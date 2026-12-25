//! DLMan Core - Robust Download Engine
//!
//! This crate provides a production-ready download manager with:
//! - Multi-segment parallel downloads (IDM-style)
//! - SQLite-based atomic persistence
//! - Token bucket rate limiting
//! - Crash-safe resume
//! - Clean pause/cancel/resume
//!
//! Architecture:
//! - Database-first (all state in SQLite)
//! - Segment workers write to temp files
//! - Temp files merged on completion
//! - Rate limiter shared across all downloads

mod engine;
mod admission;
pub use admission::TransferAdmission;
mod error;
pub mod filename;
pub mod media;
pub mod checksum;
mod queue;
mod relocate;
mod scheduler;
mod storage;
#[cfg(test)]
mod service_tests;

pub use engine::*;
pub use error::*;
pub use queue::*;
pub use scheduler::*;
pub use storage::*;

use dlman_types::{CoreEvent, Download, DownloadStatus, LinkInfo, Queue, QueueOptions, Settings, SiteCredential};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, RwLock};
use tracing::{info, debug};
use uuid::Uuid;
use queue::Advance;
use storage::RunStateStore;

/// User-Agent for requests without a browser's own (see `Download::user_agent`).
#[cfg(target_os = "windows")]
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36";
#[cfg(target_os = "macos")]
const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36";
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36";

/// Check if a URL points to an HLS/DASH streaming manifest.
pub fn is_streaming_url(url: &str) -> bool {
    let path = url.split('?').next().unwrap_or(url).to_lowercase();
    path.ends_with(".m3u8") || path.contains(".m3u8/")
        || path.ends_with(".mpd") || path.contains(".mpd/")
}

/// What a caller already knows about a file it adds, so that adding it needs no
/// request to the server.
#[derive(Debug, Clone, Default)]
pub struct KnownFile {
    pub filename: Option<String>,
    pub size: Option<u64>,
    pub final_url: Option<String>,
    /// The page with the link, and the browser that opened it.
    pub source_page_url: Option<String>,
    pub user_agent: Option<String>,
}

/// How long adding a download may wait for the server to name the file.
const NAME_PATIENCE: Duration = Duration::from_secs(5);

/// The main DLMan core instance
#[derive(Clone)]
pub struct DlmanCore {
    /// Download manager (handles all download logic) - public for advanced access
    pub download_manager: Arc<DownloadManager>,
    /// Queue manager
    queue_manager: Arc<QueueManager>,
    /// Queue scheduler (runs background task for timed starts/stops)
    scheduler: Arc<QueueScheduler>,
    /// Legacy storage for queues (JSON files) - settings moved to SQLite
    storage: Arc<Storage>,
    /// Application settings (cached from SQLite)
    settings: Arc<RwLock<Settings>>,
    /// Event broadcaster
    event_tx: broadcast::Sender<CoreEvent>,
    pub youtube: Arc<media::youtube::YoutubeService>,
    pub web_media: Arc<media::web::WebMediaService>,
    youtube_data_dir: PathBuf,
    /// Asks the queues to use free transfer slots.
    advance_tx: mpsc::UnboundedSender<Advance>,
    /// Completed downloads whose file is being moved to another folder.
    relocating: relocate::Relocating,
    /// Held from choosing a free file name until it is saved, so that two
    /// downloads added at the same time do not get the same one.
    naming: Arc<tokio::sync::Mutex<()>>,
}

impl DlmanCore {
    /// Create a new DlmanCore instance
    pub async fn new(data_dir: PathBuf) -> Result<Self, DlmanError> {
        Self::new_with_media_tools(data_dir, None).await
    }

    /// Configure optional desktop resources before scheduled jobs can start.
    pub async fn new_with_media_tools(data_dir: PathBuf, media_tools: Option<PathBuf>) -> Result<Self, DlmanError> {
        // Create event channel
        let (event_tx, _) = broadcast::channel(1000);
        
        // Initialize storage (for queues only - settings now in SQLite)
        let storage = Storage::new(data_dir.clone()).await?;
        
        // Initialize download manager (includes SQLite DB)
        let download_manager = Arc::new(DownloadManager::new(data_dir.clone(), event_tx.clone()).await?);
        let youtube = Arc::new(media::youtube::YoutubeService::with_admission(download_manager.admission.clone()));
        if let Some(root) = media_tools { youtube.configure(root); }
        youtube.configure_downloads(data_dir.join("media-tools"));
        let web_media = Arc::new(media::web::WebMediaService::new(youtube.clone()));
        
        // Load settings from SQLite database (single source of truth)
        let settings = download_manager.db().load_settings().await?;
        debug!("Loaded settings: default_segments={}", settings.default_segments);

        // Apply the temp-storage policy to the manager so downloads write their
        // scratch files to the user's chosen location (see TempStorageSettings).
        download_manager.set_temp_storage(settings.temp_storage.clone()).await;
        // A saved proxy that no longer parses must not keep the app from opening.
        if let Err(error) = download_manager.update_proxy(Some(&settings.proxy)) {
            tracing::warn!(%error, "Ignoring invalid proxy settings");
        }
        
        // Whatever the last run left unfinished stays on record until
        // start_automation continues it. Restoring resets Downloading to Paused,
        // which would make a crash look like a pause by the user.
        let run_state = RunStateStore::open(storage.clone()).await;
        let cut_off = download_manager.db().downloading_ids().await?;
        run_state.update(|state| {
            state.interrupted.extend(cut_off);
            state.interrupted.append(&mut state.requested);
            state.interrupted_queues.append(&mut state.running);
        }).await;

        // Restore downloads from database (resets Downloading → Paused for crash recovery)
        let downloads = download_manager.restore_downloads().await?;
        info!("Restored {} downloads from database", downloads.len());
        
        // Initialize queue manager
        let queues = storage.load_queues().await?;
        download_manager.budgets.set_global(settings.global_speed_limit).await;
        for queue in &queues {
            download_manager.budgets.set_queue(queue.id, queue.speed_limit).await;
        }
        let queue_manager = Arc::new(QueueManager::new(queues, event_tx.clone()).with_state(run_state));
        
        // Initialize scheduler
        let scheduler = Arc::new(QueueScheduler::new(queue_manager.clone()));
        let (advance_tx, advance_rx) = mpsc::unbounded_channel();
        
        let core = Self {
            download_manager,
            queue_manager,
            scheduler,
            storage: Arc::new(storage),
            settings: Arc::new(RwLock::new(settings)),
            event_tx,
            youtube,
            web_media,
            youtube_data_dir: data_dir.clone(),
            advance_tx,
            relocating: Default::default(),
            naming: Arc::default(),
        };
        
        // Start the queue auto-advance listener
        // This watches for download completions/failures and starts the next queued downloads
        core.start_queue_advance_listener(advance_rx);
        
        Ok(core)
    }

    /// Follow the queue schedules, and continue what was running when the
    /// application last closed or crashed, within the concurrency limits.
    ///
    /// For an application that stays open: a command that opens the same data
    /// directory for a moment must not start transfers.
    pub async fn start_automation(&self) {
        let core = self.clone();
        tokio::spawn(async move { core.remove_orphaned_stages().await });
        // First, because a schedule may have stopped a queue in the meantime.
        scheduler::check_schedules(&self.queue_manager, self, chrono::Local::now().naive_local()).await;
        self.queue_manager.resume_interrupted(self).await;
        self.scheduler.start(self.clone()).await;
    }

    /// Pause everything because the application exits. What was running is
    /// recorded, so that [`Self::start_automation`] continues it.
    pub async fn shutdown(&self) -> Result<(), DlmanError> {
        self.scheduler.stop().await;
        self.queue_manager.close(self).await
    }
    
    /// Subscribe to core events
    pub fn subscribe(&self) -> broadcast::Receiver<CoreEvent> {
        self.event_tx.subscribe()
    }
    
    /// Emit an event
    pub fn emit(&self, event: CoreEvent) {
        let _ = self.event_tx.send(event);
    }

    /// Called only while the updater holds exclusive transfer admission.
    pub async fn shutdown_for_update(&self) {
        self.scheduler.stop().await;
        self.web_media.shutdown().await;
        self.youtube.shutdown().await;
    }

    /// An installer error must leave the existing application usable.
    pub async fn recover_after_update_failure(&self, admission: tokio::sync::OwnedRwLockWriteGuard<()>) {
        self.youtube.restart_after_update_failure();
        self.web_media.restart_after_update_failure();
        drop(admission);
        self.scheduler.start(self.clone()).await;
        // A completion event may have been rejected while installation held admission.
        // Refill still-running queues so an installer failure cannot strand their work.
        self.advance_queues(Advance { queue: None, may_finish: true });
    }

    /// Have the queues use free transfer slots, in the background.
    pub(crate) fn advance_queues(&self, reason: Advance) {
        let _ = self.advance_tx.send(reason);
    }

    /// Wait until no worker of this download is left.
    pub(crate) async fn wait_until_idle(&self, id: Uuid) {
        let _ = tokio::time::timeout(Duration::from_secs(60), async {
            while self.download_manager.is_active(id).await {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await;
    }

    /// Advance the queues once a download's workers have given up its slot.
    fn advance_after(&self, id: Uuid, queue: Option<Uuid>, may_finish: bool) {
        let core = self.clone();
        tokio::spawn(async move {
            core.wait_until_idle(id).await;
            core.advance_queues(Advance { queue, may_finish });
        });
    }
    
    /// Start a background listener that auto-advances queues when downloads complete/fail/cancel
    fn start_queue_advance_listener(&self, mut requests: mpsc::UnboundedReceiver<Advance>) {
        let mut rx = self.event_tx.subscribe();
        let core = self.clone();
        
        // Starting downloads can take a while, so it must not hold up the events.
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(CoreEvent::DownloadStatusChanged { id, status, .. }) => {
                        // When a download completes, fails, or is cancelled, try to start next in queue
                        if matches!(status, DownloadStatus::Completed | DownloadStatus::Failed | DownloadStatus::Cancelled) {
                            // Look up the download's queue (it may be deleted by now)
                            let queue_id = core.get_download(id).await.ok().map(|download| download.queue_id);
                            info!("Download {} finished with status {:?}, checking queue {:?} for next downloads", 
                                  id, status, queue_id);
                            core.advance_after(id, queue_id, true);
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!("Queue advance listener lagged by {} messages", n);
                        // The end of any download may be among them.
                        core.advance_queues(Advance { queue: None, may_finish: true });
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        info!("Event channel closed, stopping queue advance listener");
                        break;
                    }
                    _ => {} // Ignore other events
                }
            }
        });

        let core = self.clone();
        tokio::spawn(async move {
            while let Some(first) = requests.recv().await {
                // Many downloads ending at once need a single pass.
                let mut reasons = vec![first];
                while let Ok(next) = requests.try_recv() {
                    reasons.push(next);
                }
                core.queue_manager.advance(&core, &reasons).await;
            }
        });
    }
    
    // ========================================================================
    // Download Operations
    // ========================================================================
    
    /// Get a unique filename in the destination directory
    /// If file exists or another download is using it, appends (1), (2), etc. until unique
    ///
    /// `exclude` is the download currently *being renamed*, so it is not treated
    /// as a collision with its own existing name.
    async fn get_unique_filename(
        destination: &PathBuf,
        filename: &str,
        db: &DownloadDatabase,
        exclude: Option<Uuid>,
    ) -> String {
        // Names already claimed by other downloads in this destination
        let existing_filenames = db.filenames_in(destination, exclude).await.unwrap_or_default();

        let full_path = destination.join(filename);
        if !full_path.exists() && !existing_filenames.contains(filename) {
            return filename.to_string();
        }

        // Split filename into stem and extension. Uses our own splitter rather
        // than `Path::extension`, which reads the `.1` of `app-v1.11.1` as an
        // extension and so produced names like `app-v1.11 (1).1`.
        let (stem, extension) = crate::filename::split_stem_ext(filename);

        // Try incrementing numbers until we find a unique name
        for i in 1..1000 {
            let new_filename = match extension {
                Some(ext) => format!("{} ({}).{}", stem, i, ext),
                None => format!("{} ({})", stem, i),
            };
            let new_path = destination.join(&new_filename);
            if !new_path.exists() && !existing_filenames.contains(&new_filename) {
                return new_filename;
            }
        }
        
        // Fallback: add UUID suffix
        let uuid_suffix = Uuid::new_v4().to_string().split('-').next().unwrap_or("").to_string();
        match extension {
            Some(ext) => format!("{}_{}.{}", stem, uuid_suffix, ext),
            None => format!("{}_{}", stem, uuid_suffix),
        }
    }

    /// Resolve a collision-free filename inside `destination`.
    ///
    /// Callers that override a download's name after it has been created (for
    /// example with a filename probed by the UI) should route it through here,
    /// otherwise two downloads can be pointed at the same file. Pass the
    /// download's own id as `exclude` so it does not collide with itself.
    pub async fn unique_filename(
        &self,
        destination: &PathBuf,
        filename: &str,
        exclude: Option<Uuid>,
    ) -> String {
        Self::get_unique_filename(destination, filename, self.download_manager.db(), exclude).await
    }

    /// Add a new download.
    ///
    /// When `auto_start` is true the download begins immediately.
    /// When false, it stays in `Queued` status until the user manually starts it.
    /// Streaming URLs (m3u8/mpd) are transparently redirected to the HLS/DASH pipeline.
    pub async fn add_download(
        &self,
        url: &str,
        destination: PathBuf,
        queue_id: Uuid,
        category_id: Option<Uuid>,
        cookies: Option<String>,
        auto_start: bool,
    ) -> Result<Download, DlmanError> {
        self.add_known_download(url, destination, queue_id, category_id, cookies, KnownFile::default(), auto_start).await
    }

    /// Like [`Self::add_download`], for a file whose name or size the caller
    /// knows already. With a usable name the server is not asked for one.
    #[allow(clippy::too_many_arguments)]
    pub async fn add_known_download(
        &self,
        url: &str,
        destination: PathBuf,
        queue_id: Uuid,
        category_id: Option<Uuid>,
        cookies: Option<String>,
        known: KnownFile,
        auto_start: bool,
    ) -> Result<Download, DlmanError> {
        if media::youtube::is_youtube_host(url) {
            return Err(DlmanError::InvalidOperation("Inspect this YouTube video and select a format first.".into()));
        }
        // Safety net: redirect streaming URLs to the HLS/DASH pipeline.
        if is_streaming_url(url) {
            info!("[add_download] Intercepted streaming URL → HLS pipeline");
            let context = cookies.map(|cookies| media::web::WebMediaContext {
                url: url.into(), referrer: known.source_page_url,
                user_agent: known.user_agent.filter(|value| refresh::valid_user_agent(value)),
                cookies: vec![], cookie_header: Some(cookies),
            });
            // The video's container decides about the extension.
            let name = known.filename.as_deref().map(|name| crate::filename::split_stem_ext(name).0.to_string());
            return self.add_web_stream_download(url, destination, queue_id, category_id, name, context, auto_start).await;
        }

        // Validate URL
        let parsed_url = url::Url::parse(url)
            .map_err(|_| DlmanError::InvalidUrl(url.to_string()))?;

        // A known name may come from a server or from typing, so clean it up.
        let known_name = known.filename.as_deref().and_then(crate::filename::sanitize_filename);
        let name_is_known = known_name.is_some();
        // Otherwise start from the URL's own path segment.
        let mut filename = known_name
            .or_else(|| crate::filename::filename_from_url(&parsed_url))
            .unwrap_or_else(|| crate::filename::DEFAULT_FILENAME.to_string());

        // A segment with no extension means the URL is not naming the file —
        // `codeload.github.com/owner/repo/zip/refs/heads/main` is `main`, while
        // the server's Content-Disposition says `repo-main.zip`. Ask before
        // committing to a name; the probe also covers Content-Type. A server
        // that does not answer soon must not hold up the download, though.
        if !name_is_known && crate::filename::split_stem_ext(&filename).1.is_none() {
            let probe = tokio::time::timeout(NAME_PATIENCE, self.download_manager.probe_url(&parsed_url)).await
                .unwrap_or_else(|_| Err(DlmanError::Unknown("the server did not answer in time".into())));
            match probe {
                // The probe does not send the cookies, so for a download that
                // needs them a page is most likely the login page.
                Ok(probed) if cookies.is_some()
                    && probed.content_type.as_deref().is_some_and(|kind| kind.starts_with("text/html")) => {}
                Ok(probed) if !probed.filename.trim().is_empty() => {
                    if probed.filename != filename {
                        info!(
                            "[add_download] Resolved filename '{}' → '{}' from response headers",
                            filename, probed.filename
                        );
                    }
                    filename = probed.filename;
                }
                Ok(_) => {}
                Err(e) => {
                    // Not fatal: an unreachable or auth-walled URL still gets the
                    // URL-derived name, exactly as before.
                    debug!(
                        "[add_download] Could not probe '{}' for a better filename ({}), keeping '{}'",
                        refresh::display_url(url), e, filename
                    );
                }
            }
        }

        let naming = self.naming.lock().await;
        let unique_filename =
            Self::get_unique_filename(&destination, &filename, self.download_manager.db(), None).await;

        let mut download = Download::new(url.to_string(), destination, queue_id);
        download.category_id = category_id;
        download.filename = unique_filename;
        download.size = known.size;
        download.final_url = known.final_url;
        download.source_page_url = known.source_page_url.filter(|url| refresh::http_url(url).is_ok());
        download.user_agent = known.user_agent.filter(|value| refresh::valid_user_agent(value));
        download.status = DownloadStatus::Queued;
        download.cookies = cookies;

        self.download_manager.db().upsert_download(&download).await?;
        drop(naming);
        self.emit(CoreEvent::DownloadAdded { download: download.clone() });

        if auto_start {
            let core = self.clone();
            let id = download.id;
            tokio::spawn(async move {
                if let Err(e) = core.resume_download(id).await {
                    tracing::warn!("Failed to auto-start download: {}", e);
                }
            });
        }

        Ok(download)
    }

    /// Convenience alias — adds a download without starting it.
    pub async fn add_download_queued(
        &self,
        url: &str,
        destination: PathBuf,
        queue_id: Uuid,
        category_id: Option<Uuid>,
        cookies: Option<String>,
    ) -> Result<Download, DlmanError> {
        self.add_download(url, destination, queue_id, category_id, cookies, false).await
    }
    
    /// Get a download by ID
    pub async fn get_download(&self, id: Uuid) -> Result<Download, DlmanError> {
        self.download_manager.db().load_download(id).await?
            .ok_or(DlmanError::NotFound(id))
    }
    
    /// Get all downloads
    pub async fn get_all_downloads(&self) -> Result<Vec<Download>, DlmanError> {
        self.download_manager.db().load_all_downloads().await
    }
    
    /// Pause a download (works for both regular and HLS/DASH downloads).
    /// Its slot goes to the next download that waits for one.
    pub async fn pause_download(&self, id: Uuid) -> Result<(), DlmanError> {
        let queue = self.get_download(id).await?.queue_id;
        self.queue_manager.forget(id).await;
        self.queue_manager.pause_one(self, id).await?;
        self.advance_after(id, Some(queue), false);
        Ok(())
    }

    /// Pause without giving the slot to another download: for a whole queue,
    /// for everything, or for an exit.
    pub(crate) async fn pause_transfer(&self, id: Uuid) -> Result<(), DlmanError> {
        let _stopping = self.queue_manager.mark_stopping(id);
        let download = self.get_download(id).await?;
        if is_media(&download) {
            return self.stop_youtube(id, DownloadStatus::Paused).await;
        }
        // Regular download — delegate to manager
        self.download_manager.pause(id).await?;
        Ok(())
    }
    
    /// Resume a download
    pub async fn resume_download(&self, id: Uuid) -> Result<(), DlmanError> {
        self.resume_download_with(id, None).await
    }

    /// Start these downloads as soon as the queue and global limits leave room;
    /// the others wait their turn. Returns those that cannot start.
    pub async fn start_within_limits(&self, ids: &[Uuid]) -> Vec<(Uuid, DlmanError)> {
        self.queue_manager.start_when_free(self, ids).await
    }

    /// Resume a download, optionally overriding the connection count for this
    /// run (clamped to the supported range).
    pub async fn resume_download_with(&self, id: Uuid, connections: Option<u32>) -> Result<(), DlmanError> {
        self.start_transfer(id, connections).await?;
        // It runs, so there is nothing left to wait for or to continue.
        self.queue_manager.forget(id).await;
        Ok(())
    }

    async fn start_transfer(&self, id: Uuid, connections: Option<u32>) -> Result<(), DlmanError> {
        let download = self.get_download(id).await?;
        if is_media(&download) {
            return self.start_youtube(id).await;
        }

        // Get queue for speed limit lookup
        let queue = self.queue_manager.get_queue(download.queue_id).await;
        let effective_speed_limit = download.speed_limit
            .or_else(|| queue.as_ref().and_then(|q| q.speed_limit));

        let settings = self.settings.read().await;
        let segment_count = connections
            .map(|count| count.clamp(1, dlman_types::MAX_CONNECTIONS_PER_DOWNLOAD))
            .unwrap_or_else(|| settings.connections_per_download());
        let max_retries = settings.max_retries;
        let retry_delay_secs = settings.retry_delay_seconds;
        drop(settings);

        debug!(
            "[resume] id={} speed={:?} segments={} retries={}",
            id, effective_speed_limit, segment_count, max_retries
        );
        
        // The manager looks up the credentials for the URL itself
        self.note_credential_use(&download.url);
        
        // Note: manager.resume() already emits DownloadStatusChanged event
        self.download_manager.resume(id, effective_speed_limit, segment_count, max_retries, retry_delay_secs, None).await?;
        
        Ok(())
    }
    
    /// Cancel a download (works for both regular and HLS/DASH downloads)
    pub async fn cancel_download(&self, id: Uuid) -> Result<(), DlmanError> {
        let download = self.get_download(id).await?;
        self.queue_manager.forget(id).await;
        if is_media(&download) {
            // A queue that is just starting it would overlook this.
            let _held = self.queue_manager.hold_starts().await;
            return self.stop_youtube(id, DownloadStatus::Cancelled).await;
        }
        // Regular download — delegate to manager
        self.download_manager.cancel(id).await?;
        Ok(())
    }
    
    /// Retry a failed download
    /// This continues from existing progress when possible, rather than starting over
    pub async fn retry_download(&self, id: Uuid) -> Result<(), DlmanError> {
        use DownloadStatus::{Cancelled, Downloading, Failed, Queued};
        // The workers of a transfer that has just ended may still be stopping.
        let _ = tokio::time::timeout(Duration::from_secs(15), async {
            while self.download_manager.is_active(id).await
                && self.get_download(id).await.is_ok_and(|d| matches!(d.status, Failed | Cancelled))
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await;
        let operation = self.download_manager.edit_guard(id).await?;
        let mut download = self.get_download(id).await?;
        self.queue_manager.forget(id).await;
        if matches!(download.status, Downloading | Queued) && self.download_manager.is_active(id).await {
            // It runs already. Resetting its record would lose its progress.
            return Ok(());
        }
        if is_media(&download) {
            drop(operation);
            return self.start_youtube(id).await;
        }

        // Check if we can resume from existing segments
        let has_usable_segments = !download.segments.is_empty() 
            && download.segments.iter().any(|s| s.downloaded > 0);
        
        if has_usable_segments {
            // Continue from existing progress - just reset status and error
            info!("Retrying download {} with existing segments ({})", id, download.segments.len());
            download.status = DownloadStatus::Queued;
            download.error = None;
            download.retry_count += 1;
            // Keep segments and downloaded bytes intact!
        } else {
            // No usable segments, start fresh
            info!("Retrying download {} from scratch (no existing progress)", id);
            download.status = DownloadStatus::Queued;
            download.downloaded = 0;
            download.error = None;
            download.retry_count += 1;
            download.segments.clear();
        }
        
        // Save to DB
        self.download_manager.db().upsert_download(&download).await?;
        
        // Emit update event
        self.emit(CoreEvent::DownloadUpdated {
            download: download.clone(),
        });
        
        // Immediately start the download instead of relying on queue logic
        let settings = self.settings.read().await;
        let effective_limit = download.speed_limit;
        let segment_count = settings.connections_per_download();
        let max_retries = settings.max_retries;
        let retry_delay = settings.retry_delay_seconds;
        drop(settings);
        
        // Start immediately
        drop(operation);
        self.note_credential_use(&download.url);
        self.download_manager.start(
            download,
            effective_limit,
            segment_count,
            max_retries,
            retry_delay,
            None,
        ).await?;
        
        Ok(())
    }
    
    /// Delete a download
    pub async fn delete_download(&self, id: Uuid, delete_file: bool) -> Result<(), DlmanError> {
        let download = self.get_download(id).await?;
        // The file is neither here nor there while it is being moved.
        let _relocating = self.relocating.claim(id)?;
        self.queue_manager.forget(id).await;
        if is_media(&download) {
            // Nor may a queue start it before its record is gone.
            let _held = self.queue_manager.hold_starts().await;
            self.stop_youtube(id, DownloadStatus::Cancelled).await?;
            let download = self.get_download(id).await?;
            self.download_manager.db().delete_download(id).await?;
            // Nothing can continue the partial transfer any more.
            self.remove_media_files(&download).await;
            if delete_file && download.status == DownloadStatus::Completed {
                let path = download.destination.join(&download.filename);
                if path.is_file() { tokio::fs::remove_file(path).await?; }
            }
            self.emit(CoreEvent::DownloadRemoved { id });
            return Ok(());
        }
        self.download_manager.delete(id, delete_file).await
    }
    
    /// Update download speed limit
    /// `speed_limit` - None means use queue limit, Some(0) is treated as unlimited, Some(x) is x bytes/sec
    pub async fn update_download_speed_limit(
        &self,
        id: Uuid,
        speed_limit: Option<u64>,
    ) -> Result<(), DlmanError> {
        // Get download to find its queue
        let download = self.get_download(id).await?;
        if is_media(&download) {
            self.download_manager.db().update_download_speed_limit(id, speed_limit).await?;
            self.emit(CoreEvent::DownloadUpdated { download: self.get_download(id).await? });
            self.refresh_media_limits(Some(id)).await;
            return Ok(());
        }
        
        // Calculate effective limit for active downloads:
        // - If speed_limit is Some(value), use that value
        // - If speed_limit is None, use queue's speed limit (or unlimited if queue has none)
        let effective_limit = if speed_limit.is_some() {
            speed_limit
        } else {
            self.queue_manager.get_queue(download.queue_id).await
                .and_then(|q| q.speed_limit)
        };
        
        // The manager stores the raw speed_limit but uses effective_limit for active downloads
        self.download_manager.update_speed_limit_with_effective(id, speed_limit, effective_limit).await
    }
    
    /// Update download status (internal)
    pub async fn update_download_status(
        &self,
        id: Uuid,
        status: DownloadStatus,
        error: Option<String>,
    ) -> Result<(), DlmanError> {
        self.download_manager.db().update_download_status(id, status, error.clone()).await?;
        self.emit(CoreEvent::DownloadStatusChanged { id, status, error });
        Ok(())
    }
    
    // ========================================================================
    // Queue Operations
    // ========================================================================
    
    /// Get all queues
    pub async fn get_queues(&self) -> Vec<Queue> {
        self.queue_manager.get_all_queues().await
    }
    
    /// Create a new queue
    pub async fn create_queue(&self, name: &str, options: QueueOptions) -> Result<Queue, DlmanError> {
        let queue = self.queue_manager.create_queue(name, options).await?;
        if queue.schedule.is_some() {
            self.follow_schedule_from_now(queue.id).await;
        }
        self.storage.save_queue(&queue).await?;
        self.download_manager.budgets.set_queue(queue.id, queue.speed_limit).await;
        Ok(queue)
    }
    
    /// Update a queue
    pub async fn update_queue(&self, id: Uuid, options: QueueOptions) -> Result<Queue, DlmanError> {
        let previous = self.queue_manager.get_queue(id).await;
        let queue = self.queue_manager.update_queue(id, options).await?;
        if previous.as_ref().map_or(true, |previous| previous.schedule != queue.schedule) {
            self.follow_schedule_from_now(id).await;
        }
        self.download_manager.budgets.set_queue(id, queue.speed_limit).await;
        self.storage.save_queue(&queue).await?;
        self.refresh_media_limits(None).await;
        
        // Update speed limits for all active downloads in this queue that use queue limit
        let downloads = self.download_manager.db().get_downloads_by_queue(id).await?;
        for download in &downloads {
            // Only update if download has no override (uses queue limit)
            if download.speed_limit.is_none() && self.download_manager.is_active(download.id).await {
                // Update the effective limit for this active download
                let effective_limit = queue.speed_limit;
                self.download_manager.update_speed_limit_with_effective(
                    download.id, 
                    None,  // Keep the download's stored value as None
                    effective_limit,
                ).await?;
            }
        }
        
        // Try to fill any newly available slots
        // (e.g., user increased max_concurrent from 2 to 4)
        self.advance_queues(Advance { queue: Some(id), may_finish: false });
        
        Ok(queue)
    }
    
    /// A new or changed schedule applies to the starts and stops after the
    /// change, and to one in the minute in which it is made.
    async fn follow_schedule_from_now(&self, queue: Uuid) {
        let since = chrono::Local::now().naive_local() - chrono::Duration::minutes(1);
        self.queue_manager.state.update(|state| state.schedules.insert(queue, since)).await;
    }

    /// The queue's stored post-action, once every one of its downloads has
    /// finished (completed, failed or cancelled). `None` while work remains.
    ///
    /// The action is read from saved configuration so a caller can only trigger
    /// what the user configured, and only when the queue is really done.
    pub async fn finished_queue_action(&self, id: Uuid) -> Result<Option<dlman_types::PostAction>, DlmanError> {
        let queue = self.queue_manager.get_queue(id).await.ok_or(DlmanError::NotFound(id))?;
        let downloads = self.download_manager.db().get_downloads_by_queue(id).await?;
        // Cancelled downloads do not come back, but a queue with nothing else
        // in it did not finish any work.
        let is_done = |d: &Download| matches!(d.status, DownloadStatus::Completed | DownloadStatus::Failed);
        let finished = downloads.iter().any(is_done)
            && downloads.iter().all(|d| is_done(d) || d.status == DownloadStatus::Cancelled);
        Ok(finished.then_some(queue.post_action))
    }

    /// Compare a completed download with a published checksum (MD5, SHA-1,
    /// SHA-256 or SHA-512, chosen by the digest's length).
    pub async fn verify_download_checksum(&self, id: Uuid, expected: String) -> Result<checksum::ChecksumResult, DlmanError> {
        let download = self.get_download(id).await?;
        if download.status != DownloadStatus::Completed {
            return Err(DlmanError::InvalidOperation("Only completed downloads can be verified.".into()));
        }
        let path = download.destination.join(&download.filename);
        tokio::task::spawn_blocking(move || checksum::verify_file(&path, &expected))
            .await
            .map_err(std::io::Error::other)?
    }

    /// Whether the media tools are ready, or what downloading them costs.
    pub async fn media_tools_status(&self) -> dlman_types::MediaToolsStatus {
        self.youtube.tools_status().await
    }

    /// Download the pinned media tools through the configured proxy.
    pub async fn install_media_tools(
        &self,
        progress: &(dyn Fn(media::youtube::InstallProgress) + Send + Sync),
    ) -> Result<(), DlmanError> {
        let client = self.download_manager.http_client();
        self.youtube.install_tools(&client, progress).await
    }

    pub fn cancel_media_tools_install(&self) {
        self.youtube.cancel_tools_install();
    }

    pub async fn remove_media_tools(&self) -> Result<(), DlmanError> {
        self.youtube.remove_tools().await
    }

    /// Delete a queue
    pub async fn delete_queue(&self, id: Uuid) -> Result<(), DlmanError> {
        // Don't allow deleting default queue
        if id == Uuid::nil() {
            return Err(DlmanError::InvalidOperation(
                "Cannot delete default queue".to_string(),
            ));
        }
        
        // Move downloads to default queue, unless one of them cannot be moved
        // now: then nothing changes, rather than leaving a half-empty queue.
        let downloads = self.download_manager.db().get_downloads_by_queue(id).await?;
        for download in &downloads {
            drop(self.download_manager.edit_guard(download.id).await?);
        }
        for download in &downloads {
            self.move_to_queue(download.id, Uuid::nil(), false).await?;
        }
        
        // Delete queue
        self.queue_manager.delete_queue(id).await?;
        self.download_manager.budgets.set_queue(id, None).await;
        self.storage.delete_queue(id).await?;
        self.advance_queues(Advance { queue: Some(Uuid::nil()), may_finish: false });
        
        Ok(())
    }

    /// Give one download, and its running transfer, to another queue.
    async fn move_to_queue(&self, id: Uuid, queue_id: Uuid, clear_speed: bool) -> Result<(), DlmanError> {
        let operation = self.download_manager.edit_guard(id).await?;
        self.download_manager.db().update_download_queue(id, queue_id, clear_speed).await?;
        drop(operation);

        let download = self.get_download(id).await?;
        let limit = self.effective_speed_limit(&download).await;
        self.emit(CoreEvent::DownloadUpdated { download: download.clone() });
        if is_media(&download) {
            self.refresh_media_limits(Some(id)).await;
        } else if self.download_manager.is_active(id).await {
            self.download_manager.update_speed_limit_with_effective(id, download.speed_limit, limit).await?;
        }
        Ok(())
    }

    /// The download's own speed limit or else its queue's.
    async fn effective_speed_limit(&self, download: &Download) -> Option<u64> {
        match download.speed_limit {
            Some(limit) => Some(limit),
            None => self.queue_manager.get_queue(download.queue_id).await.and_then(|queue| queue.speed_limit),
        }
    }
    
    /// Start a queue
    pub async fn start_queue(&self, id: Uuid) -> Result<(), DlmanError> {
        self.queue_manager.start_queue(self.clone(), id).await
    }
    
    /// Stop a queue
    pub async fn stop_queue(&self, id: Uuid) -> Result<(), DlmanError> {
        self.queue_manager.stop_queue_and_downloads(self, id).await
    }

    /// Whether a queue is running, which includes one that waits for a slot.
    pub async fn is_queue_running(&self, id: Uuid) -> bool {
        self.queue_manager.is_running(id).await
    }
    
    /// Get time until next scheduled start for a queue (in seconds)
    pub fn get_time_until_next_start(&self, queue: &Queue) -> Option<u64> {
        time_until_next_start(queue).map(|d| d.as_secs())
    }
    
    // ========================================================================
    // Bulk Operations
    // ========================================================================
    
    /// Probe multiple URLs
    pub async fn probe_links(&self, urls: Vec<String>) -> Vec<LinkInfo> {
        let mut results = Vec::new();
        
        for url in urls {
            let info = match url::Url::parse(&url) {
                Ok(parsed) => self.download_manager.probe_url(&parsed).await.unwrap_or_else(|e| LinkInfo {
                    url: url.clone(),
                    final_url: None,
                    filename: "unknown".to_string(),
                    size: None,
                    content_type: None,
                    resumable: false,
                    requires_auth: false,
                    error: Some(e.to_string()),
                }),
                Err(_) => LinkInfo {
                    url: url.clone(),
                    final_url: None,
                    filename: "unknown".to_string(),
                    size: None,
                    content_type: None,
                    resumable: false,
                    requires_auth: false,
                    error: Some("Invalid URL".to_string()),
                },
            };
            results.push(info);
        }
        
        results
    }
    
    /// Move downloads to a different queue. Each one that moved is announced
    /// with a `DownloadUpdated` event; one that cannot be moved does not keep
    /// the others back, and is reported once those are done.
    pub async fn move_downloads(&self, ids: Vec<Uuid>, queue_id: Uuid) -> Result<(), DlmanError> {
        // Verify queue exists
        if self.queue_manager.get_queue(queue_id).await.is_none() {
            return Err(DlmanError::NotFound(queue_id));
        }
        
        let mut result = Ok(());
        for id in ids {
            // Clear the download's speed limit override so it uses the new queue's limit
            if let Err(error) = self.move_to_queue(id, queue_id, true).await {
                tracing::warn!("Failed to move download {}: {}", id, error);
                result = Err(error);
            }
        }
        
        // The new queue may be running and have room for them.
        self.advance_queues(Advance { queue: Some(queue_id), may_finish: false });
        result
    }
    
    /// Pause all downloads
    pub async fn pause_all_downloads(&self) -> Result<(), DlmanError> {
        self.queue_manager.forget_requests().await;
        let downloads = self.get_all_downloads().await?;
        self.queue_manager.pause_together(self, downloads).await
    }
    
    // ========================================================================
    // Credentials
    // ========================================================================
    
    /// Get all saved site credentials
    pub async fn get_all_credentials(&self) -> Result<Vec<SiteCredential>, DlmanError> {
        self.download_manager.db().load_all_credentials().await
    }
    
    /// Get a single credential by ID
    pub async fn get_credential(&self, id: Uuid) -> Result<SiteCredential, DlmanError> {
        self.download_manager.db().load_credential(id).await?
            .ok_or(DlmanError::NotFound(id))
    }
    
    /// Add or update a credential
    pub async fn upsert_credential(&self, credential: SiteCredential) -> Result<SiteCredential, DlmanError> {
        self.download_manager.db().upsert_credential(&credential).await?;
        Ok(credential)
    }
    
    /// Delete a credential
    pub async fn delete_credential(&self, id: Uuid) -> Result<(), DlmanError> {
        self.download_manager.db().delete_credential(id).await
    }
    
    /// Record, in the background, the use of the saved credentials for a URL
    fn note_credential_use(&self, url: &str) {
        let db = self.download_manager.db().clone();
        let url = url.to_string();
        tokio::spawn(async move {
            match db.find_credentials_for_url(&url).await {
                Ok(creds) => {
                    if let Some(cred) = creds.iter().find(|cred| cred.enabled) {
                        let _ = db.touch_credential(cred.id).await;
                    }
                }
                Err(e) => tracing::warn!("Failed to look up credentials for URL: {}", e),
            }
        });
    }
    
    // ========================================================================
    // Settings
    // ========================================================================
    
    /// Get settings
    pub async fn get_settings(&self) -> Settings {
        self.settings.read().await.clone()
    }
    
    /// Update settings (saves to SQLite)
    pub async fn update_settings(&self, settings: Settings) -> Result<(), DlmanError> {
        debug!("Updating settings: default_segments={}", settings.default_segments);
        // Reject a proxy that cannot be used before saving anything.
        self.download_manager.update_proxy(Some(&settings.proxy))?;
        // Save to SQLite database (single source of truth)
        self.download_manager.db().save_settings(&settings).await?;
        // Propagate the temp-storage policy so subsequent downloads honor it.
        self.download_manager.set_temp_storage(settings.temp_storage.clone()).await;
        // Running downloads pick up a new global limit from their next chunk.
        self.download_manager.budgets.set_global(settings.global_speed_limit).await;
        // Update in-memory cache
        let limit = settings.max_concurrent_downloads;
        let global_limit = settings.global_speed_limit;
        let previous = std::mem::replace(&mut *self.settings.write().await, settings);
        if previous.global_speed_limit != global_limit {
            // Videos follow it by continuing in a new process, which takes a while.
            let core = self.clone();
            tokio::spawn(async move { core.refresh_media_limits(None).await });
        }
        // A higher limit has room for waiting downloads.
        if previous.max_concurrent_downloads != limit {
            self.advance_queues(Advance { queue: None, may_finish: false });
        }
        Ok(())
    }
    
    // ========================================================================
    // HLS / DASH Streaming Download
    // ========================================================================

    /// Download an HLS stream by fetching all segments and concatenating them.
    ///
    /// When `auto_start` is true, downloading begins immediately.
    /// When false, the record is created in `Queued` status and no segment work starts.
    pub async fn download_hls_stream(
        &self,
        master_url: &str,
        variant_index: Option<usize>,
        filename: Option<String>,
        page_title: Option<String>,
        cookies: Option<String>,
        referrer: Option<String>,
        auto_start: bool,
    ) -> Result<Download, DlmanError> {
        // Legacy callers did not carry a destination or queue. Preserve their defaults.
        // Both protocols now use the verified media tools, including DASH audio merging.
        let _ = (variant_index, page_title);
        let settings = self.get_settings().await;
        // Without browser data there is nothing to remember, and a download that
        // depends on nothing can continue after a restart.
        let context = (referrer.is_some() || cookies.is_some()).then(|| media::web::WebMediaContext {
            url: master_url.into(), referrer, user_agent: None,
            cookies: vec![], cookie_header: cookies,
        });
        self.add_web_stream_download(master_url, settings.default_download_path,
            Uuid::nil(), None, filename, context, auto_start).await
    }

    // ========================================================================
    // Export/Import
    // ========================================================================
    
    /// Export all data. Browser cookies and the proxy login are left out unless
    /// `include_secrets` is set, because exports get shared and synchronized.
    pub async fn export_data(&self, include_secrets: bool) -> Result<String, DlmanError> {
        let mut downloads = self.get_all_downloads().await?;
        let queues = self.get_queues().await;
        let mut settings = self.get_settings().await;
        if !include_secrets {
            downloads = downloads.into_iter().map(Download::without_secrets).collect();
            settings = settings.without_secrets();
        }
        
        let data = serde_json::json!({
            "version": 2,
            "downloads": downloads,
            "queues": queues,
            "settings": settings,
        });
        
        serde_json::to_string_pretty(&data)
            .map_err(|e| DlmanError::Serialization(e.to_string()))
    }
    
    /// Import data
    pub async fn import_data(&self, json: &str) -> Result<(), DlmanError> {
        let data: serde_json::Value =
            serde_json::from_str(json)
                .map_err(|e| DlmanError::Serialization(e.to_string()))?;
        
        // Import downloads
        if let Some(downloads) = data.get("downloads").and_then(|d| d.as_array()) {
            for download_value in downloads {
                if let Ok(mut download) = serde_json::from_value::<Download>(download_value.clone()) {
                    // An export without secrets does not remove the ones in use here.
                    if download.cookies.is_none() {
                        if let Ok(existing) = self.get_download(download.id).await {
                            if existing.url == download.url { download.cookies = existing.cookies; }
                        }
                    }
                    self.download_manager.db().upsert_download(&download).await?;
                }
            }
        }
        
        // Import queues
        if let Some(queues) = data.get("queues").and_then(|q| q.as_array()) {
            for queue_value in queues {
                if let Ok(queue) = serde_json::from_value::<Queue>(queue_value.clone()) {
                    self.storage.save_queue(&queue).await?;
                }
            }
        }
        
        // Import settings
        if let Some(settings_value) = data.get("settings") {
            if let Ok(mut settings) = serde_json::from_value::<Settings>(settings_value.clone()) {
                if settings.proxy.password.is_none() {
                    settings.proxy.restore_secrets(&self.get_settings().await.proxy);
                }
                self.update_settings(settings).await?;
            }
        }
        
        Ok(())
    }
}

/// Whether the media tools transfer this download, not the segmented engine.
fn is_media(download: &Download) -> bool {
    download.youtube.is_some()
        || download.web_media.is_some()
        || media::youtube::is_youtube_host(&download.url)
        // Added before video jobs existed; it gets one when it starts.
        || is_streaming_url(&download.url)
}

// Re-export for backwards compatibility
pub use engine::DownloadManager;
pub use engine::DownloadDatabase;

impl std::fmt::Debug for DlmanCore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DlmanCore")
            .field("download_manager", &"DownloadManager")
            .field("queue_manager", &"QueueManager")
            .finish()
    }
}
