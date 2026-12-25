//! Window management for DLMan
//!
//! Handles creation and management of windows for browser integration

use tauri::{AppHandle, Emitter, Manager};
use std::sync::Mutex;
use std::collections::HashMap;

/// Tauri deep-link events carry a JSON array; retain legacy newline payloads.
pub fn deep_link_urls(payload: &str) -> Vec<String> {
    serde_json::from_str(payload).unwrap_or_else(|_| payload.lines().map(str::to_owned).collect())
}

/// What a `dlman://` link asks for: `Some` to open the dialog for a new
/// download, with the address in the link if it has one.
pub fn add_download_link(link: &str) -> Option<Option<String>> {
    let request = link.strip_prefix("dlman://")?.strip_prefix("add-download")?;
    let query = request.split_once('?').map(|(_, query)| query);
    Some(query.and_then(|query| {
        let encoded = query.split('&').find_map(|param| param.strip_prefix("url="))?;
        urlencoding::decode(encoded).ok().map(|url| url.to_string())
    }))
}

/// Requests for the new download dialog from before the page could show it,
/// such as the link that started the application.
#[derive(Default)]
struct PendingDialogs {
    page_ready: bool,
    urls: Vec<Option<String>>,
}

/// Window manager for tracking windows
pub struct WindowManager {
    windows: Mutex<HashMap<String, String>>,
    pending: Mutex<PendingDialogs>,
}

impl WindowManager {
    pub fn new() -> Self {
        Self {
            windows: Mutex::new(HashMap::new()),
            pending: Mutex::default(),
        }
    }

    fn pending(&self) -> std::sync::MutexGuard<'_, PendingDialogs> {
        self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Keep a request until the page asks for it, unless the page listens.
    fn remember_dialog(&self, url: &Option<String>) {
        let mut pending = self.pending();
        if !pending.page_ready && !pending.urls.contains(url) {
            pending.urls.push(url.clone());
        }
    }

    /// Hand the kept requests to the page, which receives events from now on.
    /// Each is handed over once, so that a reload does not repeat it.
    pub fn take_pending_dialogs(&self) -> Vec<Option<String>> {
        let mut pending = self.pending();
        pending.page_ready = true;
        std::mem::take(&mut pending.urls)
    }

    /// The page is being loaded, and misses events until it has started.
    pub fn page_loading(&self) {
        self.pending().page_ready = false;
    }

    /// Show the main window and trigger the add download dialog
    /// This focuses the existing main window instead of creating a popup
    pub fn show_add_download_popup(
        &self,
        app_handle: &AppHandle,
        url: Option<String>,
    ) -> Result<(), String> {
        self.remember_dialog(&url);
        // Get the main window (first window)
        if let Some(window) = app_handle.get_webview_window("main") {
            // Show and focus the main window
            window.show().map_err(|e| e.to_string())?;
            window.unminimize().map_err(|e| e.to_string())?;
            window.set_focus().map_err(|e| e.to_string())?;

            // Emit event to show the new download dialog with the URL
            window.emit("show-new-download-dialog", url).map_err(|e| e.to_string())?;
            
            return Ok(());
        }

        // Fallback: try any webview window
        let windows = app_handle.webview_windows();
        if let Some((_, window)) = windows.into_iter().next() {
            window.show().map_err(|e| e.to_string())?;
            window.unminimize().map_err(|e| e.to_string())?;
            window.set_focus().map_err(|e| e.to_string())?;
            window.emit("show-new-download-dialog", url).map_err(|e| e.to_string())?;
            return Ok(());
        }

        Err("No windows available".to_string())
    }

    /// Close a popup window by label
    pub fn close_popup(&self, app_handle: &AppHandle, label: &str) -> Result<(), String> {
        if let Some(window) = app_handle.get_webview_window(label) {
            window.close().map_err(|e| e.to_string())?;
            self.windows.lock().unwrap().remove(label);
        }
        Ok(())
    }
}

impl Default for WindowManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{add_download_link, deep_link_urls, WindowManager};

    #[test]
    fn a_link_from_before_the_page_is_ready_is_handed_over_once() {
        let windows = WindowManager::new();
        let link = add_download_link("dlman://add-download?ref=x&url=https%3A%2F%2Fexample.com%2Fa%26b").unwrap();
        assert_eq!(link.as_deref(), Some("https://example.com/a&b"));
        windows.remember_dialog(&link);
        assert_eq!(windows.take_pending_dialogs(), vec![link.clone()]);
        assert!(windows.take_pending_dialogs().is_empty(), "a reload does not repeat it");

        // Events reach a page that listens; one that reloads misses them.
        windows.remember_dialog(&link);
        assert!(windows.take_pending_dialogs().is_empty());
        windows.page_loading();
        windows.remember_dialog(&link);
        assert_eq!(windows.take_pending_dialogs(), vec![link]);
    }

    #[test]
    fn only_add_download_links_open_the_dialog() {
        assert_eq!(add_download_link("dlman://add-download"), Some(None));
        assert_eq!(add_download_link("dlman://settings"), None);
        assert_eq!(add_download_link("https://example.com/add-download"), None);
    }

    #[test]
    fn accepts_forwarded_json_deep_links_without_changing_urls() {
        assert_eq!(deep_link_urls(r#"["dlman://add-download?url=https%3A%2F%2Fexample.com%2Ffile"]"#),
                   vec!["dlman://add-download?url=https%3A%2F%2Fexample.com%2Ffile"]);
    }

    #[test]
    fn retains_legacy_newline_deep_links() {
        assert_eq!(deep_link_urls("dlman://first\ndlman://second"), vec!["dlman://first", "dlman://second"]);
    }
}
