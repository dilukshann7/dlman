//! How many connections each host tolerates, learned from its refusals.
//!
//! Many hosts cap the connections of one client and answer the excess with 429,
//! 503, 403 or a closed socket. That is not a failure of the download: the
//! accepted connections keep delivering. A refusal while the host is serving us
//! lowers the number of connections used there, across every download, and the
//! refused range waits for a free one. One more connection is tried again later,
//! less often each time the host refuses it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::time::Instant;

/// First delay before trying one connection more than the host accepted.
const FIRST_TRIAL: Duration = Duration::from_secs(5);
const LONGEST_TRIAL: Duration = Duration::from_secs(120);
/// Delay between trials while the host keeps accepting them.
const NEXT_TRIAL: Duration = Duration::from_secs(1);
/// How long an allowance is remembered after the last download has left.
const MEMORY: Duration = Duration::from_secs(600);

#[derive(Clone, Default)]
pub struct HostGates(Arc<Mutex<HashMap<String, Arc<Gate>>>>);

struct Gate(Mutex<State>);

/// A download using the host.
struct Member {
    id: u64,
    /// Its open or opening connections.
    active: usize,
}

struct State {
    /// The first ones get what is left over when the allowance is divided.
    members: Vec<Member>,
    next_id: u64,
    /// Open or opening connections of all downloads.
    active: usize,
    /// Connections that have been answered with data.
    serving: usize,
    /// The most connections seen serving at once.
    proven: usize,
    /// The learned allowance; `None` until the host refuses something.
    allowance: Option<usize>,
    trial_at: Instant,
    trial_delay: Duration,
    /// Whether the allowance includes a connection that is being tried.
    trial: bool,
    /// Whether the host denies connections (403) that are too many.
    denies: bool,
    /// Whether one connection delivered more than several; `None` if not tried.
    single: Option<bool>,
    last_used: Instant,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl HostGates {
    /// Register a download with the host of `url` until the share is dropped.
    pub(crate) fn join(&self, url: &str) -> HostShare {
        let host = url::Url::parse(url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
            .unwrap_or_default();
        let now = Instant::now();
        let mut gates = lock(&self.0);
        gates.retain(|_, gate| {
            let state = lock(&gate.0);
            !state.members.is_empty() || ((state.allowance.is_some() || state.single.is_some()) && now - state.last_used < MEMORY)
        });
        let gate = gates
            .entry(host)
            .or_insert_with(|| {
                Arc::new(Gate(Mutex::new(State {
                    members: Vec::new(),
                    next_id: 0,
                    active: 0,
                    serving: 0,
                    proven: 0,
                    allowance: None,
                    trial_at: now,
                    trial_delay: FIRST_TRIAL,
                    trial: false,
                    denies: false,
                    single: None,
                    last_used: now,
                })))
            })
            .clone();
        let id = {
            let mut state = lock(&gate.0);
            state.next_id += 1;
            let id = state.next_id;
            state.members.push(Member { id, active: 0 });
            id
        };
        HostShare(gate, id)
    }
}

/// One download's membership of a host.
pub(crate) struct HostShare(Arc<Gate>, u64);

impl HostShare {
    /// Connections this download may use now, out of its configured `limit`.
    pub fn allowance(&self, limit: usize) -> usize {
        let mut state = lock(&self.0 .0);
        let count = state.members.len().max(1);
        let rank = state.members.iter().position(|member| member.id == self.1);
        let (Some(allowance), Some(mut rank)) = (state.allowance, rank) else { return limit };
        let share = |allowance: usize, rank: usize| {
            (allowance / count + usize::from(rank < allowance % count)).clamp(1, limit)
        };
        let active = state.members[rank].active;
        let now = Instant::now();
        if active >= share(allowance, rank) && active < limit && now >= state.trial_at {
            // The additional connection goes to the download that can use it.
            let gaining = allowance % count;
            state.members.swap(rank, gaining);
            rank = gaining;
            state.allowance = Some(allowance + 1);
            state.trial = true;
            state.trial_at = now + state.trial_delay;
        }
        share(state.allowance.unwrap_or(allowance), rank)
    }

    /// Whether the host has recently refused connections beyond some number.
    pub fn is_limited(&self) -> bool {
        lock(&self.0 .0).allowance.is_some()
    }

    /// Count a connection until the returned guard is dropped.
    pub fn connect(&self) -> Connection {
        let mut state = lock(&self.0 .0);
        state.active += 1;
        if let Some(member) = state.members.iter_mut().find(|member| member.id == self.1) {
            member.active += 1;
        }
        Connection { gate: self.0.clone(), member: self.1, serving: false }
    }

    pub fn prefers_single(&self) -> Option<bool> {
        lock(&self.0 .0).single
    }

    pub fn remember_single(&self, single: bool) {
        lock(&self.0 .0).single = Some(single);
    }

    /// Whether the host is sending something to one of the downloads.
    pub fn is_serving(&self) -> bool {
        lock(&self.0 .0).serving > 0
    }

    /// The host denied a connection for a file that it was sending over others.
    pub fn denied_excess(&self) {
        lock(&self.0 .0).denies = true;
    }

    pub fn denies_excess(&self) -> bool {
        lock(&self.0 .0).denies
    }

    /// Whether the host accepts fewer connections than there are downloads
    /// using it, so that some of them have to wait for others to finish.
    pub fn is_overbooked(&self) -> bool {
        let state = lock(&self.0 .0);
        state.serving > 0 && state.allowance.is_some_and(|allowance| allowance < state.members.len())
    }

    /// Record a refused connection, whose guard must already be dropped.
    /// Returns whether it was one connection too many: other connections are
    /// being served, and the host has not served more of them before.
    pub fn refused(&self, retry_after: Option<Duration>) -> bool {
        let mut state = lock(&self.0 .0);
        if state.serving == 0 || state.active < state.proven {
            return false;
        }
        let now = Instant::now();
        let accepted = state.active.max(1);
        // Only a connection that was tried says how soon to try again, not each
        // one of a burst.
        if std::mem::take(&mut state.trial) {
            state.trial_delay = (state.trial_delay * 2).min(LONGEST_TRIAL);
        }
        state.allowance = Some(state.allowance.map_or(accepted, |allowance| allowance.min(accepted)));
        state.trial_at = now + state.trial_delay.max(retry_after.unwrap_or_default());
        true
    }
}

impl Drop for HostShare {
    fn drop(&mut self) {
        let mut state = lock(&self.0 .0);
        state.members.retain(|member| member.id != self.1);
        state.last_used = Instant::now();
    }
}

/// An open connection to a host.
pub(crate) struct Connection {
    gate: Arc<Gate>,
    member: u64,
    serving: bool,
}

impl Connection {
    /// The host accepted this connection and is sending the file.
    pub fn serving(&mut self) {
        if std::mem::replace(&mut self.serving, true) {
            return;
        }
        let mut state = lock(&self.gate.0);
        state.serving += 1;
        state.proven = state.proven.max(state.serving);
        if state.allowance.is_some_and(|allowance| state.active >= allowance) {
            // The latest trial succeeded; the host may accept still more.
            state.trial = false;
            state.trial_delay = FIRST_TRIAL;
            state.trial_at = state.trial_at.min(Instant::now() + NEXT_TRIAL);
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let mut state = lock(&self.gate.0);
        state.active -= 1;
        if let Some(member) = state.members.iter_mut().find(|member| member.id == self.member) {
            member.active -= 1;
        }
        state.serving -= usize::from(self.serving);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "https://files.example/a";

    fn served(share: &HostShare) -> Connection {
        let mut connection = share.connect();
        connection.serving();
        connection
    }

    #[tokio::test(start_paused = true)]
    async fn refusals_converge_on_what_the_host_accepted() {
        let share = HostGates::default().join(URL);
        assert_eq!(share.allowance(8), 8);
        let _accepted = [served(&share), served(&share)];
        let mut waiting: Vec<_> = (0..6).map(|_| share.connect()).collect();
        while let Some(connection) = waiting.pop() {
            drop(connection);
            assert!(share.refused(None));
        }
        assert_eq!(share.allowance(8), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_with_nothing_served_is_not_an_allowance() {
        let share = HostGates::default().join(URL);
        drop(share.connect());
        assert!(!share.refused(None));
        assert_eq!(share.allowance(8), 8);
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_below_the_proven_number_does_not_lower_the_allowance() {
        let share = HostGates::default().join(URL);
        let _first = served(&share);
        let second = served(&share);
        assert!(share.refused(None));
        // The host may still count a connection that has just been closed.
        drop(second);
        assert!(!share.refused(None));
        assert_eq!(share.allowance(8), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn trials_back_off_when_refused_and_speed_up_when_accepted() {
        let share = HostGates::default().join(URL);
        let _first = served(&share);
        assert!(share.refused(None));
        assert_eq!(share.allowance(8), 1);
        tokio::time::advance(FIRST_TRIAL).await;
        assert_eq!(share.allowance(8), 2);
        drop(share.connect());
        assert!(share.refused(None));
        tokio::time::advance(FIRST_TRIAL).await;
        assert_eq!(share.allowance(8), 1, "the next trial waits longer");
        tokio::time::advance(FIRST_TRIAL).await;
        assert_eq!(share.allowance(8), 2);
        let _second = served(&share);
        tokio::time::advance(NEXT_TRIAL).await;
        assert_eq!(share.allowance(8), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_of_refusals_is_forgotten_soon() {
        let share = HostGates::default().join(URL);
        let mut accepted = vec![served(&share)];
        let mut waiting: Vec<_> = (0..7).map(|_| share.connect()).collect();
        while let Some(connection) = waiting.pop() {
            drop(connection);
            assert!(share.refused(None));
        }
        for _ in 0..20 {
            tokio::time::advance(Duration::from_secs(1)).await;
            if share.allowance(8) > accepted.len() { accepted.push(served(&share)); }
        }
        assert_eq!(accepted.len(), 8);
    }

    #[tokio::test(start_paused = true)]
    async fn several_downloads_find_out_that_a_host_accepts_more() {
        let gates = HostGates::default();
        let shares = [gates.join(URL), gates.join(URL)];
        let mut accepted = shares.each_ref().map(|share| vec![served(share)]);
        assert!(shares[0].refused(None));
        for _ in 0..40 {
            tokio::time::advance(Duration::from_secs(1)).await;
            for (share, accepted) in shares.iter().zip(&mut accepted) {
                if share.allowance(8) > accepted.len() { accepted.push(served(share)); }
            }
        }
        assert_eq!(accepted.each_ref().map(Vec::len), [8, 8]);
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_of_an_uneven_allowance_is_left_unused() {
        let gates = HostGates::default();
        let first = gates.join(URL);
        let _connections: Vec<_> = (0..5).map(|_| served(&first)).collect();
        assert!(first.refused(None));
        let second = gates.join(URL);
        assert_eq!(first.allowance(8) + second.allowance(8), 5);
    }

    #[tokio::test(start_paused = true)]
    async fn retry_after_postpones_the_next_trial() {
        let share = HostGates::default().join(URL);
        let _first = served(&share);
        assert!(share.refused(Some(Duration::from_secs(60))));
        tokio::time::advance(Duration::from_secs(59)).await;
        assert_eq!(share.allowance(8), 1);
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(share.allowance(8), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn downloads_from_one_host_share_its_allowance() {
        let gates = HostGates::default();
        let first = gates.join(URL);
        let _connections = [served(&first), served(&first), served(&first), served(&first)];
        assert!(first.refused(None));
        assert_eq!(first.allowance(8), 4);
        let second = gates.join("https://FILES.example/b");
        assert_eq!((first.allowance(8), second.allowance(8)), (2, 2));
        assert_eq!(gates.join("https://other.example/").allowance(8), 8);
        assert!(!first.is_overbooked());
        let _others: Vec<_> = (0..3).map(|_| gates.join(URL)).collect();
        assert!(first.is_overbooked());
        drop((second, _others));
        assert_eq!(first.allowance(8), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn the_allowance_outlives_a_download_for_a_while() {
        let gates = HostGates::default();
        let share = gates.join(URL);
        let connection = served(&share);
        assert!(share.refused(None));
        drop((connection, share));
        assert_eq!(gates.join(URL).allowance(8), 1);
        tokio::time::advance(MEMORY).await;
        assert_eq!(gates.join(URL).allowance(8), 8);
    }
}
