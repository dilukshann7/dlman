//! Spots connections that deserve to be replaced.
//!
//! One connection of several often ends up on a congested path or a dead one.
//! A browser's user would notice and restart the download; here the range is
//! simply requested again, continuing after the bytes it already has.

use std::collections::HashMap;
use std::time::Duration;
use tokio::time::Instant;

/// How often the coordinator samples its workers.
pub(super) const SAMPLE_INTERVAL: Duration = Duration::from_millis(500);

/// Silence that is suspicious while other connections deliver.
const SILENT: Duration = Duration::from_secs(8);
/// The other connections must have delivered this recently.
const FLOWING: Duration = Duration::from_secs(2);
/// Least wait for the answer to a request while other connections deliver.
const UNANSWERED: Duration = Duration::from_secs(15);

/// Age at which a connection's rate counts towards the best one.
const WARM: Duration = Duration::from_secs(1);
/// Age at which a slow connection is judged; doubled by each replacement.
const SETTLED: Duration = Duration::from_secs(3);
/// How much of the best rate is remembered from one sample to the next. The line
/// or the server may have become slower for all.
const BEST_RATE_MEMORY: f64 = 0.97;
/// How long slow connections are kept after a new request was denied.
const KEEP_SLOW: Duration = Duration::from_secs(60);
/// Replacements of one range for being slow, so a slow server is not hammered.
const MAX_REPLACEMENTS: u32 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Problem {
    /// Accepted, but no data has arrived for a while.
    Silent,
    /// Far slower than the server's other connections.
    Slow,
    /// The request has not been answered.
    Unanswered,
}

/// The progress of one connection.
#[derive(Clone, Debug)]
pub(super) struct Pace {
    started: Instant,
    /// Bytes the range had when the connection was requested.
    saved: u64,
    /// When data last arrived.
    moved: Instant,
    sampled: Instant,
    bytes: u64,
    answered: bool,
    /// When the first data arrived.
    flowing_since: Option<Instant>,
    rate: Option<f64>,
}

impl Pace {
    pub fn new(now: Instant, bytes: u64) -> Self {
        Self { started: now, saved: bytes, moved: now, sampled: now, bytes, answered: false, flowing_since: None, rate: None }
    }

    /// The rate, once data has arrived for long enough to have reached it.
    pub fn settled_rate(&self, now: Instant, ramp: Duration) -> Option<f64> {
        self.rate.filter(|_| self.flowing_since.is_some_and(|since| now - since >= ramp))
    }

    /// Time since the connection was requested.
    pub fn age(&self, now: Instant) -> Duration {
        now - self.started
    }

    /// What the connection achieves, judged from its whole life while that is
    /// short. `bytes` is what the range has now.
    pub fn estimate(&self, now: Instant, bytes: u64) -> Option<f64> {
        const SHORT: Duration = Duration::from_secs(2);
        let age = now - self.started;
        if age >= SHORT {
            return self.rate;
        }
        let received = bytes.saturating_sub(self.saved);
        (received > 0 && !age.is_zero()).then(|| received as f64 / age.as_secs_f64())
    }

    /// Average rate since the connection was requested, unless it carried too
    /// little to tell.
    pub fn average(&self, now: Instant, bytes: u64) -> Option<f64> {
        const TELLING: u64 = 256 * 1024;
        let received = bytes.saturating_sub(self.saved);
        (received >= TELLING).then(|| received as f64 / self.age(now).as_secs_f64().max(0.001))
    }

    fn sample(&mut self, now: Instant, bytes: u64, answered: bool, limited: bool) {
        self.answered = answered;
        let received = bytes.saturating_sub(self.bytes);
        // Waiting for a speed limit is no silence of the server.
        if received > 0 || limited {
            self.moved = now;
            self.flowing_since.get_or_insert(now);
        }
        let elapsed = (now - self.sampled).as_secs_f64();
        if (received > 0 || self.rate.is_some()) && elapsed > 0.0 {
            let rate = received as f64 / elapsed;
            self.rate = Some(self.rate.map_or(rate, |previous| 0.7 * previous + 0.3 * rate));
        }
        self.bytes = bytes;
        self.sampled = now;
    }
}

/// What the coordinator knows about a running range when it samples it.
pub(super) struct Observation<'a> {
    pub index: u32,
    pub pace: &'a mut Pace,
    pub bytes: u64,
    pub remaining: u64,
    pub answered: bool,
    /// Data has arrived and waits for a speed limit.
    pub limited: bool,
}

pub(super) struct Supervisor {
    next_sample: Instant,
    /// The best rate any connection of this download has reached lately.
    best_rate: f64,
    /// The best rate of all of them together lately.
    best_total: f64,
    replacements: HashMap<u32, u32>,
    /// The longest the server has taken to answer a request.
    slowest_answer: Duration,
    /// When a connection last ended that the server had answered.
    served: Option<Instant>,
    /// When a speed limit last made the rates meaningless.
    unlimited_since: Instant,
    /// Slow connections are not replaced before this time.
    keep_slow_until: Instant,
}

impl Supervisor {
    pub fn new(now: Instant) -> Self {
        Self {
            next_sample: now + SAMPLE_INTERVAL,
            best_rate: 0.0,
            best_total: 0.0,
            replacements: HashMap::new(),
            slowest_answer: Duration::ZERO,
            served: None,
            unlimited_since: now,
            keep_slow_until: now,
        }
    }

    /// The server denies new requests for this file: keep what still delivers.
    pub fn denied(&mut self, now: Instant) {
        self.keep_slow_until = now + KEEP_SLOW;
    }

    /// A connection has ended that delivered data, at this rate if that is known.
    /// Those that are done within a second show best how slow another one is.
    pub fn served(&mut self, now: Instant, rate: Option<f64>) {
        self.served = Some(now);
        self.best_rate = self.best_rate.max(rate.unwrap_or(0.0));
        self.best_total = self.best_total.max(rate.unwrap_or(0.0));
    }

    /// Update the rates and name one connection to replace, if any.
    /// `idle` tells whether a connection could be opened but has nothing to do,
    /// `measured` whether the rates are the server's and not those of a limit.
    pub fn inspect(
        &mut self,
        now: Instant,
        mut workers: Vec<Observation>,
        idle: bool,
        measured: bool,
    ) -> Option<(u32, Problem)> {
        if now < self.next_sample {
            return None;
        }
        self.next_sample = now + SAMPLE_INTERVAL;
        if !measured {
            self.unlimited_since = now;
        }
        let unlimited_since = self.unlimited_since;
        self.best_rate *= BEST_RATE_MEMORY;
        self.best_total *= BEST_RATE_MEMORY;
        let (mut total, mut sharing) = (0.0, 0u32);
        for worker in &mut workers {
            if worker.answered && !worker.pace.answered {
                self.slowest_answer = self.slowest_answer.max(now - worker.pace.started);
            }
            worker.pace.sample(now, worker.bytes, worker.answered, worker.limited);
            if now - worker.pace.started.max(unlimited_since) >= WARM {
                self.best_rate = self.best_rate.max(worker.pace.rate.unwrap_or(0.0));
            }
            total += worker.pace.rate.unwrap_or(0.0);
            sharing += u32::from(worker.pace.rate.is_some());
        }
        self.best_total = self.best_total.max(total);
        // One connection that had the line to itself is no measure for several.
        let expected = self.best_rate.min(self.best_total / f64::from(sharing.max(1)));
        let flowing = |except: u32| {
            workers.iter().any(|w| w.index != except && w.pace.rate.is_some() && now - w.pace.moved <= FLOWING)
        };
        // Distant or congested links take longer to answer and to speed up.
        let patience = UNANSWERED.max(self.slowest_answer * 3);
        let settled = SETTLED.max(self.slowest_answer * 4);
        for worker in &workers {
            let (pace, age) = (&*worker.pace, now - worker.pace.started);
            let problem = if !pace.answered {
                (age >= patience).then_some(Problem::Unanswered)
            } else {
                (now - pace.moved >= SILENT).then_some(Problem::Silent)
            };
            // Others that were served since then count as well, although they are
            // finished and nothing is left to compare with.
            let overtaken = self.served.is_some_and(|at| at > pace.moved);
            if let Some(problem) = problem.filter(|_| overtaken || flowing(worker.index)) {
                return Some((worker.index, problem));
            }
        }
        if now < self.keep_slow_until {
            return None;
        }
        // Judge a slow connection only when that would finish the file sooner:
        // with nothing left to assign, or when it would hold a slot for long.
        let (index, _) = workers
            .iter()
            .filter_map(|worker| {
                let pace = &*worker.pace;
                // One that has stopped while others were served needs no smoothing.
                let stopped = idle && now - pace.moved >= FLOWING
                    && (self.served.is_some_and(|at| at > pace.moved) || flowing(worker.index));
                let rate = pace.rate.map(|rate| if stopped { 1.0 } else { rate.max(1.0) })?;
                let replaced = self.replacements.get(&worker.index).copied().unwrap_or(0);
                let left = worker.remaining as f64 / rate;
                let slow = if idle {
                    rate < expected / 4.0 && left > 3.0
                } else {
                    rate < expected / 10.0 && left > 30.0
                };
                (slow && replaced < MAX_REPLACEMENTS && now - worker.pace.started.max(unlimited_since) >= settled * 2u32.pow(replaced))
                    .then_some((worker.index, left))
            })
            .max_by(|a, b| a.1.total_cmp(&b.1))?;
        Some((index, Problem::Slow))
    }

    /// A slow connection is being replaced; the next one of that range gets more
    /// time to prove itself.
    pub fn replaced(&mut self, index: u32) {
        *self.replacements.entry(index).or_default() += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;

    /// Run connections at fixed rates (bytes per second; `None` never answers)
    /// until one is reported or `seconds` have passed.
    fn watch(rates: &[Option<u64>], remaining: u64, idle: bool, seconds: u64) -> Option<(u32, Problem, u64)> {
        let start = Instant::now();
        let mut supervisor = Supervisor::new(start);
        let mut paces: Vec<_> = rates.iter().map(|_| Pace::new(start, 0)).collect();
        for step in 1..=seconds * 2 {
            let now = start + SAMPLE_INTERVAL * step as u32;
            let observations = paces.iter_mut().zip(rates).enumerate().map(|(index, (pace, rate))| Observation {
                index: index as u32,
                pace,
                bytes: rate.unwrap_or(0) * step / 2,
                remaining,
                answered: rate.is_some(),
                limited: false,
            });
            if let Some((index, problem)) = supervisor.inspect(now, observations.collect(), idle, true) {
                return Some((index, problem, step / 2));
            }
        }
        None
    }

    #[test]
    fn a_silent_connection_is_replaced_while_others_deliver() {
        assert_eq!(watch(&[Some(MIB), Some(0)], 90 * MIB, false, 60), Some((1, Problem::Silent, 8)));
        // Without other traffic the network is down, which is no reason to reconnect.
        assert_eq!(watch(&[Some(0), Some(0)], 90 * MIB, false, 60), None);
    }

    /// The end of a small range: its smoothed rate still looks good enough.
    #[test]
    fn a_connection_that_stopped_is_replaced_early_when_nothing_else_is_left() {
        for others_were_served in [true, false] {
            let start = Instant::now();
            let mut supervisor = Supervisor::new(start);
            let mut pace = Pace::new(start, 0);
            let reported = (1..=20u32).find_map(|step| {
                let now = start + SAMPLE_INTERVAL * step;
                if step == 4 && others_were_served { supervisor.served(now, None); }
                let worker = Observation {
                    index: 0, pace: &mut pace, bytes: MIB / 4, remaining: MIB / 6, answered: true, limited: false,
                };
                supervisor.inspect(now, vec![worker], true, true).map(|(_, problem)| (problem, step / 2))
            });
            // Without other traffic the line itself may have stopped.
            assert_eq!(reported.is_some_and(|(_, seconds)| seconds <= 3), others_were_served, "{reported:?}");
        }
    }

    #[test]
    fn a_slow_connection_is_compared_with_those_that_were_done_early() {
        for (rate, expected) in [(Some(MIB as f64), Some(3)), (Some(20.0 * 1024.0), None), (None, None)] {
            let start = Instant::now();
            let mut supervisor = Supervisor::new(start);
            let mut pace = Pace::new(start, 0);
            let reported = (1..=20u64).find_map(|step| {
                let now = start + SAMPLE_INTERVAL * step as u32;
                if step == 1 { supervisor.served(now, rate); }
                let worker = Observation {
                    index: 0, pace: &mut pace, bytes: step * 8 * 1024, remaining: MIB, answered: true, limited: false,
                };
                supervisor.inspect(now, vec![worker], true, true).map(|_| step / 2)
            });
            assert_eq!(reported, expected, "{rate:?}");
        }
        let start = Instant::now();
        let pace = Pace::new(start, MIB);
        assert_eq!(pace.average(start + Duration::from_secs(2), MIB + 4096), None);
        assert_eq!(pace.average(start + Duration::from_secs(2), 3 * MIB), Some(MIB as f64));
    }

    #[test]
    fn an_unanswered_request_is_given_up_while_others_deliver() {
        assert_eq!(watch(&[Some(MIB), None], 90 * MIB, false, 60), Some((1, Problem::Unanswered, 15)));
        assert_eq!(watch(&[None, None], 90 * MIB, false, 60), None);
    }

    #[test]
    fn a_slow_connection_is_replaced_only_when_it_delays_the_download() {
        let rates = [Some(8 * MIB), Some(MIB)];
        assert_eq!(watch(&rates, 50 * MIB, true, 60), Some((1, Problem::Slow, 3)));
        assert_eq!(watch(&rates, 50 * MIB, false, 60), None, "slots are busy; it still helps");
        assert_eq!(watch(&rates, 2 * MIB, true, 60), None, "it is nearly done");
        assert_eq!(watch(&[Some(8 * MIB), Some(MIB / 8)], 50 * MIB, false, 60), Some((1, Problem::Slow, 3)));
        assert_eq!(watch(&[Some(MIB), Some(MIB)], 500 * MIB, true, 60), None, "the server is equally slow");
    }

    #[test]
    fn connections_that_share_a_line_are_not_compared_with_one_that_had_it_alone() {
        let start = Instant::now();
        let mut supervisor = Supervisor::new(start);
        let mut paces: Vec<_> = (0..8).map(|_| Pace::new(start, 0)).collect();
        let mut received = [0u64; 8];
        for step in 1..=120u32 {
            // The first has the line for three seconds.
            let sharing = if step <= 6 { 1 } else { 8 };
            for bytes in received.iter_mut().take(sharing) { *bytes += 50 * 1024 / sharing as u64; }
            let workers = paces.iter_mut().zip(received).enumerate().map(|(index, (pace, bytes))| Observation {
                index: index as u32, pace, bytes, remaining: MIB, answered: bytes > 0, limited: false,
            }).collect();
            assert_eq!(supervisor.inspect(start + SAMPLE_INTERVAL * step, workers, true, true), None);
        }
    }

    #[test]
    fn replacements_of_one_range_are_bounded() {
        let start = Instant::now();
        let mut supervisor = Supervisor::new(start);
        let mut fast = Pace::new(start, 0);
        let mut slow = Pace::new(start, 0);
        let mut replaced = 0;
        for step in 1..=600u64 {
            let now = start + SAMPLE_INTERVAL * step as u32;
            let workers = vec![
                Observation { index: 0, pace: &mut fast, bytes: step * 4 * MIB, remaining: MIB, answered: true, limited: false },
                Observation { index: 1, pace: &mut slow, bytes: step * 1024, remaining: 50 * MIB, answered: true, limited: false },
            ];
            if supervisor.inspect(now, workers, true, true) == Some((1, Problem::Slow)) {
                replaced += 1;
                supervisor.replaced(1);
                slow = Pace::new(now, step * 1024);
            }
        }
        assert_eq!(replaced, MAX_REPLACEMENTS);
    }
}
