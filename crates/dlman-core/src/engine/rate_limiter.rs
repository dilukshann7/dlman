//! A one-second token bucket shared by the workers of a download.
//!
//! A limiter may have parents: shared budgets such as a queue's or the global
//! limit. Every byte is billed to the limiter and to each parent, so a download
//! never exceeds its own limit, its queue's total or the global total.
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;
use tokio::sync::{Mutex, Notify};
use tokio::time::Instant;

// Fixed-point byte credit: one byte per second earns one unit per nanosecond.
const BYTE: u128 = 1_000_000_000;

#[derive(Clone)]
pub struct RateLimiter {
    inner: Arc<Inner>,
    /// Shared budgets billed after this one; replaceable while workers run.
    parents: Arc<std::sync::RwLock<Arc<[RateLimiter]>>>,
    /// Wakes workers that wait for a budget that no longer applies.
    reparented: Arc<Notify>,
}

struct Inner {
    state: Mutex<Bucket>,
    unlimited: AtomicBool,
    changed: Notify,
}

struct Bucket {
    rate: u64, // 0 means unlimited.
    credit: u128,
    last_refill: Instant,
}

impl Bucket {
    fn refill(&mut self, now: Instant) {
        let earned = (self.rate as u128).saturating_mul((now - self.last_refill).as_nanos());
        self.credit = self
            .credit
            .saturating_add(earned)
            .min(self.rate as u128 * BYTE);
        self.last_refill = now;
    }
}

fn normalized(rate: u64) -> u64 {
    if rate == u64::MAX {
        0
    } else {
        rate
    }
}

impl RateLimiter {
    pub fn new(bytes_per_second: u64) -> Self {
        let rate = normalized(bytes_per_second);
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(Bucket {
                    rate,
                    credit: rate as u128 * BYTE,
                    last_refill: Instant::now(),
                }),
                unlimited: AtomicBool::new(rate == 0),
                changed: Notify::new(),
            }),
            parents: Arc::new(std::sync::RwLock::new(Arc::new([]))),
            reparented: Arc::new(Notify::new()),
        }
    }

    /// Also bill every byte to these shared budgets.
    pub fn with_parents(self, parents: Vec<RateLimiter>) -> Self {
        self.set_parents(parents);
        self
    }

    /// Replace the shared budgets, also for workers that wait for one.
    pub fn set_parents(&self, parents: Vec<RateLimiter>) {
        let previous = {
            let mut current = self.parents.write().unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::replace(&mut *current, parents.clone().into())
        };
        let same = previous.len() == parents.len()
            && previous.iter().zip(&parents).all(|(a, b)| Arc::ptr_eq(&a.inner, &b.inner));
        if !same {
            self.reparented.notify_waiters();
        }
    }

    /// The configured rate in bytes per second; `None` is unlimited.
    pub async fn limit(&self) -> Option<u64> {
        let rate = self.inner.state.lock().await.rate;
        (rate != 0).then_some(rate)
    }

    /// Whether neither this limiter nor a shared budget restricts the rate.
    pub(super) fn is_unlimited(&self) -> bool {
        self.inner.unlimited.load(Ordering::Acquire)
            && self.parents.read().unwrap_or_else(|poisoned| poisoned.into_inner())
                .iter().all(RateLimiter::is_unlimited)
    }

    pub fn unlimited() -> Self {
        Self::new(0)
    }

    pub async fn set_limit(&self, bytes_per_second: u64) {
        let rate = normalized(bytes_per_second);
        let mut state = self.inner.state.lock().await;
        if state.rate == rate {
            return;
        }
        let previous = state.rate;
        state.refill(Instant::now()); // Time before this change earns credit at the old rate.
        state.rate = rate;
        let capacity = rate as u128 * BYTE;
        state.credit = if previous == 0 {
            capacity
        } else {
            state.credit.min(capacity)
        };
        self.inner.unlimited.store(rate == 0, Ordering::Release);
        drop(state);
        self.inner.changed.notify_waiters();
    }

    /// Account for the entire chunk, even if it is larger than a full bucket.
    pub async fn acquire(&self, bytes: u64) {
        self.acquire_own(bytes).await;
        loop {
            let reparented = self.reparented.notified();
            tokio::pin!(reparented);
            // Register before reading, so that a change is not missed.
            reparented.as_mut().enable();
            let parents = self.parents.read().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
            if parents.is_empty() {
                return;
            }
            let billed = async {
                for parent in parents.iter() {
                    Box::pin(parent.acquire(bytes)).await;
                }
            };
            tokio::select! {
                _ = billed => return,
                _ = &mut reparented => {}
            }
        }
    }

    async fn acquire_own(&self, mut bytes: u64) {
        if bytes == 0 || self.inner.unlimited.load(Ordering::Acquire) {
            return;
        }
        loop {
            let changed = self.inner.changed.notified();
            tokio::pin!(changed);
            let wait = {
                let mut state = self.inner.state.lock().await;
                let rate = state.rate;
                if rate == 0 {
                    return;
                }
                state.refill(Instant::now());
                let available = (state.credit / BYTE) as u64;
                let spent = bytes.min(available);
                state.credit -= spent as u128 * BYTE;
                bytes -= spent;
                if bytes == 0 {
                    return;
                }
                // Wait for up to ~50ms worth of credit, never more than capacity.
                // There is no future reservation to strand if the caller cancels.
                let quantum = bytes.min((rate / 20).max(1));
                let missing = quantum as u128 * BYTE - state.credit;
                // Register under the lock so a concurrent limit change cannot be missed.
                changed.as_mut().enable();
                Duration::from_nanos(missing.div_ceil(rate as u128) as u64)
            };
            tokio::select! {
                _ = &mut changed => {},
                _ = tokio::time::sleep(wait) => {},
            }
        }
    }

    /// All-or-nothing non-blocking acquisition; requests above capacity cannot fit.
    pub async fn try_acquire(&self, bytes: u64) -> bool {
        if bytes == 0 || self.inner.unlimited.load(Ordering::Acquire) {
            return true;
        }
        let mut state = self.inner.state.lock().await;
        if state.rate == 0 {
            return true;
        }
        state.refill(Instant::now());
        let cost = bytes as u128 * BYTE;
        if state.credit < cost {
            return false;
        }
        state.credit -= cost;
        true
    }
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::unlimited()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_changed_budget_frees_workers_that_wait_for_the_old_one() {
        let slow = RateLimiter::new(1000);
        let limiter = RateLimiter::unlimited().with_parents(vec![slow]);
        let start = Instant::now();
        let worker = tokio::spawn({ let limiter = limiter.clone(); async move { limiter.acquire(1_000_000).await } });
        tokio::time::sleep(Duration::from_secs(1)).await;
        limiter.set_parents(Vec::new());
        worker.await.unwrap();
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn test_rate_limiter_basic() {
        let limiter = RateLimiter::new(1000); // 1KB/s

        let start = Instant::now();
        limiter.acquire(500).await; // Should be immediate
        let elapsed = start.elapsed();
        assert!(elapsed.as_millis() < 50);

        limiter.acquire(500).await; // Should also be immediate
        let elapsed = start.elapsed();
        assert!(elapsed.as_millis() < 50);

        limiter.acquire(500).await; // Should wait ~0.5s
        let elapsed = start.elapsed();
        assert!(elapsed.as_millis() >= 400);
    }

    #[tokio::test]
    async fn test_rate_limiter_unlimited() {
        let limiter = RateLimiter::unlimited();

        let start = Instant::now();
        for _ in 0..100 {
            limiter.acquire(10000).await;
        }
        let elapsed = start.elapsed();
        assert!(elapsed.as_millis() < 50);
    }
}

#[cfg(test)]
mod accounting_tests {
    use super::RateLimiter;
    use tokio::time::{advance, timeout, Duration, Instant};

    #[tokio::test(start_paused = true)]
    async fn bills_all_bytes_when_one_chunk_exceeds_16k() {
        let limiter = RateLimiter::new(16_384);
        let started = Instant::now();
        timeout(Duration::from_secs(4), limiter.acquire(65_536))
            .await
            .unwrap();
        assert!(started.elapsed() >= Duration::from_secs(3));
    }

    #[tokio::test(start_paused = true)]
    async fn chunk_larger_than_a_small_bucket_makes_progress() {
        let limiter = RateLimiter::new(1024);
        let started = Instant::now();
        timeout(Duration::from_millis(3200), limiter.acquire(4096))
            .await
            .unwrap();
        assert!(started.elapsed() >= Duration::from_secs(3));
    }

    #[tokio::test(start_paused = true)]
    async fn shared_limit_charges_concurrent_workers_once_per_byte() {
        let limiter = RateLimiter::new(4096);
        let started = Instant::now();
        timeout(Duration::from_millis(3400), async {
            tokio::join!(limiter.acquire(8192), limiter.acquire(8192));
        })
        .await
        .unwrap();
        assert!(started.elapsed() >= Duration::from_secs(3));
    }

    #[tokio::test(start_paused = true)]
    async fn changing_or_cancelling_waiters_does_not_stall_the_limiter() {
        let limiter = RateLimiter::new(10);
        limiter.acquire(10).await;
        let waiting = tokio::spawn({
            let l = limiter.clone();
            async move { l.acquire(10_000).await }
        });
        let cancelled = tokio::spawn({
            let l = limiter.clone();
            async move { l.acquire(100).await }
        });
        tokio::task::yield_now().await;
        cancelled.abort();
        assert!(cancelled.await.unwrap_err().is_cancelled());
        limiter.set_limit(0).await;
        tokio::task::yield_now().await;
        assert!(
            waiting.is_finished(),
            "limit change must wake waiting workers"
        );
        waiting.await.unwrap();
        limiter.set_limit(128).await;
        assert!(limiter.try_acquire(128).await);
        assert!(!limiter.try_acquire(1).await);
        advance(Duration::from_millis(500)).await;
        assert!(limiter.try_acquire(64).await);
        assert!(!limiter.try_acquire(1).await);
    }

    #[tokio::test(start_paused = true)]
    async fn zero_constructor_is_unlimited_and_zero_byte_acquires_are_free() {
        let limiter = RateLimiter::new(0);
        timeout(Duration::from_millis(1), limiter.acquire(65_536))
            .await
            .unwrap();
        limiter.set_limit(1).await;
        assert!(limiter.try_acquire(0).await);
        assert!(limiter.try_acquire(1).await);
    }
}

#[cfg(test)]
mod hierarchy_tests {
    use super::RateLimiter;
    use tokio::time::{timeout, Duration, Instant};

    #[tokio::test(start_paused = true)]
    async fn a_shared_parent_caps_the_sum_of_unlimited_children() {
        let queue = RateLimiter::new(4096);
        let first = RateLimiter::unlimited().with_parents(vec![queue.clone()]);
        let second = RateLimiter::unlimited().with_parents(vec![queue.clone()]);
        let started = Instant::now();
        // 4096 bytes of initial credit, then 12 KiB more at 4 KiB/s.
        timeout(Duration::from_secs(4), async {
            tokio::join!(first.acquire(8192), second.acquire(8192));
        })
        .await
        .unwrap();
        assert!(started.elapsed() >= Duration::from_secs(3));
    }

    #[tokio::test(start_paused = true)]
    async fn the_strictest_limit_in_the_chain_wins() {
        let global = RateLimiter::new(1_000_000);
        let download = RateLimiter::new(1024).with_parents(vec![RateLimiter::unlimited(), global]);
        let started = Instant::now();
        timeout(Duration::from_secs(4), download.acquire(4096)).await.unwrap();
        assert!(started.elapsed() >= Duration::from_secs(3));
    }

    #[tokio::test(start_paused = true)]
    async fn unlimited_chains_do_not_wait() {
        let chain = RateLimiter::unlimited().with_parents(vec![RateLimiter::unlimited(), RateLimiter::unlimited()]);
        timeout(Duration::from_millis(1), chain.acquire(1 << 30)).await.unwrap();
        assert_eq!(chain.limit().await, None);
    }
}
