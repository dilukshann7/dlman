//! Shared bandwidth budgets.
//!
//! A download with its own speed limit uses only that limit: the UI promises
//! that a per-download limit overrides the others. Every other download bills
//! its bytes to its queue's budget and to the global budget, so the limits cap
//! the total of all downloads they cover rather than each download separately.

use super::RateLimiter;
use std::collections::HashMap;
use tokio::sync::Mutex;
use uuid::Uuid;

#[derive(Default)]
pub struct SpeedBudgets {
    global: RateLimiter,
    queues: Mutex<HashMap<Uuid, RateLimiter>>,
}

fn rate(limit: Option<u64>) -> u64 {
    limit.unwrap_or(0)
}

impl SpeedBudgets {
    /// Set the global limit in bytes per second; `None` or 0 is unlimited.
    pub async fn set_global(&self, limit: Option<u64>) {
        self.global.set_limit(rate(limit)).await;
    }

    /// Set a queue's total limit in bytes per second; `None` or 0 is unlimited.
    pub async fn set_queue(&self, queue: Uuid, limit: Option<u64>) {
        let budget = self.queues.lock().await.entry(queue).or_default().clone();
        budget.set_limit(rate(limit)).await;
    }

    /// The budgets billed by a download with the given override.
    pub async fn parents(&self, queue: Uuid, own_limit: Option<u64>) -> Vec<RateLimiter> {
        if own_limit.is_some() {
            return Vec::new();
        }
        let queue = self.queues.lock().await.entry(queue).or_default().clone();
        vec![queue, self.global.clone()]
    }
}

#[cfg(test)]
mod tests {
    use super::SpeedBudgets;
    use tokio::time::{timeout, Duration, Instant};
    use uuid::Uuid;

    #[tokio::test(start_paused = true)]
    async fn downloads_without_an_override_share_the_global_budget() {
        let budgets = SpeedBudgets::default();
        budgets.set_global(Some(4096)).await;
        let a = crate::engine::RateLimiter::unlimited().with_parents(budgets.parents(Uuid::nil(), None).await);
        let b = crate::engine::RateLimiter::unlimited().with_parents(budgets.parents(Uuid::new_v4(), None).await);
        let started = Instant::now();
        timeout(Duration::from_secs(4), async { tokio::join!(a.acquire(8192), b.acquire(8192)) })
            .await
            .unwrap();
        assert!(started.elapsed() >= Duration::from_secs(3));
    }

    #[tokio::test(start_paused = true)]
    async fn an_override_is_exempt_from_shared_budgets() {
        let budgets = SpeedBudgets::default();
        budgets.set_global(Some(1)).await;
        budgets.set_queue(Uuid::nil(), Some(1)).await;
        assert!(budgets.parents(Uuid::nil(), Some(0)).await.is_empty());
        assert_eq!(budgets.parents(Uuid::nil(), None).await.len(), 2);
    }
}
