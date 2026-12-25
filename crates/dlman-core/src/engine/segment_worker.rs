//! Segment worker - downloads a single segment to a temporary file
//!
//! Each segment worker is independent and writes to its own temp file.
//! On completion, all segment files are merged into the final file.

use crate::engine::rate_limiter::RateLimiter;
use crate::engine::persistence::DownloadDatabase;
use crate::error::DlmanError;
use super::host_gate::{Connection, HostShare};
use super::refresh::{invalid, parse_content_range, strong_etag, validate_response_for_file, RequestContext, Route};
use super::scratch::{in_place_path, part_path, Layout, SyncGroup};
use super::segmentation::{extended, split_tail, Command, ExtendCommand, SplitCommand, WorkerSnapshot};
use dlman_types::{CoreEvent, Segment};
use futures::StreamExt;
use reqwest::Client;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::fs::OpenOptions;
use tokio::io::{AsyncSeekExt, AsyncWriteExt, BufWriter};
use tokio::sync::{broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;
use tracing::info;
use uuid::Uuid;

#[cfg(test)]
#[path = "segment_worker_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "segment_write_bench.rs"]
mod write_bench;

// Tuned by the explicitly ignored disk benchmark in segment_write_bench.rs.
const SEGMENT_WRITE_BUFFER_SIZE: usize = 512 * 1024;
type SegmentFile = BufWriter<tokio::fs::File>;

/// The least a server may answer when more was requested.
const SMALLEST_PIECE: u64 = 64 * 1024;
/// How often a running range makes its progress durable.
const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(2);

/// Silence after which a range that can be resumed is requested again. Other
/// responses keep the client's longer read timeout.
const IDLE_LIMIT: Duration = Duration::from_secs(30);

/// A response opened by the coordinator's probe, continued by the first range.
pub(crate) struct Opening {
    pub response: reqwest::Response,
    /// The last byte the probe requested.
    pub end: u64,
    pub connection: Connection,
}

fn buffered_segment_file(file: tokio::fs::File) -> SegmentFile {
    BufWriter::with_capacity(SEGMENT_WRITE_BUFFER_SIZE, file)
}

/// Result of a segment download
pub struct SegmentResult {
    /// Final ownership and progress, including any acknowledged splits.
    pub segment: Segment,
    /// Path to the downloaded segment file
    pub path: PathBuf,
    /// Total size discovered during download (if previously unknown)
    pub discovered_size: Option<u64>,
}

/// A segment worker that downloads a byte range to a temporary file
pub struct SegmentWorker {
    download_id: Uuid,
    segment: Segment,
    url: String,
    route: Arc<Route>,
    host: Option<Arc<HostShare>>,
    temp_file_path: PathBuf,
    layout: Layout,
    syncs: Arc<SyncGroup>,
    /// A checkpoint being made durable while the response is still read.
    saving: Option<tokio::task::JoinHandle<Result<(), DlmanError>>>,
    client: Client,
    rate_limiter: RateLimiter,
    db: DownloadDatabase,
    event_tx: broadcast::Sender<CoreEvent>,
    paused: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    downloaded_bytes: Arc<AtomicU64>,
    /// Optional credentials for authenticated downloads
    credentials: Option<(String, String)>, // (username, password)
    /// For other sites that redirects lead to.
    logins: Arc<super::refresh::Logins>,
    /// Optional browser cookies for session-based authentication
    cookies: Option<String>,
    expected_total: Option<u64>,
    etag: Option<String>,
    last_modified: Option<String>,
    /// Whether the server is known to serve ranges. Without them, an
    /// interrupted transfer can only start over.
    supports_range: bool,
    referrer: Option<String>,
    user_agent: Option<String>,
    allow_html: bool,
    commands: Option<mpsc::Receiver<Command>>,
    snapshot: Option<watch::Sender<WorkerSnapshot>>,
    stop: CancellationToken,
    ready: bool,
    answered: bool,
    /// A request was sent and not accepted yet.
    asking: bool,
    /// The last byte the open response delivers.
    reach: u64,
    limited: bool,
    refused: bool,
    at_end: bool,
    answered_in: Option<std::time::Duration>,
    /// Wakes the coordinator when this worker waits for a decision.
    attention: Option<Arc<tokio::sync::Notify>>,
    /// While true, nothing is read from the response.
    held: Option<watch::Receiver<bool>>,
    /// This worker already checked that the server's file is the saved one.
    verified: bool,
    /// Validators other than the saved ones that turned out to be of the same file.
    verified_as: Option<(Option<String>, Option<String>)>,
    discovered_size: Option<u64>,
    opening: Option<Opening>,
}

impl SegmentWorker {
    /// Create a new segment worker
    pub fn new(
        download_id: Uuid,
        segment: Segment,
        url: String,
        temp_dir: PathBuf,
        client: Client,
        rate_limiter: RateLimiter,
        db: DownloadDatabase,
        event_tx: broadcast::Sender<CoreEvent>,
        paused: Arc<AtomicBool>,
        cancelled: Arc<AtomicBool>,
        downloaded_bytes: Arc<AtomicU64>,
    ) -> Self {
        Self::new_with_credentials(
            download_id, segment, url, temp_dir, client, rate_limiter, db, event_tx,
            paused, cancelled, downloaded_bytes, None, None,
        )
    }
    
    /// Create a new segment worker with credentials and cookies
    pub fn new_with_credentials(
        download_id: Uuid,
        segment: Segment,
        url: String,
        temp_dir: PathBuf,
        client: Client,
        rate_limiter: RateLimiter,
        db: DownloadDatabase,
        event_tx: broadcast::Sender<CoreEvent>,
        paused: Arc<AtomicBool>,
        cancelled: Arc<AtomicBool>,
        downloaded_bytes: Arc<AtomicU64>,
        credentials: Option<(String, String)>,
        cookies: Option<String>,
    ) -> Self {
        let temp_file_path = part_path(&temp_dir, download_id, segment.index);
        
        Self {
            download_id,
            segment,
            route: Arc::new(Route::new(&url)),
            host: None,
            url,
            temp_file_path,
            layout: Layout::Parts,
            syncs: Arc::default(),
            saving: None,
            client,
            rate_limiter,
            db,
            event_tx,
            paused,
            cancelled,
            downloaded_bytes,
            credentials,
            logins: Default::default(),
            cookies,
            expected_total: None,
            etag: None,
            last_modified: None,
            supports_range: true,
            referrer: None,
            user_agent: None,
            allow_html: false,
            commands: None,
            snapshot: None,
            stop: CancellationToken::new(),
            ready: false,
            answered: false,
            asking: false,
            reach: 0,
            limited: false,
            refused: false,
            at_end: false,
            answered_in: None,
            attention: None,
            held: None,
            verified: false,
            verified_as: None,
            discovered_size: None,
            opening: None,
        }
    }
    
    pub fn with_http_context(mut self, total: Option<u64>, etag: Option<String>, referrer: Option<String>, allow_html: bool) -> Self {
        self.expected_total = total;
        self.etag = etag;
        self.referrer = referrer;
        self.allow_html = allow_html;
        self
    }

    pub(super) fn with_user_agent(mut self, user_agent: Option<String>) -> Self {
        self.user_agent = user_agent;
        self
    }

    pub(super) fn with_attention(mut self, attention: Arc<tokio::sync::Notify>) -> Self {
        self.attention = Some(attention);
        self
    }

    pub(super) fn with_hold(mut self, held: watch::Receiver<bool>) -> Self {
        self.held = Some(held);
        self
    }

    pub(super) fn with_logins(mut self, logins: Arc<super::refresh::Logins>) -> Self {
        self.logins = logins;
        self
    }

    /// Use the job's resolved address and its share of the host's connections.
    pub(super) fn with_route(mut self, route: Arc<Route>, host: Arc<HostShare>) -> Self {
        self.route = route;
        self.host = Some(host);
        self
    }

    /// What the probe learned about resuming this file.
    pub(crate) fn with_resume_support(mut self, supports_range: bool, last_modified: Option<String>) -> Self {
        self.supports_range = supports_range;
        self.last_modified = last_modified;
        self
    }

    /// Write into the job's shared in-place file at this range's offset.
    pub(crate) fn in_place(mut self, temp_dir: &std::path::Path, syncs: Arc<SyncGroup>) -> Self {
        self.layout = Layout::InPlace;
        self.syncs = syncs;
        self.temp_file_path = in_place_path(temp_dir, self.download_id);
        self
    }

    /// Continue the coordinator's probe response instead of opening a request.
    /// It is used only while this range starts at byte zero with no data.
    pub(crate) fn with_opening(mut self, opening: Opening) -> Self {
        self.opening = Some(opening);
        self
    }

    /// File offset of this range's first byte.
    fn base(&self) -> u64 {
        match self.layout {
            Layout::Parts => 0,
            Layout::InPlace => self.segment.start,
        }
    }

    pub(super) fn with_control(
        mut self,
        commands: mpsc::Receiver<Command>,
        snapshot: watch::Sender<WorkerSnapshot>,
        stop: CancellationToken,
    ) -> Self {
        self.commands = Some(commands);
        self.snapshot = Some(snapshot);
        self.stop = stop;
        self
    }

    fn publish_snapshot(&self) {
        if let Some(snapshot) = &self.snapshot {
            snapshot.send_replace(WorkerSnapshot {
                segment: self.segment.clone(),
                ready: self.ready,
                answered: self.answered,
                reach: self.reach,
                limited: self.limited,
                refused: self.refused,
                at_end: self.at_end,
                answered_in: self.answered_in,
            });
        }
    }

    fn stop_error(&self) -> Option<DlmanError> {
        if self.paused.load(Ordering::Acquire) {
            // The manager must reject resume once this worker begins draining.
            // Before this point clearing `paused` still resumes the live request.
            self.cancelled.store(true, Ordering::Release);
            Some(DlmanError::Paused)
        } else if self.cancelled.load(Ordering::Acquire) || self.stop.is_cancelled() {
            Some(DlmanError::Cancelled)
        } else {
            None
        }
    }

    /// Make every accepted byte durable. Settles a checkpoint in progress first,
    /// so an older one can never overwrite the state saved next.
    async fn sync(&mut self, file: &mut SegmentFile) -> Result<(), DlmanError> {
        self.finish_saving().await?;
        file.flush().await?;
        self.syncs.sync(file.get_ref()).await?;
        Ok(())
    }

    async fn checkpoint(&mut self, file: &mut SegmentFile) -> Result<(), DlmanError> {
        self.sync(file).await?;
        self.save_progress().await
    }

    /// Checkpoint the bytes accepted so far without waiting for the disk, which
    /// would leave the socket unread and close its receive window.
    async fn begin_checkpoint(&mut self, file: &mut SegmentFile) -> Result<(), DlmanError> {
        self.finish_saving().await?;
        file.flush().await?;
        let handle = file.get_ref().try_clone().await?;
        let (syncs, db) = (self.syncs.clone(), self.db.clone());
        let (id, index, downloaded) = (self.download_id, self.segment.index, self.segment.downloaded);
        self.saving = Some(tokio::spawn(async move {
            syncs.sync(&handle).await?;
            db.update_segment_progress(id, index, downloaded, false).await
        }));
        Ok(())
    }

    async fn finish_saving(&mut self) -> Result<(), DlmanError> {
        match self.saving.take() {
            Some(saving) => saving.await.map_err(std::io::Error::other)?,
            None => Ok(()),
        }
    }

    async fn complete_segment(&mut self, file: &mut SegmentFile) -> Result<(), DlmanError> {
        // Completion becomes visible only after all accepted bytes are durable.
        self.sync(file).await?;
        self.segment.complete = true;
        self.save_progress().await
    }

    async fn handle_command(
        &mut self,
        file: &mut SegmentFile,
        command: Command,
        rollback_checkpoint: &mut u64,
    ) -> Result<(), DlmanError> {
        match command {
            Command::Split(command) => self.handle_split(file, command, rollback_checkpoint).await,
            Command::Extend(command) => {
                self.handle_extend(command).await;
                Ok(())
            }
            Command::Finish => Ok(()),
        }
    }

    /// The range is finished, but its response goes on. A flowing response is
    /// worth more than a new request, so ask the coordinator whether to go on
    /// into the next range. Returns whether the range has grown.
    async fn wait_for_more(
        &mut self,
        file: &mut SegmentFile,
        rollback_checkpoint: &mut u64,
    ) -> Result<bool, DlmanError> {
        const PATIENCE: std::time::Duration = std::time::Duration::from_secs(5);
        let Some(attention) = self.attention.clone().filter(|_| self.ready && self.commands.is_some()) else {
            return Ok(false);
        };
        let finished = self.segment.end;
        self.at_end = true;
        self.publish_snapshot();
        attention.notify_one();
        let deadline = tokio::time::sleep(PATIENCE);
        tokio::pin!(deadline);
        let mut control_tick = tokio::time::interval(std::time::Duration::from_millis(100));
        while self.segment.end == finished {
            tokio::select! {
                _ = &mut deadline => break,
                // Stopped or not, this range is complete.
                _ = control_tick.tick() => if self.stop_error().is_some() { break },
                command = async {
                    match &mut self.commands {
                        Some(commands) => commands.recv().await,
                        None => None,
                    }
                } => match command {
                    None | Some(Command::Finish) => break,
                    Some(command) => self.handle_command(file, command, rollback_checkpoint).await?,
                },
            }
        }
        self.at_end = false;
        self.publish_snapshot();
        Ok(self.segment.end != finished)
    }

    /// Take over the next range. Only its ownership changes, so nothing needs to
    /// be synced: saved progress still describes durable bytes.
    async fn handle_extend(&mut self, command: ExtendCommand) {
        let result = async {
            if !self.ready || self.stop_error().is_some() {
                return Ok(None);
            }
            let Some(extended) = extended(&self.segment, &command.neighbour, self.reach) else {
                return Ok(None);
            };
            self.db.absorb_segment(self.download_id, &self.segment, &extended, &command.neighbour).await?;
            // What it had is received again.
            self.downloaded_bytes.fetch_sub(command.neighbour.downloaded, Ordering::AcqRel);
            self.segment = extended.clone();
            self.publish_snapshot();
            Ok(Some(extended))
        }.await;
        let _ = command.reply.send(result);
    }

    async fn handle_split(
        &mut self,
        file: &mut SegmentFile,
        command: SplitCommand,
        rollback_checkpoint: &mut u64,
    ) -> Result<(), DlmanError> {
        let result = async {
            if !self.ready || self.stop_error().is_some() {
                return Ok(None);
            }
            let Some((donor, child)) = split_tail(&self.segment, command.child_index, command.min_piece) else {
                return Ok(None);
            };
            if self.layout == Layout::Parts {
                // An earlier range with this number may have left its file behind
                // in a crash. The child would take those bytes for its own.
                let path = self.temp_file_path.with_file_name(
                    part_path(std::path::Path::new(""), self.download_id, child.index),
                );
                match tokio::fs::remove_file(path).await {
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Ok(None),
                    _ => {}
                }
            }
            // This is a write boundary: no bytes can cross into the child while
            // the donor checkpoint and its new ownership map are committed.
            self.sync(file).await?;
            self.db.split_segment(self.download_id, &self.segment, &donor, &child).await?;
            self.segment = donor.clone();
            *rollback_checkpoint = donor.downloaded;
            self.publish_snapshot();
            Ok(Some((donor, child)))
        }.await;
        // A lost acknowledgement cannot undo a committed split. The coordinator
        // drains workers and reloads the persistent map on every terminal path.
        match result {
            // Disk failures must terminate the worker. Dropping the reply lets
            // the coordinator drain it through the ordinary worker-error path.
            Err(error @ DlmanError::Io(_)) => Err(error),
            result => {
                let _ = command.reply.send(result);
                Ok(())
            }
        }
    }

    async fn rollback_attempt(&mut self, file: &mut SegmentFile, original: u64) -> Result<(), DlmanError> {
        // Drain before truncating so rejected bytes cannot be flushed back later.
        self.finish_saving().await?;
        file.flush().await?;
        if self.layout == Layout::Parts {
            // Lower the saved progress first: a crash in between must not leave a
            // record of bytes that the file no longer has.
            self.db.update_segment_progress(self.download_id, self.segment.index, original, false).await?;
            file.get_mut().set_len(original).await?;
        }
        // In place, rejected bytes stay inside this range and are overwritten.
        file.seek(std::io::SeekFrom::Start(self.base() + original)).await?;
        self.downloaded_bytes.fetch_sub(self.segment.downloaded - original, Ordering::AcqRel);
        self.segment.downloaded = original;
        self.checkpoint(file).await?;
        self.publish_snapshot();
        Ok(())
    }

    async fn checkpoint_interrupted(
        &mut self,
        file: &mut SegmentFile,
        original: u64,
    ) -> Result<(), DlmanError> {
        // Keep a known-safe retry boundary when a response fails before validated EOF.
        if !self.segment.is_unknown_size() && self.segment.downloaded == self.segment.size() {
            self.rollback_attempt(file, original).await
        } else {
            self.checkpoint(file).await?;
            self.publish_snapshot();
            Ok(())
        }
    }

    /// Run the segment download
    pub async fn run(mut self) -> Result<SegmentResult, DlmanError> {
        let result = loop {
            match self.request_range().await {
                Ok(None) => continue,
                Ok(Some(result)) => break Ok(result),
                Err(error) => break Err(error),
            }
        };
        // A checkpoint must not land after the coordinator reuses this range.
        let _ = self.finish_saving().await;
        self.ready = false;
        // The server may accept the first request of a range and refuse the next,
        // which then says no more than a refusal of the first would.
        self.answered &= !self.asking;
        self.refused = self.asking;
        self.publish_snapshot();
        result
    }

    /// Bytes to compare the server's file with: this range's own, or those of the
    /// range that has saved most.
    async fn saved_range(&self, own: u64) -> Result<Option<(PathBuf, u64, Segment)>, DlmanError> {
        if own > 0 {
            return Ok(Some((self.temp_file_path.clone(), self.base(), self.segment.clone())));
        }
        let saved = self.db.load_download(self.download_id).await?.map(|saved| saved.segments).unwrap_or_default();
        Ok(saved.into_iter().max_by_key(|segment| segment.downloaded).filter(|segment| segment.downloaded > 0).map(|segment| {
            match self.layout {
                Layout::InPlace => (self.temp_file_path.clone(), segment.start, segment),
                Layout::Parts => (self.temp_file_path.with_file_name(
                    format!("{}_segment_{}.part", self.download_id, segment.index)), 0, segment),
            }
        }))
    }

    /// Request what is missing and store the answer. Returns `None` if the server
    /// chose to answer only the first part of it.
    async fn request_range(&mut self) -> Result<Option<SegmentResult>, DlmanError> {
        info!(
            "Starting segment {} for download {} (bytes {}-{})",
            self.segment.index, self.download_id, self.segment.start, self.segment.end
        );
        
        if self.segment.end < self.segment.start { return Err(invalid("Saved segment boundaries are inconsistent.")); }
        
        // Check if segment is already complete
        if self.segment.complete {
            info!("Segment {} already complete", self.segment.index);
            return Ok(Some(SegmentResult {
                segment: self.segment.clone(),
                path: self.temp_file_path.clone(),
                discovered_size: None,
            }));
        }
        
        // Open or create temp file. The coordinator creates an in-place file
        // at its final length; a missing one means the partial data is gone.
        let mut file = match OpenOptions::new()
            .create(self.layout == Layout::Parts)
            .write(true)
            .read(true)
            .open(&self.temp_file_path)
            .await
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(invalid("Required partial download data is missing."));
            }
            Err(error) => return Err(error.into()),
        };

        // Check existing file size for resume
        // For unknown size segments, we always resume from whatever we have
        let file_length = file.metadata().await?.len();
        let existing_size = match self.layout {
            Layout::Parts => file_length,
            // Neighbouring ranges share the file, so only checkpointed progress
            // is known to belong to this range.
            Layout::InPlace => {
                if self.segment.is_unknown_size() || file_length <= self.segment.end {
                    return Err(invalid("In-place download file is shorter than its ranges; data was preserved."));
                }
                self.segment.downloaded
            }
        };
        if existing_size < self.segment.downloaded || (!self.segment.is_unknown_size() && existing_size > self.segment.size()) {
            return Err(invalid("Partial segment length is inconsistent; file was preserved."));
        }
        if existing_size > self.segment.downloaded {
            self.downloaded_bytes.fetch_add(existing_size - self.segment.downloaded, Ordering::AcqRel);
        }
        self.segment.downloaded = existing_size;
        file.seek(std::io::SeekFrom::Start(self.base() + existing_size)).await?;
        if existing_size > 0 {
            info!(
                "Resuming segment {} from byte {}",
                self.segment.index, existing_size
            );
        }
        let mut file = buffered_segment_file(file);
        // Commands are not read before the next response is accepted.
        self.ready = false;
        self.reach = 0;
        // Reconciliation is normally done by the coordinator, but standalone
        // workers also account for bytes written after the last saved checkpoint.
        self.publish_snapshot();
        let mut rollback_checkpoint = existing_size;
        let mut control_tick = tokio::time::interval(std::time::Duration::from_millis(100));
        if let Some(error) = self.stop_error() {
            self.checkpoint(&mut file).await?;
            return Err(error);
        }
        
        // A fresh first range continues the probe response, saving a round trip.
        let mut opening = self
            .opening
            .take()
            .filter(|_| self.segment.start == 0 && existing_size == 0);
        // Calculate actual byte range to download
        let end_byte = opening.as_ref().map_or(self.segment.end, |opening| opening.end);
        let unknown_size = end_byte == u64::MAX;
        // Full on disk but not complete in SQLite: this may be a crash after the last
        // write and before HTTP body validation. Replay this range, not its neighbours.
        let replay = !unknown_size && existing_size == self.segment.size();
        let offset = if replay { 0 } else { self.segment.downloaded };
        let start_byte = self.segment.start.checked_add(offset).ok_or_else(|| invalid("Invalid segment offset."))?;
        
        // Build HTTP request
        // For unknown size (end = MAX), use open-ended range "bytes=N-"
        // For known size, use "bytes=N-M"
        let mut range = if unknown_size {
            if start_byte == 0 { None } else { Some(format!("bytes={start_byte}-")) }
        } else { Some(format!("bytes={start_byte}-{end_byte}")) };
        // Apply credentials if available (HTTP Basic Auth).
        // Apply browser cookies if available (session-based auth).
        // Redirect handling scopes both to their original origin.
        let mut verification_etag = self.etag.clone();
        let mut verified_total = None;
        let mut sampled = self.verified;
        let mut compared = false;
        // The server cannot resume, so its answer replaces the saved bytes.
        let mut restart = false;
        // Owned copies: a stop request checkpoints while a request is pending.
        let (client, route, cookies, credentials, referrer, user_agent, logins) = (
            self.client.clone(), self.route.clone(), self.cookies.clone(),
            self.credentials.clone(), self.referrer.clone(), self.user_agent.clone(), self.logins.clone(),
        );
        let context = RequestContext {
            cookies: cookies.as_deref(),
            credentials: credentials.as_ref(),
            referrer: referrer.as_deref(),
            user_agent: user_agent.as_deref(),
            logins: Some(&logins),
        };
        self.asking = true;
        let mut connection = match &opening {
            Some(_) => None,
            None => self.host.as_ref().map(|host| host.connect()),
        };
        let asked = opening.is_none().then(tokio::time::Instant::now);
        // The last byte this response delivers.
        let mut response_end = end_byte;
        let (response, expected_body) = loop {
            let response = if let Some(opened) = opening.take() {
                connection = Some(opened.connection);
                opened.response
            } else {
                let request = route.send(
                    &client,
                    reqwest::Method::GET,
                    context,
                    range.as_deref(),
                    strong_etag(verification_etag.as_deref()),
                );
                tokio::pin!(request);
                loop {
                    tokio::select! {
                        result = &mut request => break result?,
                        _ = control_tick.tick() => {
                            if let Some(error) = self.stop_error() {
                                self.checkpoint(&mut file).await?;
                                return Err(error);
                            }
                        }
                    }
                }
            };

            // Check response status
            let status = response.status();
            if status.as_u16() == 401 || status.as_u16() == 403 {
                return Err(super::refresh::login_required(&response, &self.url));
            }
            if matches!(status.as_u16(), 429 | 503) {
                return Err(DlmanError::Throttled {
                    status: status.as_u16(),
                    retry_after: super::retry::retry_after_header(&response),
                });
            }
            if !status.is_success() && status.as_u16() != 206 {
                return Err(DlmanError::ServerError {
                    status: status.as_u16(),
                    message: format!("Failed to download segment {}", self.segment.index),
                });
            }

            validate_response_for_file(&response, self.allow_html)?;
            let response_etag = response
                .headers()
                .get(reqwest::header::ETAG)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            if let (Some(expected), Some(actual)) = (
                strong_etag(verification_etag.as_deref()),
                strong_etag(
                    response
                        .headers()
                        .get(reqwest::header::ETAG)
                        .and_then(|v| v.to_str().ok()),
                ),
            ) {
                if expected != actual {
                    return Err(invalid(
                        "Download resource changed; partial data was preserved.",
                    ));
                }
            }
            let expected_body;
            let mut response_total = None;
            if status == reqwest::StatusCode::PARTIAL_CONTENT {
                // Try Content-Range first (for 206 responses): "bytes 0-X/12345".
                let content_range = response
                    .headers()
                    .get(reqwest::header::CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| invalid("Missing Content-Range; partial data was preserved."))
                    .and_then(parse_content_range);
                // Such a server may still send the whole file properly.
                if content_range.is_err() && !self.supports_range && self.segment.start == 0 && range.take().is_some() {
                    continue;
                }
                let (actual_start, actual_end, total) = content_range?;
                let wanted_end = if unknown_size { total - 1 } else { end_byte };
                // Some servers limit how much one response carries. The rest is
                // requested next, unless the pieces are uselessly small.
                let limited = actual_end < wanted_end
                    && actual_end.saturating_sub(actual_start) + 1 >= SMALLEST_PIECE;
                if actual_start != start_byte
                    || (actual_end != wanted_end && !limited)
                    || self
                        .expected_total
                        .is_some_and(|expected| expected != total)
                    || verified_total.is_some_and(|expected| expected != total)
                {
                    return Err(invalid(
                        "Server returned a different byte range or file size.",
                    ));
                }
                expected_body = Some(actual_end - actual_start + 1);
                response_end = actual_end;
                response_total = Some(total);
                if unknown_size {
                    self.segment.end = total - 1;
                    self.discovered_size = Some(total);
                }
            } else if status == reqwest::StatusCode::OK
                && self.segment.start == 0
                && (start_byte == 0 || !self.supports_range)
            {
                // Try Content-Length for 200 OK responses (full content).
                // A full response is safe only for a fresh, whole-file segment,
                // or to start one over where resuming is impossible.
                let length = response.content_length();
                if !unknown_size
                    && (length != Some(self.segment.size())
                        || self
                            .expected_total
                            .is_some_and(|total| total != self.segment.size()))
                {
                    return Err(DlmanError::RangeIgnored);
                }
                restart = start_byte > 0;
                expected_body = length;
                if unknown_size {
                    if let Some(total) = length.filter(|n| *n > 0) {
                        self.segment.end = total - 1;
                        self.discovered_size = Some(total);
                    }
                }
            } else {
                return Err(DlmanError::RangeIgnored);
            }
            let confirmed_etag = strong_etag(verification_etag.as_deref())
                .zip(strong_etag(response_etag.as_deref()))
                .is_some_and(|(expected, actual)| expected == actual);
            // The same modification time and size identify the file as well.
            let confirmed_date = self.expected_total.is_some()
                && self.last_modified.as_deref().is_some_and(|expected| {
                    response.headers().get(reqwest::header::LAST_MODIFIED)
                        .is_some_and(|actual| actual.as_bytes() == expected.as_bytes())
                });
            // A validated 200 here replaces the entire file; no old bytes will be
            // retained. A bounded 206 still needs the usual identity/sample checks.
            let whole_file_replay = (replay || restart) && status == reqwest::StatusCode::OK;
            // Other validators than the saved ones: the file may have been replaced,
            // or this copy of it is only labelled differently. Its bytes tell, also
            // for a range without data and one that was verified before.
            let response_date = response.headers().get(reqwest::header::LAST_MODIFIED)
                .and_then(|value| value.to_str().ok()).map(str::to_owned);
            let differs = |saved: &Option<String>, now: &Option<String>| {
                let plain = |value: &str| value.trim_start_matches("W/").to_owned();
                saved.as_deref().zip(now.as_deref()).is_some_and(|(saved, now)| plain(saved) != plain(now))
            };
            let relabelled = !confirmed_etag && !confirmed_date
                && status == reqwest::StatusCode::PARTIAL_CONTENT
                && (differs(&self.etag, &response_etag) || differs(&self.last_modified, &response_date));
            let seen = Some((response_etag.clone(), response_date));
            let anchor = if relabelled && !compared && seen != self.verified_as {
                self.saved_range(existing_size).await?
            } else if existing_size > 0 && !sampled && !relabelled && !confirmed_etag && !confirmed_date && !whole_file_replay {
                Some((self.temp_file_path.clone(), self.base(), self.segment.clone()))
            } else {
                None
            };
            if let Some((path, base, segment)) = anchor {
                let total = response_total
                    .ok_or_else(|| invalid("Cannot verify the resumed file size."))?;
                // Release the transfer response before sample requests so verification
                // uses this worker's connection slot. Reopen only after verification.
                drop(response);
                let verifier = super::refresh::PartialVerification {
                    client: &client,
                    route: &route,
                    context,
                    allow_html: self.allow_html,
                };
                let sample_etag = strong_etag(verification_etag.as_deref())
                    .or_else(|| strong_etag(response_etag.as_deref()))
                    .map(str::to_owned);
                let verification = verifier.verify(&path, base, &segment, total, sample_etag);
                tokio::pin!(verification);
                verification_etag = loop {
                    tokio::select! {
                        result = &mut verification => break result?,
                        _ = control_tick.tick() => {
                            if let Some(error) = self.stop_error() {
                                self.checkpoint(&mut file).await?;
                                return Err(error);
                            }
                        }
                    }
                };
                verified_total = Some(total);
                sampled = true;
                if relabelled {
                    compared = true;
                    self.verified_as = seen;
                }
                continue;
            }
            break (response, expected_body);
        };
        if let Some(connection) = &mut connection {
            connection.serving();
        }
        self.answered = true;
        self.asking = false;
        self.answered_in = asked.map(|asked| asked.elapsed());
        self.verified = true;
        if replay || restart {
            // Leave the scratch bytes untouched on auth/identity/range failures. Once
            // validated headers arrive, persist the rewind *before* truncation: a
            // crash between the two steps still leaves a recoverable incomplete row.
            self.db.update_segment_progress(self.download_id, self.segment.index, 0, false).await?;
            self.rollback_attempt(&mut file, 0).await?;
            rollback_checkpoint = 0;
        }
        if let Some(total) = self.discovered_size {
            self.db.record_discovered_size(self.download_id, self.segment.index, total).await?;
            self.expected_total = Some(total);
        }
        self.ready = !unknown_size && response.status() == reqwest::StatusCode::PARTIAL_CONTENT;
        self.reach = if self.ready { response_end } else { 0 };
        self.publish_snapshot();
        let mut received = 0u64;

        // Stream and write chunks
        let mut stream = response.bytes_stream();
        let mut last_checkpoint = tokio::time::Instant::now();
        let mut last_received = tokio::time::Instant::now();
        let mut last_event_emit = tokio::time::Instant::now();
        
        'response: loop {
            let chunk_result = tokio::select! {
                _ = control_tick.tick() => {
                    if let Some(error) = self.stop_error() {
                        self.checkpoint_interrupted(&mut file, rollback_checkpoint).await?;
                        return Err(error);
                    }
                    if self.saving.as_ref().is_some_and(|saving| saving.is_finished()) {
                        self.finish_saving().await?;
                    }
                    if self.ready && last_received.elapsed() >= IDLE_LIMIT {
                        self.checkpoint_interrupted(&mut file, rollback_checkpoint).await?;
                        return Err(DlmanError::Timeout);
                    }
                    continue;
                }
                Some(command) = async {
                    match &mut self.commands {
                        Some(commands) => commands.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    self.handle_command(&mut file, command, &mut rollback_checkpoint).await?;
                    continue;
                }
                chunk = stream.next() => match chunk {
                    Some(chunk) => chunk,
                    None => break,
                },
            };
            // Check cancellation and pause before processing another chunk.
            // Pausing saves progress and closes the response for a later resume.
            if let Some(error) = self.stop_error() {
                self.checkpoint_interrupted(&mut file, rollback_checkpoint).await?;
                return Err(error);
            }

            let chunk = match chunk_result {
                Ok(chunk) => chunk,
                Err(error) => {
                    self.checkpoint_interrupted(&mut file, rollback_checkpoint).await?;
                    return Err(DlmanError::Network(error.without_url()));
                }
            };
            let chunk_len = chunk.len() as u64;
            if expected_body.is_some_and(|expected| chunk_len > expected.saturating_sub(received)) {
                self.rollback_attempt(&mut file, rollback_checkpoint).await?;
                return Err(invalid("Server sent more bytes than the requested segment."));
            }
            received += chunk_len;
            
            // Apply rate limiting
            let limiter = self.rate_limiter.clone();
            let mut held = self.held.clone();
            if !limiter.is_unlimited() || held.as_ref().is_some_and(|held| *held.borrow()) {
                self.limited = true;
                self.publish_snapshot();
            }
            let acquire = async {
                if let Some(held) = &mut held {
                    while *held.borrow_and_update() {
                        if held.changed().await.is_err() { break; }
                    }
                }
                limiter.acquire(chunk_len).await;
            };
            tokio::pin!(acquire);
            loop {
                tokio::select! {
                    _ = &mut acquire => break,
                    _ = control_tick.tick() => {
                        if let Some(error) = self.stop_error() {
                            self.checkpoint_interrupted(&mut file, rollback_checkpoint).await?;
                            return Err(error);
                        }
                    }
                    Some(command) = async {
                        match &mut self.commands {
                            Some(commands) => commands.recv().await,
                            None => std::future::pending().await,
                        }
                    } => self.handle_command(&mut file, command, &mut rollback_checkpoint).await?,
                }
            }
            if let Some(error) = self.stop_error() {
                self.checkpoint_interrupted(&mut file, rollback_checkpoint).await?;
                return Err(error);
            }
            self.limited = false;
            let mut rest = chunk;
            loop {
                let accepted = if self.segment.is_unknown_size() {
                    rest.len() as u64
                } else {
                    (rest.len() as u64).min(self.segment.size().saturating_sub(self.segment.downloaded))
                };
                file.write_all(&rest.split_to(accepted as usize)).await?;
                self.segment.downloaded += accepted;
                self.downloaded_bytes.fetch_add(accepted, Ordering::AcqRel);
                self.publish_snapshot();
                // Only an acknowledged shortening permits early completion. An
                // unchanged response must still reach EOF for body validation.
                let finished = !unknown_size && self.segment.end < response_end
                    && self.segment.downloaded == self.segment.size();
                if !finished {
                    break;
                }
                if !self.wait_for_more(&mut file, &mut rollback_checkpoint).await? {
                    break 'response;
                }
            }
            
            // Emit segment progress event every 300ms (throttled, not per-chunk)
            if last_event_emit.elapsed().as_millis() >= 300 {
                let _ = self.event_tx.send(CoreEvent::SegmentProgress {
                    download_id: self.download_id,
                    segment_index: self.segment.index,
                    downloaded: self.segment.downloaded,
                });
                last_event_emit = tokio::time::Instant::now();
            }
            
            if self.saving.is_none() && last_checkpoint.elapsed() >= CHECKPOINT_INTERVAL {
                self.begin_checkpoint(&mut file).await?;
                last_checkpoint = tokio::time::Instant::now();
            }
            last_received = tokio::time::Instant::now();
        }
        
        let shortened_complete = !unknown_size && self.segment.end < response_end
            && self.segment.downloaded == self.segment.size();
        if !shortened_complete && expected_body.is_some_and(|expected| received != expected) {
            self.checkpoint_interrupted(&mut file, rollback_checkpoint).await?;
            return Err(DlmanError::IncompleteTransfer);
        }
        if !self.segment.is_unknown_size() && response_end < self.segment.end {
            self.checkpoint(&mut file).await?;
            return Ok(None);
        }

        // Flush and sync to disk
        // Mark segment as complete
        self.complete_segment(&mut file).await?;
        
        info!(
            "Segment {} complete ({} bytes)",
            self.segment.index, self.segment.downloaded
        );
        
        Ok(Some(SegmentResult {
            segment: self.segment.clone(),
            path: self.temp_file_path.clone(),
            discovered_size: self.discovered_size,
        }))
    }
    
    /// Save progress to database
    async fn save_progress(&self) -> Result<(), DlmanError> {
        self.db
            .update_segment_progress(
                self.download_id,
                self.segment.index,
                self.segment.downloaded,
                self.segment.complete,
            )
            .await?;
        
        Ok(())
    }
}
