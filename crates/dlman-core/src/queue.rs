//! Queue Manager - manages download queues and scheduling
//!
//! Handles queue lifecycle, max concurrent downloads, and queue-based speed limits.

use crate::error::DlmanError;
use dlman_types::{CoreEvent, DownloadStatus, Queue, QueueOptions};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::{broadcast, RwLock};
use tracing::info;
use uuid::Uuid;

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
    advancing: Arc<tokio::sync::Mutex<()>>,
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
        }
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
        self.running.write().await.remove(&id);
        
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
        let queue = self.get_queue(queue_id).await
            .ok_or(DlmanError::NotFound(queue_id))?;
        
        // Mark as running
        self.running.write().await.insert(queue_id);
        
        // Emit event
        let _ = self.event_tx.send(CoreEvent::QueueStarted { id: queue_id });
        
        info!("Started queue: {} (max_concurrent: {})", queue.name, queue.max_concurrent);
        
        // Paused and failed downloads rejoin the queue. The queue then starts
        // its oldest work within the queue and global limits, exactly as it
        // advances later, so every rejoined download eventually runs.
        let downloads = core.download_manager.db().get_downloads_by_queue(queue_id).await?;
        let mut requeued = 0;
        for download in downloads
            .into_iter()
            .filter(|d| matches!(d.status, DownloadStatus::Paused | DownloadStatus::Failed))
        {
            core.download_manager.db().update_download_status(download.id, DownloadStatus::Queued, None).await?;
            let _ = self.event_tx.send(CoreEvent::DownloadStatusChanged {
                id: download.id,
                status: DownloadStatus::Queued,
                error: None,
            });
            requeued += 1;
        }
        info!("Queue '{}': {} paused or failed downloads rejoined", queue.name, requeued);
        self.try_start_next_downloads(core, queue_id).await
    }
    
    /// Stop a queue
    pub async fn stop_queue(&self, queue_id: Uuid) -> Result<(), DlmanError> {
        self.running.write().await.remove(&queue_id);
        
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
        // Check if queue is running
        let _admission = core.download_manager.admission.enter()?;
        if !self.is_running(queue_id).await {
            return Ok(());
        }
        let _advancing = self.advancing.lock().await;
        
        // Get queue
        let queue = self.get_queue(queue_id).await
            .ok_or(DlmanError::NotFound(queue_id))?;
        
        // Count currently downloading in this queue
        let downloads = core.download_manager.db().get_downloads_by_queue(queue_id).await?;
        let active_count = downloads
            .iter()
            .filter(|d| d.status == DownloadStatus::Downloading)
            .count();
        
        // Get all queued downloads, sorted by creation time (FIFO)
        let mut queued: Vec<_> = downloads
            .into_iter()
            .filter(|d| d.status == DownloadStatus::Queued)
            .collect();
        queued.sort_by(|a, b| a.created_at.cmp(&b.created_at));

        // Slots left in this queue, and under the global limit (0 = no limit).
        let global_limit = core.get_settings().await.max_concurrent_downloads as usize;
        let global_slots = if global_limit == 0 {
            usize::MAX
        } else {
            global_limit.saturating_sub(core.download_manager.busy_count().await?)
        };
        let available_slots = (queue.max_concurrent as usize).saturating_sub(active_count).min(global_slots);
        
        // Start up to available_slots downloads
        let queued_count = queued.len();
        let mut started = 0;
        for download in queued {
            if started >= available_slots {
                break;
            }
            
            info!("Auto-starting next download in queue: {}", download.filename);
            if let Err(e) = core.resume_download(download.id).await {
                tracing::warn!("Failed to auto-start download {}: {}", download.id, e);
            } else {
                started += 1;
            }
        }
        
        if started > 0 {
            info!("Auto-started {} download(s) in queue {} ({} active, {} max)", 
                  started, queue.name, active_count + started, queue.max_concurrent);
        }
        
        // Check if queue has no more work (all completed/failed, none queued).
        // Work held back by the global limit keeps the queue running.
        let held_back = queued_count > 0 && global_slots == 0;
        if started == 0 && active_count == 0 && !held_back {
            info!("Queue '{}' has no more downloads to process, marking as completed", queue.name);
            self.stop_queue(queue_id).await?;
        }
        
        Ok(())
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
