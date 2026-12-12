//! Download Manager - manages all active downloads
//!
//! This is the top-level coordinator that:
//! - Starts/stops/pauses/resumes downloads
//! - Manages the global rate limiter
//! - Handles download queue logic

use crate::engine::download_task::{candidate_cache_dirs, resolve_segment_cache_dir};
use crate::engine::{DownloadDatabase, DownloadTask, RateLimiter};
use crate::error::DlmanError;
use dlman_types::{CoreEvent, Download, DownloadStatus, LinkInfo, ProxySettings, TempStorageSettings};
use reqwest::Client;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, Mutex, RwLock};
use tracing::{info, warn, error};
use uuid::Uuid;

/// Download manager that coordinates all downloads
pub struct DownloadManager {
    pub admission: crate::TransferAdmission,
    /// Active download tasks
    pub(super) active_tasks: Arc<RwLock<HashMap<Uuid, DownloadTaskHandle>>>,
    pub(super) operation: Mutex<()>,
    pub(super) refresh: Arc<Mutex<Option<super::refresh::RefreshSession>>>,
    /// HTTP clients, rebuilt when the proxy settings change.
    clients: std::sync::RwLock<Clients>,
    /// Database
    pub(super) db: DownloadDatabase,
    /// DLMan's per-user data directory (system disk). Used to resolve the
    /// scratch directory for the `auto`/`appdata` temp-storage policies.
    data_dir: PathBuf,
    /// Current temp-storage policy (where partial segment files are written).
    /// Shared so a settings change is picked up by subsequent downloads without
    /// recreating the manager.
    temp_storage: Arc<RwLock<TempStorageSettings>>,
    /// Event broadcaster
    pub(super) event_tx: broadcast::Sender<CoreEvent>,
    /// Shared global and per-queue bandwidth budgets.
    pub budgets: Arc<super::SpeedBudgets>,
}

/// Handle to a running download task
pub(super) struct DownloadTaskHandle {
    /// Join handle for the task
    _task_handle: tokio::task::JoinHandle<Result<(), DlmanError>>,
    /// Shared references for control
    paused: Arc<std::sync::atomic::AtomicBool>,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
    /// Signals that transfer workers and the task cleanup have finished.
    stopped: tokio_util::sync::CancellationToken,
    /// Rate limiter for this specific download
    rate_limiter: RateLimiter,
}

/// Build an HTTP client with optional proxy settings
/// The manager's HTTP clients, swapped together when the proxy changes.
struct Clients {
    probe: Client,
    transfer: Client,
}

pub fn build_http_client(proxy_settings: Option<&ProxySettings>) -> Result<Client, DlmanError> {
    build_client(proxy_settings, true)
}

pub(super) fn http_client_builder(
    connect_timeout: Duration,
    read_timeout: Duration,
) -> reqwest::ClientBuilder {
    Client::builder()
        .user_agent(crate::USER_AGENT)
        .connect_timeout(connect_timeout)
        .read_timeout(read_timeout)
}

/// The transfer client used by benchmarks, matching the manager's own.
#[cfg(test)]
pub(crate) fn transfer_client_for_tests() -> Client {
    build_client(None, false).expect("transfer client")
}

fn build_client(proxy_settings: Option<&ProxySettings>, redirects: bool) -> Result<Client, DlmanError> {
    let mut builder = http_client_builder(Duration::from_secs(30), Duration::from_secs(120));
    
    if !redirects { builder = builder.redirect(reqwest::redirect::Policy::none()); }

    // Configure proxy based on settings
    if let Some(proxy) = proxy_settings {
        match proxy.mode.as_str() {
            "none" => {
                // Disable all proxies
                builder = builder.no_proxy();
            }
            "manual" => {
                // Manual proxy configuration. Bypass rules apply to this
                // client only, never to the process environment.
                let bypass = || proxy.no_proxy.as_deref().and_then(reqwest::NoProxy::from_string);
                if let Some(ref http_proxy) = proxy.http_proxy {
                    if !http_proxy.is_empty() {
                        let mut proxy_builder = reqwest::Proxy::http(http_proxy)
                            .map_err(|e| DlmanError::Unknown(format!("Invalid HTTP proxy: {}", e)))?
                            .no_proxy(bypass());
                        
                        // Add authentication if provided
                        if let (Some(ref user), Some(ref pass)) = (&proxy.username, &proxy.password) {
                            if !user.is_empty() {
                                proxy_builder = proxy_builder.basic_auth(user, pass);
                            }
                        }
                        
                        builder = builder.proxy(proxy_builder);
                    }
                }
                
                if let Some(ref https_proxy) = proxy.https_proxy {
                    if !https_proxy.is_empty() {
                        let mut proxy_builder = reqwest::Proxy::https(https_proxy)
                            .map_err(|e| DlmanError::Unknown(format!("Invalid HTTPS proxy: {}", e)))?
                            .no_proxy(bypass());
                        
                        if let (Some(ref user), Some(ref pass)) = (&proxy.username, &proxy.password) {
                            if !user.is_empty() {
                                proxy_builder = proxy_builder.basic_auth(user, pass);
                            }
                        }
                        
                        builder = builder.proxy(proxy_builder);
                    }
                }
            }
            _ => {
                // "system" - use system proxy (default behavior, no configuration needed)
                // reqwest automatically uses HTTP_PROXY, HTTPS_PROXY, NO_PROXY env vars
            }
        }
    }
    
    builder
        .build()
        .map_err(|e| DlmanError::Unknown(e.to_string()))
}

impl DownloadManager {
    /// Create a new download manager
    pub async fn new(
        data_dir: PathBuf,
        event_tx: broadcast::Sender<CoreEvent>,
    ) -> Result<Self, DlmanError> {
        Self::new_with_proxy(data_dir, event_tx, None).await
    }
    
    /// Create a new download manager with proxy settings
    pub async fn new_with_proxy(
        data_dir: PathBuf,
        event_tx: broadcast::Sender<CoreEvent>,
        proxy_settings: Option<&ProxySettings>,
    ) -> Result<Self, DlmanError> {
        // Initialize database
        let db_path = data_dir.join("downloads.db");
        let db = DownloadDatabase::new(db_path).await?;
        
        // Create HTTP client with proxy settings
        let client = build_http_client(proxy_settings)?;

        Ok(Self {
            admission: crate::TransferAdmission::default(),
            active_tasks: Arc::new(RwLock::new(HashMap::new())),
            clients: std::sync::RwLock::new(Clients {
                probe: client,
                transfer: build_client(proxy_settings, false)?,
            }),
            operation: Mutex::new(()),
            refresh: Arc::new(Mutex::new(None)),
            db,
            data_dir,
            temp_storage: Arc::new(RwLock::new(TempStorageSettings::default())),
            event_tx,
            budgets: Arc::default(),
        })
    }

    /// Update the temp-storage policy used for new downloads. Called by the core
    /// when settings are loaded or changed. In-flight downloads keep the scratch
    /// directory they started with.
    pub async fn set_temp_storage(&self, policy: TempStorageSettings) {
        *self.temp_storage.write().await = policy;
    }

    /// Resolve the scratch directory for a download under the current policy.
    pub(super) async fn resolve_temp_dir(&self, download: &Download) -> PathBuf {
        if let Some(directory) = &download.segment_cache_dir { return directory.clone(); }
        let policy = self.temp_storage.read().await.clone();
        // Legacy jobs did not persist their cache location. Find existing parts
        // before applying today's storage policy.
        for directory in candidate_cache_dirs(&policy, &download.destination, &self.data_dir) {
            for path in super::scratch::scratch_files(&directory, download.id, &download.segments) {
                if tokio::fs::try_exists(path).await.unwrap_or(false) {
                    return directory;
                }
            }
        }
        let policy = self.temp_storage.read().await.clone();
        resolve_segment_cache_dir(&policy, &download.destination, &self.data_dir, download.size)
    }
    
    /// Apply new proxy settings. Downloads started afterwards use them; running
    /// transfers keep the connections they have.
    pub fn update_proxy(&self, proxy_settings: Option<&ProxySettings>) -> Result<(), DlmanError> {
        let clients = Clients {
            probe: build_http_client(proxy_settings)?,
            transfer: build_client(proxy_settings, false)?,
        };
        *self.clients.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = clients;
        Ok(())
    }

    /// A redirect-following client with the user's proxy settings, for
    /// pipelines outside the segmented engine (HLS manifests and segments).
    pub fn http_client(&self) -> Client {
        self.client()
    }

    /// The client that follows redirects itself, for metadata probes.
    fn client(&self) -> Client {
        self.clients.read().unwrap_or_else(|poisoned| poisoned.into_inner()).probe.clone()
    }

    /// The transfer client; `send_scoped` follows redirects with origin checks.
    pub(super) fn scoped_client(&self) -> Client {
        self.clients.read().unwrap_or_else(|poisoned| poisoned.into_inner()).transfer.clone()
    }
    
    /// Get the database reference
    pub fn db(&self) -> &DownloadDatabase {
        &self.db
    }
    
    /// Probe a URL for metadata
    /// Uses HEAD request first, falls back to partial GET if HEAD doesn't return size
    /// (some servers like GitHub don't return Content-Length for HEAD on redirected downloads)
    pub async fn probe_url(&self, url: &url::Url) -> Result<LinkInfo, DlmanError> {
        info!("Probing URL: {}", url);
        
        // Try HEAD first
        let response = self.client().head(url.as_str()).send().await?;
        
        // Check for authentication required
        let status = response.status();
        if status.as_u16() == 401 || status.as_u16() == 403 {
            info!("URL requires authentication (HTTP {})", status.as_u16());
            let filename = crate::filename::filename_from_url(url)
                .unwrap_or_else(|| crate::filename::DEFAULT_FILENAME.to_string());
            return Ok(LinkInfo {
                url: url.to_string(),
                final_url: Some(response.url().to_string()),
                filename,
                size: None,
                content_type: None,
                resumable: false,
                error: None,
                requires_auth: true,
            });
        }
        
        let final_url = response.url().to_string();
        let mut size = response
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok());
        let mut content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let mut content_disposition = response
            .headers()
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let mut resumable = response
            .headers()
            .get(reqwest::header::ACCEPT_RANGES)
            .and_then(|v| v.to_str().ok())
            .map(|s| s == "bytes")
            .unwrap_or(false);
        
        // If HEAD didn't give us size, try a GET with Range header to get more info
        // This is needed for GitHub releases and similar CDNs
        if size.is_none() {
            info!("HEAD didn't return Content-Length, trying partial GET...");
            match self.client()
                .get(&final_url)
                .header(reqwest::header::RANGE, "bytes=0-0")
                .send()
                .await
            {
                Ok(range_response) => {
                    let status = range_response.status();
                    info!("Partial GET response status: {}", status);

                    // Some CDNs only name the file on GET, not on HEAD, so take
                    // whatever the HEAD response didn't already tell us.
                    if content_disposition.is_none() {
                        content_disposition = range_response
                            .headers()
                            .get(reqwest::header::CONTENT_DISPOSITION)
                            .and_then(|v| v.to_str().ok())
                            .map(|s| s.to_string());
                    }
                    if content_type.is_none() {
                        content_type = range_response
                            .headers()
                            .get(reqwest::header::CONTENT_TYPE)
                            .and_then(|v| v.to_str().ok())
                            .map(|s| s.to_string());
                    }

                    // Check Content-Range header for total size: "bytes 0-0/12345"
                    if let Some(content_range) = range_response.headers().get(reqwest::header::CONTENT_RANGE) {
                        if let Ok(range_str) = content_range.to_str() {
                            info!("Content-Range header: {}", range_str);
                            if let Some(total) = range_str.split('/').last() {
                                if total != "*" { // "*" means unknown size
                                    if let Ok(total_size) = total.parse::<u64>() {
                                        size = Some(total_size);
                                        resumable = true;
                                        info!("Got size from Content-Range: {} bytes", total_size);
                                    }
                                }
                            }
                        }
                    }
                    
                    // Check if we got a 206 Partial Content - means range is supported
                    if status == reqwest::StatusCode::PARTIAL_CONTENT {
                        resumable = true;
                    } else if status == reqwest::StatusCode::OK {
                        // Server ignored Range header - likely streaming/dynamic content
                        // Try to get Content-Length from this response
                        if let Some(len) = range_response.headers()
                            .get(reqwest::header::CONTENT_LENGTH)
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| s.parse::<u64>().ok())
                        {
                            // Only use this if it's a reasonable size (> 1KB)
                            // Some streaming servers return chunked encoding with no real length
                            if len > 1024 {
                                size = Some(len);
                                info!("Got size from full GET Content-Length: {} bytes", len);
                            }
                        }
                        // No range support for this URL
                        resumable = false;
                        info!("Server doesn't support Range requests (likely streaming/dynamic content)");
                    }
                }
                Err(e) => {
                    info!("Partial GET failed (continuing without size): {}", e);
                }
            }
        }
        
        let filename = crate::filename::resolve_filename(
            url,
            content_disposition.as_deref(),
            content_type.as_deref(),
        );

        Ok(LinkInfo {
            url: url.to_string(),
            final_url: Some(final_url),
            filename,
            size,
            content_type,
            resumable,
            error: None,
            requires_auth: false,
        })
    }
    
    /// Start or resume a download
    pub async fn start(
        &self, 
        download: Download, 
        speed_limit: Option<u64>, 
        segment_count: u32,
        max_retries: u32,
        retry_delay_secs: u32,
        _credentials: Option<(String, String)>,
    ) -> Result<(), DlmanError> {
        let id = download.id;
        let transfer = self.admission.enter()?;
        let _operation = self.edit_guard(id).await?;
        // A caller may have loaded a snapshot before a completed refresh.
        let download = self.db.load_download(id).await?.ok_or(DlmanError::NotFound(id))?;
        if matches!(download.status, DownloadStatus::Cancelled | DownloadStatus::Completed | DownloadStatus::Deleted) {
            return Err(DlmanError::InvalidOperation("This download cannot be started.".into()));
        }
        
        // Caller credentials may come from a pre-refresh URL snapshot. Resolve
        // credentials for the persisted address while holding its mutation guard.
        let credentials = self.db.find_credentials_for_url(&download.url).await?.into_iter()
            .find(|credential| credential.enabled).map(|credential| (credential.username, credential.password));

        // Use write lock from the start to prevent race conditions
        // This ensures atomicity: check-then-insert happens under a single lock
        let mut active_tasks = self.active_tasks.write().await;
        
        // Check if already running
        if active_tasks.contains_key(&id) {
            warn!("Download {} is already running", id);
            return Ok(());
        }
        
        info!("Starting download {}: {} (segments: {}, speed_limit: {:?}, max_retries: {})", 
              id, download.filename, segment_count, speed_limit, max_retries);
        
        // A download's own limit applies alone; without one, its bytes are
        // billed to the shared queue and global budgets (see SpeedBudgets).
        let own_limit = download.speed_limit.and(speed_limit);
        let download_rate_limiter = RateLimiter::new(own_limit.unwrap_or(0))
            .with_parents(self.budgets.parents(download.queue_id, download.speed_limit).await);
        
        // Clone the rate limiter so we can keep a reference for dynamic updates
        let rate_limiter_for_handle = download_rate_limiter.clone();
        
        // Create control flags that are shared with the task
        let paused = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        
        // Clone for cleanup task (clone before we hold the write lock to avoid deadlock)
        let active_tasks_for_cleanup = self.active_tasks.clone();
        let task_id = id;
        
        // Resolve where this download's partial segment files will live, based
        // on the user's temp-storage policy (see resolve_segment_cache_dir).
        let temp_dir = self.resolve_temp_dir(&download).await;
        info!("Scratch directory for {}: {:?}", id, temp_dir);

        // Create download task with its own rate limiter
        let task = DownloadTask::new_with_credentials(
            download,
            temp_dir,
            self.scoped_client(),
            download_rate_limiter,
            self.db.clone(),
            self.event_tx.clone(),
            paused.clone(),
            cancelled.clone(),
            segment_count,
            max_retries,
            retry_delay_secs,
            credentials,
        )
        .with_in_place_writes(true)
        .with_streaming_probe(true);

        // Spawn task with cleanup
        let failure_db = self.db.clone();
        let failure_tx = self.event_tx.clone();
        let stopped = tokio_util::sync::CancellationToken::new();
        let stopped_for_cleanup = stopped.clone();
        let task_handle = tokio::spawn(async move {
            let _transfer = transfer;
            let result = task.run().await;
            // Probe/setup errors happen before the task's transfer error handler.
            if let Err(error) = &result {
                if !matches!(error, DlmanError::Paused | DlmanError::Cancelled) && failure_db.load_download(task_id).await.ok().flatten().is_some_and(|d| d.status == DownloadStatus::Downloading) {
                    let message = error.to_string();
                    let _ = failure_db.update_download_status(task_id, DownloadStatus::Failed, Some(message.clone())).await;
                    let _ = failure_tx.send(CoreEvent::DownloadStatusChanged { id: task_id, status: DownloadStatus::Failed, error: Some(message) });
                }
            }
            // Remove from active tasks when done
            active_tasks_for_cleanup.write().await.remove(&task_id);
            stopped_for_cleanup.cancel();
            result
        });
        
        // Store handle with shared control flags and rate limiter
        // We still hold the write lock from the beginning of this function
        active_tasks.insert(
            id,
            DownloadTaskHandle {
                _task_handle: task_handle,
                paused,
                cancelled,
                stopped,
                rate_limiter: rate_limiter_for_handle,
            },
        );
        
        Ok(())
    }
    
    /// Pause a download
    pub async fn pause(&self, id: Uuid) -> Result<(), DlmanError> {
        // Set pause flag immediately - the task will save progress and exit
        if let Some(handle) = self.active_tasks.read().await.get(&id) {
            handle.paused.store(true, std::sync::atomic::Ordering::Release);
            info!("Signaled pause for download {}", id);
        }
        
        // Emit status change event immediately for responsive UI
        let _ = self.event_tx.send(CoreEvent::DownloadStatusChanged {
            id,
            status: DownloadStatus::Paused,
            error: None,
        });
        
        // Update DB in background (non-blocking)
        let db = self.db.clone();
        tokio::spawn(async move {
            if let Err(e) = db.update_download_status(id, DownloadStatus::Paused, None).await {
                tracing::warn!("Failed to update pause status in DB: {}", e);
            }
        });
        
        Ok(())
    }
    
    /// Resume a download
    /// `effective_speed_limit` - the resolved speed limit (download override > queue limit > None for unlimited)
    /// `segment_count` - maximum active connections, including resumed downloads
    pub async fn resume(
        &self, 
        id: Uuid, 
        effective_speed_limit: Option<u64>, 
        segment_count: u32,
        max_retries: u32,
        retry_delay_secs: u32,
        credentials: Option<(String, String)>,
    ) -> Result<(), DlmanError> {
        // Check if task is still running (might be if pause was very recent)
        let _admission = self.admission.enter()?;
        {
            let tasks = self.active_tasks.read().await;
            if let Some(handle) = tasks.get(&id) {
                if handle.cancelled.load(std::sync::atomic::Ordering::Acquire) {
                    return Err(DlmanError::InvalidOperation("Download workers are still stopping. Try again shortly.".into()));
                }
                // Task still running, just unpause
                handle.paused.store(false, std::sync::atomic::Ordering::Release);
                info!("Unpaused running download {}", id);
                
                // Update rate limiter with effective limit if provided
                if let Some(limit) = effective_speed_limit {
                    handle.rate_limiter.set_limit(limit).await;
                }
                
                // Emit status change
                let _ = self.event_tx.send(CoreEvent::DownloadStatusChanged {
                    id,
                    status: DownloadStatus::Downloading,
                    error: None,
                });
                
                // Update DB in background
                let db = self.db.clone();
                tokio::spawn(async move {
                    let _ = db.update_download_status(id, DownloadStatus::Downloading, None).await;
                });
                
                return Ok(());
            }
        }
        
        // Task not running, need to start fresh
        info!("Resuming download {} from DB", id);
        
        // Load from DB
        let download = self.db.load_download(id).await?
            .ok_or(DlmanError::NotFound(id))?;
        
        // Start the download with the effective speed limit
        self.start(download, effective_speed_limit, segment_count, max_retries, retry_delay_secs, credentials).await?;
        
        Ok(())
    }
    
    /// Cancel a download
    pub async fn cancel(&self, id: Uuid) -> Result<(), DlmanError> {
        let _operation = self.operation.lock().await;
        self.cancel_locked(id).await
    }

    /// Caller retains the mutation guard across cancellation and optional deletion.
    async fn cancel_locked(&self, id: Uuid) -> Result<(), DlmanError> {
        let mut refresh = self.refresh.lock().await;
        if refresh.as_ref().is_some_and(|s| s.info.download_id == id) { *refresh = None; }
        drop(refresh);
        let tasks = self.active_tasks.write().await;
        
        if let Some(handle) = tasks.get(&id) {
            handle.cancelled.store(true, std::sync::atomic::Ordering::Release);
            handle.paused.store(false, std::sync::atomic::Ordering::Release);
            info!("Cancelled download {}", id);
        }
        
        // Update status in DB
        self.db.update_download_status(id, DownloadStatus::Cancelled, None).await?;
        
        // Emit status change event
        let _ = self.event_tx.send(CoreEvent::DownloadStatusChanged {
            id,
            status: DownloadStatus::Cancelled,
            error: None,
        });
        
        Ok(())
    }
    
    /// Delete a download
    pub async fn delete(&self, id: Uuid, delete_file: bool) -> Result<(), DlmanError> {
        let _operation = self.operation.lock().await;
        // Load download info BEFORE canceling (so we can check original status)
        let download = self.db.load_download(id).await?;
        let originally_completed = download.as_ref().is_some_and(|download| download.status == DownloadStatus::Completed);
        
        // Cancel if running
        self.cancel_locked(id).await?;

        // Wait without holding the task map lock: cleanup itself removes the
        // handle. Then reload so every dynamically created part is included.
        let stopped = self.active_tasks.read().await.get(&id).map(|handle| handle.stopped.clone());
        if let Some(stopped) = stopped { stopped.cancelled().await; }
        let download = self.db.load_download(id).await?;
        
        if let Some(download) = download {
            // Also clean staging left by a process interruption during assembly.
            let staging = download.destination.join(format!(".{}.assembling", id));
            let _ = tokio::fs::remove_file(staging).await;
            // Delete file if requested and was completed (check original status before cancel)
            if delete_file && originally_completed {
                let file_path = download.destination.join(&download.filename);
                if file_path.exists() {
                    match tokio::fs::remove_file(&file_path).await {
                        Ok(_) => {
                            info!("Deleted file: {:?}", file_path);
                        }
                        Err(e) => {
                            // Log error but continue with deletion - removing from list should still work
                            error!("Failed to delete file {:?}: {}", file_path, e);
                        }
                    }
                } else {
                    info!("File not found for deletion: {:?}", file_path);
                }
            }
            
            // Delete partial segment files from every directory this download's
            // scratch could live in. We check all candidates (destination,
            // appdata, custom) rather than just the currently-resolved one, so
            // changing the temp-storage policy mid-flight never leaves orphans.
            let policy = self.temp_storage.read().await.clone();
            let mut cache_dirs = candidate_cache_dirs(&policy, &download.destination, &self.data_dir);
            if let Some(saved) = &download.segment_cache_dir {
                if !cache_dirs.contains(saved) { cache_dirs.push(saved.clone()); }
            }
            for cache_dir in &cache_dirs {
                for temp_path in super::scratch::scratch_files(cache_dir, id, &download.segments) {
                    if temp_path.exists() {
                        let _ = tokio::fs::remove_file(&temp_path).await;
                    }
                }
                // Best-effort: drop the scratch dir if no other downloads' parts
                // remain (remove_dir only succeeds when the directory is empty).
                let _ = tokio::fs::remove_dir(cache_dir).await;
            }
        }
        
        // Delete from DB (always happens, even if file deletion failed)
        self.db.delete_download(id).await?;
        
        // Emit event
        let _ = self.event_tx.send(CoreEvent::DownloadRemoved { id });
        
        Ok(())
    }
    
    /// Update speed limit for a download
    /// Stores `speed_limit` in DB and applies `effective_limit` to active downloads
    pub async fn update_speed_limit_with_effective(
        &self, 
        id: Uuid, 
        speed_limit: Option<u64>,
        effective_limit: Option<u64>,
    ) -> Result<(), DlmanError> {
        let _operation = self.edit_guard(id).await?;
        // Update in DB (store the user's setting, not the resolved value)
        self.db.update_download_speed_limit(id, speed_limit).await?;
        
        // Update rate limiter if download is active
        let queue = self.db.load_download(id).await?.map(|download| download.queue_id);
        let tasks = self.active_tasks.read().await;
        if let (Some(handle), Some(queue)) = (tasks.get(&id), queue) {
            // An override applies alone; otherwise the queue budget governs.
            handle.rate_limiter.set_limit(speed_limit.and(effective_limit).unwrap_or(0)).await;
            handle.rate_limiter.set_parents(self.budgets.parents(queue, speed_limit).await);
            info!("Updated speed limit for active download {} to {:?} (effective: {:?})", id, speed_limit, effective_limit);
        }
        
        Ok(())
    }
    
    /// Update speed limit for a download (simple version, effective = stored)
    pub async fn update_speed_limit(&self, id: Uuid, speed_limit: Option<u64>) -> Result<(), DlmanError> {
        self.update_speed_limit_with_effective(id, speed_limit, speed_limit).await
    }
    
    /// Pause all downloads
    pub async fn pause_all(&self) -> Result<(), DlmanError> {
        let tasks = self.active_tasks.read().await;
        let ids: Vec<Uuid> = tasks.keys().copied().collect();
        drop(tasks);
        
        for id in ids {
            self.pause(id).await?;
        }
        
        Ok(())
    }
    
    /// Resume all paused downloads
    /// Note: This uses default values. For proper queue/settings resolution,
    /// use the DlmanCore API instead.
    pub async fn resume_all(&self) -> Result<(), DlmanError> {
        // Load all paused downloads from DB
        let all_downloads = self.db.load_all_downloads().await?;
        let paused: Vec<Download> = all_downloads
            .into_iter()
            .filter(|d| d.status == DownloadStatus::Paused)
            .collect();
        
        for download in paused {
            // Use download's stored speed limit and default settings
            // Queue resolution should be done at API layer
            let settings = self.db.load_settings().await?;
            self.resume(download.id, download.speed_limit, settings.connections_per_download(),
                settings.max_retries, settings.retry_delay_seconds, None).await?;
        }
        
        Ok(())
    }
    
    /// Get count of active downloads
    pub async fn active_count(&self) -> usize {
        self.active_tasks.read().await.len()
    }
    
    /// Downloads using a transfer slot: those recorded as downloading plus
    /// HTTP tasks that have started but not yet recorded their status.
    pub async fn busy_count(&self) -> Result<usize, DlmanError> {
        let mut busy: std::collections::HashSet<Uuid> = self.db.downloading_ids().await?.into_iter().collect();
        busy.extend(self.active_tasks.read().await.keys().copied());
        Ok(busy.len())
    }

    /// Check if a download is active
    pub async fn is_active(&self, id: Uuid) -> bool {
        self.active_tasks.read().await.contains_key(&id)
    }
    
    /// Restore downloads on app startup
    pub async fn restore_downloads(&self) -> Result<Vec<Download>, DlmanError> {
        let downloads = self.db.load_all_downloads().await?;
        
        info!("Loaded {} downloads from database", downloads.len());
        
        // Auto-resume downloads that were downloading when app closed
        let downloading: Vec<Download> = downloads
            .iter()
            .filter(|d| d.status == DownloadStatus::Downloading)
            .cloned()
            .collect();
        
        for download in &downloading {
            tracing::debug!("Resetting stale Downloading → Paused: {}", download.filename);
            // Set to paused first so resume logic works
            self.db.update_download_status(download.id, DownloadStatus::Paused, None).await?;
        }
        
        Ok(downloads)
    }
}
