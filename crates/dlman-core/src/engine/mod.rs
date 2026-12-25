//! Download Engine - The heart of DLMan
//!
//! This module implements a robust, IDM-style download engine with:
//! - Multi-segment parallel downloads
//! - Atomic persistence (SQLite)
//! - Token bucket rate limiting
//! - Clean pause/resume/cancel
//! - Crash-safe resume

mod persistence;
mod rate_limiter;
mod budgets;
pub use budgets::SpeedBudgets;
mod segment_worker;
mod segmentation;
mod download_task;
mod host_gate;
pub use host_gate::HostGates;
mod manager;
mod retry;
mod supervision;
mod trial;
pub(crate) mod scratch;
#[cfg(test)]
mod proxy_tests;
pub mod refresh;
mod service_refresh;
pub use service_refresh::ReleasedRefreshCapture;

pub use persistence::*;
pub use rate_limiter::*;
pub use segment_worker::*;
pub use download_task::*;
pub use manager::*;
