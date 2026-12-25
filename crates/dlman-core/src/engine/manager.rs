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
use futures::FutureExt;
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
    /// Connections each host accepts, shared by all downloads.
    hosts: super::HostGates,
    /// Logins the user entered for one download without saving them, with the
    /// origin they were entered for. Never written to disk.
    session_logins: Arc<std::sync::Mutex<HashMap<Uuid, (url::Origin, String, String)>>>,
    /// The origin that asked for a login when each download last failed, which a
    /// redirect may have led to.
    login_origins: Arc<std::sync::Mutex<HashMap<Uuid, url::Origin>>>,
    /// How often each download was told to pause. A start that was still waiting
    /// at that time is void.
    pauses: std::sync::Mutex<HashMap<Uuid, u64>>,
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

/// Remove scratch files that a completed download kept because the application
/// ended right after recording the completion. Runs in the background: a saved
/// folder may be on a drive that answers slowly or not at all.
fn remove_leftovers(downloads: &[Download]) {
    let mut folders = HashMap::<PathBuf, HashMap<String, PathBuf>>::new();
    for download in downloads.iter().filter(|download| download.status == DownloadStatus::Completed) {
        if let Some(folder) = &download.segment_cache_dir {
            folders.entry(folder.clone()).or_default()
                .insert(download.id.to_string(), download.destination.join(&download.filename));
        }
    }
    tokio::task::spawn_blocking(move || {
        for (folder, completed) in folders {
            for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                // Without the published file, these bytes may be the only copy.
                let published = name.get(..36).and_then(|id| completed.get(id)).is_some_and(|file| file.is_file());
                if published && name.ends_with(".part") {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
            super::scratch::remove_if_unused(&folder);
        }
    });
}

/// How long to wait for a stopping task to save its progress.
const STOP_PATIENCE: Duration = Duration::from_secs(15);

/// The manager's HTTP clients, swapped together when the proxy changes.
struct Clients {
    probe: Client,
    transfer: Client,
}

/// Build an HTTP client with optional proxy settings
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
            hosts: super::HostGates::default(),
            session_logins: Default::default(),
            login_origins: Default::default(),
            pauses: Default::default(),
        })
    }

    /// Use a login for this download only, until it is deleted or the app ends.
    /// It takes precedence over saved logins and applies from the next start.
    pub async fn set_session_login(&self, id: Uuid, username: String, password: String) -> Result<(), DlmanError> {
        let download = self.db.load_download(id).await?.ok_or(DlmanError::NotFound(id))?;
        let asked = self.login_origins.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).get(&id).cloned();
        let origin = match asked {
            Some(origin) => origin,
            None => super::refresh::http_url(&download.url)?.origin(),
        };
        self.session_logins.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id, (origin, username, password));
        Ok(())
    }

    /// The login entered for this download, if `url` is where it belongs.
    pub(super) fn session_login(&self, id: Uuid, url: &str) -> Option<(String, String)> {
        let origin = super::refresh::http_url(url).ok()?.origin();
        self.session_logins.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&id)
            .filter(|(entered_for, ..)| *entered_for == origin)
            .map(|(_, username, password)| (username.clone(), password.clone()))
    }

    /// The logins a download may use where its redirects lead.
    pub(super) async fn logins(&self, id: Uuid) -> Result<super::refresh::Logins, DlmanError> {
        let saved = self.db.load_all_credentials().await?.into_iter().filter(|login| login.enabled).collect();
        let entered = self.session_logins.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).get(&id).cloned();
        Ok(super::refresh::Logins { entered, saved })
    }

    fn pauses(&self, id: Uuid) -> u64 {
        self.pauses.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).get(&id).copied().unwrap_or(0)
    }

    /// Update the temp-storage policy used for new downloads. Called by the core
    /// when settings are loaded or changed. In-flight downloads keep the scratch
    /// directory they started with.
    pub async fn set_temp_storage(&self, policy: TempStorageSettings) {
        *self.temp_storage.write().await = policy;
    }

    /// Resolve the scratch directory for a download under the current policy.
    pub(super) async fn resolve_temp_dir(&self, download: &Download) -> PathBuf {
        // The saved directory holds the saved bytes. Without any, today's policy
        // applies, unless a file was already created there.
        let fresh = download.segments.iter().all(|segment| segment.downloaded == 0 && !segment.complete);
        if let Some(directory) = &download.segment_cache_dir {
            if !fresh || super::scratch::existing_layout(directory, download.id, &download.segments)
                .await.map_or(true, |layout| layout.is_some())
            {
                return directory.clone();
            }
        }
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
        use super::refresh::header_string;
        use reqwest::header;
        info!("Probing URL: {}", super::refresh::display_url(url.as_str()));
        // The dialog waits for this; the transfer itself asks again anyway.
        const PATIENCE: Duration = Duration::from_secs(15);
        // The transfer's own client: a download started from this information
        // continues on the connection that is already open.
        let client = self.scoped_client();
        let request = |method: reqwest::Method, address: String, range: Option<&'static str>| {
            let client = client.clone();
            async move {
                super::refresh::send_scoped(&client, method, &address, None, None, None, range, None).await
            }
        };
        
        // Many servers refuse or mishandle HEAD, for example for signed links, so
        // only a successful answer counts; the GET below decides otherwise.
        let head = match tokio::time::timeout(PATIENCE, request(reqwest::Method::HEAD, url.to_string(), None)).await {
            Ok(Ok(response)) => Some(response),
            Ok(Err(DlmanError::Network(error))) if error.is_connect() => return Err(DlmanError::Network(error)),
            Ok(Err(_)) | Err(_) => None,
        };
        let refused = |status: reqwest::StatusCode| matches!(status.as_u16(), 401 | 403);
        let head_refused = head.as_ref().is_some_and(|response| refused(response.status()));
        let mut final_url = head.as_ref().map_or_else(|| url.to_string(), |response| response.url().to_string());
        let head = head.filter(|response| response.status().is_success());
        let head_header = |name| head.as_ref().and_then(|response| header_string(response.headers(), name));
        let head_size: Option<u64> = head_header(header::CONTENT_LENGTH).and_then(|value| value.parse().ok());
        let mut content_type = head_header(header::CONTENT_TYPE);
        let mut content_disposition = head_header(header::CONTENT_DISPOSITION);
        let mut resumable = head_header(header::ACCEPT_RANGES).is_some_and(|value| value == "bytes");
        let mut requires_auth = false;
        // Servers that mishandle HEAD report zero, like an empty file does.
        let mut size = head_size.filter(|size| *size > 0);
        
        // If HEAD didn't give us size, try a GET with Range header to get more info
        // This is needed for GitHub releases and similar CDNs
        if size.is_none() {
            info!("HEAD didn't return Content-Length, trying partial GET...");
            // After a refusal, start again from the original address.
            let address = if head.is_some() { final_url.clone() } else { url.to_string() };
            let request = request(reqwest::Method::GET, address, Some("bytes=0-0"));
            match tokio::time::timeout(PATIENCE, request).await {
                Ok(Ok(response)) if response.status().is_success() => {
                    let headers = response.headers();
                    if head.is_none() { final_url = response.url().to_string(); }
                    // Some CDNs only name the file on GET, not on HEAD. What HEAD
                    // said without knowing the size is only a fallback, and of no
                    // use if it described an empty page instead of the file.
                    if head_size == Some(0) {
                        (content_disposition, content_type) = (None, None);
                    }
                    content_disposition = header_string(headers, header::CONTENT_DISPOSITION).or(content_disposition);
                    content_type = header_string(headers, header::CONTENT_TYPE).or(content_type);
                    // 206 means ranges work and names the total: "bytes 0-0/12345".
                    resumable = response.status() == reqwest::StatusCode::PARTIAL_CONTENT;
                    size = if resumable {
                        header_string(headers, header::CONTENT_RANGE)
                            .and_then(|value| value.rsplit('/').next().and_then(|total| total.trim().parse().ok()))
                    } else {
                        header_string(headers, header::CONTENT_LENGTH).and_then(|value| value.parse().ok())
                    };
                    // Reading the single byte leaves the connection usable.
                    if resumable && response.content_length().is_some_and(|length| length <= 1024) {
                        let _ = tokio::time::timeout(Duration::from_secs(2), response.bytes()).await;
                    }
                }
                Ok(Ok(response)) => requires_auth = head_refused || (head.is_none() && refused(response.status())),
                Ok(Err(error)) if head.is_none() && !head_refused => return Err(error),
                Err(_) if head.is_none() && !head_refused => return Err(DlmanError::Timeout),
                Ok(Err(_)) | Err(_) => requires_auth = head_refused,
            }
        }
        let size = size.or(head_size);
        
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
            requires_auth,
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
        let pauses = self.pauses(download.id);
        self.start_unless_paused(download, speed_limit, segment_count, max_retries, retry_delay_secs, pauses).await
    }

    /// Start a download, unless it was told to pause after `pauses` was read.
    async fn start_unless_paused(
        &self,
        download: Download,
        speed_limit: Option<u64>,
        segment_count: u32,
        max_retries: u32,
        retry_delay_secs: u32,
        pauses: u64,
    ) -> Result<(), DlmanError> {
        let id = download.id;
        let transfer = self.admission.enter()?;
        self.wait_until_stopped(id).await?;
        let _operation = self.edit_guard(id).await?;
        // A caller may have loaded a snapshot before a completed refresh.
        let download = self.db.load_download(id).await?.ok_or(DlmanError::NotFound(id))?;
        if matches!(download.status, DownloadStatus::Cancelled | DownloadStatus::Completed | DownloadStatus::Deleted) {
            return Err(DlmanError::InvalidOperation("This download cannot be started.".into()));
        }
        
        // Caller credentials may come from a pre-refresh URL snapshot. Resolve
        // credentials for the persisted address while holding its mutation guard.
        let logins = self.logins(id).await?;
        let entered = logins.entered.clone();
        let credentials = match self.session_login(id, &download.url) {
            Some(login) => Some(login),
            None => self.db.find_credentials_for_url(&download.url).await?.into_iter()
                .find(|credential| credential.enabled).map(|credential| (credential.username, credential.password)),
        };

        // Use write lock from the start to prevent race conditions
        // This ensures atomicity: check-then-insert happens under a single lock
        let mut active_tasks = self.active_tasks.write().await;
        
        // Check if already running
        if active_tasks.contains_key(&id) {
            warn!("Download {} is already running", id);
            return Ok(());
        }
        // A pause counts itself before it looks for a task, so it either finds
        // the one started here or is noticed now.
        if self.pauses(id) != pauses {
            info!("Download {} was paused before it started", id);
            return Ok(());
        }
        
        info!("Starting download {}: {} (segments: {}, speed_limit: {:?}, max_retries: {})", 
              id, download.filename, segment_count, speed_limit, max_retries);
        
        // A download's own limit applies alone; without one, its bytes are
        // billed to the shared queue and global budgets (see SpeedBudgets).
        let own_limit = download.speed_limit;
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
        let policy = self.temp_storage.read().await.clone();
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
        .with_logins(logins)
        .with_host_gates(&self.hosts)
        .with_storage_policy(policy, self.data_dir.clone())
        .with_in_place_writes(true)
        .with_streaming_probe(true);

        // Spawn task with cleanup
        let failure_db = self.db.clone();
        let failure_tx = self.event_tx.clone();
        let session_logins = self.session_logins.clone();
        let login_origins = self.login_origins.clone();
        let stopped = tokio_util::sync::CancellationToken::new();
        let stopped_for_cleanup = stopped.clone();
        let task_handle = tokio::spawn(async move {
            let _transfer = transfer;
            // Whatever goes wrong, the download must not stay marked as running.
            let result = std::panic::AssertUnwindSafe(task.run()).catch_unwind().await
                .unwrap_or_else(|_| Err(DlmanError::Unknown("The download ended with an internal error.".into())));
            // Probe/setup errors happen before the task's transfer error handler.
            if let Err(error) = &result {
                if let DlmanError::AuthenticationRequired { status, url, .. } = error {
                    let origin = super::refresh::http_url(url).ok().map(|url| url.origin()).filter(|_| *status == 401);
                    // A rejected login must not hide one that is saved afterwards.
                    // Keep any that was entered since.
                    if entered.as_ref().is_some_and(|(entered_for, ..)| Some(entered_for) == origin.as_ref()) {
                        let mut logins = session_logins.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                        if logins.get(&task_id) == entered.as_ref() {
                            logins.remove(&task_id);
                        }
                    }
                    let mut origins = login_origins.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    match origin {
                        Some(origin) => origins.insert(task_id, origin),
                        None => origins.remove(&task_id),
                    };
                }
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
    
    /// Pause a download. Returns once its progress is saved.
    pub async fn pause(&self, id: Uuid) -> Result<(), DlmanError> {
        let stopped = self.signal_pause(id).await;
        self.finish_pause(id, stopped).await
    }

    async fn signal_pause(&self, id: Uuid) -> Option<tokio_util::sync::CancellationToken> {
        *self.pauses.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).entry(id).or_default() += 1;
        let tasks = self.active_tasks.read().await;
        let handle = tasks.get(&id)?;
        handle.paused.store(true, std::sync::atomic::Ordering::Release);
        info!("Signaled pause for download {}", id);
        Some(handle.stopped.clone())
    }

    /// A running task records and announces its own end: it may complete or fail
    /// before it notices the pause, and must not be marked as paused then.
    async fn finish_pause(
        &self,
        id: Uuid,
        stopped: Option<tokio_util::sync::CancellationToken>,
    ) -> Result<(), DlmanError> {
        if let Some(stopped) = stopped {
            // A slow disk only delays the event.
            let _ = tokio::time::timeout(STOP_PATIENCE, stopped.cancelled()).await;
        } else if self.db.pause_idle_download(id).await? {
            let _ = self.event_tx.send(CoreEvent::DownloadStatusChanged {
                id,
                status: DownloadStatus::Paused,
                error: None,
            });
        } else if let Some(download) = self.db.load_download(id).await? {
            // Correct whoever asked, without repeating the original event.
            let _ = self.event_tx.send(CoreEvent::DownloadUpdated { download });
        }
        Ok(())
    }

    /// Wait for a paused or cancelled task to save its progress and end, so that
    /// the next one starts from it.
    async fn wait_until_stopped(&self, id: Uuid) -> Result<(), DlmanError> {
        use std::sync::atomic::Ordering;
        let stopping = self.active_tasks.read().await.get(&id)
            .filter(|handle| handle.paused.load(Ordering::Acquire) || handle.cancelled.load(Ordering::Acquire))
            .map(|handle| handle.stopped.clone());
        let Some(stopped) = stopping else { return Ok(()) };
        tokio::time::timeout(STOP_PATIENCE, stopped.cancelled()).await.map_err(|_| {
            DlmanError::InvalidOperation("Download workers are still stopping. Try again shortly.".into())
        })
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
        _credentials: Option<(String, String)>,
    ) -> Result<(), DlmanError> {
        let pauses = self.pauses(id);
        let _admission = self.admission.enter()?;
        self.wait_until_stopped(id).await?;
        if self.is_active(id).await {
            info!("Download {} is already running", id);
            return Ok(());
        }
        
        // Task not running, need to start fresh
        info!("Resuming download {} from DB", id);
        
        // Load from DB
        let download = self.db.load_download(id).await?
            .ok_or(DlmanError::NotFound(id))?;
        
        // Start the download with the effective speed limit
        self.start_unless_paused(download, effective_speed_limit, segment_count, max_retries, retry_delay_secs, pauses).await?;
        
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
        if !self.db.cancel_unfinished_download(id).await? {
            // Correct whoever asked: it has completed in the meantime.
            if let Some(download) = self.db.load_download(id).await? {
                let _ = self.event_tx.send(CoreEvent::DownloadUpdated { download });
            }
            return Ok(());
        }
        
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
            // Delete the file if requested. A transfer that published it before it
            // noticed the cancellation has still recorded its completion.
            if delete_file && download.status == DownloadStatus::Completed {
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
                // Best-effort: drop the hidden folder if no other downloads' parts
                // remain and no running download uses it.
                super::scratch::remove_if_unused(cache_dir);
            }
        }
        
        self.session_logins.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(&id);
        self.login_origins.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(&id);
        self.pauses.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(&id);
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
        
        // Signal all of them before waiting for the first.
        let mut stopping = Vec::with_capacity(ids.len());
        for id in ids {
            stopping.push((id, self.signal_pause(id).await));
        }
        for (id, stopped) in stopping {
            self.finish_pause(id, stopped).await?;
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
        remove_leftovers(&downloads);
        
        Ok(downloads)
    }
}
