//! Application state management

use crate::browser_connection::{BrowserConnection, BrowserServerStatus};
use crate::browser_server::BrowserServer;
use crate::window_manager::WindowManager;
use dlman_core::DlmanCore;
use dlman_types::CoreEvent;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Emitter};
use tokio::sync::RwLock;

/// Application state managed by Tauri
pub struct AppState {
    pub core: Arc<RwLock<Option<DlmanCore>>>,
    pub window_manager: Arc<WindowManager>,
    browser: Arc<BrowserConnection>,
    #[allow(dead_code)]
    pub data_dir: PathBuf,
}

impl AppState {
    pub async fn new(data_dir: PathBuf, media_tools: Option<PathBuf>) -> Result<Self, dlman_core::DlmanError> {
        let core = DlmanCore::new_with_media_tools(data_dir.clone(), media_tools).await?;

        Ok(Self {
            core: Arc::new(RwLock::new(Some(core))),
            window_manager: Arc::new(WindowManager::new()),
            browser: Arc::default(),
            data_dir,
        })
    }

    /// Start the browser integration server, and keep it on the port in the
    /// settings: a port that is taken now may become free later.
    pub fn start_browser_server(&self, app_handle: AppHandle) {
        let core = self.core.clone();
        let browser = self.browser.clone();
        
        tauri::async_runtime::spawn(async move {
            let Some(core) = core.read().await.clone() else { return };
            let mut reported = None;
            loop {
                {
                    let _changing = browser.changing.lock().await;
                    let port = core.get_settings().await.browser_integration_port;
                    let error = serve_browser(&browser, &core, &app_handle, port).await.err();
                    // Once is enough while nothing changes.
                    if error != reported {
                        if let Some(error) = &error {
                            tracing::error!("Failed to start browser integration server: {}", error);
                        }
                        reported = error;
                    }
                }
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        });
    }

    /// Save new settings. A changed browser port is taken into use first: if
    /// that fails nothing is saved, and the current connection stays.
    pub async fn save_settings(&self, app_handle: &AppHandle, settings: dlman_types::Settings) -> Result<(), String> {
        let core = self.with_core_async(|core| async move { Ok(core) }).await?;
        let _changing = self.browser.changing.lock().await;
        let previous = core.get_settings().await.browser_integration_port;
        let port = settings.browser_integration_port;
        if port != previous {
            serve_browser(&self.browser, &core, app_handle, port).await?;
        }
        let saved = crate::autostart::save(app_handle, &core, settings).await;
        if saved.is_err() && port != previous {
            if let Err(error) = serve_browser(&self.browser, &core, app_handle, previous).await {
                tracing::warn!(%error, "Could not return to the previous browser integration port");
            }
        }
        saved.map_err(|error| error.to_string())
    }

    /// Whether the browser extension can connect, and on which port.
    pub async fn browser_server_status(&self) -> Result<BrowserServerStatus, String> {
        let port = self
            .with_core_async(|core| async move { Ok(core.get_settings().await.browser_integration_port) })
            .await?;
        Ok(self.browser.status(port))
    }

    /// Start forwarding core events to the Tauri frontend
    pub fn start_event_forwarding(&self, app_handle: AppHandle) {
        let core = self.core.clone();
        
        tauri::async_runtime::spawn(async move {
            let guard = core.read().await;
            if let Some(core) = guard.as_ref() {
                let mut rx = core.subscribe();
                drop(guard); // Release lock before loop
                
                loop {
                    match rx.recv().await {
                        Ok(event) => {
                            // Forward event to frontend based on type
                            let event_name = match &event {
                                CoreEvent::DownloadProgress { .. } => "download-progress",
                                CoreEvent::SegmentProgress { .. } => "segment-progress",
                                CoreEvent::DownloadStatusChanged { .. } => "download-status",
                                CoreEvent::DownloadAdded { .. } => "download-added",
                                CoreEvent::DownloadUpdated { .. } => "download-updated",
                                CoreEvent::DownloadRemoved { .. } => "download-removed",
                                CoreEvent::QueueStarted { .. } => "queue-started",
                                CoreEvent::QueueCompleted { .. } => "queue-completed",
                                CoreEvent::CredentialRequired { .. } => "credential-required",
                                CoreEvent::Error { .. } => "core-error",
                            };
                            
                            // Wrap in the expected format
                            let payload = match &event {
                                CoreEvent::DownloadProgress { id, downloaded, total, speed, eta } => {
                                    serde_json::json!({
                                        "type": "DownloadProgress",
                                        "payload": {
                                            "id": id.to_string(),
                                            "downloaded": downloaded,
                                            "total": total,
                                            "speed": speed,
                                            "eta": eta
                                        }
                                    })
                                }
                                CoreEvent::SegmentProgress { download_id, segment_index, downloaded } => {
                                    serde_json::json!({
                                        "type": "SegmentProgress",
                                        "payload": {
                                            "downloadId": download_id.to_string(),
                                            "segmentIndex": segment_index,
                                            "downloaded": downloaded
                                        }
                                    })
                                }
                                CoreEvent::DownloadStatusChanged { id, status, error } => {
                                    serde_json::json!({
                                        "type": "DownloadStatusChanged",
                                        "payload": {
                                            "id": id.to_string(),
                                            "status": status,
                                            "error": error
                                        }
                                    })
                                }
                                CoreEvent::DownloadAdded { download } => {
                                    serde_json::json!({
                                        "type": "DownloadAdded",
                                        "payload": {
                                            "download": download
                                        }
                                    })
                                }
                                CoreEvent::DownloadUpdated { download } => {
                                    serde_json::json!({
                                        "type": "DownloadUpdated",
                                        "payload": {
                                            "download": download
                                        }
                                    })
                                }
                                CoreEvent::DownloadRemoved { id } => {
                                    serde_json::json!({
                                        "type": "DownloadRemoved",
                                        "payload": {
                                            "id": id.to_string()
                                        }
                                    })
                                }
                                CoreEvent::QueueStarted { id } => {
                                    serde_json::json!({
                                        "type": "QueueStarted",
                                        "payload": { "id": id.to_string() }
                                    })
                                }
                                CoreEvent::QueueCompleted { id } => {
                                    serde_json::json!({
                                        "type": "QueueCompleted",
                                        "payload": { "id": id.to_string() }
                                    })
                                }
                                CoreEvent::Error { message, context } => {
                                    serde_json::json!({
                                        "type": "Error",
                                        "payload": {
                                            "message": message,
                                            "context": context
                                        }
                                    })
                                }
                                CoreEvent::CredentialRequired { download_id, domain, url, status_code } => {
                                    serde_json::json!({
                                        "type": "CredentialRequired",
                                        "payload": {
                                            "downloadId": download_id.to_string(),
                                            "domain": domain,
                                            "url": url,
                                            "statusCode": status_code
                                        }
                                    })
                                }
                            };
                            
                            if let Err(e) = app_handle.emit(event_name, payload) {
                                tracing::warn!("Failed to emit event {}: {}", event_name, e);
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            tracing::warn!("Event receiver lagged by {} messages", n);
                            // The lists on screen may miss changes: have them loaded again.
                            let _ = app_handle.emit("core-events-lost", n);
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            tracing::info!("Event channel closed, stopping forwarding");
                            break;
                        }
                    }
                }
            }
        });
    }

    /// Continue interrupted downloads and follow the queue schedules.
    pub fn start_automation(&self) {
        let core = self.core.clone();
        tauri::async_runtime::spawn(async move {
            let core = core.read().await.clone();
            if let Some(core) = core {
                core.start_automation().await;
            }
        });
    }

    #[allow(dead_code)]
    pub async fn with_core<F, R>(&self, f: F) -> Result<R, String>
    where
        F: FnOnce(&DlmanCore) -> R,
    {
        let guard = self.core.read().await;
        guard
            .as_ref()
            .map(f)
            .ok_or_else(|| "Core not initialized".to_string())
    }

    pub async fn with_core_async<F, Fut, R>(&self, f: F) -> Result<R, String>
    where
        F: FnOnce(DlmanCore) -> Fut,
        Fut: std::future::Future<Output = Result<R, dlman_core::DlmanError>>,
    {
        let guard = self.core.read().await;
        match guard.as_ref() {
            Some(core) => f(core.clone()).await.map_err(|e| e.to_string()),
            None => Err("Core not initialized".to_string()),
        }
    }
}

async fn serve_browser(
    browser: &BrowserConnection,
    core: &DlmanCore,
    app_handle: &AppHandle,
    port: u16,
) -> Result<(), String> {
    let (core, app_handle) = (core.clone(), app_handle.clone());
    browser
        .listen_on(port, move |port| async move {
            if let Err(e) = BrowserServer::new(core, app_handle, port).start().await {
                tracing::error!("Browser integration server stopped: {}", e);
            }
        })
        .await
}
