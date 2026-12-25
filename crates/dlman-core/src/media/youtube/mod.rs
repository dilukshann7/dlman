//! Public, individual YouTube downloads using pinned bundled executables.
mod install;
mod metadata;
mod plan;
mod process;
mod tools;
mod transfer;
mod verification;

use crate::{DlmanCore, DlmanError};
use dlman_types::*;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, Semaphore};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub use metadata::parse_preview;
pub use metadata::parse_web_preview;
use tools::MediaTools;
pub use install::InstallProgress;

pub(super) fn media_error(message: &str) -> DlmanError {
    DlmanError::InvalidOperation(message.to_owned())
}

pub fn is_youtube_host(value: &str) -> bool {
    url::Url::parse(value)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .is_some_and(|host| {
            matches!(
                host.as_str(),
                "youtube.com" | "www.youtube.com" | "m.youtube.com" | "youtu.be" | "www.youtu.be"
            )
        })
}

pub fn canonical_url(value: &str) -> Result<String, DlmanError> {
    let url = url::Url::parse(value).map_err(|_| media_error("Invalid YouTube URL."))?;
    if value.len() > 8192
        || !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || !is_youtube_host(value)
    {
        return Err(media_error(
            "Only public YouTube video and Shorts links are supported.",
        ));
    }
    let video = if matches!(url.host_str(), Some("youtu.be" | "www.youtu.be")) {
        Some(url.path().trim_start_matches('/').to_owned())
    } else if url.path() == "/watch" {
        url.query_pairs().find(|(key, _)| key == "v").map(|(_, v)| v.into_owned())
    } else {
        url.path().strip_prefix("/shorts/").map(|id| id.trim_end_matches('/').to_owned())
    }.filter(|id| id.len() == 11 && id.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-')))
        .ok_or_else(|| media_error("Only individual YouTube videos and Shorts are supported; playlists and live links are unsupported."))?;
    Ok(format!("https://www.youtube.com/watch?v={video}"))
}

struct InspectionEntry {
    url: String,
    session_id: Option<Uuid>,
    created: Instant,
    result: YoutubeInspection,
}

pub(crate) struct YoutubeTask {
    cancel: CancellationToken,
    join: tokio::task::JoinHandle<Result<(), DlmanError>>,
    limit: AppliedLimit,
}

/// The total speed limit the running media tool was started with, 0 for none.
/// Empty while no tool downloads, when a new limit needs no restart.
#[derive(Clone, Default)]
pub(crate) struct AppliedLimit(Arc<std::sync::Mutex<Option<u64>>>);

impl AppliedLimit {
    fn get(&self) -> Option<u64> {
        *self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn set(&self, limit: u64) {
        *self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(limit);
    }

    fn clear(&self) {
        *self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }
}

pub struct YoutubeService {
    pub(crate) admission: crate::TransferAdmission,
    root: RwLock<Option<PathBuf>>,
    /// Where tools downloaded on first use are installed.
    downloads: RwLock<Option<PathBuf>>,
    install: Mutex<()>,
    install_cancel: std::sync::Mutex<Option<CancellationToken>>,
    verification: Mutex<verification::VerificationStore>,
    inspections: Mutex<HashMap<Uuid, InspectionEntry>>,
    slots: Semaphore,
    /// Extractions for downloads, which must not wait for those of open dialogs.
    job_slots: Semaphore,
    /// Shared by everything that runs the media tools, and taken alone to remove them.
    in_use: tokio::sync::RwLock<()>,
    inspection_tasks: Mutex<HashMap<Uuid, tokio::task::JoinHandle<()>>>,
    pub(crate) tasks: Mutex<HashMap<Uuid, YoutubeTask>>,
    pub(crate) controls: Mutex<()>,
    shutdown: RwLock<CancellationToken>,
}

impl Default for YoutubeService {
    fn default() -> Self {
        Self {
            admission: crate::TransferAdmission::default(),
            root: RwLock::new(None),
            downloads: RwLock::new(None),
            install: Mutex::new(()),
            install_cancel: std::sync::Mutex::new(None),
            verification: Mutex::new(verification::VerificationStore::default()),
            inspections: Mutex::new(HashMap::new()),
            slots: Semaphore::new(2),
            job_slots: Semaphore::new(4),
            in_use: tokio::sync::RwLock::new(()),
            inspection_tasks: Mutex::new(HashMap::new()),
            tasks: Mutex::new(HashMap::new()),
            controls: Mutex::new(()),
            shutdown: RwLock::new(CancellationToken::new()),
        }
    }
}

impl YoutubeService {
    pub fn with_admission(admission: crate::TransferAdmission) -> Self {
        Self { admission, ..Self::default() }
    }

    fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.read().expect("Media shutdown lock poisoned").clone()
    }

    pub fn restart_after_update_failure(&self) {
        *self.shutdown.write().expect("Media shutdown lock poisoned") = CancellationToken::new();
    }
    pub async fn begin_verification(&self, url: &str) -> Result<YoutubeVerification, DlmanError> {
        self.verification.lock().await.begin(url)
    }

    pub async fn verification_ready(&self, id: Uuid) -> Result<bool, DlmanError> {
        self.verification.lock().await.ready(id)
    }

    pub async fn cancel_verification(&self, id: Uuid) {
        self.verification.lock().await.cancel(id);
    }

    pub async fn complete_verification(
        &self,
        request: YoutubeVerificationSubmission,
    ) -> Result<(), DlmanError> {
        self.verification
            .lock()
            .await
            .complete(request.token, &request.url, request.cookies)
    }

    async fn browser_session(
        &self,
        url: &str,
        required: bool,
    ) -> Result<Option<Arc<verification::BrowserSession>>, DlmanError> {
        let session = self.verification.lock().await.session(&canonical_url(url)?);
        if required && session.is_none() {
            return Err(media_error("YouTube browser verification expired or the app restarted. Verify this video again in Add Download, then Retry the existing download."));
        }
        Ok(session)
    }

    /// Called once by the desktop host with Tauri's resolved resource directory.
    pub fn configure(&self, root: PathBuf) {
        *self.root.write().expect("media tools lock") = Some(root);
    }

    /// Where tools downloaded on first use are kept (inside the app's data).
    pub fn configure_downloads(&self, base: PathBuf) {
        *self.downloads.write().expect("media tools lock") = Some(base);
    }

    fn tools(&self) -> Result<MediaTools, DlmanError> {
        let bundled = self.root.read().map_err(|_| media_error("Media tools unavailable."))?.clone();
        if let Some(tools) = bundled.and_then(|root| MediaTools::load(&root).ok()) {
            return Ok(tools);
        }
        let catalog = install::catalog().ok_or_else(|| media_error("Video and audio downloads are unavailable on this platform."))?;
        let base = self.download_base().map_err(|_| tools::not_installed())?;
        MediaTools::load_installed(&catalog.install_dir(&base), &catalog)
    }

    fn download_base(&self) -> Result<PathBuf, DlmanError> {
        self.downloads
            .read()
            .map_err(|_| media_error("Media tools unavailable."))?
            .clone()
            .ok_or_else(|| media_error("Media tools unavailable."))
    }

    /// Whether the tools are ready, and what a download would cost.
    pub async fn tools_status(self: &Arc<Self>) -> MediaToolsStatus {
        let service = self.clone();
        let (ready, bundled) = tokio::task::spawn_blocking(move || {
            let bundled = service.root.read().ok().and_then(|root| root.clone())
                .is_some_and(|root| MediaTools::load(&root).is_ok());
            (bundled || service.tools().is_ok(), bundled)
        })
        .await
        .unwrap_or((false, false));
        let catalog = install::catalog();
        MediaToolsStatus {
            supported: catalog.is_some() || bundled,
            ready,
            bundled,
            installing: self.install.try_lock().is_err(),
            download_size: catalog.map_or(0, |catalog| catalog.download_size()),
        }
    }

    /// Download and install the pinned tools. Only one install runs at a time.
    pub async fn install_tools(
        &self,
        client: &reqwest::Client,
        progress: &(dyn Fn(InstallProgress) + Send + Sync),
    ) -> Result<(), DlmanError> {
        let _admission = self.admission.enter()?;
        let _installing = self.install.try_lock().map_err(|_| media_error("The media tools are already downloading."))?;
        let catalog = install::catalog().ok_or_else(|| media_error("Video and audio downloads are unavailable on this platform."))?;
        let base = self.download_base()?;
        let cancel = self.shutdown_token().child_token();
        *self.install_cancel.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(cancel.clone());
        let result = install::install(&catalog, client, &base, progress, &cancel).await;
        *self.install_cancel.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        result?;
        // Confirm the new install loads exactly as media jobs will load it.
        let dir = catalog.install_dir(&base);
        tokio::task::spawn_blocking(move || MediaTools::load_installed(&dir, &catalog).map(|_| ()))
            .await
            .map_err(std::io::Error::other)?
    }

    pub fn cancel_tools_install(&self) {
        if let Some(cancel) = self.install_cancel.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).as_ref() {
            cancel.cancel();
        }
    }

    /// Delete downloaded tools. Refused while media work could be using them.
    pub async fn remove_tools(&self) -> Result<(), DlmanError> {
        let _installing = self.install.try_lock().map_err(|_| media_error("The media tools are downloading."))?;
        let _unused = self.in_use.try_write()
            .map_err(|_| media_error("Stop video and audio downloads before removing the media tools."))?;
        let base = self.download_base()?;
        match tokio::fs::remove_dir_all(&base).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        tools::forget_verified();
        Ok(())
    }

    /// Reuse the verified executables and process limits without YouTube session handling.
    pub(crate) async fn extract_web_metadata(
        &self,
        context: &crate::media::web::WebMediaContext,
        proxy: &ProxySettings,
        cancel: CancellationToken,
    ) -> Result<serde_json::Value, DlmanError> {
        let _in_use = self.in_use.read().await;
        Ok(self.tools()?.metadata_context(context, proxy, cancel).await?)
    }

    pub async fn inspect(
        self: &Arc<Self>,
        value: &str,
        proxy: ProxySettings,
    ) -> Result<YoutubeInspection, DlmanError> {
        let url = canonical_url(value)?;
        let session = self.verification.lock().await.session(&url);
        let session_id = session.as_ref().map(|session| session.id);
        let mut records = self.inspections.lock().await;
        records.retain(|_, entry| {
            entry.created.elapsed()
                < Duration::from_secs(if entry.result.status == "pending" {
                    180
                } else {
                    120
                })
        });
        if let Some(record) = records.values().find(|entry| {
            entry.url == url && entry.session_id == session_id && entry.result.status != "failed"
        }) {
            return Ok(record.result.clone());
        }
        if records.len() >= 64 {
            return Err(media_error(
                "Too many video inspections. Try again shortly.",
            ));
        }
        // Acquire before spawning: waiting HTTP requests must not create an unbounded queue.
        let work = self.admission.enter()?;
        let permit = self.clone().slots_available()?;
        let id = Uuid::new_v4();
        let result = YoutubeInspection {
            id,
            status: "pending".into(),
            preview: None,
            error: None,
        };
        records.insert(
            id,
            InspectionEntry {
                url: url.clone(),
                session_id,
                created: Instant::now(),
                result: result.clone(),
            },
        );
        let service = self.clone();
        let task = tokio::spawn(async move {
            let _work = work;
            let _permit = permit;
            let _in_use = service.in_use.read().await;
            let inspected = async {
                let tools = service.tools()?;
                let value = tools
                    .metadata(
                        &url,
                        &proxy,
                        service.shutdown_token().child_token(),
                        session.as_deref(),
                    )
                    .await?;
                parse_preview(&url, &value)
            }
            .await;
            if let Some(entry) = service.inspections.lock().await.get_mut(&id) {
                entry.created = Instant::now();
                match inspected {
                    Ok(preview) => {
                        entry.result.status = "ready".into();
                        entry.result.preview = Some(preview);
                    }
                    Err(error) => {
                        entry.result.status = "failed".into();
                        entry.result.error = Some(error.to_string());
                    }
                }
            }
        });
        self.inspection_tasks
            .lock()
            .await
            .retain(|_, task| !task.is_finished());
        self.inspection_tasks.lock().await.insert(id, task);
        Ok(result)
    }

    fn slots_available(self: &Arc<Self>) -> Result<InspectionPermit, DlmanError> {
        // The permit owns the service; this keeps the semaphore alive for the task.
        if self
            .slots
            .try_acquire()
            .map(|permit| permit.forget())
            .is_err()
        {
            return Err(media_error(
                "Two video inspections are already running. Try again shortly.",
            ));
        }
        Ok(InspectionPermit(self.clone()))
    }

    pub async fn inspection(&self, id: Uuid) -> Result<YoutubeInspection, DlmanError> {
        self.inspections
            .lock()
            .await
            .get(&id)
            .filter(|entry| {
                entry.created.elapsed()
                    < Duration::from_secs(if entry.result.status == "pending" {
                        180
                    } else {
                        120
                    })
            })
            .map(|entry| entry.result.clone())
            .ok_or_else(|| media_error("Video preview expired. Inspect the video again."))
    }

    pub async fn validate_preview(
        &self,
        id: Uuid,
        value: &str,
        selection: &YoutubeSelection,
    ) -> Result<YoutubePreview, DlmanError> {
        let preview = self
            .inspection(id)
            .await?
            .preview
            .ok_or_else(|| media_error("Video inspection is not ready."))?;
        if preview.url != canonical_url(value)? || !selection.matches(&preview) {
            return Err(media_error(
                "The selected video format is unavailable. Refresh the quality list.",
            ));
        }
        Ok(preview)
    }

    pub async fn shutdown(&self) {
        self.shutdown_token().cancel();
        let inspections: Vec<_> = self
            .inspection_tasks
            .lock()
            .await
            .drain()
            .map(|(_, task)| task)
            .collect();
        for task in inspections {
            let _ = task.await;
        }
        let tasks: Vec<_> = self
            .tasks
            .lock()
            .await
            .drain()
            .map(|(_, task)| task)
            .collect();
        for task in &tasks {
            task.cancel.cancel();
        }
        for task in tasks {
            let _ = task.join.await;
        }
        self.verification.lock().await.clear();
    }
}

struct InspectionPermit(Arc<YoutubeService>);
impl Drop for InspectionPermit {
    fn drop(&mut self) {
        self.0.slots.add_permits(1);
    }
}

impl DlmanCore {
    pub async fn add_youtube_download(
        &self,
        url: &str,
        inspection_id: Uuid,
        selection: YoutubeSelection,
        destination: PathBuf,
        queue_id: Uuid,
        category_id: Option<Uuid>,
        filename: Option<String>,
        auto_start: bool,
    ) -> Result<Download, DlmanError> {
        let preview = self
            .youtube
            .validate_preview(inspection_id, url, &selection)
            .await?;
        let requires_browser_session = self
            .youtube
            .inspections
            .lock()
            .await
            .get(&inspection_id)
            .is_some_and(|entry| entry.session_id.is_some());
        if !destination.is_absolute() {
            return Err(media_error("Choose an absolute destination folder."));
        }
        if self.queue_manager.get_queue(queue_id).await.is_none() {
            return Err(media_error("The selected queue no longer exists."));
        }
        let mut download = Download::new(preview.url, destination, queue_id);
        let chosen =
            filename.unwrap_or_else(|| format!("{}.{}", preview.title, selection.container));
        let chosen = safe_filename(&chosen, &selection.container)?;
        download.filename = self
            .unique_filename(&download.destination, &chosen, None)
            .await;
        download.category_id = category_id;
        download.size = preview
            .variants
            .iter()
            .find(|v| v.id == selection.format_id && v.output_mode == selection.output_mode)
            .and_then(|v| v.size);
        download.status = DownloadStatus::Queued;
        let settings = self.get_settings().await;
        let stage = crate::engine::resolve_segment_cache_dir(
            &settings.temp_storage,
            &download.destination,
            &self.youtube_data_dir,
            // The tracks and the file merged from them exist at the same time.
            download.size.map(|size| size.saturating_mul(2)),
        )
        .join(format!("youtube-{}", download.id));
        download.youtube = Some(
            serde_json::to_value(YoutubeJob {
                selection,
                stage_dir: stage,
                requires_browser_session,
            })
            .map_err(|_| media_error("Cannot persist YouTube selection."))?,
        );
        self.download_manager
            .db()
            .upsert_download(&download)
            .await?;
        self.emit(CoreEvent::DownloadAdded {
            download: download.clone(),
        });
        if auto_start {
            self.start_youtube(download.id).await?;
        }
        Ok(download)
    }

    pub(crate) async fn start_youtube(&self, id: Uuid) -> Result<(), DlmanError> {
        let transfer = self.download_manager.admission.enter()?;
        let _control = self.youtube.controls.lock().await;
        self.launch_media(id, transfer).await
    }

    /// Requires the `controls` lock.
    async fn launch_media(
        &self,
        id: Uuid,
        transfer: tokio::sync::OwnedRwLockReadGuard<()>,
    ) -> Result<(), DlmanError> {
        let mut tasks = self.youtube.tasks.lock().await;
        if tasks.get(&id).is_some_and(|task| !task.join.is_finished()) {
            return Ok(());
        }
        tasks.remove(&id);
        let mut download = self.get_download(id).await?;
        if download.status == DownloadStatus::Completed {
            return Err(media_error("This download is already complete."));
        }
        let checked = (|| -> Result<Option<YoutubeJob>, DlmanError> {
            let web = download.web_media.is_some();
            if !web && download.youtube.is_none() && crate::is_streaming_url(&download.url) {
                // Added before these jobs existed; the transfer gives it one.
                crate::media::web::canonical_url(&download.url)?;
                return Ok(None);
            }
            let job: YoutubeJob = if let Some(value) = download.web_media.clone() {
                let job: WebMediaJob = serde_json::from_value(value)
                    .map_err(|_| media_error("Invalid stored video selection. Add the video again."))?;
                if job.selection.output_mode != YoutubeOutput::Video {
                    return Err(media_error("Invalid webpage video output mode."));
                }
                YoutubeJob { selection: job.selection, stage_dir: job.stage_dir, requires_browser_session: false }
            } else {
                serde_json::from_value(download.youtube.clone().ok_or_else(|| {
                    media_error("Missing YouTube selection. Add the video again.")
                })?)
                .map_err(|_| {
                    media_error("Invalid stored YouTube selection. Add the video again.")
                })?
            };
            if web { crate::media::web::canonical_url(&download.url)?; }
            else { canonical_url(&download.url)?; }
            if owned_stage(&download).is_none() {
                return Err(media_error("Invalid YouTube staging location."));
            }
            validate_stored_filename(&download.filename, &job.selection.container)?;
            Ok(Some(job))
        })();
        let job = match checked {
            Ok(job) => job,
            Err(error) => {
                let message = error.to_string();
                self.download_manager
                    .db()
                    .update_download_status(id, DownloadStatus::Failed, Some(message.clone()))
                    .await?;
                self.emit(CoreEvent::DownloadStatusChanged {
                    id,
                    status: DownloadStatus::Failed,
                    error: Some(message),
                });
                return Err(error);
            }
        };
        // Claim before any slow extraction so queue advancement sees an occupied slot.
        download.status = DownloadStatus::Downloading;
        download.error = None;
        self.download_manager
            .db()
            .upsert_download(&download)
            .await?;
        self.emit(CoreEvent::DownloadStatusChanged {
            id,
            status: DownloadStatus::Downloading,
            error: None,
        });
        let core = self.clone();
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let limit = AppliedLimit::default();
        let applied = limit.clone();
        let join = tokio::spawn(async move {
            let _transfer = transfer;
            let _in_use = core.youtube.in_use.read().await;
            let result = transfer::run(&core, id, job, &applied, &token).await;
            if result.is_ok() {
                core.web_media.release(id).await;
            }
            if !token.is_cancelled() {
                if let Err(error) = result {
                    let message = error.to_string();
                    let _ = core
                        .download_manager
                        .db()
                        .update_download_status(id, DownloadStatus::Failed, Some(message.clone()))
                        .await;
                    core.emit(CoreEvent::DownloadStatusChanged {
                        id,
                        status: DownloadStatus::Failed,
                        error: Some(message),
                    });
                }
            } else if let Err(error) = result {
                if !matches!(error, DlmanError::Cancelled) {
                    return Err(error);
                }
            }
            Ok(())
        });
        tasks.insert(id, YoutubeTask { cancel, join, limit });
        Ok(())
    }

    /// Requires the `controls` lock.
    async fn end_media_task(&self, id: Uuid) -> Result<(), DlmanError> {
        let task = self.youtube.tasks.lock().await.remove(&id);
        let Some(task) = task else {
            return Ok(());
        };
        task.cancel.cancel();
        task.join.await.map_err(|_| {
            media_error("YouTube transfer did not stop cleanly; staging was retained.")
        })?
    }

    /// The download's own limit if it has one, else the stricter of the queue and
    /// global limits. 0 means unlimited.
    async fn media_limit(&self, id: Uuid) -> Result<u64, DlmanError> {
        let download = self.get_download(id).await?;
        if let Some(limit) = download.speed_limit {
            return Ok(limit);
        }
        let queue = self.queue_manager.get_queue(download.queue_id).await;
        let global = self.get_settings().await.global_speed_limit;
        Ok([queue.and_then(|queue| queue.speed_limit), global]
            .into_iter()
            .flatten()
            .filter(|limit| *limit > 0)
            .min()
            .unwrap_or(0))
    }

    /// Apply changed speed limits to running videos. The media tool cannot change
    /// its limit, so those it affects continue in a new process; the others are not
    /// interrupted. Call this after the new limits are stored.
    pub(crate) async fn refresh_media_limits(&self, only: Option<Uuid>) {
        let running: Vec<Uuid> = self
            .youtube
            .tasks
            .lock()
            .await
            .iter()
            .filter(|(_, task)| !task.join.is_finished() && task.limit.get().is_some())
            .map(|(id, _)| *id)
            .filter(|id| only.is_none_or(|only| only == *id))
            .collect();
        for id in running {
            if let Err(error) = self.refresh_media_limit(id).await {
                tracing::warn!(%id, %error, "Could not apply the new speed limit to a running video");
            }
        }
    }

    async fn refresh_media_limit(&self, id: Uuid) -> Result<(), DlmanError> {
        let transfer = self.download_manager.admission.enter()?;
        let _control = self.youtube.controls.lock().await;
        let applied = self
            .youtube
            .tasks
            .lock()
            .await
            .get(&id)
            .filter(|task| !task.join.is_finished())
            .and_then(|task| task.limit.get());
        let Some(applied) = applied else {
            return Ok(());
        };
        if applied == self.media_limit(id).await? {
            return Ok(());
        }
        let download = self.get_download(id).await?;
        // A download whose browser session is gone can finish but not start again.
        if let Some(web) = &download.web_media {
            let key = web["source_key"].as_str();
            self.web_media.context_for_download(&download, key).await?;
        } else if let Some(job) = &download.youtube {
            let required = job["requires_browser_session"].as_bool() == Some(true);
            self.youtube.browser_session(&download.url, required).await?;
        }
        if let Err(error) = self.end_media_task(id).await {
            self.set_media_status(id, DownloadStatus::Paused).await?;
            return Err(error);
        }
        if self.get_download(id).await?.status != DownloadStatus::Downloading {
            return Ok(());
        }
        self.launch_media(id, transfer).await
    }

    async fn set_media_status(&self, id: Uuid, status: DownloadStatus) -> Result<(), DlmanError> {
        self.download_manager
            .db()
            .update_download_status(id, status, None)
            .await?;
        self.emit(CoreEvent::DownloadStatusChanged {
            id,
            status,
            error: None,
        });
        Ok(())
    }

    /// Delete what an unfinished video left on disk. Call this after its row is
    /// deleted: a file that cannot be deleted must not bring the row back.
    pub(crate) async fn remove_media_files(&self, download: &Download) {
        self.web_media.release(download.id).await;
        if let Some(stage) = owned_stage(download) {
            remove_owned_dir(&stage).await;
            if let Some(folder) = stage.parent() {
                crate::engine::scratch::remove_if_unused(folder);
            }
        }
        let copy = download
            .destination
            .join(format!(".dlman-{}.publishing", download.id));
        if tokio::fs::symlink_metadata(&copy).await.is_ok_and(|info| info.is_file()) {
            if let Err(error) = tokio::fs::remove_file(&copy).await {
                tracing::warn!(%error, "Could not delete an unfinished video copy");
            }
        }
        self.remove_old_segments(download).await;
    }

    /// The former stream downloader kept its segments next to the output, or in the
    /// default folder when it continued a download.
    pub(crate) async fn remove_old_segments(&self, download: &Download) {
        let default = self.get_settings().await.default_download_path;
        for folder in [&download.destination, &default] {
            remove_owned_dir(&folder.join(format!(".dlman_hls_{}", download.id))).await;
        }
    }

    /// Earlier versions did not delete the partial files of deleted videos.
    pub(crate) async fn remove_orphaned_stages(&self) {
        let Ok(mut entries) = tokio::fs::read_dir(self.youtube_data_dir.join("temp")).await else {
            return;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name();
            let id = name.to_str().and_then(|name| {
                let id = name.strip_prefix("youtube-").or_else(|| name.strip_prefix("web-media-"))?;
                Uuid::parse_str(id).ok()
            });
            // The row exists before the folder does, so a new download is never missed.
            let Some(id) = id else { continue };
            if matches!(self.download_manager.db().load_download(id).await, Ok(None)) {
                remove_owned_dir(&entry.path()).await;
            }
        }
    }

    pub(crate) async fn stop_youtube(
        &self,
        id: Uuid,
        status: DownloadStatus,
    ) -> Result<(), DlmanError> {
        let _control = self.youtube.controls.lock().await;
        let stopped = self.end_media_task(id).await;
        // A completion that won the race must not be changed into a pause/cancel.
        if self.get_download(id).await?.status == DownloadStatus::Completed {
            return Ok(());
        }
        // The task is gone either way. Without this the row would stay `Downloading`
        // with nothing that could finish or stop it.
        self.set_media_status(id, status).await?;
        stopped
    }
}

/// The stage of a stored job, if it has the location this app would give it.
fn owned_stage(download: &Download) -> Option<PathBuf> {
    let (prefix, job) = if let Some(job) = &download.web_media {
        ("web-media", job)
    } else {
        ("youtube", download.youtube.as_ref()?)
    };
    let stage = PathBuf::from(job["stage_dir"].as_str()?);
    let name = format!("{prefix}-{}", download.id);
    (stage.is_absolute() && stage.file_name()?.to_str()? == name).then_some(stage)
}

async fn remove_owned_dir(path: &std::path::Path) {
    let Ok(info) = tokio::fs::symlink_metadata(path).await else {
        return;
    };
    if !info.is_dir() || info.file_type().is_symlink() {
        return;
    }
    if let Err(error) = tokio::fs::remove_dir_all(path).await {
        tracing::warn!(%error, "Could not delete the partial files of a video");
    }
}

pub(crate) fn safe_filename(value: &str, extension: &str) -> Result<String, DlmanError> {
    if !["mp4", "webm", "mkv", "mp3"].contains(&extension) {
        return Err(media_error("Invalid output container."));
    }
    let clean: String = value
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| if "/\\:*?\"<>|".contains(c) { '_' } else { c })
        .take(160)
        .collect();
    let mut clean = clean.trim_matches([' ', '.']).to_owned();
    if clean.is_empty() {
        clean = "YouTube video".into();
    }
    if !clean.to_lowercase().ends_with(&format!(".{extension}")) {
        clean.push_str(&format!(".{extension}"));
    }
    if matches!(
        clean
            .split('.')
            .next()
            .unwrap_or("")
            .to_uppercase()
            .as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    ) {
        clean.insert(0, '_');
    }
    Ok(clean)
}

/// Apply the selected container when a legacy download intake supplies a manifest filename.
pub fn safe_web_filename(value: &str, extension: &str) -> Result<String, DlmanError> {
    if !["mp4", "webm", "mkv"].contains(&extension) {
        return Err(media_error("Invalid webpage video output container."));
    }
    let value = std::path::Path::new(value).file_stem().and_then(|v| v.to_str()).unwrap_or(value);
    safe_filename(value, extension)
}

#[cfg(test)]
mod tests;

fn validate_stored_filename(value: &str, extension: &str) -> Result<(), DlmanError> {
    // Collision suffixes are generated after title truncation. Validate without
    // truncating again so a second download of a long title stays resumable.
    if value.is_empty()
        || value.len() > 1024
        || value
            .chars()
            .any(|c| c.is_control() || "/\\:*?\"<>|".contains(c))
        || value.trim_matches([' ', '.']) != value
        || !["mp4", "webm", "mkv", "mp3"].contains(&extension)
        || !value.to_lowercase().ends_with(&format!(".{extension}"))
    {
        return Err(media_error("Invalid stored YouTube output filename."));
    }
    Ok(())
}
