//! Tauri commands for the desktop application

use crate::state::AppState;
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
    source_page_url: Option<String>,
) -> Result<Download, String> {
    tracing::info!("[add_download] URL={} start_later={:?}", &url, start_later);
    // The core preserves destination, queue and category when routing manifest URLs.
    let queue_uuid = Uuid::parse_str(&queue_id).map_err(|e| e.to_string())?;
    let category_uuid = category_id.map(|s| Uuid::parse_str(&s).map_err(|e| e.to_string())).transpose()?;
    let dest_path = PathBuf::from(destination);
    let auto_start = !start_later.unwrap_or(false);

    state
        .with_core_async(|core| async move { 
            let mut download = core.add_download(&url, dest_path, queue_uuid, category_uuid, cookies.clone(), false).await?;

            // Apply probed info if provided (filename, size from dialog probe)
            if let Some(info) = probed_info {
                let mut updated = false;
                // The dialog's filename is user-editable, so sanitize it, and run it
                // through the collision check — assigning it straight through let two
                // downloads point at the same file on disk.
                if let Some(filename) = info
                    .filename
                    .as_deref()
                    .and_then(dlman_core::filename::sanitize_filename)
                {
                    let filename = if let Some(job) = download.web_media.clone() {
                        let job: dlman_types::WebMediaJob = serde_json::from_value(job)
                            .map_err(|_| dlman_core::DlmanError::InvalidOperation("Invalid stored video selection.".into()))?;
                        dlman_core::media::youtube::safe_web_filename(&filename, &job.selection.container)?
                    } else { filename };
                    let filename = core
                        .unique_filename(&download.destination, &filename, Some(download.id))
                        .await;
                    if filename != download.filename {
                        download.filename = filename;
                        updated = true;
                    }
                }
                if let Some(size) = info.size {
                    download.size = Some(size);
                    updated = true;
                }
                if let Some(final_url) = info.final_url {
                    download.final_url = Some(final_url);
                    updated = true;
                }
                if updated {
                    core.download_manager.db().upsert_download(&download).await?;
                    // Emit update event so UI reflects the probed filename/size
                    core.emit(dlman_types::CoreEvent::DownloadUpdated {
                        download: download.clone(),
                    });
                }
            }
            
            download.source_page_url = source_page_url.filter(|url| dlman_core::refresh::http_url(url).is_ok());
            core.download_manager.db().upsert_download(&download).await?;
            core.emit(dlman_types::CoreEvent::DownloadUpdated { download: download.clone() });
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
            let mut results = Vec::with_capacity(downloads.len());
            
            for req in downloads {
                let add_result = core.add_download(&req.url, dest_path.clone(), queue_uuid, category_uuid, None, should_start).await;
                
                match add_result {
                    Ok(mut download) => {
                        // Apply probed info if provided
                        if let Some(info) = req.probed_info {
                            let mut updated = false;
                            // Sanitized and de-duplicated for the same reason as the
                            // single-download path above.
                            if let Some(filename) = info
                                .filename
                                .as_deref()
                                .and_then(dlman_core::filename::sanitize_filename)
                            {
                                let filename = core
                                    .unique_filename(&download.destination, &filename, Some(download.id))
                                    .await;
                                if filename != download.filename {
                                    download.filename = filename;
                                    updated = true;
                                }
                            }
                            if let Some(size) = info.size {
                                download.size = Some(size);
                                updated = true;
                            }
                            if let Some(final_url) = info.final_url {
                                download.final_url = Some(final_url);
                                updated = true;
                            }
                            if updated {
                                core.download_manager.db().upsert_download(&download).await?;
                                // Emit update event so UI reflects the probed filename/size
                                core.emit(dlman_types::CoreEvent::DownloadUpdated {
                                    download: download.clone(),
                                });
                            }
                        }
                        results.push(download);
                    }
                    Err(e) => {
                        tracing::warn!("Failed to add download {}: {}", req.url, e);
                        // Continue with other downloads
                    }
                }
            }
            
            Ok(results)
        })
        .await
}

#[tauri::command]
pub async fn pause_download(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let uuid = Uuid::parse_str(&id).map_err(|e| e.to_string())?;
    state
        .with_core_async(|core| async move { core.pause_download(uuid).await })
        .await
}

#[tauri::command]
pub async fn resume_download(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let uuid = Uuid::parse_str(&id).map_err(|e| e.to_string())?;
    state
        .with_core_async(|core| async move { core.resume_download(uuid).await })
        .await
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

#[tauri::command]
pub async fn retry_download(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let uuid = Uuid::parse_str(&id).map_err(|e| e.to_string())?;
    state
        .with_core_async(|core| async move { core.retry_download(uuid).await })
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
    referrer: Option<String>, cookies: Option<String>, page_title: Option<String>, master_url: Option<String>,
) -> Result<dlman_types::WebMediaInspection, String> {
    let capture_id = capture_id.map(|id| Uuid::parse_str(&id)).transpose().map_err(|_| "Invalid capture ID")?;
    let _ = page_title;
    let probe_url = master_url.clone().unwrap_or_else(|| url.clone());
    let context = if referrer.is_some() || cookies.is_some() || master_url.is_some() {
        Some(dlman_core::media::web::legacy_context(&probe_url, referrer, cookies).map_err(|e| e.to_string())?)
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
    state.with_core_async(|core| async move {
        let mut capture = core.web_media.begin_capture(&url).await?;
        let port = core.get_settings().await.browser_integration_port;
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

#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct DownloadUpdates {
    pub speed_limit: Option<Option<u64>>,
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
    state
        .with_core_async(|core| async move { crate::autostart::save(&app_handle, &core, settings).await })
        .await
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
        .with_core_async(|core| async move { core.export_data().await })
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
    let path = PathBuf::from(&path);
    
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(&path)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("cmd")
            .args(["/C", "start", "", &path.to_string_lossy()])
            .spawn()
            .map_err(|e| e.to_string())?;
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

/// Move a completed download file to a new destination
#[tauri::command(rename_all = "snake_case")]
pub async fn move_download_file(
    state: State<'_, AppState>,
    id: String,
    new_destination: String,
) -> Result<(), String> {
    let download_uuid = Uuid::parse_str(&id).map_err(|e| e.to_string())?;
    let new_dest_path = PathBuf::from(&new_destination);
    let operation_core = state.with_core_async(|core| async move { Ok(core) }).await?;
    let _operation = operation_core.download_manager.edit_guard(download_uuid).await.map_err(String::from)?;
    
    // Get the download from core
    let download = state
        .with_core_async(|core| async move {
            core.get_download(download_uuid).await
        })
        .await
        .map_err(|e| e.to_string())?;
    
    if download.status != dlman_types::DownloadStatus::Completed {
        return Err("Only completed downloads can move their output file.".into());
    }

    // Build source and destination paths
    let source_path = PathBuf::from(&download.destination).join(&download.filename);
    let dest_file_path = new_dest_path.join(&download.filename);
    
    // Check if source file exists
    if !source_path.exists() {
        return Err(format!("Source file not found: {}", source_path.display()));
    }
    
    // Create destination directory if it doesn't exist
    if !new_dest_path.exists() {
        std::fs::create_dir_all(&new_dest_path)
            .map_err(|e| format!("Failed to create destination directory: {}", e))?;
    }
    
    // Move the file
    std::fs::rename(&source_path, &dest_file_path)
        .or_else(|_| {
            // If rename fails (cross-device), try copy + delete
            std::fs::copy(&source_path, &dest_file_path)?;
            std::fs::remove_file(&source_path)?;
            Ok::<_, std::io::Error>(())
        })
        .map_err(|e| format!("Failed to move file: {}", e))?;
    
    // Update the download's destination in the database and emit event
    let new_dest_clone = new_destination.clone();
    state
        .with_core_async(|core| async move {
            let mut updated_download = core.get_download(download_uuid).await?;
            updated_download.destination = PathBuf::from(new_dest_clone);
            core.download_manager.db().upsert_download(&updated_download).await?;
            
            // Emit event to update frontend
            core.emit(dlman_types::CoreEvent::DownloadUpdated {
                download: updated_download,
            });
            
            Ok(())
        })
        .await
        .map_err(|e| e.to_string())?;
    
    Ok(())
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
