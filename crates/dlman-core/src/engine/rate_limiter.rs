//! A one-second token bucket shared by the workers of a download.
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
        }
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
    pub async fn acquire(&self, mut bytes: u64) {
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

#[cfg(test)]
mod tests {
    use super::*;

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
