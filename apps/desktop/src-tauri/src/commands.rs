//! Tauri commands for the desktop application

use crate::state::AppState;
use dlman_core::KnownFile;
use dlman_types::{Download, LinkInfo, Queue, QueueOptions, Settings, SiteCredential};
use std::path::PathBuf;
use tauri::{Manager, State};
use uuid::Uuid;

// ============================================================================
// Download Commands
// ============================================================================

/// Optional pre-probed info from batch import
#[derive(serde::Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub struct ProbedInfo {
    pub filename: Option<String>,
    pub size: Option<u64>,
    pub final_url: Option<String>,
}

/// What the page knows about a download: from probing it, and from the browser
/// that handed it over.
fn known_file(info: Option<ProbedInfo>, user_agent: Option<String>, source_page_url: Option<String>) -> KnownFile {
    let info = info.unwrap_or_default();
    KnownFile { filename: info.filename, size: info.size, final_url: info.final_url, source_page_url, user_agent }
}

/// A login typed for one download that the user chose not to save.
#[derive(serde::Deserialize)]
pub struct OneTimeCredentials {
    pub username: String,
    pub password: String,
}

#[tauri::command(rename_all = "snake_case")]
pub async fn add_download(
    state: State<'_, AppState>,
    url: String,
    destination: String,
    queue_id: String,
    category_id: Option<String>,
    probed_info: Option<ProbedInfo>,
    start_later: Option<bool>,
    cookies: Option<String>,
    user_agent: Option<String>,
    source_page_url: Option<String>,
) -> Result<Download, String> {
    tracing::info!("[add_download] URL={} start_later={:?}", dlman_core::refresh::display_url(&url), start_later);
    // The core preserves destination, queue and category when routing manifest URLs.
    let queue_uuid = Uuid::parse_str(&queue_id).map_err(|e| e.to_string())?;
    let category_uuid = category_id.map(|s| Uuid::parse_str(&s).map_err(|e| e.to_string())).transpose()?;
    let dest_path = PathBuf::from(destination);
    let auto_start = !start_later.unwrap_or(false);

    state
        .with_core_async(|core| async move { 
            // The dialog has usually probed the address already, so its name and
            // size spare another request. The name is also editable there.
            let known = known_file(probed_info, user_agent, source_page_url);
            let download = core.add_known_download(
                &url, dest_path, queue_uuid, category_uuid, cookies, known, false,
            ).await?;
            if auto_start { core.resume_download(download.id).await?; }
            Ok(download)
        })
        .await
}

/// Request for batch adding downloads
#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct BatchDownloadRequest {
    pub url: String,
    pub probed_info: Option<ProbedInfo>,
    /// The browser's context for this link, for links from the extension.
    pub cookies: Option<String>,
    pub user_agent: Option<String>,
    pub source_page_url: Option<String>,
}

/// Add multiple downloads at once (batch import)
#[tauri::command(rename_all = "snake_case")]
pub async fn add_downloads_batch(
    state: State<'_, AppState>,
    downloads: Vec<BatchDownloadRequest>,
    destination: String,
    queue_id: String,
    category_id: Option<String>,
    start_immediately: Option<bool>,
) -> Result<Vec<Download>, String> {
    let queue_uuid = Uuid::parse_str(&queue_id).map_err(|e| e.to_string())?;
    let category_uuid = category_id.map(|s| Uuid::parse_str(&s).map_err(|e| e.to_string())).transpose()?;
    let dest_path = PathBuf::from(destination);
    let should_start = start_immediately.unwrap_or(false);

    state
        .with_core_async(|core| async move {
            Ok(add_batch(&core, downloads, dest_path, queue_uuid, category_uuid, should_start).await)
        })
        .await
}

/// Add every download that can be added. They only start once all are there,
/// and only as many at a time as the queue and global limits allow.
async fn add_batch(
    core: &dlman_core::DlmanCore,
    requests: Vec<BatchDownloadRequest>,
    destination: PathBuf,
    queue_id: Uuid,
    category_id: Option<Uuid>,
    start: bool,
) -> Vec<Download> {
    use futures_util::StreamExt;
    // Links without a known name are looked up, a few at a time.
    let added: Vec<Option<Download>> = futures_util::stream::iter(requests)
        .map(|request| {
            let destination = destination.clone();
            async move {
                let known = known_file(request.probed_info, request.user_agent, request.source_page_url);
                match core.add_known_download(&request.url, destination, queue_id, category_id, request.cookies, known, false).await {
                    Ok(download) => Some(download),
                    Err(e) => {
                        tracing::warn!("Failed to add download {}: {}", dlman_core::refresh::display_url(&request.url), e);
                        None // Continue with other downloads
                    }
                }
            }
        })
        .buffered(8)
        .collect()
        .await;
    let added: Vec<Download> = added.into_iter().flatten().collect();
    if start {
        let ids: Vec<Uuid> = added.iter().map(|download| download.id).collect();
        for (id, error) in core.start_within_limits(&ids).await {
            tracing::warn!("Failed to start download {}: {}", id, error);
        }
    }
    added
}

#[tauri::command]
pub async fn pause_download(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let uuid = Uuid::parse_str(&id).map_err(|e| e.to_string())?;
    state
        .with_core_async(|core| async move { core.pause_download(uuid).await })
        .await
}

/// Start one download now, even if the queue is full. `credentials` is a login
/// for this download only; it is kept in memory and never saved.
#[tauri::command]
pub async fn resume_download(
    state: State<'_, AppState>,
    id: String,
    credentials: Option<OneTimeCredentials>,
) -> Result<(), String> {
    let uuid = Uuid::parse_str(&id).map_err(|e| e.to_string())?;
    state
        .with_core_async(|core| async move {
            if let Some(login) = credentials {
                core.download_manager.set_session_login(uuid, login.username, login.password).await?;
            }
            core.resume_download(uuid).await
        })
        .await
}

/// Start several downloads, only as many at a time as the queue and global
/// limits allow. The others stay queued and start by themselves later.
/// Fails if some cannot be started, after dealing with all of them.
#[tauri::command]
pub async fn resume_downloads(state: State<'_, AppState>, ids: Vec<String>) -> Result<(), String> {
    let ids = parse_ids(&ids)?;
    state
        .with_core_async(|core| async move {
            let mut failed = core.start_within_limits(&ids).await;
            for (id, error) in &failed {
                tracing::warn!("Failed to start download {}: {}", id, error);
            }
            failed.pop().map_or(Ok(()), |(_, error)| Err(error))
        })
        .await
}

/// Move downloads to another queue, whose limits then apply to them. Each one
/// that moved is announced with a `download-updated` event.
#[tauri::command(rename_all = "snake_case")]
pub async fn move_downloads(state: State<'_, AppState>, ids: Vec<String>, queue_id: String) -> Result<(), String> {
    let ids = parse_ids(&ids)?;
    let queue_id = Uuid::parse_str(&queue_id).map_err(|e| e.to_string())?;
    state
        .with_core_async(|core| async move { core.move_downloads(ids, queue_id).await })
        .await
}

fn parse_ids(ids: &[String]) -> Result<Vec<Uuid>, String> {
    ids.iter().map(|id| Uuid::parse_str(id).map_err(|e| e.to_string())).collect()
}

#[tauri::command]
pub async fn begin_download_refresh(state: State<'_, AppState>, id: String) -> Result<dlman_core::refresh::RefreshSessionInfo, String> {
    let id = Uuid::parse_str(&id).map_err(|e| e.to_string())?;
    state.with_core_async(|core| async move { core.download_manager.begin_refresh(id).await }).await
}

#[derive(serde::Serialize)]
pub struct RefreshAddressResult {
    download: Download,
    started: bool,
    error: Option<String>,
}

#[tauri::command(rename_all = "snake_case")]
pub async fn refresh_download_address(
    state: State<'_, AppState>, session_id: String, url: Option<String>, candidate_id: Option<String>,
) -> Result<RefreshAddressResult, String> {
    let session_id = Uuid::parse_str(&session_id).map_err(|e| e.to_string())?;
    let candidate_id = candidate_id.map(|id| Uuid::parse_str(&id)).transpose().map_err(|e| e.to_string())?;
    state.with_core_async(|core| async move {
        let mut download = core.download_manager.refresh_address(session_id, url, candidate_id).await?;
        let started = core.resume_download(download.id).await.is_ok();
        download.cookies = None;
        Ok(RefreshAddressResult { download, started, error: if started { None } else {
            Some("Address saved, but the download could not start. Try Resume again.".into())
        } })
    }).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn cancel_download_refresh(state: State<'_, AppState>, session_id: String) -> Result<(), String> {
    let session_id = Uuid::parse_str(&session_id).map_err(|e| e.to_string())?;
    state.with_core_async(|core| async move { core.download_manager.cancel_refresh(session_id).await; Ok(()) }).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn release_refresh_candidate(
    app: tauri::AppHandle, state: State<'_, AppState>, session_id: String, candidate_id: String,
) -> Result<(), String> {
    use tauri::Emitter;
    let session_id = Uuid::parse_str(&session_id).map_err(|e| e.to_string())?;
    let candidate_id = Uuid::parse_str(&candidate_id).map_err(|e| e.to_string())?;
    let capture = state.with_core_async(|core| async move {
        let capture = core.download_manager.release_refresh_candidate(session_id, candidate_id).await?;
        core.download_manager.cancel_refresh(session_id).await;
        Ok(capture)
    }).await?;
    app.emit("show-new-download-dialog", capture).map_err(|_| "Could not open the new-download dialog.".to_string())
}

/// Try a failed download again. For `credentials` see [`resume_download`].
#[tauri::command]
pub async fn retry_download(
    state: State<'_, AppState>,
    id: String,
    credentials: Option<OneTimeCredentials>,
) -> Result<(), String> {
    let uuid = Uuid::parse_str(&id).map_err(|e| e.to_string())?;
    state
        .with_core_async(|core| async move {
            if let Some(login) = credentials {
                core.download_manager.set_session_login(uuid, login.username, login.password).await?;
            }
            core.retry_download(uuid).await
        })
        .await
}

#[tauri::command]
pub async fn cancel_download(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let uuid = Uuid::parse_str(&id).map_err(|e| e.to_string())?;
    state
        .with_core_async(|core| async move { core.cancel_download(uuid).await })
        .await
}

/// Begin an explicit, video-scoped browser verification challenge.
#[tauri::command(rename_all = "snake_case")]
pub async fn begin_youtube_verification(state: State<'_, AppState>, url: String) -> Result<dlman_types::YoutubeVerification, String> {
    state.with_core_async(|core| async move { core.youtube.begin_verification(&url).await }).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_youtube_verification(state: State<'_, AppState>, id: String) -> Result<bool, String> {
    let id = Uuid::parse_str(&id).map_err(|_| "Invalid verification ID")?;
    state.with_core_async(|core| async move { core.youtube.verification_ready(id).await }).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn cancel_youtube_verification(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let id = Uuid::parse_str(&id).map_err(|_| "Invalid verification ID")?;
    state.with_core_async(|core| async move { core.youtube.cancel_verification(id).await; Ok(()) }).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn inspect_youtube(state: State<'_, AppState>, url: String) -> Result<dlman_types::YoutubeInspection, String> {
    state.with_core_async(|core| async move {
        let proxy = core.get_settings().await.proxy;
        core.youtube.inspect(&url, proxy).await
    }).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_youtube_inspection(state: State<'_, AppState>, id: String) -> Result<dlman_types::YoutubeInspection, String> {
    let id = Uuid::parse_str(&id).map_err(|_| "Invalid inspection ID")?;
    state.with_core_async(|core| async move { core.youtube.inspection(id).await }).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn start_youtube_download(state: State<'_, AppState>, url: String, inspection_id: String,
    selection: dlman_types::YoutubeSelection, destination: String, queue_id: String,
    category_id: Option<String>, filename: Option<String>, start_later: Option<bool>,
) -> Result<Download, String> {
    let inspection_id = Uuid::parse_str(&inspection_id).map_err(|_| "Invalid inspection ID")?;
    let queue_id = Uuid::parse_str(&queue_id).map_err(|_| "Invalid queue ID")?;
    let category_id = category_id.map(|id| Uuid::parse_str(&id)).transpose().map_err(|_| "Invalid category ID")?;
    state.with_core_async(|core| async move {
        core.add_youtube_download(&url, inspection_id, selection, PathBuf::from(destination), queue_id,
            category_id, filename, !start_later.unwrap_or(false)).await
    }).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn inspect_web_media(
    state: State<'_, AppState>, url: String, capture_id: Option<String>, source_id: Option<String>,
    referrer: Option<String>, cookies: Option<String>, user_agent: Option<String>,
    page_title: Option<String>, master_url: Option<String>,
) -> Result<dlman_types::WebMediaInspection, String> {
    let capture_id = capture_id.map(|id| Uuid::parse_str(&id)).transpose().map_err(|_| "Invalid capture ID")?;
    let _ = page_title;
    let probe_url = master_url.clone().unwrap_or_else(|| url.clone());
    let context = if referrer.is_some() || cookies.is_some() || master_url.is_some() {
        Some(dlman_core::media::web::legacy_context(&probe_url, referrer, cookies)
            .map_err(|e| e.to_string())?.with_user_agent(user_agent))
    } else { None };
    state.with_core_async(|core| async move {
        let proxy = core.get_settings().await.proxy;
        // Saved site credentials are used only for classifying an ordinary file.
        // They are never passed to webpage extraction or the browser capture flow.
        let credentials = if capture_id.is_none() {
            core.download_manager.db().find_credentials_for_url(&probe_url).await?
                .into_iter().find(|credential| credential.enabled)
                .map(|credential| (credential.username, credential.password))
        } else { None };
        core.web_media.inspect_with_probe_credentials(&url, proxy, capture_id, source_id, context, credentials).await
    }).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_web_media_inspection(state: State<'_, AppState>, id: String) -> Result<dlman_types::WebMediaInspection, String> {
    let id = Uuid::parse_str(&id).map_err(|_| "Invalid inspection ID")?;
    state.with_core_async(|core| async move { core.web_media.inspection(id).await }).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn start_web_media_download(
    state: State<'_, AppState>, url: String, inspection_id: String,
    selection: dlman_types::WebMediaSelection, destination: String, queue_id: String,
    category_id: Option<String>, filename: Option<String>, start_later: Option<bool>,
) -> Result<Download, String> {
    let inspection_id = Uuid::parse_str(&inspection_id).map_err(|_| "Invalid inspection ID")?;
    let queue_id = Uuid::parse_str(&queue_id).map_err(|_| "Invalid queue ID")?;
    let category_id = category_id.map(|id| Uuid::parse_str(&id)).transpose().map_err(|_| "Invalid category ID")?;
    state.with_core_async(|core| async move {
        core.add_web_media_download(&url, inspection_id, selection, PathBuf::from(destination), queue_id,
            category_id, filename, !start_later.unwrap_or(false)).await
    }).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn begin_web_media_capture(state: State<'_, AppState>, url: String) -> Result<dlman_types::WebMediaCapture, String> {
    // The port in use, which differs from the setting if that one is taken.
    let port = state.browser_server_status().await?.port;
    state.with_core_async(|core| async move {
        let mut capture = core.web_media.begin_capture(&url).await?;
        capture.bridge_url = Some(format!("http://127.0.0.1:{port}/web-media-capture#{}", capture.id));
        Ok(capture)
    }).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_web_media_capture(state: State<'_, AppState>, id: String) -> Result<dlman_types::WebMediaCapture, String> {
    let id = Uuid::parse_str(&id).map_err(|_| "Invalid capture ID")?;
    state.with_core_async(|core| async move { core.web_media.capture(id).await }).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn cancel_web_media_capture(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let id = Uuid::parse_str(&id).map_err(|_| "Invalid capture ID")?;
    state.with_core_async(|core| async move { core.web_media.cancel_capture(id).await; Ok(()) }).await
}

/// Start an HLS/DASH media download (called after user approves in dialog).
/// This is the second half of the unified pipeline:
/// 1. Extension sends media → server shows dialog (handle_media_download)
/// 2. User clicks Download → frontend calls this command
/// 3. This calls core.download_hls_stream() to begin segment downloading
#[tauri::command(rename_all = "snake_case")]
pub async fn start_media_download(
    state: State<'_, AppState>,
    master_url: String,
    protocol: String,
    variant_index: Option<usize>,
    filename: Option<String>,
    page_title: Option<String>,
    cookies: Option<String>,
    referrer: Option<String>,
    start_later: Option<bool>,
) -> Result<dlman_types::Download, String> {
    tracing::info!(
        "[start_media_download] protocol={} variant={:?} start_later={:?}",
        protocol, variant_index, start_later,
    );
    if protocol != "hls" && protocol != "dash" {
        return Err(format!("Unsupported media protocol: {}", protocol));
    }
    let auto_start = !start_later.unwrap_or(false);
    state
        .with_core_async(|core| async move {
            core.download_hls_stream(
                &master_url,
                variant_index,
                filename,
                page_title,
                cookies,
                referrer,
                auto_start,
            )
            .await
        })
        .await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn delete_download(
    state: State<'_, AppState>,
    id: String,
    delete_file: bool,
) -> Result<(), String> {
    let uuid = Uuid::parse_str(&id).map_err(|e| e.to_string())?;
    state
        .with_core_async(|core| async move { core.delete_download(uuid, delete_file).await })
        .await
}

/// An absent field stays as it is; `null` clears it.
#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct DownloadUpdates {
    /// Bytes per second. `0` is unlimited, `null` follows the queue's limit.
    #[serde(default, deserialize_with = "dlman_types::clearable")]
    pub speed_limit: Option<Option<u64>>,
    #[serde(default, deserialize_with = "dlman_types::clearable")]
    pub category_id: Option<Option<String>>,
    pub destination: Option<String>,
}

#[tauri::command]
pub async fn update_download(
    state: State<'_, AppState>,
    id: String,
    updates: DownloadUpdates,
) -> Result<(), String> {
    let uuid = Uuid::parse_str(&id).map_err(|e| e.to_string())?;
    state
        .with_core_async(|core| async move {
            // Update speed limit for running downloads
            if let Some(speed_limit) = updates.speed_limit {
                core.update_download_speed_limit(uuid, speed_limit).await?;
            }

            let _operation = core.download_manager.edit_guard(uuid).await?;
            // Get download for other updates
            let mut download = core.get_download(uuid).await?;
            let mut needs_db_update = false;

            // Update category in database
            if let Some(category_id) = updates.category_id {
                download.category_id = category_id.map(|s| Uuid::parse_str(&s)).transpose().unwrap_or(None);
                needs_db_update = true;
            }
            
            // Update destination
            if let Some(destination) = updates.destination {
                if core.download_manager.is_active(uuid).await {
                    return Err(dlman_core::DlmanError::InvalidOperation("Pause this download and wait for its workers to stop before changing its destination.".into()));
                }
                if (download.youtube.is_some() || download.web_media.is_some()) && download.status == dlman_types::DownloadStatus::Downloading {
                    return Err(dlman_core::DlmanError::InvalidOperation("Pause this YouTube download before changing its destination.".into()));
                }
                download.destination = PathBuf::from(destination);
                needs_db_update = true;
            }
            
            if needs_db_update {
                core.download_manager.db().update_download_location_and_category(
                    uuid, &download.destination, download.category_id,
                ).await?;
            }
            Ok(())
        })
        .await
}

#[tauri::command]
pub async fn get_downloads(state: State<'_, AppState>) -> Result<Vec<Download>, String> {
    state
        .with_core_async(|core| async move { core.get_all_downloads().await })
        .await
}

#[tauri::command]
pub async fn probe_links(
    state: State<'_, AppState>,
    urls: Vec<String>,
) -> Result<Vec<LinkInfo>, String> {
    state
        .with_core_async(|core| async move { Ok(core.probe_links(urls).await) })
        .await
}

// ============================================================================
// Queue Commands
// ============================================================================

#[tauri::command]
pub async fn get_queues(state: State<'_, AppState>) -> Result<Vec<Queue>, String> {
    state
        .with_core_async(|core| async move { Ok(core.get_queues().await) })
        .await
}

#[tauri::command]
pub async fn create_queue(
    state: State<'_, AppState>,
    name: String,
    options: QueueOptions,
) -> Result<Queue, String> {
    state
        .with_core_async(|core| async move { core.create_queue(&name, options).await })
        .await
}

#[tauri::command]
pub async fn update_queue(
    state: State<'_, AppState>,
    id: String,
    options: QueueOptions,
) -> Result<Queue, String> {
    let uuid = Uuid::parse_str(&id).map_err(|e| e.to_string())?;
    state
        .with_core_async(|core| async move { core.update_queue(uuid, options).await })
        .await
}

#[tauri::command]
pub async fn delete_queue(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let uuid = Uuid::parse_str(&id).map_err(|e| e.to_string())?;
    state
        .with_core_async(|core| async move { core.delete_queue(uuid).await })
        .await
}

#[tauri::command]
pub async fn start_queue(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let uuid = Uuid::parse_str(&id).map_err(|e| e.to_string())?;
    state
        .with_core_async(|core| async move { core.start_queue(uuid).await })
        .await
}

#[tauri::command]
pub async fn stop_queue(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let uuid = Uuid::parse_str(&id).map_err(|e| e.to_string())?;
    state
        .with_core_async(|core| async move { core.stop_queue(uuid).await })
        .await
}

/// Queue info with schedule timing
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueScheduleInfo {
    pub queue_id: String,
    pub seconds_until_start: Option<u64>,
}

/// Get schedule info for all queues with time until next start
#[tauri::command]
pub async fn get_queue_schedules(state: State<'_, AppState>) -> Result<Vec<QueueScheduleInfo>, String> {
    state
        .with_core_async(|core| async move {
            let queues = core.get_queues().await;
            Ok(queues.iter().map(|q| QueueScheduleInfo {
                queue_id: q.id.to_string(),
                seconds_until_start: core.get_time_until_next_start(q),
            }).collect())
        })
        .await
}

// ============================================================================
// Settings Commands
// ============================================================================

#[tauri::command]
pub async fn get_settings(state: State<'_, AppState>) -> Result<Settings, String> {
    state
        .with_core_async(|core| async move { Ok(core.get_settings().await) })
        .await
}

#[tauri::command]
pub async fn update_settings(
    app_handle: tauri::AppHandle,
    state: State<'_, AppState>,
    settings: Settings,
) -> Result<(), String> {
    tracing::info!("update_settings called with default_segments={}", settings.default_segments);
    state.save_settings(&app_handle, settings).await
}

/// Whether the browser extension can connect, on which port, and if not why.
#[tauri::command]
pub async fn get_browser_server_status(
    state: State<'_, AppState>,
) -> Result<crate::browser_connection::BrowserServerStatus, String> {
    state.browser_server_status().await
}

// ============================================================================
// Credentials Commands
// ============================================================================

#[tauri::command]
pub async fn get_credentials(state: State<'_, AppState>) -> Result<Vec<SiteCredential>, String> {
    state
        .with_core_async(|core| async move { core.get_all_credentials().await })
        .await
}

#[tauri::command]
pub async fn add_credential(
    state: State<'_, AppState>,
    credential: SiteCredential,
) -> Result<SiteCredential, String> {
    state
        .with_core_async(|core| async move { core.upsert_credential(credential).await })
        .await
}

#[tauri::command]
pub async fn update_credential(
    state: State<'_, AppState>,
    credential: SiteCredential,
) -> Result<SiteCredential, String> {
    state
        .with_core_async(|core| async move { core.upsert_credential(credential).await })
        .await
}

#[tauri::command]
pub async fn delete_credential(
    state: State<'_, AppState>,
    id: String,
) -> Result<(), String> {
    let uuid = Uuid::parse_str(&id).map_err(|e| e.to_string())?;
    state
        .with_core_async(|core| async move { core.delete_credential(uuid).await })
        .await
}

// ============================================================================
// Data Commands
// ============================================================================

#[tauri::command]
pub async fn export_data(state: State<'_, AppState>) -> Result<String, String> {
    state
        // Without cookies and the proxy login: the file may be shared.
        .with_core_async(|core| async move { core.export_data(false).await })
        .await
}

#[tauri::command]
pub async fn import_data(state: State<'_, AppState>, data: String) -> Result<(), String> {
    state
        .with_core_async(|core| async move { core.import_data(&data).await })
        .await
}

// ============================================================================
// File System Commands
// ============================================================================

#[tauri::command]
pub async fn show_in_folder(path: String) -> Result<(), String> {
    let path = PathBuf::from(&path);
    
    // Ensure path exists, if not try parent
    let path_to_show = if path.exists() {
        path.clone()
    } else if let Some(parent) = path.parent() {
        if parent.exists() {
            parent.to_path_buf()
        } else {
            return Err(format!("Path does not exist: {}", path.display()));
        }
    } else {
        return Err(format!("Path does not exist: {}", path.display()));
    };
    
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg("-R")
            .arg(&path_to_show)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    
    #[cfg(target_os = "windows")]
    {
        // On Windows, use /select with proper escaping
        let path_str = path_to_show.to_string_lossy().replace('/', "\\");
        std::process::Command::new("explorer")
            .args(["/select,", &path_str])
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    
    #[cfg(target_os = "linux")]
    {
        // Try xdg-open on the parent directory
        if let Some(parent) = path_to_show.parent() {
            std::process::Command::new("xdg-open")
                .arg(parent)
                .spawn()
                .map_err(|e| e.to_string())?;
        }
    }
    
    Ok(())
}

#[tauri::command]
pub async fn open_folder(path: String) -> Result<(), String> {
    let path = PathBuf::from(&path);
    
    // Ensure path exists
    if !path.exists() {
        // Try to create the directory if it doesn't exist
        std::fs::create_dir_all(&path).map_err(|e| format!("Failed to create directory: {}", e))?;
    }
    
    // Ensure we're opening a directory, not a file
    let folder_path = if path.is_file() {
        path.parent().unwrap_or(&path).to_path_buf()
    } else {
        path.clone()
    };
    
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(&folder_path)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    
    #[cfg(target_os = "windows")]
    {
        // Convert forward slashes to backslashes for Windows
        let path_str = folder_path.to_string_lossy().replace('/', "\\");
        std::process::Command::new("explorer")
            .arg(&path_str)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open")
            .arg(&folder_path)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    
    Ok(())
}

#[tauri::command]
pub async fn open_file(path: String) -> Result<(), String> {
    let path = existing_file(&path)?;
    
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(&path)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    
    #[cfg(target_os = "windows")]
    {
        // The shell may show a dialog and run extensions, so not on a thread
        // that transfers share.
        tokio::task::spawn_blocking(move || shell_open(&path)).await.map_err(|e| e.to_string())??;
    }
    
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open")
            .arg(&path)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    
    Ok(())
}

/// The path of a file to open, in the notation of the system.
fn existing_file(path: &str) -> Result<PathBuf, String> {
    // The page joins folder and name with a forward slash.
    let path = if cfg!(windows) { PathBuf::from(path.replace('/', "\\")) } else { PathBuf::from(path) };
    if !path.is_absolute() || !path.exists() {
        return Err(format!("File not found: {}", path.display()));
    }
    Ok(path)
}

/// Open a file with its application. The name comes from a server, so it must
/// not pass through a command interpreter, which would run parts of it.
#[cfg(target_os = "windows")]
fn shell_open(path: &std::path::Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};

    let file: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: `file` is a valid string that ends with zero, and lives through the call.
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(), std::ptr::null(), file.as_ptr(),
            std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL,
        )
    };
    // Values up to 32 are errors.
    if result as usize > 32 {
        return Ok(());
    }
    Err(format!("Could not open {}: {}", path.display(), std::io::Error::last_os_error()))
}

#[tauri::command]
pub async fn delete_file_only(path: String) -> Result<(), String> {
    let path = PathBuf::from(&path);
    if path.exists() {
        std::fs::remove_file(&path).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
pub async fn file_exists(path: String) -> Result<bool, String> {
    let path = PathBuf::from(&path);
    Ok(path.exists())
}

/// Run a finished queue's post-action (shutdown, sleep, hibernate, command).
///
/// The webview names only the queue. The action comes from the queue's saved
/// settings and runs only once all of its downloads have finished, so page
/// content cannot run arbitrary commands or power actions through this call.
#[tauri::command(rename_all = "snake_case")]
pub async fn execute_post_action(state: State<'_, AppState>, queue_id: String) -> Result<(), String> {
    let id = Uuid::parse_str(&queue_id).map_err(|e| e.to_string())?;
    let Some(action) = state
        .with_core_async(|core| async move { core.finished_queue_action(id).await })
        .await?
    else {
        return Err("The queue still has unfinished downloads.".to_string());
    };
    let (action, command) = match action {
        dlman_types::PostAction::None => ("none", None),
        dlman_types::PostAction::Notify => ("notify", None),
        dlman_types::PostAction::Sleep => ("sleep", None),
        dlman_types::PostAction::Shutdown => ("shutdown", None),
        dlman_types::PostAction::Hibernate => ("hibernate", None),
        dlman_types::PostAction::RunCommand(command) => ("run_command", Some(command)),
    };
    run_post_action(action, command)
}

fn run_post_action(action: &str, command: Option<String>) -> Result<(), String> {
    match action {
        "none" => Ok(()),
        "notify" => Ok(()), // Handled on frontend via notifications
        "sleep" => {
            #[cfg(target_os = "macos")]
            {
                std::process::Command::new("pmset")
                    .args(["sleepnow"])
                    .spawn()
                    .map_err(|e| format!("Failed to sleep: {}", e))?;
            }
            #[cfg(target_os = "windows")]
            {
                std::process::Command::new("rundll32.exe")
                    .args(["powrprof.dll,SetSuspendState", "0", "1", "0"])
                    .spawn()
                    .map_err(|e| format!("Failed to sleep: {}", e))?;
            }
            #[cfg(target_os = "linux")]
            {
                std::process::Command::new("systemctl")
                    .args(["suspend"])
                    .spawn()
                    .map_err(|e| format!("Failed to sleep: {}", e))?;
            }
            Ok(())
        }
        "shutdown" => {
            #[cfg(target_os = "macos")]
            {
                std::process::Command::new("osascript")
                    .args(["-e", "tell application \"System Events\" to shut down"])
                    .spawn()
                    .map_err(|e| format!("Failed to shutdown: {}", e))?;
            }
            #[cfg(target_os = "windows")]
            {
                std::process::Command::new("shutdown")
                    .args(["/s", "/t", "30"])
                    .spawn()
                    .map_err(|e| format!("Failed to shutdown: {}", e))?;
            }
            #[cfg(target_os = "linux")]
            {
                std::process::Command::new("shutdown")
                    .args(["-h", "now"])
                    .spawn()
                    .map_err(|e| format!("Failed to shutdown: {}", e))?;
            }
            Ok(())
        }
        "hibernate" => {
            #[cfg(target_os = "macos")]
            {
                // macOS doesn't have true hibernate, use sleep instead
                std::process::Command::new("pmset")
                    .args(["sleepnow"])
                    .spawn()
                    .map_err(|e| format!("Failed to hibernate: {}", e))?;
            }
            #[cfg(target_os = "windows")]
            {
                std::process::Command::new("shutdown")
                    .args(["/h"])
                    .spawn()
                    .map_err(|e| format!("Failed to hibernate: {}", e))?;
            }
            #[cfg(target_os = "linux")]
            {
                std::process::Command::new("systemctl")
                    .args(["hibernate"])
                    .spawn()
                    .map_err(|e| format!("Failed to hibernate: {}", e))?;
            }
            Ok(())
        }
        "run_command" => {
            if let Some(cmd) = command {
                #[cfg(target_os = "windows")]
                {
                    std::process::Command::new("cmd")
                        .args(["/C", &cmd])
                        .spawn()
                        .map_err(|e| format!("Failed to run command: {}", e))?;
                }
                #[cfg(not(target_os = "windows"))]
                {
                    std::process::Command::new("sh")
                        .args(["-c", &cmd])
                        .spawn()
                        .map_err(|e| format!("Failed to run command: {}", e))?;
                }
                Ok(())
            } else {
                Err("No command provided".to_string())
            }
        }
        _ => Err(format!("Unknown action: {}", action)),
    }
}

/// Move a completed download file to a new destination. It gets another name
/// if that is taken there: use the returned download, which is also announced
/// with a `download-updated` event.
#[tauri::command(rename_all = "snake_case")]
pub async fn move_download_file(
    state: State<'_, AppState>,
    id: String,
    new_destination: String,
) -> Result<Download, String> {
    let id = Uuid::parse_str(&id).map_err(|e| e.to_string())?;
    state
        .with_core_async(|core| async move {
            core.move_completed_file(id, PathBuf::from(new_destination)).await.map(Download::without_secrets)
        })
        .await
}

// ============================================================================
// Window Commands
// ============================================================================

/// Show the add download popup window (for browser extension integration)
#[tauri::command]
pub async fn show_add_download_popup(
    app_handle: tauri::AppHandle,
    state: State<'_, AppState>,
    url: Option<String>,
) -> Result<(), String> {
    state.window_manager.show_add_download_popup(&app_handle, url)
}

/// Requests to open the new download dialog from before the page could receive
/// events, such as the `dlman://` link that started the application. Call it
/// once the listener for `show-new-download-dialog` is registered. Each entry
/// is an address, or `null` for an empty dialog, and is returned only once.
#[tauri::command]
pub fn take_pending_dialogs(state: State<'_, AppState>) -> Vec<Option<String>> {
    state.window_manager.take_pending_dialogs()
}

/// Open DevTools for the main window (dev mode only)
#[cfg(any(debug_assertions, feature = "devtools"))]
#[tauri::command]
pub async fn open_devtools(app_handle: tauri::AppHandle) -> Result<(), String> {
    if let Some(window) = app_handle.get_webview_window("main") {
        window.open_devtools();
        Ok(())
    } else {
        Err("Main window not found".to_string())
    }
}

/// Stub for release builds without devtools
#[cfg(not(any(debug_assertions, feature = "devtools")))]
#[tauri::command]
pub async fn open_devtools(_app_handle: tauri::AppHandle) -> Result<(), String> {
    Err("DevTools not available in release builds".to_string())
}

/// Clear all downloads from the database (dev mode reset)
#[tauri::command]
pub async fn clear_all_downloads(state: State<'_, AppState>) -> Result<(), String> {
    state
        .with_core_async(|core| async move {
            // Get all downloads and delete them
            let downloads = core.get_all_downloads().await?;
            for download in downloads {
                core.delete_download(download.id, false).await?;
            }
            Ok(())
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use dlman_types::DownloadStatus;

    #[test]
    fn a_cleared_limit_differs_from_an_absent_and_an_unlimited_one() {
        let updates = |json| serde_json::from_str::<DownloadUpdates>(json).unwrap();
        assert_eq!(updates(r#"{"speed_limit":null}"#).speed_limit, Some(None));
        assert_eq!(updates(r#"{"speed_limit":0}"#).speed_limit, Some(Some(0)));
        assert_eq!(updates("{}").speed_limit, None);
        assert_eq!(updates(r#"{"category_id":null}"#).category_id, Some(None));
        assert_eq!(updates(r#"{"destination":"x"}"#).category_id, None);
    }

    #[test]
    fn only_existing_files_are_opened_and_names_are_not_interpreted() {
        let folder = std::env::temp_dir().join(format!("dlman-open-{}", Uuid::new_v4()));
        std::fs::create_dir(&folder).unwrap();
        let file = folder.join("Tom&Jerry%PATH%.mp4");
        std::fs::write(&file, b"x").unwrap();
        // As the page builds it, with a forward slash before the name.
        let shown = format!("{}/Tom&Jerry%PATH%.mp4", folder.display());
        assert_eq!(existing_file(&shown).unwrap(), file);
        assert!(existing_file(&format!("{}/missing.mp4", folder.display())).is_err());
        assert!(existing_file("calc").is_err(), "a bare name could be a program");
        std::fs::remove_file(file).unwrap();
        std::fs::remove_dir(folder).unwrap();
    }

    /// Accepts connections and never answers, so that transfers stay active.
    async fn stalled_server() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });
        url
    }

    #[tokio::test]
    async fn a_batch_keeps_probed_names_and_starts_only_what_the_limits_allow() {
        let root = std::env::temp_dir().join(format!("dlman-batch-{}", Uuid::new_v4()));
        let core = dlman_core::DlmanCore::new(root.join("data")).await.unwrap();
        let mut settings = core.get_settings().await;
        settings.max_concurrent_downloads = 2;
        core.update_settings(settings).await.unwrap();
        let server = stalled_server().await;
        let request = |url: String| BatchDownloadRequest {
            url,
            probed_info: Some(ProbedInfo { filename: Some("report.pdf".into()), size: Some(1 << 20), final_url: None }),
            cookies: None,
            user_agent: None,
            source_page_url: None,
        };
        let mut requests: Vec<_> = (0..5).map(|n| request(format!("{server}/get?id={n}"))).collect();
        requests.insert(1, request("not an address".into()));
        let waiting = core.add_known_download(&format!("{server}/later.bin"), root.join("out"), Uuid::nil(), None,
            None, KnownFile::default(), false).await.unwrap();

        let began = std::time::Instant::now();
        let added = add_batch(&core, requests, root.join("out"), Uuid::nil(), None, true).await;
        assert!(began.elapsed() < std::time::Duration::from_secs(4), "known names need no request");
        assert_eq!(added.len(), 5, "one bad address does not stop the others");
        let mut names: Vec<_> = added.iter().map(|d| d.filename.clone()).collect();
        names.sort();
        assert_eq!(names, ["report (1).pdf", "report (2).pdf", "report (3).pdf", "report (4).pdf", "report.pdf"]);

        let running = || async {
            let mut running = 0;
            for download in &added {
                running += core.download_manager.is_active(download.id).await as usize;
            }
            running
        };
        for _ in 0..200 {
            if running().await == 2 { break; }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(running().await, 2);
        for download in &added {
            let saved = core.get_download(download.id).await.unwrap();
            assert_eq!((saved.filename.as_str(), saved.size), (download.filename.as_str(), Some(1 << 20)));
        }
        // "Download later" items of the same queue are not started along.
        assert_eq!(core.get_download(waiting.id).await.unwrap().status, DownloadStatus::Queued);
        assert!(!core.download_manager.is_active(waiting.id).await);

        core.pause_all_downloads().await.unwrap();
        drop(core);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn links_of_a_batch_keep_the_browser_context_they_came_with() {
        let root = std::env::temp_dir().join(format!("dlman-context-{}", Uuid::new_v4()));
        let core = dlman_core::DlmanCore::new(root.join("data")).await.unwrap();
        // As the batch dialog sends it.
        let requests = serde_json::from_value(serde_json::json!([
            { "url": "http://127.0.0.1:9/a.zip", "cookies": "sid=1", "user_agent": "Browser/1",
              "source_page_url": "https://example.com/page" },
            { "url": "http://127.0.0.1:9/b.zip", "probed_info": { "size": 5 } },
            { "url": "http://127.0.0.1:9/c.zip", "user_agent": "bad\nagent", "source_page_url": "about:blank" },
        ])).unwrap();
        let added = add_batch(&core, requests, root.join("out"), Uuid::nil(), None, false).await;
        let mut saved = Vec::new();
        for download in &added {
            let download = core.get_download(download.id).await.unwrap();
            saved.push((download.cookies, download.user_agent, download.source_page_url));
        }
        let text = |value: &str| Some(value.to_string());
        assert_eq!(saved, [
            (text("sid=1"), text("Browser/1"), text("https://example.com/page")),
            (None, None, None),
            (None, None, None),
        ]);
        drop(core);
        let _ = std::fs::remove_dir_all(root);
    }
}
