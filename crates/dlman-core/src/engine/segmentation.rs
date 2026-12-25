//! Range ownership and the private coordinator/worker control protocol.

use crate::error::DlmanError;
use dlman_types::Segment;
use std::time::Duration;
use tokio::sync::oneshot;

pub(super) const MIN_SPLIT_SIZE: u64 = 1024 * 1024;

/// Pieces this small are worth a connection of their own only on slow links,
/// where the donor would otherwise need [`SLOW_REMAINDER`] or longer.
const MIN_SLOW_SPLIT_SIZE: u64 = 128 * 1024;
const SLOW_REMAINDER: f64 = 4.0;

/// The least to divide before the donor's rate is known. A connection starts
/// slowly, so its first bytes say little about how long the rest will take.
const MIN_UNMEASURED: u64 = 4 * MIN_SPLIT_SIZE;

#[derive(Clone, Debug)]
pub(super) struct WorkerSnapshot {
    pub segment: Segment,
    /// Set only after the worker has validated a bounded HTTP 206 response.
    pub ready: bool,
    /// Whether the server accepted this attempt's request.
    pub answered: bool,
    /// The last byte the open response delivers, which is beyond the segment
    /// when the segment was shortened or the response is the probe's.
    pub reach: u64,
    /// Whether data that arrived is waiting for its share of a speed limit.
    pub limited: bool,
    /// Whether the worker ended with a request that was not accepted.
    pub refused: bool,
    /// Whether the range is finished while its response goes on. The worker
    /// waits to be told whether to continue into the next range.
    pub at_end: bool,
    /// How long the server took to accept a request of this worker.
    pub answered_in: Option<Duration>,
}

/// What the coordinator may ask of a running worker.
pub(super) enum Command {
    Split(SplitCommand),
    Extend(ExtendCommand),
    /// Close the response, whose range is finished.
    Finish,
}

/// Continue the open response into the following range, which must not have a
/// worker. Bytes it has already are received again.
pub(super) struct ExtendCommand {
    pub neighbour: Segment,
    pub reply: oneshot::Sender<Result<Option<Segment>, DlmanError>>,
}

/// The segment that takes over `neighbour`, if the open response reaches it.
pub(super) fn extended(segment: &Segment, neighbour: &Segment, reach: u64) -> Option<Segment> {
    let adjacent = !segment.is_unknown_size() && !neighbour.is_unknown_size()
        && segment.end.checked_add(1) == Some(neighbour.start)
        && neighbour.end >= neighbour.start;
    if !adjacent || neighbour.end > reach || segment.complete || neighbour.complete {
        return None;
    }
    let mut segment = segment.clone();
    segment.end = neighbour.end;
    Some(segment)
}

pub(super) struct SplitCommand {
    pub child_index: u32,
    /// The least either side of the split must keep.
    pub min_piece: u64,
    pub reply: oneshot::Sender<Result<Option<(Segment, Segment)>, DlmanError>>,
}

/// Divide only the unreceived tail, leaving the donor's saved prefix in place.
pub(super) fn split_tail(segment: &Segment, child_index: u32, min_piece: u64) -> Option<(Segment, Segment)> {
    if segment.complete
        || segment.is_unknown_size()
        || segment.end < segment.start
        || segment.index == child_index
    {
        return None;
    }
    let remaining = segment.size().checked_sub(segment.downloaded)?;
    if remaining < 2 * min_piece {
        return None;
    }
    let next = segment.start.checked_add(segment.downloaded)?;
    let midpoint = next.checked_add(remaining / 2)?;
    let mut donor = segment.clone();
    donor.end = midpoint - 1;
    Some((donor, Segment::new(child_index, midpoint, segment.end)))
}

/// The bytes a worker still has to receive, if its range can be divided.
fn divisible(snapshot: &WorkerSnapshot) -> Option<u64> {
    let segment = &snapshot.segment;
    if !snapshot.ready || segment.complete || segment.is_unknown_size() || segment.end < segment.start {
        return None;
    }
    segment.size().checked_sub(segment.downloaded)
}

/// The range to divide next and the least each side must keep. Each worker
/// comes with its rate in bytes per second, once that has settled. `setup` is
/// what a new connection takes to be accepted.
pub(super) fn split_candidate<'a>(
    workers: impl Iterator<Item = (&'a WorkerSnapshot, Option<f64>)>,
    setup: Duration,
) -> Option<(u32, u64)> {
    // A new connection also needs a few round trips to reach its speed.
    let worthwhile = (3.0 * setup.as_secs_f64()).max(0.5);
    workers
        .filter_map(|(snapshot, rate)| {
            let remaining = divisible(snapshot)?;
            let (least, min_piece) = match rate.map(|rate| remaining as f64 / rate) {
                None => (MIN_UNMEASURED, MIN_SPLIT_SIZE),
                Some(left) if left < worthwhile => return None,
                Some(left) if left >= SLOW_REMAINDER => (0, MIN_SLOW_SPLIT_SIZE),
                Some(_) => (0, MIN_SPLIT_SIZE),
            };
            (remaining >= least.max(2 * min_piece))
                .then_some((remaining, std::cmp::Reverse(snapshot.segment.index), min_piece))
        })
        .max()
        .map(|(_, index, min_piece)| (index.0, min_piece))
}

/// Check ownership independently of segment IDs or persisted row order.
pub(super) fn validate_map(
    segments: &[Segment],
    total: Option<u64>,
    complete: bool,
) -> Result<(), DlmanError> {
    use super::refresh::invalid;
    if segments.is_empty() {
        return Err(invalid("Saved segment map is empty."));
    }
    if segments.len() == 1 && segments[0].start == 0 && segments[0].is_unknown_size() {
        if complete && !segments[0].complete {
            return Err(invalid("Cannot assemble an unfinished segment."));
        }
        return Ok(());
    }
    let mut ordered: Vec<_> = segments.iter().collect();
    ordered.sort_by_key(|segment| segment.start);
    let mut next = 0;
    let mut ids = std::collections::HashSet::new();
    for segment in ordered {
        if !ids.insert(segment.index)
            || segment.is_unknown_size()
            || segment.start != next
            || segment.end < segment.start
            || segment.downloaded > segment.size()
            || (complete && (!segment.complete || segment.downloaded != segment.size()))
        {
            return Err(invalid(
                "Saved segment boundaries or progress are inconsistent.",
            ));
        }
        next = segment
            .end
            .checked_add(1)
            .ok_or_else(|| invalid("Invalid segment end."))?;
    }
    if total.is_some_and(|total| total != next) {
        return Err(invalid(
            "Saved segment map does not cover the complete file.",
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "segmentation_tests.rs"]
mod tests;
