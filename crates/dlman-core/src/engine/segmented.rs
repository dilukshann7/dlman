//! Continuously scheduled ranges for a single DownloadTask.

use super::*;
use crate::engine::retry::{RetryDecision, RetryState, PROGRESS_RESET_BYTES};
use crate::engine::segmentation::{extended, split_candidate, Command, ExtendCommand, SplitCommand, WorkerSnapshot};
use crate::engine::supervision::{Observation, Pace, Problem, Supervisor};
use crate::engine::trial::{Situation, Trial};
use std::collections::{HashMap, HashSet};
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// Times a request is repeated after the server denied it although it has
/// served this file before, e.g. because it still counts a closed connection.
const MAX_DENIALS: u32 = 3;

struct ActiveWorker {
    commands: mpsc::Sender<Command>,
    snapshot: watch::Receiver<WorkerSnapshot>,
    stop: CancellationToken,
    pace: Pace,
    /// Whether it pauses reading; see `trial`.
    hold: watch::Sender<bool>,
}

impl ActiveWorker {
    fn answered(&self) -> bool {
        self.snapshot.borrow().answered
    }
}

/// Why the coordinator stopped a range that will be continued.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Handover {
    /// Another connection should take over.
    Replace(Problem),
    /// Other downloads need a connection to this host.
    Yield,
    /// The response of the range before it continues into this one.
    Absorb,
}

/// A range being handed to the open response of the one before it.
struct Absorption {
    donor: u32,
    neighbour: u32,
    /// `None` until the neighbour's own request has been withdrawn.
    reply: Option<oneshot::Receiver<Result<Option<Segment>, DlmanError>>>,
}

/// After a refusal, wait this long before dividing ranges for more requests.
const REFUSED_LATELY: Duration = Duration::from_secs(5);

/// Budget for a host that accepts none of the requests, whichever range asks.
const WHOLE_HOST: u32 = u32::MAX;

impl DownloadTask {
    pub(super) async fn publish_range_map(&self) -> Result<(), DlmanError> {
        let mut snapshot = self
            .db
            .load_download(self.download.id)
            .await?
            .ok_or(DlmanError::NotFound(self.download.id))?;
        snapshot.segments = self.download.segments.clone();
        snapshot.downloaded = self.total_downloaded.load(Ordering::Acquire);
        if self.paused.load(Ordering::Acquire) {
            snapshot.status = DownloadStatus::Paused;
        } else if self.download.status == DownloadStatus::Cancelled {
            snapshot.status = DownloadStatus::Cancelled;
        }
        let _ = self
            .event_tx
            .send(CoreEvent::DownloadUpdated { download: snapshot });
        Ok(())
    }

    pub(super) fn can_rebalance(&self) -> bool {
        self.segment_count > 1
            && self.download.supports_range
            && self.download.size.is_some_and(|size| size > 1024 * 1024)
            && url::Url::parse(&self.download.url)
                .is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
    }

    fn refresh_worker_snapshots(&mut self, active: &HashMap<u32, ActiveWorker>) {
        for (index, worker) in active {
            if let Some(segment) = self
                .download
                .segments
                .iter_mut()
                .find(|s| s.index == *index)
            {
                *segment = worker.snapshot.borrow().segment.clone();
            }
        }
        self.download.downloaded = self.total_downloaded.load(Ordering::Acquire);
    }

    fn spawn_range(
        &mut self,
        segment: Segment,
        stop: &CancellationToken,
        attention: &Arc<Notify>,
        active: &mut HashMap<u32, ActiveWorker>,
        tasks: &mut JoinSet<(u32, Result<crate::engine::SegmentResult, DlmanError>)>,
    ) {
        let index = segment.index;
        let (start, downloaded) = (segment.start, segment.downloaded);
        let fresh = downloaded == 0 && !segment.complete;
        let stop = stop.child_token();
        let (commands, receiver) = mpsc::channel(1);
        let (snapshot, updates) = watch::channel(WorkerSnapshot {
            segment: segment.clone(),
            ready: false,
            answered: false,
            reach: 0,
            limited: false,
            refused: false,
            at_end: false,
            answered_in: None,
        });
        let (hold, held) = watch::channel(false);
        let worker = SegmentWorker::new_with_credentials(
            self.download.id,
            segment,
            self.effective_url().to_string(),
            self.temp_dir.clone(),
            self.client.clone(),
            self.rate_limiter.clone(),
            self.db.clone(),
            self.event_tx.clone(),
            self.paused.clone(),
            self.cancelled.clone(),
            self.total_downloaded.clone(),
            self.credentials.clone(),
            self.download.cookies.clone(),
        )
        .with_http_context(
            self.download.size,
            self.download.etag.clone(),
            self.download.source_page_url.clone(),
            super::super::refresh::expects_html(&self.download.filename),
        )
        .with_route(self.route.clone(), self.host.clone())
        .with_user_agent(self.download.user_agent.clone())
        .with_logins(self.logins.clone())
        .with_hold(held)
        .with_resume_support(self.download.supports_range, self.download.last_modified.clone())
        .with_control(receiver, snapshot, stop.clone())
        .with_attention(attention.clone());
        let worker = if self.layout == crate::engine::scratch::Layout::InPlace {
            worker.in_place(&self.temp_dir, self.syncs.clone())
        } else {
            worker
        };
        // Only a fresh range at byte zero can continue the probe response.
        let opening = if index == 0 && start == 0 && fresh { self.opening.take() } else { None };
        let worker = match opening {
            Some(opening) => worker.with_opening(opening),
            None => worker,
        };
        active.insert(
            index,
            ActiveWorker {
                commands,
                snapshot: updates,
                stop,
                pace: Pace::new(Instant::now(), downloaded),
                hold,
            },
        );
        tasks.spawn(async move { (index, worker.run().await) });
    }

    /// Ask for one byte where a slow connection is, to learn whether the server
    /// would accept another one in its place. That then also reuses this one.
    fn check_replacement(&self, index: u32, position: u64) -> impl std::future::Future<Output = (u32, bool)> + Send + 'static {
        const PATIENCE: Duration = Duration::from_secs(15);
        let (client, route, logins) = (self.client.clone(), self.route.clone(), self.logins.clone());
        let (download, credentials) = (self.download.clone(), self.credentials.clone());
        let connection = self.host.connect();
        async move {
            let _connection = connection;
            let context = super::super::refresh::RequestContext {
                cookies: download.cookies.as_deref(),
                credentials: credentials.as_ref(),
                referrer: download.source_page_url.as_deref(),
                user_agent: download.user_agent.as_deref(),
                logins: Some(&logins),
            };
            let range = format!("bytes={position}-{position}");
            let etag = super::super::refresh::strong_etag(download.etag.as_deref());
            let request = async {
                let response = route.send(&client, reqwest::Method::GET, context, Some(&range), etag).await.ok()?;
                let accepted = response.status() == reqwest::StatusCode::PARTIAL_CONTENT;
                if response.content_length() == Some(1) {
                    let _ = response.bytes().await;
                }
                Some(accepted)
            };
            let accepted = tokio::time::timeout(PATIENCE, request).await.ok().flatten().unwrap_or(false);
            (index, accepted)
        }
    }

    /// Delay before repeating a denied request, growing up to the configured one.
    fn denial_delay(&self, denials: u32) -> Duration {
        Duration::from_secs(4u64.saturating_pow(denials))
            .min(Duration::from_secs(self.retry_delay_secs.into()))
    }

    /// The range that the open response of `donor`, which has delivered its own,
    /// should continue into. The alternative is to close it and to rely on a new
    /// request, which the server may answer late, slowly or not at all.
    /// One that is to deliver `alone` also replaces connections that work.
    fn next_for(
        &self,
        donor: &ActiveWorker,
        active: &HashMap<u32, ActiveWorker>,
        refusals: &HashMap<u32, u32>,
        alone: bool,
        now: Instant,
    ) -> Option<Segment> {
        let snapshot = donor.snapshot.borrow();
        let segment = &snapshot.segment;
        let neighbour = self.download.segments.iter().find(|next| Some(next.start) == segment.end.checked_add(1))?;
        extended(segment, neighbour, snapshot.reach)?;
        let rate = donor.pace.estimate(now, segment.downloaded).filter(|_| self.rate_limiter.is_unlimited());
        // What the neighbour has is received again: at most a second's worth, unless
        // the server refuses to send the rest of it. One that has just begun to
        // deliver alone does not show its rate yet.
        let cheap = neighbour.downloaded == 0 || refusals.contains_key(&neighbour.index)
            || alone && neighbour.downloaded <= neighbour.size() / 4
            || rate.is_some_and(|rate| neighbour.downloaded as f64 <= rate);
        let worthwhile = match active.get(&neighbour.index) {
            Some(next) if next.answered() && !alone => rate.is_some_and(|rate| {
                let theirs = next.pace.estimate(now, neighbour.downloaded).unwrap_or(0.0).max(1.0);
                let left = neighbour.size().saturating_sub(neighbour.downloaded) as f64 / theirs;
                theirs < rate / 4.0 && left > 2.0 * neighbour.size() as f64 / rate
            }),
            _ => cheap,
        };
        worthwhile.then(|| neighbour.clone())
    }

    /// Decide for ranges whose response goes on beyond their end.
    fn direct_open_responses(
        &self,
        active: &HashMap<u32, ActiveWorker>,
        handovers: &mut HashMap<u32, Handover>,
        absorption: &mut Option<Absorption>,
        refusals: &HashMap<u32, u32>,
        alone: Option<u32>,
        now: Instant,
    ) {
        if absorption.is_none() {
            for (index, donor) in active.iter().filter(|(_, worker)| worker.snapshot.borrow().at_end) {
                match self.next_for(donor, active, refusals, alone == Some(*index), now).filter(|_| self.can_rebalance()) {
                    Some(neighbour) => {
                        if let Some(next) = active.get(&neighbour.index) {
                            // Its request must be withdrawn first.
                            handovers.entry(neighbour.index).or_insert(Handover::Absorb);
                            next.stop.cancel();
                        }
                        *absorption = Some(Absorption { donor: *index, neighbour: neighbour.index, reply: None });
                        break;
                    }
                    None => { let _ = donor.commands.try_send(Command::Finish); }
                }
            }
        }
        let Some(waiting) = absorption.as_mut().filter(|a| a.reply.is_none() && !active.contains_key(&a.neighbour)) else {
            return;
        };
        let neighbour = self.download.segments.iter().find(|segment| segment.index == waiting.neighbour);
        let donor = active.get(&waiting.donor).filter(|donor| donor.snapshot.borrow().at_end);
        let sent = donor.zip(neighbour).is_some_and(|(donor, neighbour)| {
            let (reply, receiver) = oneshot::channel();
            let command = Command::Extend(ExtendCommand { neighbour: neighbour.clone(), reply });
            waiting.reply = Some(receiver);
            donor.commands.try_send(command).is_ok()
        });
        if !sent {
            *absorption = None;
        }
    }

    pub(super) async fn download_multi_segment(&mut self) -> Result<(), DlmanError> {
        let progress = self.spawn_progress_reporter();
        let result = self.run_range_pool().await;
        progress.abort();
        let _ = progress.await;
        result
    }

    async fn run_range_pool(&mut self) -> Result<(), DlmanError> {
        let limit = self.segment_count.max(1) as usize;
        let rebalance = self.can_rebalance();
        let stop = CancellationToken::new();
        let mut tasks = JoinSet::new();
        let mut active = HashMap::<u32, ActiveWorker>::new();
        let mut retries = HashMap::<u32, RetryState>::new();
        // Bytes of the whole download when a range's streak of failures began.
        let mut streaks = HashMap::<u32, u64>::new();
        // Refused requests of a range since it was last answered.
        let mut refusals = HashMap::<u32, u32>::new();
        // Refused ranges waiting for the connections that were accepted.
        let mut deferred = HashSet::<u32>::new();
        let mut last_refusal: Option<Instant> = None;
        let attention = Arc::new(Notify::new());
        // What a new connection takes to be accepted.
        let mut setup = Duration::ZERO;
        let mut handovers = HashMap::<u32, Handover>::new();
        let mut supervisor = Supervisor::new(Instant::now());
        let mut checks = JoinSet::<(u32, bool)>::new();
        let known = if rebalance { self.host.prefers_single() } else { Some(false) };
        let mut trial = Trial::new(Instant::now(), known, self.trial_after);
        // The connection that goes on alone.
        let mut keeper = None::<u32>;
        // Bytes that were received again.
        let mut repeated = 0u64;
        // The first refusal since a connection last delivered, and how long
        // refusals cost nothing while other requests are open.
        let mut unserved_since: Option<Instant> = None;
        let patience = Duration::from_secs(u64::from(self.max_retries) * u64::from(self.retry_delay_secs))
            .max(Duration::from_secs(20));
        // Whether the server has accepted a request for this file in this run. A
        // host known to limit connections may still count those of the last run.
        let mut served = self.opening.is_some()
            || (self.host.is_limited() && self.download.segments.iter().any(|s| s.downloaded > 0));
        // Bytes each range had when its current attempt started.
        let mut attempt_start = HashMap::<u32, u64>::new();
        let mut retry_at = HashMap::<u32, Instant>::new();
        let mut split_disabled = HashSet::<u32>::new();
        let mut next_index = self
            .download
            .segments
            .iter()
            .map(|s| s.index)
            .max()
            .and_then(|i| i.checked_add(1));
        let mut pending: Option<oneshot::Receiver<Result<Option<(Segment, Segment)>, DlmanError>>> =
            None;
        let mut pending_donor = None;
        let mut absorption: Option<Absorption> = None;
        let mut failure = None;
        let mut tick = tokio::time::interval(Duration::from_millis(100));

        loop {
            self.refresh_worker_snapshots(&active);
            if failure.is_none() {
                if self.paused.load(Ordering::Acquire) {
                    failure = Some(DlmanError::Paused);
                } else if self.cancelled.load(Ordering::Acquire) {
                    failure = Some(DlmanError::Cancelled);
                }
            }
            if failure.is_some() {
                self.cancelled.store(true, Ordering::Release);
                stop.cancel();
                if tasks.is_empty() {
                    break;
                }
            } else {
                let now = Instant::now();
                let limit = if trial.result() == Some(true) { 1 } else { self.host.allowance(limit) };
                if active.is_empty() {
                    for index in deferred.drain() {
                        retry_at.remove(&index);
                    }
                }
                // Before assigning waiting ranges: an open response may take one over.
                // One change to the map at a time, so replies cannot cross.
                if pending.is_none() {
                    let alone = keeper.filter(|_| trial.is_running() || trial.result() == Some(true));
                    self.direct_open_responses(&active, &mut handovers, &mut absorption, &refusals, alone, now);
                }
                // A split in flight reserves one slot until its acknowledgement.
                while !trial.is_running() && active.len() + usize::from(pending.is_some()) < limit {
                    let next = self
                        .download
                        .segments
                        .iter()
                        .find(|segment| {
                            !segment.complete
                                && !active.contains_key(&segment.index)
                                && absorption.as_ref().map_or(true, |a| a.neighbour != segment.index)
                                && retry_at
                                    .get(&segment.index)
                                    .map_or(true, |time| *time <= now)
                        })
                        .cloned();
                    let Some(segment) = next else {
                        break;
                    };
                    retry_at.remove(&segment.index);
                    deferred.remove(&segment.index);
                    attempt_start.insert(segment.index, segment.downloaded);
                    self.spawn_range(segment, &stop, &attention, &mut active, &mut tasks);
                }
                // Rates say nothing about connections while a limit slows them all.
                let unlimited = self.rate_limiter.is_unlimited();
                // A range that sits out a delay needs no connection meanwhile, but
                // a host that has just refused one should not be asked for more.
                let refused_lately = last_refusal.is_some_and(|at| now - at < REFUSED_LATELY);
                let waiting = self.download.segments.iter()
                    .filter(|segment| !segment.complete && !active.contains_key(&segment.index))
                    .count();
                // Each keeps its slot, or a host that refuses connections would
                // have the file divided ever finer.
                let idle = pending.is_none() && active.len() + waiting < limit
                    && !(refused_lately && waiting > 0);
                if !trial.is_over() && !trial.is_running() {
                    // Its response reaches the end of the file, and nothing before
                    // its range is missing.
                    keeper = self.download.segments.iter()
                        .filter(|segment| !segment.complete)
                        .min_by_key(|segment| segment.start)
                        .map(|segment| segment.index)
                        .filter(|index| active.get(index).is_some_and(|worker| {
                            let snapshot = worker.snapshot.borrow();
                            snapshot.ready && Some(snapshot.reach.saturating_add(1)) == self.download.size
                        }));
                }
                keeper = keeper.filter(|index| active.contains_key(index));
                if !trial.is_over() {
                    let bytes = self.total_downloaded.load(Ordering::Acquire);
                    trial.observe(Situation {
                        now,
                        bytes: bytes + repeated,
                        left: self.download.size.unwrap_or(0).saturating_sub(bytes),
                        keeper: keeper.is_some(),
                        undisturbed: unlimited && active.len() > 1 && handovers.is_empty()
                            && pending.is_none() && absorption.is_none()
                            && !self.host.is_limited() && active.values().all(ActiveWorker::answered),
                        unlimited,
                    });
                    if let Some(single) = trial.result() {
                        if single { info!("One connection is faster than several for {}", self.download.id); }
                        self.host.remember_single(single);
                    }
                }
                let alone = keeper.filter(|_| trial.is_running() || trial.result() == Some(true));
                for (index, worker) in &active {
                    let hold = alone.is_some_and(|keeper| keeper != *index);
                    worker.hold.send_if_modified(|held| std::mem::replace(held, hold) != hold);
                }
                let measured = unlimited && !trial.is_running();
                let idle = idle && !trial.is_running();
                let workers = active
                    .iter_mut()
                    .filter(|(index, _)| !handovers.contains_key(*index))
                    .map(|(index, worker)| {
                        let snapshot = worker.snapshot.borrow();
                        let segment = &snapshot.segment;
                        Observation {
                            index: *index,
                            pace: &mut worker.pace,
                            bytes: segment.downloaded,
                            remaining: if segment.is_unknown_size() { 0 } else {
                                segment.size().saturating_sub(segment.downloaded)
                            },
                            answered: snapshot.answered,
                            limited: snapshot.limited,
                        }
                    })
                    .collect();
                if let Some((index, problem)) = supervisor.inspect(now, workers, idle, measured) {
                    if problem == Problem::Slow && !self.host.is_limited() {
                        // It still delivers: give it up only for a better one. A
                        // host that counts connections would refuse the question.
                        if rebalance && checks.is_empty() {
                            let snapshot = active[&index].snapshot.borrow();
                            let position = snapshot.segment.start + snapshot.segment.downloaded;
                            checks.spawn(self.check_replacement(index, position));
                        }
                    } else if rebalance && pending_donor != Some(index) {
                        info!("Replacing connection of segment {} of {}: {:?}", index, self.download.id, problem);
                        handovers.insert(index, Handover::Replace(problem));
                        if problem == Problem::Slow { supervisor.replaced(index); }
                        active[&index].stop.cancel();
                    }
                }
                // Requests that are not answered yet may still be refused. Closing an
                // accepted one for them could leave nothing.
                let accepted = active.values().filter(|worker| worker.answered()).count();
                if rebalance && !trial.is_running() && accepted > limit && handovers.is_empty() {
                    let value = |worker: &ActiveWorker| {
                        let snapshot = worker.snapshot.borrow();
                        // A response that goes on beyond its range can deliver the
                        // rest although the server accepts nothing more.
                        let goes_on = snapshot.ready && snapshot.reach > snapshot.segment.end;
                        (goes_on, worker.pace.estimate(now, snapshot.segment.downloaded).unwrap_or(0.0))
                    };
                    let least = active
                        .iter()
                        .filter(|(index, worker)| {
                            worker.answered() && pending_donor != Some(**index) && alone != Some(**index)
                        })
                        .min_by(|(_, a), (_, b)| {
                            let (a, b) = (value(a), value(b));
                            a.0.cmp(&b.0).then(a.1.total_cmp(&b.1))
                        });
                    if let Some((index, worker)) = least {
                        handovers.insert(*index, Handover::Yield);
                        worker.stop.cancel();
                    }
                }
                let (answers, count) = active.values()
                    .filter_map(|worker| worker.snapshot.borrow().answered_in)
                    .fold((Duration::ZERO, 0), |(sum, count), time| (sum + time, count + 1));
                if count > 0 {
                    setup = answers / count;
                }
                // A request that is still waiting tells as well.
                let longest = active.values().filter(|worker| !worker.answered()).map(|worker| worker.pace.age(now)).max();
                let setup = setup.max(longest.unwrap_or_default());
                if rebalance && idle && absorption.is_none() {
                    let ramp = Duration::from_secs(1).max(4 * setup);
                    let workers: Vec<_> = active
                        .iter()
                        .filter(|(index, _)| !split_disabled.contains(*index) && !handovers.contains_key(*index))
                        .map(|(_, worker)| {
                            (worker.snapshot.borrow().clone(), worker.pace.settled_rate(now, ramp).filter(|_| measured))
                        })
                        .collect();
                    let candidate = split_candidate(workers.iter().map(|(snapshot, rate)| (snapshot, *rate)), setup);
                    if let (Some((donor, min_piece)), Some(child_index)) = (candidate, next_index) {
                        let (reply, receiver) = oneshot::channel();
                        if active[&donor]
                            .commands
                            .try_send(Command::Split(SplitCommand { child_index, min_piece, reply }))
                            .is_ok()
                        {
                            pending = Some(receiver);
                            pending_donor = Some(donor);
                            next_index = child_index.checked_add(1);
                        }
                    }
                }
                if tasks.is_empty()
                    && pending.is_none()
                    && absorption.is_none()
                    && self
                        .download
                        .segments
                        .iter()
                        .all(|segment| segment.complete)
                {
                    break;
                }
            }

            tokio::select! {
                checked = checks.join_next(), if !checks.is_empty() => {
                    match checked {
                        Some(Ok((index, true))) if failure.is_none() && pending_donor != Some(index) => {
                            if let Some(worker) = active.get(&index).filter(|_| !handovers.contains_key(&index)) {
                                info!("Replacing connection of segment {} of {}: {:?}", index, self.download.id, Problem::Slow);
                                handovers.insert(index, Handover::Replace(Problem::Slow));
                                supervisor.replaced(index);
                                worker.stop.cancel();
                            }
                        }
                        Some(Ok((_, false))) => supervisor.denied(Instant::now()),
                        _ => {}
                    }
                }
                _ = attention.notified() => {}
                answer = async {
                    match absorption.as_mut().and_then(|absorption| absorption.reply.as_mut()) {
                        Some(reply) => reply.await,
                        None => std::future::pending().await,
                    }
                } => {
                    let Absorption { donor, neighbour, .. } = absorption.take().expect("an answered absorption");
                    if !matches!(answer, Ok(Ok(Some(_)))) {
                        if let Some(donor) = active.get(&donor) {
                            let _ = donor.commands.try_send(Command::Finish);
                        }
                    }
                    if let Ok(Ok(Some(extended))) = answer {
                        retry_at.remove(&neighbour);
                        refusals.remove(&neighbour);
                        deferred.remove(&neighbour);
                        // Should a crash leave this file, a later range with the
                        // same number removes it before it starts.
                        let part = crate::engine::scratch::part_path(&self.temp_dir, self.download.id, neighbour);
                        let _ = tokio::fs::remove_file(part).await;
                        repeated += self.download.segments.iter()
                            .find(|segment| segment.index == neighbour)
                            .map_or(0, |segment| segment.downloaded);
                        self.download.segments.retain(|segment| segment.index != neighbour);
                        if let Some(segment) = self.download.segments.iter_mut().find(|s| s.index == donor) {
                            segment.end = segment.end.max(extended.end);
                        }
                        self.refresh_worker_snapshots(&active);
                        if let Err(error) = self.publish_range_map().await {
                            failure = Some(error);
                        }
                    }
                }
                acknowledgement = async { pending.as_mut().expect("guarded split receiver").await }, if pending.is_some() => {
                    pending = None;
                    let donor_index = pending_donor.take();
                    match acknowledgement {
                        Ok(Ok(Some((donor, child)))) => {
                            if let Some(segment) = self.download.segments.iter_mut().find(|s| s.index == donor.index) {
                                if segment.end != donor.end || segment.downloaded < donor.downloaded {
                                    *segment = donor;
                                }
                            }
                            self.download.segments.push(child);
                            self.refresh_worker_snapshots(&active);
                            self.download.segments.sort_by_key(|segment| segment.start);
                            if let Err(error) = self.publish_range_map().await {
                                failure = Some(error);
                            }
                        }
                        Ok(Err(error)) => {
                            // A rejected transaction leaves ownership unchanged.
                            // Finish this donor without further split attempts.
                            warn!("Segment split rejected: {}", error);
                            if let Some(index) = donor_index { split_disabled.insert(index); }
                        }
                        Ok(Ok(None)) | Err(_) => {}
                    }
                }
                joined = tasks.join_next(), if !tasks.is_empty() => {
                    match joined {
                        Some(Ok((index, result))) => {
                            let handover = handovers.remove(&index);
                            let mut answered = false;
                            let mut refused = false;
                            let mut delivered = false;
                            let mut rate = None;
                            if let Some(worker) = active.remove(&index) {
                                answered = worker.answered();
                                refused = worker.snapshot.borrow().refused;
                                if let Some(segment) = self.download.segments.iter_mut().find(|s| s.index == index) {
                                    *segment = worker.snapshot.borrow().segment.clone();
                                    rate = worker.pace.average(Instant::now(), segment.downloaded);
                                    delivered = attempt_start.get(&index).is_some_and(|start| segment.downloaded > *start);
                                }
                            }
                            // Only data shows that the host serves, not an answer.
                            if delivered || result.is_ok() {
                                supervisor.served(Instant::now(), rate);
                                unserved_since = None;
                            } else if refused {
                                unserved_since.get_or_insert_with(Instant::now);
                            }
                            if answered || delivered || result.is_ok() {
                                // The host serves this file, so ranges it denied
                                // before need not sit out their delays.
                                served = true;
                                retries.remove(&WHOLE_HOST);
                                streaks.remove(&WHOLE_HOST);
                                let refused = refusals.drain().map(|(index, _)| index);
                                if result.is_ok() {
                                    // The connection of this range is free now.
                                    refused.for_each(|index| { retry_at.remove(&index); });
                                } else {
                                    deferred.extend(refused);
                                }
                            }
                            match result {
                                Ok(_) => {}
                                Err(error) if failure.is_some() => { tracing::debug!("Worker drained: {}", error); }
                                Err(DlmanError::Paused) => failure = Some(DlmanError::Paused),
                                // The range stays in the map and is assigned again.
                                Err(DlmanError::Cancelled) if handover.is_some() => {
                                    if handover == Some(Handover::Replace(Problem::Unanswered)) {
                                        self.host.refused(None);
                                    }
                                }
                                Err(DlmanError::Cancelled) => failure = Some(DlmanError::Cancelled),
                                // The other connections still deliver: this one was too
                                // many, or its turn comes later. Never fail for it.
                                Err(error) if refused
                                    && error.may_concern_one_request()
                                    && active.values().any(ActiveWorker::answered) =>
                                {
                                    last_refusal = Some(Instant::now());
                                    if error.is_denial() {
                                        self.host.denied_excess();
                                    }
                                    if !error.is_retryable() {
                                        supervisor.denied(Instant::now());
                                    }
                                    let excess = self.host.refused(error.retry_after());
                                    tracing::debug!("Segment {} of {} was refused ({}); too many connections: {}",
                                        index, self.download.id, error, excess);
                                    if !excess {
                                        let refused = refusals.entry(index).or_default();
                                        retry_at.insert(index, Instant::now() + self.denial_delay(*refused));
                                        deferred.insert(index);
                                        *refused += 1;
                                    }
                                }
                                // A refusal says nothing about the file yet while other
                                // requests are open: refusals are answered first.
                                // After a while they count as failures all the same:
                                // requests to a dead host would keep each other alive.
                                Err(error) if refused && !active.is_empty()
                                    && error.may_concern_one_request()
                                    && unserved_since.map_or(true, |since| since.elapsed() < patience) =>
                                {
                                    last_refusal = Some(Instant::now());
                                    tracing::debug!("Segment {} of {} was denied ({}); waiting for the others",
                                        index, self.download.id, error);
                                    let refused = refusals.entry(index).or_default();
                                    retry_at.insert(index, Instant::now() + self.denial_delay(*refused));
                                    deferred.insert(index);
                                    *refused += 1;
                                }
                                Err(error) => {
                                    // A host that has just served us may still count the
                                    // closed connection. Ask again soon, whatever delay
                                    // it demands, before taking it at its word.
                                    let limited = matches!(error, DlmanError::Throttled { .. });
                                    let denied = refused && served && error.may_concern_one_request()
                                        && (!error.is_retryable()
                                            || limited && refusals.get(&index).map_or(true, |refused| *refused < MAX_DENIALS));
                                    let now = self
                                        .download
                                        .segments
                                        .iter()
                                        .find(|s| s.index == index)
                                        .map_or(0, |s| s.downloaded);
                                    let progress = now.saturating_sub(
                                        attempt_start.get(&index).copied().unwrap_or(now),
                                    );
                                    // Whether other ranges moved on during its failures.
                                    let mut advanced = false;
                                    let budget = if refused { WHOLE_HOST } else { index };
                                    let waits = refused && !delivered && error.is_denial() && self.waits_for_other_downloads(&error);
                                    let decision = if waits {
                                        RetryDecision::Retry(super::BUSY_HOST)
                                    } else if denied {
                                        let refused = refusals.entry(index).or_default();
                                        *refused += 1;
                                        if *refused <= MAX_DENIALS {
                                            RetryDecision::Retry(self.denial_delay(*refused - 1))
                                        } else {
                                            RetryDecision::GiveUp
                                        }
                                    } else {
                                        let total = self.total_downloaded.load(Ordering::Acquire);
                                        let before = streaks.get(&budget).copied().filter(|_| progress < PROGRESS_RESET_BYTES).unwrap_or(total);
                                        advanced = total.saturating_sub(before) >= PROGRESS_RESET_BYTES;
                                        streaks.insert(budget, before);
                                        self.after_failure(retries.entry(budget).or_default(), &error, progress)
                                    };
                                    // The file still arrives: this range can wait.
                                    let decision = match decision {
                                        RetryDecision::GiveUp if error.is_retryable()
                                            && (advanced || active.iter().any(|(index, worker)| {
                                                let start = attempt_start.get(index).copied().unwrap_or(u64::MAX);
                                                worker.snapshot.borrow().segment.downloaded > start
                                            })) =>
                                        {
                                            retries.remove(&budget);
                                            streaks.remove(&budget);
                                            deferred.insert(index);
                                            RetryDecision::Retry(Duration::from_secs(self.retry_delay_secs.max(1).into()))
                                        }
                                        decision => decision,
                                    };
                                    match decision {
                                        RetryDecision::Retry(wait) => {
                                            warn!(
                                                "Segment {} of {} interrupted ({}); retrying in {:.1}s",
                                                index, self.download.id, error, wait.as_secs_f64()
                                            );
                                            let time = Instant::now() + wait;
                                            retry_at.insert(index, time);
                                            // With nothing left to wait for, the ranges
                                            // denied alongside try again together with it.
                                            if active.is_empty() {
                                                retry_at.extend(deferred.drain().map(|index| (index, time)));
                                            }
                                        }
                                        RetryDecision::GiveUp => {
                                            failure = Some(error);
                                        }
                                    }
                                }
                            }
                        }
                        Some(Err(error)) => {
                            failure = Some(DlmanError::Unknown(format!("Segment task panicked: {}", error)));
                        }
                        None => {}
                    }
                }
                _ = tick.tick() => {}
            }
        }

        // Every worker is now stopped; loading only the range map avoids stale
        // metadata/status writes and recovers splits whose receiver disappeared.
        if let Some(saved) = self.db.load_download(self.download.id).await? {
            self.download.segments = saved.segments;
            self.download.size = saved.size;
        }
        self.reconcile_segments().await?;
        if matches!(&failure, Some(DlmanError::Paused))
            && !self.paused.load(Ordering::Acquire)
            && self.cancelled.load(Ordering::Acquire)
        {
            failure = Some(DlmanError::Cancelled);
        }
        if matches!(&failure, Some(DlmanError::Paused)) {
            self.download.status = DownloadStatus::Paused;
        } else if matches!(&failure, Some(DlmanError::Cancelled)) {
            self.download.status = DownloadStatus::Cancelled;
        }
        self.publish_range_map().await?;
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}
