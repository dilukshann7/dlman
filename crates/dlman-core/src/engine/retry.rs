//! Retry policy shared by single-stream and multi-segment transfers.
//!
//! The configured `max_retries` / `retry_delay_seconds` describe a budget for
//! *unproductive* failures: attempts that could not move the transfer forward
//! (connection refused, DNS failure, server errors, stalls). Most of those are
//! over within seconds, so the first attempts come sooner than the configured
//! delay; the transfer still survives an outage of `max_retries` times that
//! delay. Long downloads on
//! flaky links are different: a stream that delivered a meaningful amount of
//! data before it broke is reconnected almost immediately and does not consume
//! the budget, so a multi-gigabyte transfer is not abandoned just because the
//! connection reset a handful of times over several hours.

use crate::error::DlmanError;
use std::time::Duration;
use tokio::time::Instant;

/// Bytes an attempt must add before its failure is treated as a transient
/// interruption instead of a budgeted retry. Large enough that a server which
/// repeatedly drops the connection after a few packets still exhausts the
/// budget, small enough that any genuinely flowing stream clears it.
pub(crate) const PROGRESS_RESET_BYTES: u64 = 256 * 1024;

/// Delay before reconnecting a stream that was making progress.
const QUICK_RETRY: Duration = Duration::from_secs(1);

/// Delay before the first retry of a stream that delivered nothing. Each further
/// one waits `RAMP` times longer, up to the configured delay.
const FIRST_RETRY: Duration = Duration::from_secs(1);
const RAMP: u32 = 4;

/// Upper bound for a server-provided `Retry-After`, so a hostile or broken
/// header cannot park a download for days.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(10 * 60);

/// What the coordinator should do after a failed attempt.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RetryDecision {
    /// Wait for the delay, then start another attempt.
    Retry(Duration),
    /// Give up and surface the error.
    GiveUp,
}

/// Tracks one range's consecutive unproductive failures.
#[derive(Debug, Default, Clone)]
pub(crate) struct RetryState {
    attempts: u32,
    /// When the current streak of unproductive failures began.
    since: Option<Instant>,
    denials: u32,
}

impl RetryState {
    /// Whether to repeat a request that was denied while the server is sending
    /// other files. It may allow no more connections, or deny just this file;
    /// a few attempts tell.
    pub(crate) fn on_denial(&mut self) -> bool {
        self.denials += 1;
        self.denials <= 3
    }

    /// Decide whether to retry after `error`, given how many bytes the failed
    /// attempt added to the range.
    pub(crate) fn on_failure(
        &mut self,
        error: &DlmanError,
        progress: u64,
        max_retries: u32,
        retry_delay_secs: u32,
    ) -> RetryDecision {
        if !error.is_retryable() {
            return RetryDecision::GiveUp;
        }
        let configured = Duration::from_secs(u64::from(retry_delay_secs));
        let server_hint = error.retry_after().map(|hint| hint.min(MAX_RETRY_AFTER));
        if progress >= PROGRESS_RESET_BYTES && server_hint.is_none() {
            // The stream was flowing: reconnect quickly and start a new streak.
            *self = Self::default();
            return RetryDecision::Retry(QUICK_RETRY.min(configured));
        }
        let now = Instant::now();
        let streak = now - *self.since.get_or_insert(now);
        if self.attempts >= max_retries && streak >= configured.saturating_mul(max_retries) {
            return RetryDecision::GiveUp;
        }
        let ramp = FIRST_RETRY.saturating_mul(RAMP.saturating_pow(self.attempts)).min(configured);
        self.attempts += 1;
        RetryDecision::Retry(with_jitter(server_hint.map_or(ramp, |hint| hint.max(ramp))))
    }
}

/// Add up to 10% so parallel segments that failed together do not reconnect
/// to the same server in the same instant.
fn with_jitter(base: Duration) -> Duration {
    if base < Duration::from_secs(1) {
        return base;
    }
    let spread = base.as_millis() as u64 / 10;
    if spread == 0 {
        return base;
    }
    let entropy = (uuid::Uuid::new_v4().as_u128() & u128::from(u64::MAX)) as u64;
    base + Duration::from_millis(entropy % (spread + 1))
}

/// Parse an HTTP `Retry-After` value: either delta-seconds or an HTTP-date.
pub(crate) fn parse_retry_after(value: &str) -> Option<Duration> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let when = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    let delta = when.with_timezone(&chrono::Utc) - chrono::Utc::now();
    Some(delta.to_std().unwrap_or(Duration::ZERO))
}

/// Read `Retry-After` from a response, if present and well formed.
pub(crate) fn retry_after_header(response: &reqwest::Response) -> Option<u64> {
    response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_retry_after)
        .map(|delay| delay.min(MAX_RETRY_AFTER).as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn network_like() -> DlmanError {
        DlmanError::IncompleteTransfer
    }

    #[tokio::test]
    async fn unproductive_failures_consume_the_configured_budget() {
        let mut state = RetryState::default();
        for _ in 0..3 {
            assert_eq!(
                state.on_failure(&network_like(), 0, 3, 0),
                RetryDecision::Retry(Duration::ZERO)
            );
        }
        assert_eq!(state.on_failure(&network_like(), 0, 3, 0), RetryDecision::GiveUp);
    }

    #[tokio::test(start_paused = true)]
    async fn early_retries_come_sooner_without_shortening_the_tolerated_outage() {
        let mut state = RetryState::default();
        let started = Instant::now();
        let mut waits = Vec::new();
        while let RetryDecision::Retry(wait) = state.on_failure(&network_like(), 0, 5, 30) {
            waits.push(wait.as_secs());
            tokio::time::advance(wait).await;
        }
        assert_eq!(waits[..2], [1, 4]);
        assert!((16..=17).contains(&waits[2]), "{waits:?}");
        assert!(waits[3..].iter().all(|wait| (30..=33).contains(wait)), "{waits:?}");
        let outage = started.elapsed();
        assert!(outage >= Duration::from_secs(150) && outage < Duration::from_secs(190), "{outage:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn productive_failures_reconnect_quickly_and_reset_the_budget() {
        let mut state = RetryState::default();
        assert!(matches!(state.on_failure(&network_like(), 0, 1, 30), RetryDecision::Retry(_)));
        // Budget is spent, but the next failure followed real progress.
        assert_eq!(
            state.on_failure(&network_like(), PROGRESS_RESET_BYTES, 1, 30),
            RetryDecision::Retry(QUICK_RETRY)
        );
        // The streak restarted, so one more unproductive retry is allowed.
        assert!(matches!(state.on_failure(&network_like(), 10, 1, 30), RetryDecision::Retry(_)));
        tokio::time::advance(Duration::from_secs(30)).await;
        assert_eq!(state.on_failure(&network_like(), 10, 1, 30), RetryDecision::GiveUp);
    }

    #[tokio::test]
    async fn small_progress_does_not_reset_the_budget() {
        let mut state = RetryState::default();
        assert!(matches!(state.on_failure(&network_like(), 8192, 1, 0), RetryDecision::Retry(_)));
        assert_eq!(state.on_failure(&network_like(), 8192, 1, 0), RetryDecision::GiveUp);
    }

    #[tokio::test]
    async fn permanent_errors_are_never_retried() {
        let mut state = RetryState::default();
        let error = DlmanError::ServerError { status: 404, message: String::new() };
        assert_eq!(state.on_failure(&error, PROGRESS_RESET_BYTES, 5, 0), RetryDecision::GiveUp);
        let auth = DlmanError::AuthenticationRequired { domain: "x".into(), url: "x".into(), status: 401 };
        assert_eq!(state.on_failure(&auth, 0, 5, 0), RetryDecision::GiveUp);
    }

    #[tokio::test]
    async fn throttling_honors_retry_after_within_bounds() {
        let mut state = RetryState::default();
        let throttled = DlmanError::Throttled { status: 429, retry_after: Some(7) };
        let RetryDecision::Retry(delay) = state.on_failure(&throttled, 0, 5, 0) else { panic!("expected retry") };
        assert!(delay >= Duration::from_secs(7) && delay <= Duration::from_millis(7700), "{delay:?}");
        let huge = DlmanError::Throttled { status: 503, retry_after: Some(u64::MAX / 2) };
        let RetryDecision::Retry(delay) = state.on_failure(&huge, 0, 5, 0) else { panic!("expected retry") };
        assert!(delay >= MAX_RETRY_AFTER && delay <= MAX_RETRY_AFTER + MAX_RETRY_AFTER / 10);
    }

    #[test]
    fn jitter_stays_within_ten_percent() {
        for _ in 0..100 {
            let delay = with_jitter(Duration::from_secs(30));
            assert!(delay >= Duration::from_secs(30) && delay <= Duration::from_secs(33));
        }
    }

    #[test]
    fn parses_retry_after_seconds_and_dates() {
        assert_eq!(parse_retry_after(" 120 "), Some(Duration::from_secs(120)));
        assert_eq!(parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT"), Some(Duration::ZERO));
        assert_eq!(parse_retry_after("soon"), None);
    }

    #[test]
    fn retryable_statuses() {
        for status in [408, 425, 429, 500, 502, 503, 504] {
            assert!(DlmanError::ServerError { status, message: String::new() }.is_retryable(), "{status}");
        }
        for status in [400, 404, 410, 416] {
            assert!(!DlmanError::ServerError { status, message: String::new() }.is_retryable(), "{status}");
        }
    }
}
