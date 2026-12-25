//! Browser Extension Integration Server
//!
//! HTTP + WebSocket server for browser extension communication.
//! Runs on localhost:<port> (default 7899).
//!
//! Architecture:
//! - HTTP REST is the PRIMARY transport (always reliable if server is up)
//! - WebSocket is OPTIONAL for real-time progress events only
//! - No deep links, no protocol handlers — just direct HTTP calls
//! - Extension sends URLs → server emits Tauri events → frontend opens dialogs

mod guard;
mod handoff;

use axum::{
    extract::{
        ws::{Message, WebSocket},
        State, WebSocketUpgrade,
    },
    http::{header, Method},
    response::IntoResponse,
    routing::{get, post},
    Router,
};
use dlman_core::DlmanCore;
use dlman_types::{CoreEvent, Download, MediaDownloadRequest, MediaProtocol};
use futures_util::{SinkExt, StreamExt};
use handoff::{Handoffs, Outcome, Stage};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::{broadcast, mpsc, RwLock};
use tower_http::cors::{AllowOrigin, CorsLayer};

// ============================================================================
// Request/Response types
// ============================================================================

/// Request to show the download dialog (single URL)
#[derive(Clone, Default, Deserialize)]
pub struct ShowDialogRequest {
    pub url: String,
    pub referrer: Option<String>,
    pub filename: Option<String>,
    pub cookies: Option<String>,
    /// Where the browser's redirects ended, and the cookies it sent there.
    pub final_url: Option<String>,
    pub final_cookies: Option<String>,
    pub user_agent: Option<String>,
    pub size: Option<u64>,
    /// The browser has already received this address as a file.
    #[serde(default)]
    pub is_file: bool,
}

/// One link of a batch, with the browser's context for that address.
#[derive(Clone, Serialize, Deserialize)]
pub struct BatchLink {
    pub url: String,
    pub cookies: Option<String>,
    pub referrer: Option<String>,
}

/// Request to show the batch download dialog (multiple URLs)
#[derive(Clone, Deserialize)]
pub struct ShowBatchDialogRequest {
    pub urls: Vec<String>,
    pub referrer: Option<String>,
    /// Sent by newer extensions in addition to `urls`.
    #[serde(default)]
    pub items: Vec<BatchLink>,
    pub user_agent: Option<String>,
}

/// A detected stream, with the browser's identity.
#[derive(Deserialize)]
pub struct MediaDialogRequest {
    #[serde(flatten)]
    request: MediaDownloadRequest,
    user_agent: Option<String>,
}

/// Response after requesting a dialog
#[derive(Debug, Clone, Serialize)]
pub struct ShowDialogResponse {
    pub success: bool,
    pub error: Option<String>,
    /// Lets the browser ask whether the app took the download over.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handoff_id: Option<uuid::Uuid>,
}

impl From<Result<uuid::Uuid, String>> for ShowDialogResponse {
    fn from(shown: Result<uuid::Uuid, String>) -> Self {
        match shown {
            Ok(id) => Self { success: true, error: None, handoff_id: Some(id) },
            Err(error) => Self { success: false, error: Some(error), handoff_id: None },
        }
    }
}

/// Only what the extension displays: the full record holds cookies, credentials
/// in signed addresses and local paths.
#[derive(Debug, Serialize)]
pub struct DownloadSummary {
    pub id: uuid::Uuid,
    pub url: String,
    pub filename: String,
    pub size: Option<u64>,
    pub downloaded: u64,
    pub status: dlman_types::DownloadStatus,
    pub queue_id: uuid::Uuid,
}

impl From<Download> for DownloadSummary {
    fn from(download: Download) -> Self {
        Self {
            id: download.id,
            url: dlman_core::refresh::display_url(&download.url),
            filename: download.filename,
            size: download.size,
            downloaded: download.downloaded,
            status: download.status,
            queue_id: download.queue_id,
        }
    }
}

/// Status response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusResponse {
    pub connected: bool,
    pub version: String,
    pub active_downloads: usize,
    pub queues: usize,
}

/// Simple response for control operations
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlResponse {
    pub success: bool,
    pub error: Option<String>,
}

// ============================================================================
// WebSocket message types (simple JSON — no tagged enums, no flattening)
// ============================================================================

/// Outbound WS event sent from server → extension
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub downloaded: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eta: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

// ============================================================================
// Shared state — holds DlmanCore + Tauri AppHandle
// ============================================================================

pub struct ServerState {
    pub core: DlmanCore,
    pub app_handle: AppHandle,
    handoffs: Arc<Handoffs>,
}

// ============================================================================
// Browser Server
// ============================================================================

pub struct BrowserServer {
    core: DlmanCore,
    app_handle: AppHandle,
    port: u16,
    shutdown_tx: Option<broadcast::Sender<()>>,
}

impl BrowserServer {
    pub fn new(core: DlmanCore, app_handle: AppHandle, port: u16) -> Self {
        Self {
            core,
            app_handle,
            port,
            shutdown_tx: None,
        }
    }

    pub async fn start(&mut self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let (shutdown_tx, _) = broadcast::channel::<()>(1);
        self.shutdown_tx = Some(shutdown_tx.clone());

        let shared_state = Arc::new(RwLock::new(ServerState {
            core: self.core.clone(),
            app_handle: self.app_handle.clone(),
            handoffs: Handoffs::shared(&self.app_handle),
        }));

        let app = Router::new()
            // Health check — extension pings this to check if app is running
            .route("/ping", get(|| async { "pong" }))
            // Dialog endpoints — extension sends URLs, app shows dialogs
            .route("/api/show-dialog", post(handle_show_dialog))
            .route("/api/show-dialog/batch", post(handle_show_batch_dialog)
                .layer(axum::extract::DefaultBodyLimit::max(32 * 1024 * 1024)))
            // What became of a download the browser offered
            .route("/api/handoffs/:id", get(handle_handoff))
            .route("/api/handoffs/:id/withdraw", post(handle_withdraw_handoff))
            // REST API (data queries, download control)
            .route("/api/status", get(handle_status))
            .route("/api/queues", get(handle_get_queues))
            .route("/api/downloads", get(handle_get_downloads))
            // Download control
            .route("/api/downloads/:id/pause", post(handle_pause_download))
            .route("/api/downloads/:id/resume", post(handle_resume_download))
            .route("/api/downloads/:id/cancel", post(handle_cancel_download))
            // Media download — handles video streams from extension
            .route("/api/media/download", post(handle_media_download))
            .route("/api/media/inspect", post(handle_youtube_inspect))
            .route("/api/media/inspect/:id", get(handle_youtube_inspection))
            .route("/api/web-media/inspect", post(handle_web_media_inspect)
                .layer(axum::extract::DefaultBodyLimit::max(16 * 1024)))
            .route("/api/web-media/inspect/:id", get(handle_web_media_inspection))
            .route("/api/web-media/download", post(handle_web_media_download)
                .layer(axum::extract::DefaultBodyLimit::max(16 * 1024)))
            .route("/api/media/verify", post(handle_youtube_verification)
                .layer(axum::extract::DefaultBodyLimit::max(128 * 1024)))
            .route("/api/media/verify/:id/cancel", post(handle_cancel_youtube_verification))
            // Explicit browser capture returns sources only; it never emits a download dialog.
            .route("/web-media-capture", get(handle_web_media_capture_bridge))
            .route("/api/web-media/capture/:id", get(handle_web_media_capture_status))
            .route("/api/web-media/capture/:id/claim", post(handle_web_media_capture_claim)
                .layer(axum::extract::DefaultBodyLimit::max(256 * 1024)))
            .route("/api/web-media/capture/:id/sources", post(handle_web_media_capture_sources)
                .layer(axum::extract::DefaultBodyLimit::max(256 * 1024)))
            .route("/api/web-media/capture/:id/cancel", post(handle_web_media_capture_cancel)
                .layer(axum::extract::DefaultBodyLimit::max(256 * 1024)))
            // WebSocket for real-time events (optional)
            .route("/ws", get(handle_websocket))
            .layer(cors())
            .layer(axum::middleware::from_fn_with_state(self.port, guard::guard))
            .with_state(shared_state);

        let addr = SocketAddr::from(([127, 0, 0, 1], self.port));
        tracing::info!("Browser integration server starting on http://{}", addr);

        let listener = tokio::net::TcpListener::bind(addr).await?;

        let mut shutdown_rx = shutdown_tx.subscribe();
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.recv().await;
            })
            .await?;

        Ok(())
    }

    pub fn stop(&self) {
        if let Some(tx) = &self.shutdown_tx {
            let _ = tx.send(());
        }
    }
}

// ============================================================================
// HTTP Handlers
// ============================================================================

type SharedState = Arc<RwLock<ServerState>>;

fn cors() -> CorsLayer {
    CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(|origin, _| guard::extension_origin(origin)))
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers([header::CONTENT_TYPE, header::AUTHORIZATION])
}

/// Send an offer to the window and wait until it has it. Emitting alone also
/// succeeds while the window is loading, when nobody listens yet.
async fn present(state: &SharedState, event: &str, mut payload: serde_json::Value) -> Result<uuid::Uuid, String> {
    // The lock must not be held while waiting: pausing a download needs it too.
    let (app_handle, handoffs) = {
        let state = state.read().await;
        (state.app_handle.clone(), state.handoffs.clone())
    };
    let id = handoffs.offer();
    payload["handoff_id"] = serde_json::json!(id);
    if let Err(error) = app_handle.emit(event, payload) {
        tracing::error!("Failed to emit {event}: {error}");
        handoffs.settle(id, false);
        return Err("Failed to open the download dialog.".into());
    }
    if !handoffs.delivered(id, handoff::DELIVERY_PATIENCE).await {
        let _ = app_handle.emit(handoff::WITHDRAW_EVENT, serde_json::json!({ "id": id }));
        return Err("DLMan is not ready to show downloads yet.".into());
    }
    request_attention(&app_handle);
    Ok(id)
}

fn text(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

fn browser_agent(value: Option<String>) -> Option<String> {
    value.filter(|value| dlman_core::refresh::valid_user_agent(value))
}

/// The address to download, its cookies, and a resolved address to try first.
///
/// Cookies are never sent to another origin. If the redirects ended at one with
/// a session of its own, only that address and session can get the file; every
/// other redirect is resolved again from the original, because it may expire.
/// That includes signed addresses: they need no session, and some cookie of
/// their host must not cost the download the address that still works later.
fn download_source(request: &ShowDialogRequest) -> (String, Option<String>, Option<String>) {
    let original = (request.url.clone(), text(request.cookies.clone()));
    let resolved = request.final_url.clone().filter(|resolved| {
        *resolved != request.url
            && dlman_core::refresh::ordinary_url(resolved)
            && !(request.url.starts_with("https:") && resolved.starts_with("http:"))
    });
    let Some(resolved) = resolved else { return (original.0, original.1, None) };
    let origin = |url: &str| dlman_core::refresh::http_url(url).ok().map(|url| url.origin());
    match text(request.final_cookies.clone()) {
        Some(cookies) if origin(&resolved) != origin(&request.url) && !is_signed(&resolved) => (resolved, Some(cookies), None),
        _ => (original.0, original.1, Some(resolved)),
    }
}

/// What the browser knows about a file, besides its address and session.
fn browser_details(request: &ShowDialogRequest, final_url: Option<&str>) -> serde_json::Value {
    serde_json::json!({
        "final_url": final_url,
        "filename": text(request.filename.clone()),
        "user_agent": browser_agent(request.user_agent.clone()),
        "size": request.size,
        "is_file": request.is_file,
    })
}

/// Whether an address itself permits the download, usually for a limited time.
fn is_signed(address: &str) -> bool {
    dlman_core::refresh::http_url(address).is_ok_and(|url| url.query_pairs().any(|(name, value)| {
        let name = name.to_ascii_lowercase();
        !value.is_empty() && (["signature", "token", "hmac"].iter().any(|end| name.ends_with(end))
            || ["sig", "sign", "expires", "expiry", "exp", "policy"].contains(&name.as_str()))
    }))
}

type CaptureHttpError = (axum::http::StatusCode, &'static str);

async fn handle_web_media_inspect(
    State(state): State<SharedState>,
    headers: axum::http::HeaderMap,
    request: Result<axum::Json<dlman_types::WebMediaInspectRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<axum::Json<dlman_types::WebMediaInspection>, CaptureHttpError> {
    validate_capture_origin(&headers)?;
    let axum::Json(request) = request.map_err(|_| (axum::http::StatusCode::BAD_REQUEST, "Invalid webpage inspection."))?;
    let core = state.read().await.core.clone();
    let proxy = core.get_settings().await.proxy;
    // Background discovery is anonymous, even when saved site credentials exist.
    core.web_media.inspect_automatic(&request.url, proxy).await.map(axum::Json)
        .map_err(|error| {
            let message = error.to_string();
            if message.contains("inspection is busy") || message.contains("inspections are already running") {
                (axum::http::StatusCode::TOO_MANY_REQUESTS, "Automatic video inspection is busy.")
            } else {
                (axum::http::StatusCode::BAD_REQUEST, "Video inspection is unavailable. Retry shortly or start playback.")
            }
        })
}

async fn handle_web_media_inspection(
    State(state): State<SharedState>,
    axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
    headers: axum::http::HeaderMap,
) -> Result<axum::Json<dlman_types::WebMediaInspection>, CaptureHttpError> {
    validate_capture_origin(&headers)?;
    let core = state.read().await.core.clone();
    core.web_media.inspection(id).await.map(axum::Json)
        .map_err(|_| (axum::http::StatusCode::NOT_FOUND, "Video preview expired. Inspect the webpage again."))
}

async fn handle_web_media_download(
    State(state): State<SharedState>,
    headers: axum::http::HeaderMap,
    request: Result<axum::Json<dlman_types::WebMediaDownloadRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<axum::Json<ControlResponse>, CaptureHttpError> {
    validate_capture_origin(&headers)?;
    let axum::Json(request) = request.map_err(|_| (axum::http::StatusCode::BAD_REQUEST, "Invalid video selection."))?;
    let core = state.read().await.core.clone();
    let (preview, _) = core.web_media.validate_preview(request.inspection_id, &request.url, &request.selection).await
        .map_err(|_| (axum::http::StatusCode::BAD_REQUEST, "Video selection changed or expired. Refresh the quality list."))?;
    let payload = serde_json::json!({
        "url": request.url,
        "media_protocol": "webpage",
        "media_page_title": preview.title,
        "web_media_selection": request.selection,
        "inspection_id": request.inspection_id,
    });
    present(&state, "show-new-download-dialog", payload).await
        .map_err(|_| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "Could not open the download dialog."))?;
    Ok(axum::Json(ControlResponse { success: true, error: None }))
}

/// The fragment ticket is read only by the extension content script. This page has
/// no remote scripts and no destination links that could leak it in a referrer.
async fn handle_web_media_capture_bridge() -> impl IntoResponse {
    (
        [
            (header::CONTENT_SECURITY_POLICY, "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        axum::response::Html("<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>DLMan browser video detection</title><body style=\"font:18px system-ui;max-width:680px;margin:80px auto;padding:24px\"><h1>DLMan browser video detection</h1><p>The DLMan extension will open your requested video page in this tab. Play the video there, then return to DLMan to select a source and quality.</p><p>If this page stays open, enable the DLMan extension in this browser and retry Detect in browser. Private browsing and disabled sites are not supported.</p></body></html>"),
    )
}

fn validate_capture_origin(headers: &axum::http::HeaderMap) -> Result<(), CaptureHttpError> {
    if guard::allowed_origin(headers) {
        Ok(())
    } else {
        Err((axum::http::StatusCode::FORBIDDEN, "Use the DLMan extension for browser capture."))
    }
}

async fn handle_web_media_capture_status(
    State(state): State<SharedState>,
    axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
    headers: axum::http::HeaderMap,
) -> Result<axum::Json<dlman_types::WebMediaCapture>, CaptureHttpError> {
    validate_capture_origin(&headers)?;
    let core = state.read().await.core.clone();
    core.web_media.capture(id).await.map(axum::Json)
        .map_err(|_| (axum::http::StatusCode::NOT_FOUND, "Browser capture is unavailable or expired."))
}

async fn handle_web_media_capture_claim(
    State(state): State<SharedState>,
    axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
    headers: axum::http::HeaderMap,
    request: Result<axum::Json<dlman_types::WebMediaCaptureClaim>, axum::extract::rejection::JsonRejection>,
) -> Result<axum::Json<dlman_types::WebMediaCapture>, CaptureHttpError> {
    validate_capture_origin(&headers)?;
    let axum::Json(request) = request.map_err(|_| (axum::http::StatusCode::BAD_REQUEST, "Invalid browser capture claim."))?;
    let core = state.read().await.core.clone();
    core.web_media.claim_capture(id, request).await.map(axum::Json)
        .map_err(|_| (axum::http::StatusCode::BAD_REQUEST, "Browser capture could not be claimed. Start again in DLMan."))
}

async fn handle_web_media_capture_sources(
    State(state): State<SharedState>,
    axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
    headers: axum::http::HeaderMap,
    request: Result<axum::Json<dlman_types::WebMediaCaptureSubmission>, axum::extract::rejection::JsonRejection>,
) -> Result<axum::Json<dlman_types::WebMediaCapture>, CaptureHttpError> {
    validate_capture_origin(&headers)?;
    // Never echo deserialization diagnostics: the payload includes temporary cookies.
    let axum::Json(request) = request.map_err(|_| (axum::http::StatusCode::BAD_REQUEST, "Invalid browser capture sources."))?;
    let core = state.read().await.core.clone();
    core.web_media.submit_capture(id, request).await.map(axum::Json)
        .map_err(|_| (axum::http::StatusCode::BAD_REQUEST, "Browser capture sources were rejected. Keep the original page open and retry."))
}

async fn handle_web_media_capture_cancel(
    State(state): State<SharedState>,
    axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
    headers: axum::http::HeaderMap,
    request: Result<axum::Json<dlman_types::WebMediaCaptureClaim>, axum::extract::rejection::JsonRejection>,
) -> Result<axum::Json<ControlResponse>, CaptureHttpError> {
    validate_capture_origin(&headers)?;
    let axum::Json(request) = request.map_err(|_| (axum::http::StatusCode::BAD_REQUEST, "Invalid browser capture cancellation."))?;
    let core = state.read().await.core.clone();
    core.web_media.cancel_capture_claim(id, request).await
        .map_err(|_| (axum::http::StatusCode::BAD_REQUEST, "Browser capture could not be cancelled."))?;
    Ok(axum::Json(ControlResponse { success: true, error: None }))
}

/// Helper: activate the app window for browser download dialogs.
fn request_attention(app_handle: &AppHandle) {
    if let Some(window) = app_handle.get_webview_window("main") {
        // Show the window if hidden
        let _ = window.show();
        let _ = window.unminimize();
        if let Err(error) = window.set_focus() {
            tracing::warn!("Failed to focus download dialog window: {}", error);
        }
        // Request user attention (bounces dock icon on macOS, flashes taskbar on Windows)
        let _ = window.request_user_attention(Some(tauri::UserAttentionType::Informational));
    }
}

/// POST /api/show-dialog — single download dialog
async fn handle_show_dialog(
    State(state): axum::extract::State<SharedState>,
    axum::Json(req): axum::Json<ShowDialogRequest>,
) -> axum::Json<ShowDialogResponse> {
    let core = state.read().await.core.clone();
    let (url, cookies, final_url) = download_source(&req);
    let referrer = text(req.referrer.clone());
    let filename = text(req.filename.clone());

    if let Some(session) = core.download_manager.capture_refresh_candidate(
        url.clone(), referrer.clone(), filename.clone(), cookies.clone(), req.user_agent.clone(),
    ).await {
        if let Ok(mut payload) = serde_json::to_value(&session) {
            // The user may still choose an ordinary download of this file.
            payload["browser"] = browser_details(&req, final_url.as_deref());
            if let Ok(id) = present(&state, "download-refresh-candidate", payload).await {
                state.read().await.handoffs.replaces_address(id, url);
                return axum::Json(Ok(id).into());
            }
        }
        // Restore the ordinary dialog if the refresh UI did not take it.
        if let Some(candidate) = session.candidate {
            let _ = core.download_manager.release_refresh_candidate(session.session_id, candidate.candidate_id).await;
        }
    }

    // Auto-detect HLS/DASH streaming URLs and include media metadata
    // so the frontend dialog routes to start_media_download instead of add_download.
    let url_lower = url.split('?').next().unwrap_or(&url).to_lowercase();
    let media_protocol = if url_lower.ends_with(".m3u8") || url_lower.contains(".m3u8/") {
        Some("hls")
    } else if url_lower.ends_with(".mpd") || url_lower.contains(".mpd/") {
        Some("dash")
    } else {
        None
    };

    // Emit event to frontend with the full request (url, referrer, filename, cookies)
    let mut payload = browser_details(&req, final_url.as_deref());
    payload["url"] = serde_json::json!(url);
    payload["referrer"] = serde_json::json!(referrer);
    payload["cookies"] = serde_json::json!(cookies);
    if media_protocol.is_some() {
        // Include media metadata when URL is a streaming manifest
        payload["media_protocol"] = serde_json::json!(media_protocol);
        payload["media_master_url"] = serde_json::json!(url);
    }
    axum::Json(present(&state, "show-new-download-dialog", payload).await.into())
}

/// POST /api/show-dialog/batch — bulk download dialog
async fn handle_show_batch_dialog(
    State(state): axum::extract::State<SharedState>,
    axum::Json(req): axum::Json<ShowBatchDialogRequest>,
) -> axum::Json<ShowDialogResponse> {
    let user_agent = browser_agent(req.user_agent.clone());
    let mut items = batch_links(req);

    let shown = match items.len() {
        0 => Err("No URLs provided".to_string()),
        // If single URL, use the single dialog
        1 => {
            let item = items.remove(0);
            present(&state, "show-new-download-dialog", serde_json::json!({
                "url": item.url,
                "referrer": item.referrer,
                "cookies": item.cookies,
                "user_agent": user_agent,
            })).await
        }
        // Multiple URLs → batch dialog
        _ => present(&state, "show-batch-download-dialog", serde_json::json!({
            "items": items,
            "user_agent": user_agent,
        })).await,
    };
    axum::Json(shown.into())
}

/// Older extensions send only the addresses and one common page.
fn batch_links(request: ShowBatchDialogRequest) -> Vec<BatchLink> {
    let links = if request.items.is_empty() {
        request.urls.into_iter().map(|url| BatchLink { url, cookies: None, referrer: None }).collect()
    } else {
        request.items
    };
    let page = text(request.referrer);
    links.into_iter().map(|link| BatchLink {
        url: link.url,
        cookies: text(link.cookies),
        referrer: text(link.referrer).or_else(|| page.clone()),
    }).collect()
}

#[derive(Serialize)]
struct HandoffResponse {
    status: Outcome,
}

/// GET /api/handoffs/:id — may the browser discard its own copy?
async fn handle_handoff(
    State(state): State<SharedState>,
    axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
) -> Result<axum::Json<HandoffResponse>, axum::http::StatusCode> {
    let (core, handoffs) = {
        let state = state.read().await;
        (state.core.clone(), state.handoffs.clone())
    };
    let status = match handoffs.stage(id).ok_or(axum::http::StatusCode::NOT_FOUND)? {
        Stage::Sent | Stage::Received => Outcome::Pending,
        Stage::Accepted => Outcome::Accepted,
        Stage::Rejected => Outcome::Rejected,
        Stage::Added(download) => {
            // Asked first: a transfer that ends in between has saved its result.
            let running = core.download_manager.is_active(download).await;
            match core.get_download(download).await {
                Ok(download) => handoffs.judge(id, Some(&download), running),
                Err(dlman_core::DlmanError::NotFound(_)) => handoffs.judge(id, None, running),
                // A list that cannot be read now says nothing about the download.
                Err(_) => Outcome::Pending,
            }
        }
    };
    Ok(axum::Json(HandoffResponse { status }))
}

/// POST /api/handoffs/:id/withdraw — the browser has finished the file itself
/// or continues with it.
async fn handle_withdraw_handoff(
    State(state): State<SharedState>,
    axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
) -> axum::Json<ControlResponse> {
    let state = state.read().await;
    let withdrawn = state.handoffs.withdraw(id);
    if withdrawn {
        let _ = state.app_handle.emit(handoff::WITHDRAW_EVENT, serde_json::json!({ "id": id }));
    }
    axum::Json(ControlResponse { success: withdrawn, error: None })
}

async fn handle_status(
    State(state): axum::extract::State<SharedState>,
) -> impl axum::response::IntoResponse {
    let state = state.read().await;
    let downloads = state.core.get_all_downloads().await.unwrap_or_default();
    let queues = state.core.get_queues().await;

    let active = downloads
        .iter()
        .filter(|d| {
            matches!(
                d.status,
                dlman_types::DownloadStatus::Downloading | dlman_types::DownloadStatus::Pending
            )
        })
        .count();

    axum::Json(StatusResponse {
        connected: true,
        version: env!("CARGO_PKG_VERSION").to_string(),
        active_downloads: active,
        queues: queues.len(),
    })
}

async fn handle_get_queues(
    State(state): axum::extract::State<SharedState>,
) -> impl axum::response::IntoResponse {
    let state = state.read().await;
    let queues = state.core.get_queues().await;
    axum::Json(queues)
}

async fn handle_get_downloads(
    State(state): axum::extract::State<SharedState>,
) -> impl axum::response::IntoResponse {
    let state = state.read().await;
    match state.core.get_all_downloads().await {
        Ok(downloads) => axum::Json(downloads.into_iter().map(DownloadSummary::from).collect()),
        Err(_) => axum::Json(Vec::new()),
    }
}

async fn handle_pause_download(
    State(state): axum::extract::State<SharedState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> impl axum::response::IntoResponse {
    let Ok(uuid) = uuid::Uuid::parse_str(&id) else {
        return axum::Json(ControlResponse {
            success: false,
            error: Some("Invalid download ID".to_string()),
        });
    };

    let state = state.read().await;
    match state.core.pause_download(uuid).await {
        Ok(_) => axum::Json(ControlResponse {
            success: true,
            error: None,
        }),
        Err(e) => axum::Json(ControlResponse {
            success: false,
            error: Some(e.to_string()),
        }),
    }
}

async fn handle_resume_download(
    State(state): axum::extract::State<SharedState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> impl axum::response::IntoResponse {
    let Ok(uuid) = uuid::Uuid::parse_str(&id) else {
        return axum::Json(ControlResponse {
            success: false,
            error: Some("Invalid download ID".to_string()),
        });
    };

    let state = state.read().await;
    match state.core.resume_download(uuid).await {
        Ok(_) => axum::Json(ControlResponse {
            success: true,
            error: None,
        }),
        Err(e) => axum::Json(ControlResponse {
            success: false,
            error: Some(e.to_string()),
        }),
    }
}

async fn handle_cancel_download(
    State(state): axum::extract::State<SharedState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> impl axum::response::IntoResponse {
    let Ok(uuid) = uuid::Uuid::parse_str(&id) else {
        return axum::Json(ControlResponse {
            success: false,
            error: Some("Invalid download ID".to_string()),
        });
    };

    let state = state.read().await;
    match state.core.cancel_download(uuid).await {
        Ok(_) => axum::Json(ControlResponse {
            success: true,
            error: None,
        }),
        Err(e) => axum::Json(ControlResponse {
            success: false,
            error: Some(e.to_string()),
        }),
    }
}

// ============================================================================
// Media Download — handles video stream downloads from extension
// ============================================================================

/// POST /api/media/download — show dialog for detected media stream
///
/// UNIFIED PIPELINE: ALL protocols (Direct, HLS, DASH) go through the
/// download dialog first. The user must approve before any download starts.
/// This matches the standard download flow and enables pause/cancel.
async fn handle_youtube_inspect(
    State(state): axum::extract::State<SharedState>,
    axum::Json(request): axum::Json<dlman_types::YoutubeInspectRequest>,
) -> Result<axum::Json<dlman_types::YoutubeInspection>, (axum::http::StatusCode, String)> {
    let core = state.read().await.core.clone();
    let proxy = core.get_settings().await.proxy;
    core.youtube.inspect(&request.url, proxy).await.map(axum::Json)
        .map_err(|error| (axum::http::StatusCode::BAD_REQUEST, error.to_string()))
}

async fn handle_youtube_verification(
    State(state): axum::extract::State<SharedState>,
    headers: axum::http::HeaderMap,
    request: Result<axum::Json<dlman_types::YoutubeVerificationSubmission>, axum::extract::rejection::JsonRejection>,
) -> Result<axum::Json<ControlResponse>, (axum::http::StatusCode, String)> {
    // A random, single-use token issued only through Tauri authorizes this submission.
    // Never return the payload or arbitrary deserialization diagnostics to the caller.
    let origin = headers.get(header::ORIGIN).and_then(|value| value.to_str().ok()).unwrap_or("");
    if !origin.is_empty() && !origin.starts_with("chrome-extension://") && !origin.starts_with("moz-extension://") {
        return Err((axum::http::StatusCode::FORBIDDEN, "Use the DLMan extension to share verification.".into()));
    }
    let axum::Json(request) = request.map_err(|_| (axum::http::StatusCode::BAD_REQUEST, "Invalid browser verification payload.".into()))?;
    let core = state.read().await.core.clone();
    core.youtube.complete_verification(request).await
        .map_err(|error| (axum::http::StatusCode::BAD_REQUEST, error.to_string()))?;
    Ok(axum::Json(ControlResponse { success: true, error: None }))
}

async fn handle_youtube_inspection(
    State(state): axum::extract::State<SharedState>, axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
) -> Result<axum::Json<dlman_types::YoutubeInspection>, (axum::http::StatusCode, String)> {
    let core = state.read().await.core.clone();
    core.youtube.inspection(id).await.map(axum::Json)
        .map_err(|error| (axum::http::StatusCode::NOT_FOUND, error.to_string()))
}

async fn handle_cancel_youtube_verification(
    State(state): axum::extract::State<SharedState>,
    axum::extract::Path(id): axum::extract::Path<uuid::Uuid>,
) -> axum::Json<ControlResponse> {
    // The single-use challenge also authorizes cancellation; no session data is returned.
    state.read().await.core.youtube.cancel_verification(id).await;
    axum::Json(ControlResponse { success: true, error: None })
}

async fn handle_media_download(
    State(state): axum::extract::State<SharedState>,
    axum::Json(MediaDialogRequest { request: req, user_agent }): axum::Json<MediaDialogRequest>,
) -> axum::Json<ShowDialogResponse> {
    if req.media.protocol == MediaProtocol::Youtube {
        let core = state.read().await.core.clone();
        let validation = match (&req.youtube_selection, req.inspection_id) {
            (Some(selection), Some(id)) => core.youtube.validate_preview(id, &req.media.master_url, selection).await.map(|_| ()),
            _ => Err(dlman_core::DlmanError::InvalidOperation("Select a YouTube quality before downloading.".into())),
        };
        if let Err(error) = validation {
            return axum::Json(Err(error.to_string()).into());
        }
    }

    // For ALL protocols, show the download dialog first.
    // The dialog will call /api/media/start when the user confirms.
    let download_url = match req.media.protocol {
        MediaProtocol::Direct => {
            // For direct files, use variant URL if specified
            if let Some(idx) = req.variant_index {
                req.media
                    .variants
                    .get(idx)
                    .map(|v| v.url.clone())
                    .unwrap_or(req.media.master_url.clone())
            } else {
                req.media.master_url.clone()
            }
        }
        MediaProtocol::Hls | MediaProtocol::Dash | MediaProtocol::Youtube => {
            // For streaming protocols, use the master URL
            req.media.master_url.clone()
        }
    };

    // Build a human-readable filename from page title or URL.
    // Filter out manifest filenames (master.m3u8 etc.) — they're not useful.
    let clean_filename = req.output_filename.clone()
        .or_else(|| req.media.filename.clone())
        .and_then(|f| {
            let lower = f.to_lowercase();
            if lower.ends_with(".m3u8") || lower.ends_with(".mpd")
                || lower == "master" || lower == "index" || lower == "playlist"
            {
                None // useless manifest name, skip it
            } else {
                Some(f)
            }
        });
    let filename = clean_filename
        .or_else(|| {
            req.media.page_title.as_ref().map(|title| {
                let sanitized: String = title
                    .chars()
                    .map(|c| if "/\\:*?\"<>|".contains(c) { '_' } else { c })
                    .collect();
                let sanitized = sanitized.trim().to_string();
                if !sanitized.is_empty() && sanitized.len() <= 200 {
                    sanitized
                } else {
                    "video".to_string()
                }
            })
        });

    let browser = req.media.protocol != MediaProtocol::Youtube;
    let payload = serde_json::json!({
        "url": download_url,
        "referrer": text(req.media.referrer),
        "filename": filename,
        "cookies": text(req.media.cookies).filter(|_| browser),
        "user_agent": browser_agent(user_agent).filter(|_| browser),
        "youtube_selection": req.youtube_selection,
        "media_quality": req.media_quality,
        "inspection_id": req.inspection_id,
        // Pass media metadata for HLS/DASH so the start command has full context
        "media_protocol": format!("{:?}", req.media.protocol).to_lowercase(),
        "media_master_url": req.media.master_url,
        "media_page_title": req.media.page_title,
        "variant_index": req.variant_index,
    });

    axum::Json(present(&state, "show-new-download-dialog", payload).await.into())
}

// ============================================================================
// WebSocket — real-time event streaming only
// ============================================================================

async fn handle_websocket(
    ws: WebSocketUpgrade,
    State(state): State<SharedState>,
) -> impl IntoResponse {
    ws.on_upgrade(|socket| handle_ws_connection(socket, state))
}

async fn handle_ws_connection(socket: WebSocket, state: SharedState) {
    let (mut ws_sender, mut ws_receiver) = socket.split();

    // Create an mpsc channel so the event-forwarding task can send to the WS sender
    let (tx, mut rx) = mpsc::channel::<String>(128);

    // Task 1: Drain mpsc → WebSocket sender
    let send_task = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if ws_sender.send(Message::Text(msg.into())).await.is_err() {
                break;
            }
        }
    });

    // Task 2: Forward core events → mpsc channel
    let server_state = state.read().await;
    let mut event_rx = server_state.core.subscribe();
    drop(server_state);

    let event_tx = tx.clone();
    let forward_task = tokio::spawn(async move {
        loop {
            let event = match event_rx.recv().await {
                Ok(event) => event,
                // Missed progress is made up for by the next event.
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            };
            let ws_event = match &event {
                CoreEvent::DownloadProgress {
                    id,
                    downloaded,
                    total,
                    speed,
                    eta,
                } => Some(WsEvent {
                    event_type: "progress".to_string(),
                    id: Some(id.to_string()),
                    downloaded: Some(*downloaded),
                    total: *total,
                    speed: Some(*speed),
                    eta: *eta,
                    status: None,
                    message: None,
                }),
                CoreEvent::DownloadStatusChanged { id, status, error } => Some(WsEvent {
                    event_type: "status_changed".to_string(),
                    id: Some(id.to_string()),
                    downloaded: None,
                    total: None,
                    speed: None,
                    eta: None,
                    status: Some(format!("{:?}", status).to_lowercase()),
                    message: error.clone(),
                }),
                CoreEvent::DownloadAdded { download } => Some(WsEvent {
                    event_type: "download_added".to_string(),
                    id: Some(download.id.to_string()),
                    downloaded: None,
                    total: download.size,
                    speed: None,
                    eta: None,
                    status: Some(format!("{:?}", download.status).to_lowercase()),
                    message: Some(download.filename.clone()),
                }),
                CoreEvent::Error { message, .. } => Some(WsEvent {
                    event_type: "error".to_string(),
                    id: None,
                    downloaded: None,
                    total: None,
                    speed: None,
                    eta: None,
                    status: None,
                    message: Some(message.clone()),
                }),
                _ => None,
            };

            if let Some(evt) = ws_event {
                if let Ok(json) = serde_json::to_string(&evt) {
                    if event_tx.send(json).await.is_err() {
                        break; // WS closed
                    }
                }
            }
        }
    });

    // Task 3: Handle incoming WS messages (ping/pong keepalive only)
    let ping_tx = tx.clone();
    while let Some(result) = ws_receiver.next().await {
        match result {
            Ok(Message::Text(text)) => {
                // Simple ping/pong for keepalive
                let text_str: &str = &text;
                if text_str.trim() == "\"ping\"" || text_str.trim() == "ping" {
                    let _ = ping_tx.send("\"pong\"".to_string()).await;
                }
                // All other operations go through HTTP REST — WS is events-only
            }
            Ok(Message::Ping(data)) => {
                let _ = ping_tx.send(String::from_utf8_lossy(&data).to_string()).await;
            }
            Ok(Message::Close(_)) => break,
            Err(_) => break,
            _ => {}
        }
    }

    // Cleanup
    forward_task.abort();
    send_task.abort();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(final_url: &str, final_cookies: Option<&str>) -> ShowDialogRequest {
        ShowDialogRequest {
            url: "https://site.test/download?token=1".into(),
            cookies: Some("site=1".into()),
            final_url: Some(final_url.into()),
            final_cookies: final_cookies.map(str::to_owned),
            ..Default::default()
        }
    }

    #[test]
    fn redirected_downloads_never_mix_the_cookies_of_two_origins() {
        let original = "https://site.test/download?token=1".to_owned();
        // A signed address without a session expires, so the original stays.
        let cdn = "https://cdn.test/file.zip?signature=1";
        assert_eq!(
            download_source(&request(cdn, None)),
            (original.clone(), Some("site=1".into()), Some(cdn.into()))
        );
        assert_eq!(download_source(&request(cdn, Some(" "))).0, original);
        // Nor does it need one: any cookie of its host is unrelated.
        for signed in [cdn, "https://cdn.test/a?se=2026&sig=x", "https://cdn.test/a?X-Amz-Signature=x", "https://cdn.test/a?Expires=1"] {
            assert_eq!(
                download_source(&request(signed, Some("cdn=2"))),
                (original.clone(), Some("site=1".into()), Some(signed.into()))
            );
        }
        // Only the session of the other origin opens this one.
        let private = "https://cdn.test/download?id=5&export=download&sig=";
        assert_eq!(
            download_source(&request(private, Some("cdn=2"))),
            (private.into(), Some("cdn=2".into()), None)
        );
        let moved = "https://site.test/files/file.zip";
        assert_eq!(
            download_source(&request(moved, Some("site=1; path=2"))),
            (original.clone(), Some("site=1".into()), Some(moved.into()))
        );
        for unusable in ["", "blob:https://site.test/1", "http://cdn.test/file.zip", &original] {
            assert_eq!(download_source(&request(unusable, Some("cdn=2"))), (original.clone(), Some("site=1".into()), None));
        }
    }

    #[test]
    fn requests_of_older_extensions_are_still_understood() {
        let single: ShowDialogRequest = serde_json::from_str(r#"{"url":"https://a.test/1","referrer":""}"#).unwrap();
        assert!(!single.is_file && single.final_url.is_none());
        let batch: ShowBatchDialogRequest =
            serde_json::from_str(r#"{"urls":["https://a.test/1","https://b.test/2"],"referrer":"https://a.test/"}"#).unwrap();
        let links = batch_links(batch);
        assert_eq!(links.len(), 2);
        assert!(links.iter().all(|link| link.cookies.is_none() && link.referrer.as_deref() == Some("https://a.test/")));
    }

    #[test]
    fn batch_links_keep_their_own_cookies_and_page() {
        let batch: ShowBatchDialogRequest = serde_json::from_value(serde_json::json!({
            "urls": ["https://a.test/1", "https://b.test/2"],
            "referrer": "https://a.test/",
            "items": [
                { "url": "https://a.test/1", "cookies": "a=1", "referrer": "https://a.test/frame" },
                { "url": "https://b.test/2", "cookies": "" },
            ],
        })).unwrap();
        let links = batch_links(batch);
        assert_eq!(links[0].cookies.as_deref(), Some("a=1"));
        assert_eq!(links[0].referrer.as_deref(), Some("https://a.test/frame"));
        assert_eq!(links[1].cookies, None);
        assert_eq!(links[1].referrer.as_deref(), Some("https://a.test/"));
    }

    #[test]
    fn listed_downloads_contain_no_secrets() {
        let mut download = Download::new("https://a.test/file.zip?signature=secret".into(), "C:/secret/folder".into(), uuid::Uuid::nil());
        download.filename = "file.zip".into();
        download.final_url = Some("https://cdn.test/file.zip?signature=secret".into());
        download.source_page_url = Some("https://a.test/?session=secret".into());
        download.cookies = Some("sid=secret".into());
        download.user_agent = Some("secret agent".into());
        download.error = Some("secret".into());
        let listed = serde_json::to_value(DownloadSummary::from(download)).unwrap();
        assert!(!listed.to_string().contains("secret"), "{listed}");
        assert_eq!(listed["url"], "https://a.test/file.zip");
        assert_eq!(listed["filename"], "file.zip");
        assert_eq!(listed["status"], "pending");
    }

    #[test]
    fn dialog_responses_name_the_handoff_only_on_success() {
        let id = uuid::Uuid::new_v4();
        let shown = serde_json::to_value(ShowDialogResponse::from(Ok(id))).unwrap();
        assert_eq!(shown, serde_json::json!({ "success": true, "error": null, "handoff_id": id }));
        let failed = serde_json::to_value(ShowDialogResponse::from(Err("no".to_string()))).unwrap();
        assert_eq!(failed, serde_json::json!({ "success": false, "error": "no" }));
    }
}
