//! Queue Manager - manages download queues and scheduling
//!
//! Handles queue lifecycle, max concurrent downloads, and queue-based speed limits.

use crate::error::DlmanError;
use crate::storage::RunStateStore;
use crate::DlmanCore;
use dlman_types::{CoreEvent, Download, DownloadStatus, Queue, QueueOptions};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, Mutex, RwLock};
use tracing::info;
use uuid::Uuid;

/// How long to wait for workers that were told to stop to save their progress.
const STOP_PATIENCE: Duration = Duration::from_secs(20);

/// A reason to look for transfer slots that waiting downloads can use.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Advance {
    /// Where the slot was freed; `None` when it could be any queue.
    pub queue: Option<Uuid>,
    /// Whether a queue without anything left to do is now finished. A queue
    /// whose last item was paused stays running instead.
    pub may_finish: bool,
}

/// See [`QueueManager::mark_stopping`].
pub(crate) struct Stopping {
    queues: Arc<QueueManager>,
    id: Uuid,
}

impl Drop for Stopping {
    fn drop(&mut self) {
        self.queues.stopping().remove(&self.id);
    }
}

/// Queue manager for organizing and scheduling downloads
pub struct QueueManager {
    /// All queues
    queues: Arc<RwLock<HashMap<Uuid, Queue>>>,
    /// Currently running queues
    running: Arc<RwLock<HashSet<Uuid>>>,
    /// Event broadcaster
    event_tx: broadcast::Sender<CoreEvent>,
    /// Serializes queue advancement so concurrent advances cannot overfill the
    /// global download limit.
    advancing: Arc<Mutex<()>>,
    /// Serializes starting and stopping a queue, so that a start right after a
    /// stop finds every download that the stop paused.
    control: Mutex<()>,
    /// Downloads told to stop whose workers are still saving their progress.
    stopping: std::sync::Mutex<HashSet<Uuid>>,
    /// Set while the application exits: nothing may start any more.
    closing: AtomicBool,
    /// What to continue on the next start, and starts waiting for a free slot.
    pub(crate) state: RunStateStore,
}

impl QueueManager {
    /// Create a new queue manager
    pub fn new(queues: Vec<Queue>, event_tx: broadcast::Sender<CoreEvent>) -> Self {
        let mut queue_map = HashMap::new();
        for queue in queues {
            queue_map.insert(queue.id, queue);
        }
        
        // Ensure default queue exists
        if !queue_map.contains_key(&Uuid::nil()) {
            queue_map.insert(Uuid::nil(), Queue::default_queue());
        }
        
        Self {
            queues: Arc::new(RwLock::new(queue_map)),
            running: Arc::new(RwLock::new(HashSet::new())),
            event_tx,
            advancing: Arc::default(),
            control: Mutex::default(),
            stopping: std::sync::Mutex::default(),
            closing: AtomicBool::new(false),
            state: RunStateStore::default(),
        }
    }

    /// Remember what is running in `state`.
    pub(crate) fn with_state(mut self, state: RunStateStore) -> Self {
        self.state = state;
        self
    }
    
    /// Get all queues
    pub async fn get_all_queues(&self) -> Vec<Queue> {
        self.queues.read().await.values().cloned().collect()
    }
    
    /// Get a queue by ID
    pub async fn get_queue(&self, id: Uuid) -> Option<Queue> {
        self.queues.read().await.get(&id).cloned()
    }
    
    /// Create a new queue
    pub async fn create_queue(&self, name: &str, options: QueueOptions) -> Result<Queue, DlmanError> {
        let mut queue = Queue::new(name.to_string());
        
        // Apply options
        if let Some(color) = options.color {
            queue.color = color;
        }
        if let Some(icon) = options.icon {
            queue.icon = icon;
        }
        if let Some(max_concurrent) = options.max_concurrent {
            queue.max_concurrent = max_concurrent;
        }
        if let Some(speed_limit) = options.speed_limit {
            // 0 means unlimited, stored as no limit.
            queue.speed_limit = speed_limit.filter(|limit| *limit > 0);
        }
        if let Some(schedule) = options.schedule {
            queue.schedule = schedule;
        }
        if let Some(post_action) = options.post_action {
            queue.post_action = post_action;
        }
        
        self.queues.write().await.insert(queue.id, queue.clone());
        
        Ok(queue)
    }
    
    /// Update a queue
    pub async fn update_queue(&self, id: Uuid, options: QueueOptions) -> Result<Queue, DlmanError> {
        tracing::info!("update_queue: id={}, options={:?}", id, options);
        
        let mut queues = self.queues.write().await;
        let queue = queues.get_mut(&id).ok_or(DlmanError::NotFound(id))?;
        
        // Apply options
        if let Some(name) = options.name {
            queue.name = name;
        }
        if let Some(color) = options.color {
            queue.color = color;
        }
        if let Some(icon) = options.icon {
            queue.icon = icon;
        }
        if let Some(max_concurrent) = options.max_concurrent {
            queue.max_concurrent = max_concurrent;
        }
        if let Some(speed_limit) = options.speed_limit {
            // 0 means unlimited, stored as no limit.
            queue.speed_limit = speed_limit.filter(|limit| *limit > 0);
        }
        // Note: segment_count is now managed at app settings level, not per-queue
        if let Some(schedule) = options.schedule {
            queue.schedule = schedule;
        }
        if let Some(post_action) = options.post_action {
            queue.post_action = post_action;
        }
        
        let updated = queue.clone();
        Ok(updated)
    }
    
    /// Delete a queue
    pub async fn delete_queue(&self, id: Uuid) -> Result<(), DlmanError> {
        if id == Uuid::nil() {
            return Err(DlmanError::InvalidOperation(
                "Cannot delete default queue".to_string(),
            ));
        }
        
        self.queues.write().await.remove(&id);
        self.set_running(id, false).await;
        self.state.update(|state| {
            state.interrupted_queues.remove(&id);
            state.schedules.remove(&id);
        }).await;
        
        Ok(())
    }
    
    /// Start a queue
    pub async fn start_queue(
        &self,
        core: crate::DlmanCore,
        queue_id: Uuid,
    ) -> Result<(), DlmanError> {
        // Verify queue exists
        let _admission = core.download_manager.admission.enter()?;
        let _control = self.control.lock().await;
        let queue = self.get_queue(queue_id).await
            .ok_or(DlmanError::NotFound(queue_id))?;
        
        // Workers that are still stopping record their pause last.
        let downloads = core.download_manager.db().get_downloads_by_queue(queue_id).await?;
        self.wait_until_stopped(&downloads.iter().map(|d| d.id).collect::<Vec<_>>(), STOP_PATIENCE).await;
        
        // Until its work has rejoined, a download that ends just now must not
        // make the queue look finished.
        let held = self.hold_starts().await;
        
        // Mark as running
        self.set_running(queue_id, true).await;
        
        // Emit event
        let _ = self.event_tx.send(CoreEvent::QueueStarted { id: queue_id });
        
        info!("Started queue: {} (max_concurrent: {})", queue.name, queue.max_concurrent);
        
        // Paused and failed downloads rejoin the queue. The queue then starts
        // its oldest work within the queue and global limits, exactly as it
        // advances later, so every rejoined download eventually runs.
        let mut requeued = 0;
        for download in downloads {
            // One that waits for a replacement address keeps its state.
            if self.queue_again(&core, download.id).await.is_ok_and(|changed| changed) {
                requeued += 1;
            }
        }
        info!("Queue '{}': {} paused or failed downloads rejoined", queue.name, requeued);
        drop(held);
        self.try_start_next_downloads(core, queue_id).await
    }

    /// Record that a paused or failed download waits for a slot again.
    /// Returns whether its status changed.
    async fn queue_again(&self, core: &DlmanCore, id: Uuid) -> Result<bool, DlmanError> {
        let _operation = core.download_manager.edit_guard(id).await?;
        let download = core.get_download(id).await?;
        if !matches!(download.status, DownloadStatus::Paused | DownloadStatus::Failed | DownloadStatus::Pending) {
            return Ok(false);
        }
        core.update_download_status(id, DownloadStatus::Queued, None).await?;
        Ok(true)
    }

    /// Stop a queue and pause its downloads.
    pub(crate) async fn stop_queue_and_downloads(&self, core: &DlmanCore, queue_id: Uuid) -> Result<(), DlmanError> {
        let _control = self.control.lock().await;
        // Stopped first, so that nothing starts in place of a paused download.
        self.stop_queue(queue_id).await?;
        drop(self.hold_starts().await);
        let downloads = core.download_manager.db().get_downloads_by_queue(queue_id).await?;
        // Nor may the next launch continue what an earlier one left behind.
        self.state.update(|state| {
            state.interrupted_queues.remove(&queue_id);
            for download in &downloads {
                state.requested.remove(&download.id);
                state.interrupted.remove(&download.id);
            }
        }).await;
        self.pause_together(core, downloads).await
    }

    /// Keep the queues from starting downloads until the returned guard is
    /// dropped. A pass that is starting some right now ends first, so that what
    /// it starts is not overlooked, unless a slow server holds it up.
    pub(crate) async fn hold_starts(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        tokio::time::timeout(Duration::from_secs(5), self.advancing.lock()).await.ok()
    }

    /// Pause one download, also if its queue is about to start it.
    pub(crate) async fn pause_one(&self, core: &DlmanCore, id: Uuid) -> Result<(), DlmanError> {
        let held = self.hold_starts().await;
        let download = core.get_download(id).await?;
        if self.is_busy(core, &download).await {
            // Its workers can take a while to stop, and are not started again.
            drop(held);
        }
        core.pause_transfer(id).await
    }

    /// Pause those of `downloads` that run. All are told before waiting for any.
    pub(crate) async fn pause_together(&self, core: &DlmanCore, downloads: Vec<Download>) -> Result<(), DlmanError> {
        let mut running = Vec::new();
        for download in downloads {
            if self.is_busy(core, &download).await {
                running.push(download.id);
            }
        }
        let paused = futures::future::join_all(running.iter().map(|id| core.pause_transfer(*id))).await;
        let mut result = Ok(());
        for (id, outcome) in running.iter().zip(paused) {
            if let Err(error) = outcome {
                tracing::warn!("Failed to pause download {}: {}", id, error);
                result = Err(error);
            }
        }
        result
    }

    /// Start `ids` as soon as their queue's and the global limit leave room.
    /// They run although their queue is not started, and before the work it
    /// has waiting. Returns the ids that cannot start, with the reason.
    pub(crate) async fn start_when_free(&self, core: &DlmanCore, ids: &[Uuid]) -> Vec<(Uuid, DlmanError)> {
        self.wait_until_stopped(ids, STOP_PATIENCE).await;
        let mut failed = Vec::new();
        let mut accepted = Vec::new();
        for &id in ids {
            match self.request(core, id).await {
                Ok(Some(queue)) => accepted.push((id, queue)),
                Ok(None) => {}
                Err(error) => failed.push((id, error)),
            }
        }
        self.state.update(|state| {
            for (id, _) in &accepted {
                state.interrupted.remove(id);
                state.requested.insert(*id);
            }
        }).await;
        for queue in accepted.into_iter().map(|(_, queue)| queue).collect::<HashSet<_>>() {
            core.advance_queues(Advance { queue: Some(queue), may_finish: false });
        }
        failed
    }

    /// Queue one download for [`Self::start_when_free`]. Returns its queue, or
    /// `None` if it is running already.
    async fn request(&self, core: &DlmanCore, id: Uuid) -> Result<Option<Uuid>, DlmanError> {
        let download = core.get_download(id).await?;
        if matches!(download.status, DownloadStatus::Completed | DownloadStatus::Cancelled | DownloadStatus::Deleted) {
            return Err(DlmanError::InvalidOperation("This download cannot be started.".into()));
        }
        if self.is_busy(core, &download).await {
            return Ok(None);
        }
        let mut queue = download.queue_id;
        if self.get_queue(queue).await.is_none() {
            // Its queue was deleted: only an existing one can ever start it.
            queue = Uuid::nil();
            core.download_manager.db().update_download_queue(id, queue, false).await?;
        }
        self.queue_again(core, id).await?;
        Ok(Some(queue))
    }

    /// Continue what an exit or a crash cut off, within the usual limits.
    /// Downloads that the user paused stay paused.
    pub(crate) async fn resume_interrupted(&self, core: &DlmanCore) {
        let _control = self.control.lock().await;
        let state = self.state.read().await;
        let mut requested = Vec::new();
        for id in state.interrupted {
            let Ok(download) = core.get_download(id).await else { continue };
            // Paused by the restart, or still waiting for its first slot.
            if !matches!(download.status, DownloadStatus::Paused | DownloadStatus::Queued) || needs_browser(&download) {
                continue;
            }
            if state.interrupted_queues.contains(&download.queue_id) {
                if let Err(error) = self.queue_again(core, id).await {
                    tracing::warn!("Could not continue download {}: {}", id, error);
                }
            } else {
                requested.push(id);
            }
        }
        for queue in state.interrupted_queues {
            // Its schedule has started it already.
            if self.is_running(queue).await {
                continue;
            }
            // A queue without anything left would end at once, and run its
            // post-action (such as a shutdown) right after the start.
            if self.get_queue(queue).await.is_some() && self.has_status(core, queue, &[DownloadStatus::Queued]).await {
                self.set_running(queue, true).await;
                let _ = self.event_tx.send(CoreEvent::QueueStarted { id: queue });
                core.advance_queues(Advance { queue: Some(queue), may_finish: true });
            }
        }
        for (id, error) in self.start_when_free(core, &requested).await {
            tracing::warn!("Could not continue download {}: {}", id, error);
        }
        self.state.update(|state| {
            state.interrupted.clear();
            state.interrupted_queues.clear();
        }).await;
    }

    /// Whether starting the queue would run anything.
    pub(crate) async fn has_startable_work(&self, core: &DlmanCore, queue_id: Uuid) -> bool {
        use DownloadStatus::{Failed, Paused, Pending, Queued};
        self.has_status(core, queue_id, &[Queued, Paused, Failed, Pending]).await
    }

    /// Whether the queue is running and has a transfer. It also counts as
    /// running after the user paused its last one.
    pub(crate) async fn is_transferring(&self, core: &DlmanCore, queue_id: Uuid) -> bool {
        if !self.is_running(queue_id).await {
            return false;
        }
        for download in core.download_manager.db().get_downloads_by_queue(queue_id).await.unwrap_or_default() {
            if self.is_busy(core, &download).await {
                return true;
            }
        }
        false
    }

    async fn has_status(&self, core: &DlmanCore, queue_id: Uuid, wanted: &[DownloadStatus]) -> bool {
        core.download_manager.db().get_downloads_by_queue(queue_id).await
            .is_ok_and(|downloads| downloads.iter().any(|d| wanted.contains(&d.status)))
    }

    /// Do not continue `queue_id`: its schedule stopped it in the meantime.
    pub(crate) async fn forget_interrupted_queue(&self, core: &DlmanCore, queue_id: Uuid) -> Result<(), DlmanError> {
        let _control = self.control.lock().await;
        if !self.state.read().await.interrupted_queues.contains(&queue_id) {
            return Ok(());
        }
        let downloads = core.download_manager.db().get_downloads_by_queue(queue_id).await?;
        self.state.update(|state| {
            state.interrupted_queues.remove(&queue_id);
            for download in &downloads {
                state.interrupted.remove(&download.id);
            }
        }).await;
        Ok(())
    }

    /// The user decided what happens to this download: neither a waiting start
    /// nor the next launch may override it.
    pub(crate) async fn forget(&self, id: Uuid) {
        if self.closing.load(Ordering::Acquire) {
            return;
        }
        self.state.update(|state| {
            state.requested.remove(&id);
            state.interrupted.remove(&id);
        }).await;
    }

    /// Drop the waiting starts, for a pause of everything.
    pub(crate) async fn forget_requests(&self) {
        self.state.update(|state| state.requested.clear()).await;
    }

    /// Stop everything for an application exit, remembering what was running.
    pub(crate) async fn close(&self, core: &DlmanCore) -> Result<(), DlmanError> {
        self.closing.store(true, Ordering::Release);
        drop(self.hold_starts().await);
        let mut active = Vec::new();
        for download in core.get_all_downloads().await? {
            // One that the user just paused is not to be continued.
            if self.is_busy(core, &download).await && !self.is_stopping(download.id) {
                active.push(download);
            }
        }
        self.state.update(|state| state.interrupted.extend(active.iter().map(|d| d.id))).await;
        self.pause_together(core, active).await
    }

    /// Whether a transfer occupies a slot, including one that has just been
    /// started and has not recorded its status yet.
    async fn is_busy(&self, core: &DlmanCore, download: &Download) -> bool {
        match download.status {
            DownloadStatus::Downloading => true,
            DownloadStatus::Completed | DownloadStatus::Cancelled | DownloadStatus::Deleted => false,
            _ => core.download_manager.is_active(download.id).await,
        }
    }

    fn stopping(&self) -> std::sync::MutexGuard<'_, HashSet<Uuid>> {
        self.stopping.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn is_stopping(&self, id: Uuid) -> bool {
        self.stopping().contains(&id)
    }

    /// Record that a download's workers are being stopped, until the returned
    /// value is dropped.
    pub(crate) fn mark_stopping(self: &Arc<Self>, id: Uuid) -> Stopping {
        self.stopping().insert(id);
        Stopping { queues: self.clone(), id }
    }

    /// Wait until none of `ids` has workers left that were told to stop.
    pub(crate) async fn wait_until_stopped(&self, ids: &[Uuid], patience: Duration) {
        let _ = tokio::time::timeout(patience, async {
            while ids.iter().any(|id| self.is_stopping(*id)) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await;
    }

    async fn set_running(&self, queue_id: Uuid, running: bool) {
        if running {
            self.running.write().await.insert(queue_id);
        } else {
            self.running.write().await.remove(&queue_id);
        }
        // An exit stops the queues, but the next start continues them.
        if !self.closing.load(Ordering::Acquire) {
            self.state.update(|state| if running {
                state.running.insert(queue_id)
            } else {
                state.running.remove(&queue_id)
            }).await;
        }
    }
    
    /// Stop a queue
    pub async fn stop_queue(&self, queue_id: Uuid) -> Result<(), DlmanError> {
        self.set_running(queue_id, false).await;
        
        // Emit event
        let _ = self.event_tx.send(CoreEvent::QueueCompleted { id: queue_id });
        
        Ok(())
    }
    
    /// Check if a queue is running
    pub async fn is_running(&self, queue_id: Uuid) -> bool {
        self.running.read().await.contains(&queue_id)
    }
    
    /// Try to start the next download(s) in a queue.
    /// This fills up to `max_concurrent` slots with queued downloads.
    /// Called when:
    /// - A download completes, fails, or is cancelled
    /// - Queue's max_concurrent is updated
    /// - Queue is started
    pub async fn try_start_next_downloads(
        &self,
        core: crate::DlmanCore,
        queue_id: Uuid,
    ) -> Result<(), DlmanError> {
        self.fill(&core, queue_id, true).await
    }

    /// Use free slots, first where they were freed and then in every other
    /// queue, because the slot may be the global one that those wait for.
    pub(crate) async fn advance(&self, core: &DlmanCore, reasons: &[Advance]) {
        let everywhere = reasons.iter().any(|reason| reason.queue.is_none() && reason.may_finish);
        let mut order: Vec<(Uuid, bool)> = Vec::new();
        for reason in reasons {
            let Some(queue) = reason.queue else { continue };
            match order.iter_mut().find(|(id, _)| *id == queue) {
                Some((_, may_finish)) => *may_finish |= reason.may_finish,
                None => order.push((queue, reason.may_finish)),
            }
        }
        let mut others = self.get_all_queues().await;
        others.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        for queue in others {
            if order.iter().all(|(id, _)| *id != queue.id) {
                order.push((queue.id, false));
            }
        }
        for (queue, may_finish) in order {
            if let Err(error) = self.fill(core, queue, may_finish || everywhere).await {
                tracing::warn!("Failed to auto-advance queue {}: {}", queue, error);
            }
        }
    }

    async fn fill(&self, core: &DlmanCore, queue_id: Uuid, may_finish: bool) -> Result<(), DlmanError> {
        let _admission = core.download_manager.admission.enter()?;
        // Check if queue is running or has downloads the user asked to start
        if self.closing.load(Ordering::Acquire)
            || (!self.is_running(queue_id).await && self.state.read().await.requested.is_empty())
        {
            return Ok(());
        }
        let _advancing = self.advancing.lock().await;
        
        // Get queue
        let queue = self.get_queue(queue_id).await
            .ok_or(DlmanError::NotFound(queue_id))?;
        let running = self.is_running(queue_id).await;
        let requested = self.state.read().await.requested;
        
        // Count currently downloading in this queue, and collect what may
        // start: requested downloads first, then by creation time (FIFO)
        let downloads = core.download_manager.db().get_downloads_by_queue(queue_id).await?;
        let mut active_count = 0;
        let mut queued = Vec::new();
        for download in downloads {
            if self.is_busy(core, &download).await {
                active_count += 1;
            } else if download.status == DownloadStatus::Queued && (running || requested.contains(&download.id)) {
                queued.push(download);
            }
        }
        queued.sort_by_key(|d| (!requested.contains(&d.id), d.created_at));

        // Slots left in this queue, and under the global limit (0 = no limit).
        let global_limit = core.get_settings().await.max_concurrent_downloads as usize;
        let global_slots = if global_limit == 0 {
            usize::MAX
        } else {
            global_limit.saturating_sub(core.download_manager.busy_count().await?)
        };
        let queue_limit = if queue.max_concurrent == 0 { usize::MAX } else { queue.max_concurrent as usize };
        let available_slots = queue_limit.saturating_sub(active_count).min(global_slots);
        
        // Start up to available_slots downloads
        let queued_count = queued.len();
        let mut started = 0;
        for download in queued {
            if started >= available_slots || self.closing.load(Ordering::Acquire) {
                break;
            }
            // The queue may have been stopped since the list was read.
            if !requested.contains(&download.id) && !self.is_running(queue_id).await {
                break;
            }
            // So may this download have been paused.
            if !core.get_download(download.id).await.is_ok_and(|d| d.status == DownloadStatus::Queued) {
                continue;
            }
            
            info!("Auto-starting next download in queue: {}", download.filename);
            if let Err(e) = core.resume_download(download.id).await {
                tracing::warn!("Failed to auto-start download {}: {}", download.id, e);
                self.start_refused(core, &download, e).await;
            } else {
                started += 1;
            }
        }
        
        if started > 0 {
            info!("Auto-started {} download(s) in queue {} ({} active, {} max)", 
                  started, queue.name, active_count + started, queue.max_concurrent);
        }
        
        // Check if queue has no more work (all completed/failed, none queued).
        // Waiting work keeps the queue running, whatever holds it back.
        if running && may_finish && queued_count == 0 && active_count == 0 {
            info!("Queue '{}' has no more downloads to process, marking as completed", queue.name);
            self.stop_queue(queue_id).await?;
        }
        
        Ok(())
    }

    /// A start failed before the transfer could report anything itself. Workers
    /// that are still stopping get another chance once they have. Any other
    /// download is marked as failed, so that the user sees the reason and the
    /// queue can finish instead of offering the same download forever.
    async fn start_refused(&self, core: &DlmanCore, download: &Download, error: DlmanError) {
        let id = download.id;
        // Nor can it start while its address is being replaced.
        let refreshing = core.download_manager.edit_guard(id).await.is_err();
        if refreshing || core.download_manager.is_active(id).await {
            let (core, queue) = (core.clone(), download.queue_id);
            tokio::spawn(async move {
                core.wait_until_idle(id).await;
                while core.download_manager.edit_guard(id).await.is_err() {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                core.advance_queues(Advance { queue: Some(queue), may_finish: true });
            });
            return;
        }
        self.forget(id).await;
        let still_queued = core.get_download(id).await.is_ok_and(|d| d.status == DownloadStatus::Queued);
        if still_queued {
            if let Err(error) = core.update_download_status(id, DownloadStatus::Failed, Some(error.to_string())).await {
                tracing::warn!("Could not record why download {} did not start: {}", id, error);
            }
        }
    }

    /// Legacy alias - kept for backwards compatibility
    pub async fn try_start_next_download(
        &self,
        core: crate::DlmanCore,
        queue_id: Uuid,
    ) -> Result<(), DlmanError> {
        self.try_start_next_downloads(core, queue_id).await
    }
}

/// Whether a job depends on a browser session that only this process knew.
fn needs_browser(download: &Download) -> bool {
    download.web_media.as_ref().is_some_and(|job| !job["source_key"].is_null())
        || download.youtube.as_ref().is_some_and(|job| job["requires_browser_session"] == true)
}

#[cfg(test)]
mod update_tests {
    use super::*;

    #[tokio::test]
    async fn install_denial_does_not_mark_a_running_queue_completed() {
        let temp = tempfile::tempdir().unwrap();
        let core = crate::DlmanCore::new(temp.path().to_owned()).await.unwrap();
        core.scheduler.stop().await;
        let queue = Uuid::nil();
        core.queue_manager.running.write().await.insert(queue);
        let admission = core.download_manager.admission.try_install().unwrap();
        assert!(core.queue_manager.try_start_next_downloads(core.clone(), queue).await.is_err());
        assert!(core.queue_manager.is_running(queue).await);
        drop(admission);
        core.queue_manager.try_start_next_downloads(core.clone(), queue).await.unwrap();
        assert!(!core.queue_manager.is_running(queue).await);
    }
}

#[cfg(test)]
mod option_tests {
    use super::*;

    fn options(json: &str) -> QueueOptions {
        serde_json::from_str(json).unwrap()
    }

    #[tokio::test]
    async fn null_clears_a_value_and_absence_keeps_it() {
        let (events, _) = broadcast::channel(4);
        let manager = QueueManager::new(Vec::new(), events);
        let queue = manager
            .create_queue("Q", options(r#"{"speed_limit":4096,"icon":"star"}"#))
            .await
            .unwrap();
        assert_eq!(queue.speed_limit, Some(4096));
        let kept = manager.update_queue(queue.id, options(r#"{"name":"R"}"#)).await.unwrap();
        assert_eq!((kept.speed_limit, kept.icon.as_deref()), (Some(4096), Some("star")));
        let cleared = manager
            .update_queue(queue.id, options(r#"{"speed_limit":null,"icon":null,"schedule":null}"#))
            .await
            .unwrap();
        assert_eq!((cleared.speed_limit, cleared.icon), (None, None));
        assert!(cleared.schedule.is_none());
        let zero = manager.update_queue(queue.id, options(r#"{"speed_limit":0}"#)).await.unwrap();
        assert_eq!(zero.speed_limit, None, "0 is unlimited");
    }
}

#[cfg(test)]
mod order_tests {
    use super::*;

    /// A server that accepts connections and never answers, so started
    /// downloads stay active for the duration of the test.
    async fn stalled() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/file", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });
        url
    }

    #[tokio::test]
    async fn starting_a_queue_runs_its_oldest_work_within_the_global_limit() {
        let root = tempfile::tempdir().unwrap();
        let core = crate::DlmanCore::new(root.path().to_owned()).await.unwrap();
        core.scheduler.stop().await;
        let mut settings = core.get_settings().await;
        settings.max_concurrent_downloads = 1;
        core.update_settings(settings).await.unwrap();
        let url = stalled().await;
        let mut ids = Vec::new();
        for (age, status) in [(30, DownloadStatus::Paused), (20, DownloadStatus::Queued), (10, DownloadStatus::Failed)] {
            let mut download = dlman_types::Download::new(format!("{url}{age}"), root.path().join("out"), Uuid::nil());
            download.status = status;
            download.created_at = chrono::Utc::now() - chrono::Duration::seconds(age);
            core.download_manager.db().upsert_download(&download).await.unwrap();
            ids.push(download.id);
        }
        core.queue_manager.start_queue(core.clone(), Uuid::nil()).await.unwrap();
        let status = |id| {
            let core = core.clone();
            async move { core.download_manager.db().load_download(id).await.unwrap().unwrap().status }
        };
        assert!(core.download_manager.is_active(ids[0]).await, "the oldest download starts first");
        assert_eq!(status(ids[1]).await, DownloadStatus::Queued);
        assert_eq!(status(ids[2]).await, DownloadStatus::Queued, "failed downloads rejoin the queue");
        assert_eq!(core.download_manager.busy_count().await.unwrap(), 1);
        assert!(core.queue_manager.is_running(Uuid::nil()).await, "held-back work keeps the queue running");
        core.download_manager.pause_all().await.unwrap();
    }
}
