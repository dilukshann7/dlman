//! Finds out whether a server delivers more over one connection than over several.
//!
//! A server that reads from a hard disk, or that slows down clients with many
//! connections, may send less in total the more requests it serves at once. All
//! connections are then equally slow, so comparing them with each other shows
//! nothing. A long download therefore tries once what one connection achieves.
//!
//! The others only pause reading meanwhile: a signed link may have expired, and
//! the server would not accept them again. The one that goes on is the first
//! request, whose response reaches the end of the file. It can deliver everything
//! that is missing, whatever the server answers to further requests.

use std::time::Duration;
use tokio::time::Instant;

/// How long several connections are measured before the trial.
const TOGETHER: Duration = Duration::from_secs(3);
/// How long the single connection may speed up, and is then measured.
const RAMP: Duration = Duration::from_secs(1);
const ALONE: Duration = Duration::from_secs(2);
/// How long a better single connection is on probation.
const PROBATION: Duration = Duration::from_secs(10);
/// How much better one connection must be, since rates vary by themselves.
const CLEARLY: f64 = 1.3;

/// Seconds that must be left for a trial, which may cost two or three.
pub(super) const WORTH_A_TRIAL: f64 = 60.0;

pub(super) struct Situation {
    pub now: Instant,
    /// Bytes received for the whole download so far.
    pub bytes: u64,
    pub left: u64,
    /// Whether the connection that would go on alone is delivering.
    pub keeper: bool,
    /// Several connections deliver, and nothing but the server limits them.
    pub undisturbed: bool,
    /// Whether no speed limit applies.
    pub unlimited: bool,
}

enum Stage {
    /// Several connections deliver since then, when this much was there.
    Together(Instant, u64),
    /// The others pause: the rate before, and since when it is measured.
    Alone(f64, Instant, Option<u64>),
    Probation(f64, Instant, u64),
    /// Whether one connection is better, if that is known.
    Over(Option<bool>),
}

pub(super) struct Trial {
    stage: Stage,
    worth: f64,
}

impl Trial {
    /// `known` is what an earlier trial with this server showed.
    pub fn new(now: Instant, known: Option<bool>, worth: f64) -> Self {
        let stage = if known.is_some() { Stage::Over(known) } else { Stage::Together(now, 0) };
        Self { stage, worth }
    }

    /// Whether all connections but one pause.
    pub fn is_running(&self) -> bool {
        matches!(self.stage, Stage::Alone(..) | Stage::Probation(..))
    }

    pub fn is_over(&self) -> bool {
        matches!(self.stage, Stage::Over(_))
    }

    /// Whether one connection is better than several, once that is known.
    pub fn result(&self) -> Option<bool> {
        match self.stage {
            Stage::Over(result) => result,
            _ => None,
        }
    }

    pub fn observe(&mut self, at: Situation) {
        let rate = |since: Instant, base: u64| {
            at.bytes.saturating_sub(base) as f64 / (at.now - since).as_secs_f64().max(0.001)
        };
        match self.stage {
            Stage::Together(..) if !at.undisturbed || !at.keeper => {
                self.stage = Stage::Together(at.now, at.bytes);
            }
            Stage::Together(since, base) if at.now - since >= TOGETHER => {
                let rate = rate(since, base);
                self.stage = if rate > 0.0 && at.left as f64 > rate * self.worth {
                    Stage::Alone(rate, at.now + RAMP, None)
                } else {
                    Stage::Over(None)
                };
            }
            Stage::Alone(..) | Stage::Probation(..) if !at.unlimited || !at.keeper => {
                self.stage = Stage::Over(None);
            }
            Stage::Alone(before, from, None) if at.now >= from => {
                self.stage = Stage::Alone(before, at.now, Some(at.bytes));
            }
            Stage::Alone(before, from, Some(base)) if at.now >= from + ALONE => {
                self.stage = if rate(from, base) >= before * CLEARLY {
                    Stage::Probation(before, at.now, at.bytes)
                } else {
                    Stage::Over(Some(false))
                };
            }
            Stage::Probation(before, since, base) if at.now - since >= PROBATION => {
                self.stage = Stage::Over(Some(rate(since, base) >= before));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run a download of 10,000 s at `together`, or `alone` bytes per second.
    /// Returns the result and the seconds spent with one connection.
    fn run(together: u64, alone: impl Fn(u32) -> u64) -> (Option<bool>, f64) {
        let start = Instant::now();
        let mut trial = Trial::new(start, None, WORTH_A_TRIAL);
        let (mut bytes, mut ticks) = (0, 0);
        for step in 1..=400u32 {
            let single = trial.is_running();
            ticks += u32::from(single);
            bytes += if single { alone(ticks) } else { together } / 10;
            trial.observe(Situation {
                now: start + Duration::from_millis(100) * step,
                bytes,
                left: 10_000 * together,
                keeper: true,
                undisturbed: !single,
                unlimited: true,
            });
        }
        (trial.result(), f64::from(ticks) / 10.0)
    }

    #[test]
    fn one_connection_is_kept_only_where_it_is_clearly_faster() {
        assert_eq!(run(1_000_000, |_| 3_000_000).0, Some(true));
        for alone in [125_000, 1_000_000, 1_200_000] {
            let (result, seconds) = run(1_000_000, |_| alone);
            assert_eq!(result, Some(false));
            assert!(seconds < 4.0, "{seconds}");
        }
        // It was only a good moment.
        assert_eq!(run(1_000_000, |tick| if tick < 40 { 3_000_000 } else { 300_000 }).0, Some(false));
    }

    #[test]
    fn a_trial_needs_time_and_a_connection_that_can_go_on_alone() {
        let start = Instant::now();
        let at = |seconds, left, keeper| Situation {
            now: start + Duration::from_secs(seconds), bytes: seconds * 1000, left, keeper, undisturbed: true, unlimited: true,
        };
        // Nothing is learned about the server from a short download.
        let mut trial = Trial::new(start, None, WORTH_A_TRIAL);
        trial.observe(at(4, 50_000, true));
        assert!(trial.is_over() && trial.result().is_none());
        let mut trial = Trial::new(start, None, WORTH_A_TRIAL);
        trial.observe(at(4, 100_000, false));
        assert!(!trial.is_running() && !trial.is_over());
        trial.observe(at(8, 100_000, true));
        assert!(trial.is_running());
        // The others continue as soon as it is gone.
        trial.observe(at(9, 100_000, false));
        assert!(trial.is_over() && trial.result().is_none());
        assert_eq!(Trial::new(start, Some(true), WORTH_A_TRIAL).result(), Some(true));
    }
}
