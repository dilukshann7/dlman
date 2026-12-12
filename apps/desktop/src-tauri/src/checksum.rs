//! Checksum verification of completed downloads.
use crate::state::AppState;
use tauri::State;

/// Compare a completed download with a checksum pasted from its source.
#[tauri::command]
pub async fn verify_download_checksum(
    state: State<'_, AppState>,
    id: String,
    expected: String,
) -> Result<dlman_core::checksum::ChecksumResult, String> {
    let id = uuid::Uuid::parse_str(&id).map_err(|error| error.to_string())?;
    state
        .with_core_async(|core| async move { core.verify_download_checksum(id, expected).await })
        .await
}
