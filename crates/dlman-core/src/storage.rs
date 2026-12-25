//! Storage layer for persistent data (queues and what was running - settings
//! and downloads are in SQLite)

use crate::error::DlmanError;
use chrono::NaiveDateTime;
use dlman_types::Queue;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use tokio::fs;
use uuid::Uuid;

/// Storage manager for DLMan data (queues and what was running)
#[derive(Clone)]
#[derive(Debug)]
pub struct Storage {
    /// Data directory
    data_dir: PathBuf,
}

impl Storage {
    /// Create a new storage instance
    pub async fn new(data_dir: PathBuf) -> Result<Self, DlmanError> {
        // Create data directories
        fs::create_dir_all(&data_dir).await?;
        fs::create_dir_all(data_dir.join("queues")).await?;

        Ok(Self { data_dir })
    }

    // ========================================================================
    // Queues (JSON files - will migrate to SQLite later)
    // ========================================================================

    /// Load all queues from storage
    pub async fn load_queues(&self) -> Result<Vec<Queue>, DlmanError> {
        let queues_dir = self.data_dir.join("queues");
        let mut queues = Vec::new();

        if !queues_dir.exists() {
            return Ok(queues);
        }

        let mut entries = fs::read_dir(&queues_dir).await?;

        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            if path.extension().map(|e| e == "json").unwrap_or(false) {
                if let Ok(content) = fs::read_to_string(&path).await {
                    if let Ok(queue) = serde_json::from_str::<Queue>(&content) {
                        queues.push(queue);
                    }
                }
            }
        }

        Ok(queues)
    }

    /// Save a queue to storage
    pub async fn save_queue(&self, queue: &Queue) -> Result<(), DlmanError> {
        let path = self
            .data_dir
            .join("queues")
            .join(format!("{}.json", queue.id));

        let content =
            serde_json::to_string_pretty(queue).map_err(|e| DlmanError::Serialization(e.to_string()))?;

        fs::write(&path, content).await?;

        Ok(())
    }

    /// Delete a queue from storage
    pub async fn delete_queue(&self, id: Uuid) -> Result<(), DlmanError> {
        let path = self.data_dir.join("queues").join(format!("{}.json", id));

        if path.exists() {
            fs::remove_file(&path).await?;
        }

        Ok(())
    }

    fn run_state_path(&self) -> PathBuf {
        self.data_dir.join("run-state.json")
    }

    async fn load_run_state(&self) -> RunState {
        match fs::read(self.run_state_path()).await {
            Ok(content) => serde_json::from_slice(&content).unwrap_or_else(|error| {
                tracing::warn!(%error, "Ignoring an unreadable run state");
                RunState::default()
            }),
            Err(_) => RunState::default(),
        }
    }

    async fn save_run_state(&self, state: &RunState) -> Result<(), DlmanError> {
        let content = serde_json::to_vec_pretty(state).map_err(|e| DlmanError::Serialization(e.to_string()))?;
        // Replace the file in one step: a crash must not leave half of it.
        let staging = self.data_dir.join("run-state.json.new");
        fs::write(&staging, content).await?;
        fs::rename(&staging, self.run_state_path()).await?;
        Ok(())
    }
}

/// What is running, saved so that the next start can continue it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct RunState {
    /// Queues that are running.
    pub running: BTreeSet<Uuid>,
    /// Downloads waiting for a free slot after the user asked to start them.
    pub requested: BTreeSet<Uuid>,
    /// Queues and downloads that an exit or a crash cut off, until they are
    /// continued or the user decides otherwise.
    pub interrupted_queues: BTreeSet<Uuid>,
    pub interrupted: BTreeSet<Uuid>,
    /// Until when (local time) each queue's scheduled starts and stops have
    /// been dealt with, so that a restart does not repeat one that the user
    /// has overruled since.
    pub schedules: BTreeMap<Uuid, NaiveDateTime>,
}

/// The run state in memory and, for an opened store, on disk.
#[derive(Default)]
pub(crate) struct RunStateStore {
    storage: Option<Storage>,
    state: tokio::sync::Mutex<RunState>,
}

impl RunStateStore {
    pub async fn open(storage: Storage) -> Self {
        let state = storage.load_run_state().await;
        Self { storage: Some(storage), state: tokio::sync::Mutex::new(state) }
    }

    pub async fn read(&self) -> RunState {
        self.state.lock().await.clone()
    }

    /// Change the state and save it, if anything changed.
    pub async fn update<R>(&self, change: impl FnOnce(&mut RunState) -> R) -> R {
        let mut state = self.state.lock().await;
        let before = state.clone();
        let result = change(&mut state);
        if *state != before {
            if let Some(storage) = &self.storage {
                if let Err(error) = storage.save_run_state(&state).await {
                    tracing::warn!(%error, "Could not save what is running");
                }
            }
        }
        result
    }
}
