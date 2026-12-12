//! First-use download of the media tools (yt-dlp, FFmpeg, Deno).
//!
//! The webview only asks; the pinned URLs and checksums are compiled into the
//! core, so page content cannot choose what is downloaded or executed.
use crate::state::AppState;
use dlman_types::MediaToolsStatus;
use tauri::{AppHandle, Emitter, State};

/// Progress events while the tools download: `MediaToolsProgress` payloads.
const PROGRESS_EVENT: &str = "media-tools-progress";

#[tauri::command]
pub async fn media_tools_status(state: State<'_, AppState>) -> Result<MediaToolsStatus, String> {
    state
        .with_core_async(|core| async move { Ok(core.media_tools_status().await) })
        .await
}

#[tauri::command]
pub async fn install_media_tools(app: AppHandle, state: State<'_, AppState>) -> Result<MediaToolsStatus, String> {
    state
        .with_core_async(|core| async move {
            let report = |progress: dlman_core::media::youtube::InstallProgress| {
                let _ = app.emit(PROGRESS_EVENT, progress);
            };
            core.install_media_tools(&report).await?;
            Ok(core.media_tools_status().await)
        })
        .await
}

#[tauri::command]
pub async fn cancel_media_tools_install(state: State<'_, AppState>) -> Result<(), String> {
    state
        .with_core_async(|core| async move {
            core.cancel_media_tools_install();
            Ok(())
        })
        .await
}

#[tauri::command]
pub async fn remove_media_tools(state: State<'_, AppState>) -> Result<MediaToolsStatus, String> {
    state
        .with_core_async(|core| async move {
            core.remove_media_tools().await?;
            Ok(core.media_tools_status().await)
        })
        .await
}

