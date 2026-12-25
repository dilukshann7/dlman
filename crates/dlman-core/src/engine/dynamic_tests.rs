//! These HTTP fixtures are authored regression tests only. They must not be
//! started by source verification, normal startup, or a development server.

use super::*;
use crate::engine::segmentation::{split_tail, validate_map, MIN_SPLIT_SIZE};
use std::sync::atomic::AtomicUsize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Mutex, Notify};
use tokio::time::{timeout, Duration};
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Normal,
    GatedDonor,
    RetryChild,
    RetryChildPrefix,
    WrongChildRange,
    ChangedChildEtag,
    TruncatedChild,
    NoRanges,
    UnknownSize,
    StalledHeaders,
    LateOverlong,
}

struct Fixture {
    url: String,
    body: Arc<Vec<u8>>,
    ranges: Arc<Mutex<Vec<(u64, u64)>>>,
    helper: Arc<Notify>,
    release: Arc<Notify>,
    max_active: Arc<AtomicUsize>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

struct RequestGuard(Arc<AtomicUsize>);
impl Drop for RequestGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

async fn serve(size: usize, mode: Mode) -> Fixture {
    let body: Arc<Vec<u8>> = Arc::new((0..size).map(|i| (i % 251) as u8).collect());
    let ranges = Arc::new(Mutex::new(Vec::new()));
    let helper = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = {
        let body = body.clone();
        let ranges = ranges.clone();
        let helper = helper.clone();
        let release = release.clone();
        let max_active = max_active.clone();
        let child_failed = Arc::new(AtomicBool::new(false));
        tokio::spawn(async move {
            let mut handlers = JoinSet::new();
            loop {
                let (mut socket, _) = tokio::select! {
                    accepted = listener.accept() => accepted.unwrap(),
                    _ = handlers.join_next(), if !handlers.is_empty() => continue,
                };
                let body = body.clone();
                let ranges = ranges.clone();
                let helper = helper.clone();
                let release = release.clone();
                let active = active.clone();
                let max_active = max_active.clone();
                let child_failed = child_failed.clone();
                handlers.spawn(async move {
                    let mut bytes = Vec::new();
                    while !bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                        let mut buffer = [0; 1024];
                        let length = socket.read(&mut buffer).await.unwrap();
                        if length == 0 { return; }
                        bytes.extend_from_slice(&buffer[..length]);
                        assert!(bytes.len() < 16384);
                    }
                    let request = String::from_utf8(bytes).unwrap();
                    if request.starts_with("HEAD ") {
                        let headers = if mode == Mode::UnknownSize {
                            String::new()
                        } else {
                            format!("Content-Length: {}\r\n{}", body.len(),
                                if mode == Mode::NoRanges { "" } else { "Accept-Ranges: bytes\r\n" })
                        };
                        let response = format!("HTTP/1.1 200 OK\r\n{headers}ETag: \"stable\"\r\nConnection: close\r\n\r\n");
                        let _ = socket.write_all(response.as_bytes()).await;
                        return;
                    }
                    let count = active.fetch_add(1, Ordering::AcqRel) + 1;
                    let _guard = RequestGuard(active);
                    max_active.fetch_max(count, Ordering::AcqRel);
                    let range = request.lines().find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("range").then_some(value.trim())
                    });
                    let (start, end) = range.map(|value| {
                        let (start, end) = value.strip_prefix("bytes=").unwrap().split_once('-').unwrap();
                        (start.parse::<u64>().unwrap(), if end.is_empty() { body.len() as u64 - 1 } else { end.parse().unwrap() })
                    }).unwrap_or((0, body.len() as u64 - 1));
                    // A streaming probe opens `bytes=0-`; the first range continues it.
                    let open_ended = range.is_some_and(|value| value.ends_with('-'));
                    ranges.lock().await.push((start, end));
                    if mode == Mode::StalledHeaders {
                        std::future::pending::<()>().await;
                    }
                    let initial_end = body.len() as u64 / 2 - 1;
                    let child = start > 0 && start <= initial_end && end <= initial_end;
                    if child { helper.notify_one(); }
                    let entire = matches!(mode, Mode::NoRanges | Mode::UnknownSize);
                    let (start, end) = if entire { (0, body.len() as u64 - 1) } else { (start, end) };
                    let length = end - start + 1;
                    let status = if entire { "200 OK" } else { "206 Partial Content" };
                    let etag = if child && mode == Mode::ChangedChildEtag { "\"changed\"" } else { "\"stable\"" };
                    let range_header = if entire { String::new() } else {
                        let actual_start = start + u64::from(child && mode == Mode::WrongChildRange);
                        format!("Content-Range: bytes {actual_start}-{end}/{}\r\n", body.len())
                    };
                    let length_header = if mode == Mode::UnknownSize { String::new() } else {
                        format!("Content-Length: {}\r\n", length + u64::from(mode == Mode::LateOverlong))
                    };
                    let headers = format!("HTTP/1.1 {status}\r\n{range_header}{length_header}ETag: {etag}\r\nConnection: close\r\n\r\n");
                    if socket.write_all(headers.as_bytes()).await.is_err() { return; }
                    if child && matches!(mode, Mode::RetryChild | Mode::RetryChildPrefix) && !child_failed.swap(true, Ordering::AcqRel) {
                        if mode == Mode::RetryChildPrefix {
                            let _ = socket.write_all(&body[start as usize..start as usize + 8192]).await;
                            tokio::time::sleep(Duration::from_millis(30)).await;
                        }
                        return;
                    }
                    let payload = &body[start as usize..=end as usize];
                    let gated = !matches!(mode, Mode::Normal | Mode::NoRanges | Mode::UnknownSize | Mode::StalledHeaders | Mode::LateOverlong);
                    if mode == Mode::LateOverlong {
                        if socket.write_all(&payload[..1]).await.is_err() { return; }
                        tokio::time::sleep(Duration::from_millis(2100)).await;
                        if socket.write_all(&payload[1..]).await.is_err() { return; }
                        // Ensure the complete advertised range can be checkpointed
                        // before invalid extra framing arrives in a later chunk.
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        let _ = socket.write_all(&[255]).await;
                    } else if gated && start == 0 && (end == initial_end || open_ended) {
                        let prefix = 65536.min(payload.len());
                        if socket.write_all(&payload[..prefix]).await.is_err() { return; }
                        release.notified().await;
                        let _ = socket.write_all(&payload[prefix..]).await;
                    } else if child && mode == Mode::TruncatedChild {
                        let _ = socket.write_all(&payload[..payload.len() - 1]).await;
                    } else {
                        let _ = socket.write_all(payload).await;
                    }
                });
            }
        })
    };
    Fixture {
        url: format!("http://{address}/file"),
        body,
        ranges,
        helper,
        release,
        max_active,
        server,
    }
}

async fn make_task(
    root: &Path,
    download: Download,
    connections: u32,
) -> (DownloadTask, broadcast::Receiver<CoreEvent>) {
    let db = DownloadDatabase::new(root.join("downloads.db"))
        .await
        .unwrap();
    db.upsert_download(&download).await.unwrap();
    let (events, receiver) = broadcast::channel(1024);
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    (
        DownloadTask::new(
            download,
            root.join("cache"),
            client,
            RateLimiter::unlimited(),
            db,
            events,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            connections,
            2,
            0,
        ),
        receiver,
    )
}

fn download(root: &Path, url: &str) -> Download {
    let mut download = Download::new(url.into(), root.join("output"), Uuid::nil());
    download.filename = "payload.bin".into();
    download
}

#[tokio::test]
async fn fast_worker_helps_a_live_donor_and_publishes_exact_bytes() {
    let root = tempfile::tempdir().unwrap();
    let fixture = serve(12 * MIN_SPLIT_SIZE as usize + 37, Mode::GatedDonor).await;
    let download = download(root.path(), &fixture.url);
    let id = download.id;
    let output = download.destination.join(&download.filename);
    let (task, mut events) = make_task(root.path(), download, 2).await;
    let db = task.db.clone();
    let work = tokio::spawn(task.run());
    timeout(Duration::from_secs(10), fixture.helper.notified())
        .await
        .unwrap();
    assert!(
        !work.is_finished(),
        "donor must still be running when help starts"
    );
    let saved = db.load_download(id).await.unwrap().unwrap();
    assert!(saved.segments.len() > 2);
    validate_map(&saved.segments, saved.size, false).unwrap();
    let mut saw_split = false;
    while let Ok(event) = events.try_recv() {
        if let CoreEvent::DownloadUpdated { download } = event {
            saw_split |= download.segments.len() > 2;
        }
    }
    assert!(saw_split, "map must be published before the child starts");
    fixture.release.notify_one();
    timeout(Duration::from_secs(10), work)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(tokio::fs::read(output).await.unwrap(), *fixture.body);
    assert!(fixture.max_active.load(Ordering::Acquire) <= 2);
    let saved = db.load_download(id).await.unwrap().unwrap();
    assert_eq!(saved.downloaded, fixture.body.len() as u64);
    assert_eq!(saved.status, DownloadStatus::Completed);
    validate_map(&saved.segments, saved.size, true).unwrap();
}

#[tokio::test]
async fn split_transaction_collision_rolls_back_donor_and_keeps_other_rows() {
    let root = tempfile::tempdir().unwrap();
    let mut download = download(root.path(), "https://example.com/file");
    download.size = Some(16 * MIN_SPLIT_SIZE);
    download.segments = vec![
        Segment::new(0, 0, 8 * MIN_SPLIT_SIZE - 1),
        Segment::new(1, 8 * MIN_SPLIT_SIZE, 16 * MIN_SPLIT_SIZE - 1),
    ];
    let db = DownloadDatabase::new(root.path().join("downloads.db"))
        .await
        .unwrap();
    db.upsert_download(&download).await.unwrap();
    let (donor, child) = split_tail(&download.segments[0], 1, MIN_SPLIT_SIZE).unwrap();
    assert!(db
        .split_segment(download.id, &download.segments[0], &donor, &child)
        .await
        .is_err());
    let saved = db.load_download(download.id).await.unwrap().unwrap();
    assert_eq!(saved.segments.len(), 2);
    assert_eq!(saved.segments[0].end, 8 * MIN_SPLIT_SIZE - 1);
    assert_eq!(saved.segments[1].start, 8 * MIN_SPLIT_SIZE);
}

#[tokio::test]
async fn committed_split_survives_reopen_before_child_file_creation() {
    let root = tempfile::tempdir().unwrap();
    let mut download = download(root.path(), "https://example.com/file");
    download.size = Some(8 * MIN_SPLIT_SIZE);
    download.supports_range = true;
    download.segments = vec![Segment::new(4, 0, 8 * MIN_SPLIT_SIZE - 1)];
    download.segments[0].downloaded = 65536;
    let (mut task, _) = make_task(root.path(), download.clone(), 2).await;
    tokio::fs::create_dir_all(&task.temp_dir).await.unwrap();
    let prefix = vec![42; 65536];
    tokio::fs::write(
        task.temp_dir
            .join(format!("{}_segment_4.part", download.id)),
        &prefix,
    )
    .await
    .unwrap();
    let (donor, child) = split_tail(&download.segments[0], 9, MIN_SPLIT_SIZE).unwrap();
    task.db
        .split_segment(download.id, &download.segments[0], &donor, &child)
        .await
        .unwrap();
    let reopened = DownloadDatabase::new(root.path().join("downloads.db"))
        .await
        .unwrap();
    task.download = reopened.load_download(download.id).await.unwrap().unwrap();
    task.reconcile_segments().await.unwrap();
    assert_eq!(task.total_downloaded.load(Ordering::Acquire), 65536);
    assert_eq!(task.download.segments.len(), 2);
    assert_eq!(task.download.segments[1].index, 9);
    assert!(!task
        .temp_dir
        .join(format!("{}_segment_9.part", download.id))
        .exists());
    validate_map(&task.download.segments, task.download.size, false).unwrap();
}

#[tokio::test]
async fn merge_orders_by_offsets_and_preserves_parts_if_publication_fails() {
    let root = tempfile::tempdir().unwrap();
    let mut download = download(root.path(), "https://example.com/file");
    download.size = Some(6);
    download.segments = vec![
        Segment::new(0, 0, 1),
        Segment::new(1, 4, 5),
        Segment::new(9, 2, 3),
    ];
    for segment in &mut download.segments {
        segment.downloaded = 2;
        segment.complete = true;
    }
    let output = download.destination.join(&download.filename);
    let (mut task, _) = make_task(root.path(), download.clone(), 2).await;
    tokio::fs::create_dir_all(&task.temp_dir).await.unwrap();
    for (id, bytes) in [(0, b"ab"), (1, b"ef"), (9, b"cd")] {
        tokio::fs::write(
            task.temp_dir
                .join(format!("{}_segment_{id}.part", download.id)),
            bytes,
        )
        .await
        .unwrap();
    }
    // Force a failure after the staging file is fully assembled: the row that
    // must record the alternate name is gone, so publication is refused.
    tokio::fs::create_dir_all(&output).await.unwrap();
    task.db.delete_download(download.id).await.unwrap();
    assert!(task.merge_segments().await.is_err());
    assert!(!task
        .download
        .destination
        .join(format!(".{}.assembling", download.id))
        .exists());
    for id in [0, 1, 9] {
        assert!(task
            .temp_dir
            .join(format!("{}_segment_{id}.part", download.id))
            .exists());
    }
    tokio::fs::remove_dir(&output).await.unwrap();
    assert_eq!(task.merge_segments().await.unwrap(), vec![2, 2, 2]);
    assert_eq!(tokio::fs::read(output).await.unwrap(), b"abcdef");
}

#[tokio::test]
async fn publication_never_overwrites_an_existing_file() {
    let root = tempfile::tempdir().unwrap();
    let mut download = download(root.path(), "https://example.com/file");
    download.filename = "report.pdf".into();
    download.size = Some(4);
    download.segments = vec![Segment::new(0, 0, 1), Segment::new(1, 2, 3)];
    for segment in &mut download.segments {
        segment.downloaded = 2;
        segment.complete = true;
    }
    let (mut task, _) = make_task(root.path(), download.clone(), 2).await;
    tokio::fs::create_dir_all(&task.temp_dir).await.unwrap();
    for (id, bytes) in [(0, b"ab"), (1, b"cd")] {
        tokio::fs::write(task.temp_dir.join(format!("{}_segment_{id}.part", download.id)), bytes)
            .await
            .unwrap();
    }
    tokio::fs::create_dir_all(&download.destination).await.unwrap();
    // The user's own file, plus an earlier duplicate, already hold the names.
    tokio::fs::write(download.destination.join("report.pdf"), b"mine").await.unwrap();
    tokio::fs::write(download.destination.join("report (1).pdf"), b"older").await.unwrap();

    assert_eq!(task.merge_segments().await.unwrap(), vec![2, 2]);

    assert_eq!(tokio::fs::read(download.destination.join("report.pdf")).await.unwrap(), b"mine");
    assert_eq!(tokio::fs::read(download.destination.join("report (1).pdf")).await.unwrap(), b"older");
    assert_eq!(tokio::fs::read(download.destination.join("report (2).pdf")).await.unwrap(), b"abcd");
    assert_eq!(task.download.filename, "report (2).pdf");
    let saved = task.db.load_download(download.id).await.unwrap().unwrap();
    assert_eq!(saved.filename, "report (2).pdf");
}

#[tokio::test]
async fn resumed_range_count_does_not_increase_the_connection_limit() {
    let root = tempfile::tempdir().unwrap();
    let fixture = serve(65536, Mode::Normal).await;
    let mut download = download(root.path(), &fixture.url);
    download.size = Some(65536);
    download.supports_range = true;
    download.segments = (0..8)
        .map(|index| Segment::new(index, index as u64 * 8192, (index as u64 + 1) * 8192 - 1))
        .collect();
    let output = download.destination.join(&download.filename);
    let (task, _) = make_task(root.path(), download, 2).await;
    timeout(Duration::from_secs(10), task.run())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fixture.ranges.lock().await.len(), 8);
    assert!(fixture.max_active.load(Ordering::Acquire) <= 2);
    assert_eq!(tokio::fs::read(output).await.unwrap(), *fixture.body);
}

#[tokio::test]
async fn single_stream_fallbacks_keep_exact_output() {
    for (mode, size, limit) in [
        (Mode::NoRanges, 3 * MIN_SPLIT_SIZE as usize, 4),
        (Mode::UnknownSize, 65536, 4),
        (Mode::Normal, 65536, 4),
        (Mode::Normal, 3 * MIN_SPLIT_SIZE as usize, 1),
    ] {
        let root = tempfile::tempdir().unwrap();
        let fixture = serve(size, mode).await;
        let download = download(root.path(), &fixture.url);
        let output = download.destination.join(&download.filename);
        let id = download.id;
        let (task, _) = make_task(root.path(), download, limit).await;
        let db = task.db.clone();
        timeout(Duration::from_secs(10), task.run())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(tokio::fs::read(output).await.unwrap(), *fixture.body);
        assert_eq!(
            db.load_download(id).await.unwrap().unwrap().segments.len(),
            1
        );
    }
}

#[tokio::test]
async fn pause_after_split_drains_workers_and_resumes_the_saved_map() {
    let root = tempfile::tempdir().unwrap();
    let fixture = serve(12 * MIN_SPLIT_SIZE as usize + 37, Mode::GatedDonor).await;
    let download = download(root.path(), &fixture.url);
    let output = download.destination.join(&download.filename);
    let id = download.id;
    let (task, _) = make_task(root.path(), download, 2).await;
    let paused = task.paused();
    let db = task.db.clone();
    let work = tokio::spawn(task.run());
    timeout(Duration::from_secs(10), fixture.helper.notified())
        .await
        .unwrap();
    paused.store(true, Ordering::Release);
    timeout(Duration::from_secs(10), work)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!output.exists());
    let saved = db.load_download(id).await.unwrap().unwrap();
    let donor = saved
        .segments
        .iter()
        .find(|segment| segment.index == 0)
        .unwrap();
    assert!(donor.downloaded > 0);
    assert!(saved.segments.len() > 2);
    validate_map(&saved.segments, saved.size, false).unwrap();
    // The old fixture's handler may remain blocked after its client disconnects;
    // releasing it ensures it cannot affect the resumed concurrency observation.
    fixture.release.notify_one();
    let (task, _) = make_task(root.path(), saved, 1).await;
    timeout(Duration::from_secs(10), task.run())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tokio::fs::read(output).await.unwrap(), *fixture.body);
}

#[tokio::test]
async fn cancellation_interrupts_a_worker_waiting_for_response_headers() {
    let root = tempfile::tempdir().unwrap();
    let fixture = serve(65536, Mode::StalledHeaders).await;
    let download = download(root.path(), &fixture.url);
    let id = download.id;
    let (task, _) = make_task(root.path(), download, 1).await;
    let cancelled = task.cancelled();
    let db = task.db.clone();
    let work = tokio::spawn(task.run());
    timeout(Duration::from_secs(10), async {
        while fixture.ranges.lock().await.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    cancelled.store(true, Ordering::Release);
    timeout(Duration::from_secs(10), work)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        db.load_download(id).await.unwrap().unwrap().status,
        DownloadStatus::Cancelled
    );
}

#[tokio::test]
async fn a_failed_child_retries_its_current_range_without_waiting_for_the_donor() {
    let root = tempfile::tempdir().unwrap();
    let fixture = serve(12 * MIN_SPLIT_SIZE as usize + 37, Mode::RetryChild).await;
    let download = download(root.path(), &fixture.url);
    let output = download.destination.join(&download.filename);
    let (task, _) = make_task(root.path(), download, 2).await;
    let work = tokio::spawn(task.run());
    timeout(Duration::from_secs(10), async {
        loop {
            let ranges = fixture.ranges.lock().await.clone();
            if ranges.iter().any(|range| {
                range.0 > 0
                    && range.0 < fixture.body.len() as u64 / 2
                    && ranges.iter().filter(|other| *other == range).count() >= 2
            }) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!work.is_finished());
    fixture.release.notify_one();
    timeout(Duration::from_secs(10), work)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(tokio::fs::read(output).await.unwrap(), *fixture.body);
}

#[tokio::test]
async fn interrupted_split_child_retries_after_its_checkpointed_prefix() {
    let root = tempfile::tempdir().unwrap();
    let fixture = serve(12 * MIN_SPLIT_SIZE as usize + 37, Mode::RetryChildPrefix).await;
    let download = download(root.path(), &fixture.url);
    let output = download.destination.join(&download.filename);
    let (task, _) = make_task(root.path(), download, 2).await;
    let work = tokio::spawn(task.run());
    timeout(Duration::from_secs(10), async {
        loop {
            let ranges = fixture.ranges.lock().await.clone();
            if ranges.iter().any(|(start, end)| {
                *start > 0 && *end < fixture.body.len() as u64 / 2
                    && ranges.contains(&(*start + 8192, *end))
            }) {
                break;
            }
            tokio::task::yield_now().await;
        }
    }).await.unwrap();
    fixture.release.notify_one();
    timeout(Duration::from_secs(10), work).await.unwrap().unwrap().unwrap();
    assert_eq!(tokio::fs::read(output).await.unwrap(), *fixture.body);
    assert!(fixture.max_active.load(Ordering::Acquire) <= 2);
}

/// A crash can leave the file of a range that was given up, and its number is
/// used again.
#[tokio::test]
async fn a_split_never_adopts_a_file_that_was_left_behind() {
    let root = tempfile::tempdir().unwrap();
    let fixture = serve(12 * MIN_SPLIT_SIZE as usize + 37, Mode::GatedDonor).await;
    let download = download(root.path(), &fixture.url);
    let output = download.destination.join(&download.filename);
    let cache = root.path().join("cache");
    std::fs::create_dir_all(&cache).unwrap();
    for index in 2..10 {
        std::fs::write(crate::engine::scratch::part_path(&cache, download.id, index), [0xEE; 4096]).unwrap();
    }
    let (task, _) = make_task(root.path(), download, 2).await;
    let work = tokio::spawn(task.run());
    timeout(Duration::from_secs(10), fixture.helper.notified()).await.unwrap();
    fixture.release.notify_one();
    timeout(Duration::from_secs(10), work).await.unwrap().unwrap().unwrap();
    assert!(tokio::fs::read(output).await.unwrap() == *fixture.body, "bytes of another range");
}

/// The donor's response still holds the right bytes, so it goes on alone.
#[tokio::test]
async fn a_child_with_a_wrong_answer_is_left_to_its_donor() {
    for mode in [Mode::WrongChildRange, Mode::ChangedChildEtag] {
        let root = tempfile::tempdir().unwrap();
        let fixture = serve(12 * MIN_SPLIT_SIZE as usize + 37, mode).await;
        let download = download(root.path(), &fixture.url);
        let output = download.destination.join(&download.filename);
        let (mut task, _) = make_task(root.path(), download, 2).await;
        task.max_retries = 0;
        let work = tokio::spawn(task.run());
        timeout(Duration::from_secs(10), fixture.helper.notified()).await.unwrap();
        fixture.release.notify_one();
        timeout(Duration::from_secs(10), work).await.unwrap().unwrap().unwrap();
        assert_eq!(tokio::fs::read(output).await.unwrap(), *fixture.body);
    }
}

#[tokio::test]
async fn invalid_child_responses_stop_and_preserve_the_committed_donor_prefix() {
    for mode in [Mode::TruncatedChild] {
        let root = tempfile::tempdir().unwrap();
        let fixture = serve(12 * MIN_SPLIT_SIZE as usize + 37, mode).await;
        let download = download(root.path(), &fixture.url);
        let id = download.id;
        let output = download.destination.join(&download.filename);
        let (mut task, _) = make_task(root.path(), download, 2).await;
        task.max_retries = 0;
        let db = task.db.clone();
        let work = tokio::spawn(task.run());
        timeout(Duration::from_secs(10), fixture.helper.notified())
            .await
            .unwrap();
        assert!(timeout(Duration::from_secs(10), work)
            .await
            .unwrap()
            .unwrap()
            .is_err());
        assert!(!output.exists());
        let saved = db.load_download(id).await.unwrap().unwrap();
        validate_map(&saved.segments, saved.size, false).unwrap();
        let donor = saved
            .segments
            .iter()
            .find(|segment| segment.index == 0)
            .unwrap();
        let bytes = tokio::fs::read(
            root.path()
                .join("cache")
                .join(format!("{id}_segment_0.part")),
        )
        .await
        .unwrap();
        assert_eq!(bytes, fixture.body[..donor.downloaded as usize]);
        assert!(donor.downloaded > 0);
    }
}

#[tokio::test]
async fn ordinary_checkpoint_does_not_accept_a_later_rejected_response() {
    let root = tempfile::tempdir().unwrap();
    let fixture = serve(65536, Mode::LateOverlong).await;
    let mut download = download(root.path(), &fixture.url);
    download.size = Some(65536);
    download.supports_range = true;
    download.segments = vec![Segment::new(0, 0, 65535)];
    let id = download.id;
    let output = download.destination.join(&download.filename);
    let (task, _) = make_task(root.path(), download, 1).await;
    let db = task.db.clone();
    assert!(timeout(Duration::from_secs(10), task.run())
        .await
        .unwrap()
        .is_err());
    let saved = db.load_download(id).await.unwrap().unwrap();
    assert!(!saved.segments[0].complete);
    assert_eq!(saved.segments[0].downloaded, 0);
    assert!(!output.exists());
}

#[tokio::test]
async fn concurrent_metadata_updates_preserve_splits_and_transfer_completion_preserves_metadata() {
    let root = tempfile::tempdir().unwrap();
    let mut download = download(root.path(), "https://example.com/file");
    download.size = Some(8 * MIN_SPLIT_SIZE);
    download.segments = vec![Segment::new(0, 0, 8 * MIN_SPLIT_SIZE - 1)];
    let db = DownloadDatabase::new(root.path().join("downloads.db"))
        .await
        .unwrap();
    db.upsert_download(&download).await.unwrap();
    let (donor, child) = split_tail(&download.segments[0], 1, MIN_SPLIT_SIZE).unwrap();
    db.split_segment(download.id, &download.segments[0], &donor, &child)
        .await
        .unwrap();
    let queue = Uuid::new_v4();
    let category = Uuid::new_v4();
    db.update_download_speed_limit(download.id, Some(12345))
        .await
        .unwrap();
    db.update_download_queue(download.id, queue, false)
        .await
        .unwrap();
    let new_destination = root.path().join("moved");
    db.update_download_location_and_category(download.id, &new_destination, Some(category))
        .await
        .unwrap();
    let saved = db.load_download(download.id).await.unwrap().unwrap();
    assert_eq!(saved.segments.len(), 2);
    assert_eq!(saved.segments[0].end + 1, saved.segments[1].start);
    download.segments = saved.segments;
    db.save_transfer(&download).await.unwrap();
    let saved = db.load_download(download.id).await.unwrap().unwrap();
    assert_eq!(saved.queue_id, queue);
    assert_eq!(saved.category_id, Some(category));
    assert_eq!(saved.speed_limit, Some(12345));
    assert_eq!(saved.destination, new_destination);
    validate_map(&saved.segments, saved.size, false).unwrap();
}

#[tokio::test]
async fn paused_assembly_removes_staging_but_keeps_every_partial() {
    let root = tempfile::tempdir().unwrap();
    let mut download = download(root.path(), "https://example.com/file");
    download.size = Some(3);
    let mut segment = Segment::new(0, 0, 2);
    segment.downloaded = 3;
    segment.complete = true;
    download.segments = vec![segment];
    let id = download.id;
    let (mut task, _) = make_task(root.path(), download, 1).await;
    tokio::fs::create_dir_all(&task.temp_dir).await.unwrap();
    let partial = task.temp_dir.join(format!("{id}_segment_0.part"));
    tokio::fs::write(&partial, b"abc").await.unwrap();
    task.paused.store(true, Ordering::Release);
    assert!(matches!(
        task.merge_segments().await,
        Err(DlmanError::Paused)
    ));
    assert!(task.cancelled.load(Ordering::Acquire));
    assert_eq!(tokio::fs::read(partial).await.unwrap(), b"abc");
    assert!(!task
        .download
        .destination
        .join(format!(".{id}.assembling"))
        .exists());
}

#[tokio::test]
async fn deletion_waits_for_split_workers_and_removes_all_parts_and_staging() {
    let root = tempfile::tempdir().unwrap();
    let fixture = serve(12 * MIN_SPLIT_SIZE as usize + 37, Mode::GatedDonor).await;
    let mut download = download(root.path(), &fixture.url);
    let id = download.id;
    let cache = root.path().join("cache");
    download.segment_cache_dir = Some(cache.clone());
    let destination = download.destination.clone();
    let (events, _) = broadcast::channel(1024);
    let manager = crate::engine::DownloadManager::new(root.path().into(), events)
        .await
        .unwrap();
    manager.db().upsert_download(&download).await.unwrap();
    manager.start(download, None, 2, 0, 0, None).await.unwrap();
    timeout(Duration::from_secs(10), fixture.helper.notified())
        .await
        .unwrap();
    tokio::fs::create_dir_all(&destination).await.unwrap();
    let staging = destination.join(format!(".{id}.assembling"));
    tokio::fs::write(&staging, b"interrupted assembly")
        .await
        .unwrap();
    timeout(Duration::from_secs(10), manager.delete(id, false))
        .await
        .unwrap()
        .unwrap();
    assert!(manager.db().load_download(id).await.unwrap().is_none());
    assert!(!manager.is_active(id).await);
    assert!(!staging.exists());
    if cache.exists() {
        let mut files = tokio::fs::read_dir(cache).await.unwrap();
        while let Some(file) = files.next_entry().await.unwrap() {
            assert!(!file
                .file_name()
                .to_string_lossy()
                .starts_with(&id.to_string()));
        }
    }
}

#[tokio::test]
async fn publication_single_part_is_zero_copy_and_survives_cleanup() {
    let root = tempfile::tempdir().unwrap();
    let (mut task, partial) = finished_publish_task(root.path(), b"abc").await;
    let final_path = task.download.destination.join(&task.download.filename);
    // The zero-copy guarantee is conditional on hard-link support.
    let probe = root.path().join("fs-link-probe");
    if std::fs::hard_link(&partial, &probe).is_err() { return; }
    std::fs::remove_file(probe).unwrap();
    assert_eq!(task.merge_segments().await.unwrap(), vec![3]);
    assert_eq!(tokio::fs::read(&final_path).await.unwrap(), b"abc");
    // Change one byte in this test-only input to confirm the files share storage,
    // rather than comparing platform-specific inode/Windows file-index APIs.
    tokio::fs::write(&partial, b"xyz").await.unwrap();
    assert_eq!(tokio::fs::read(&final_path).await.unwrap(), b"xyz");
    task.cleanup_segments().await;
    assert!(!partial.exists());
    assert_eq!(tokio::fs::read(final_path).await.unwrap(), b"xyz");
}

async fn finished_publish_task(root: &std::path::Path, bytes: &[u8]) -> (DownloadTask, PathBuf) {
    let mut job = download(root, "https://example.com/file");
    let n = bytes.len() as u64;
    job.filename = "report.pdf".into();
    job.size = Some(n);
    let mut segment = Segment::new(0, 0, n - 1);
    segment.complete = true;
    segment.downloaded = n;
    job.segments = vec![segment];
    let id = job.id;
    let (task, _) = make_task(root, job, 1).await;
    tokio::fs::create_dir_all(&task.temp_dir).await.unwrap();
    let part = task.temp_dir.join(format!("{id}_segment_0.part"));
    tokio::fs::write(&part, bytes).await.unwrap();
    (task, part)
}

#[tokio::test]
async fn publication_retry_does_not_truncate_stale_linked_staging() {
    let root = tempfile::tempdir().unwrap();
    let (mut task, partial) = finished_publish_task(root.path(), b"hello").await;
    tokio::fs::create_dir_all(&task.download.destination).await.unwrap();
    let stale = task.download.destination.join(format!(".{}.assembling", task.download.id));
    if std::fs::hard_link(&partial, &stale).is_err() { return; }
    assert_eq!(task.merge_segments().await.unwrap(), vec![5]);
    assert_eq!(tokio::fs::read(partial).await.unwrap(), b"hello");
    assert!(!stale.exists());
}

#[tokio::test]
async fn publication_concurrent_same_name_preserves_both_files() {
    let root = tempfile::tempdir().unwrap();
    let (mut first, _) = finished_publish_task(root.path(), b"one").await;
    let (mut second, _) = finished_publish_task(root.path(), b"two").await;
    let (a, b) = tokio::join!(first.merge_segments(), second.merge_segments());
    assert_eq!(a.unwrap(), vec![3]);
    assert_eq!(b.unwrap(), vec![3]);
    assert_ne!(first.download.filename, second.download.filename);
    for (task, bytes) in [(&first, b"one"), (&second, b"two")] {
        assert_eq!(tokio::fs::read(task.download.destination.join(&task.download.filename)).await.unwrap(), bytes);
    }
}


#[tokio::test]
async fn publication_optional_second_volume_preserves_part_and_bytes() {
    let Some(other) = std::env::var_os("DLMAN_TEST_OTHER_VOLUME") else { return };
    let root = tempfile::tempdir().unwrap();
    let dest = tempfile::tempdir_in(other).unwrap();
    let (mut task, partial) = finished_publish_task(root.path(), b"abc").await;
    task.download.destination = dest.path().to_path_buf();
    assert!(std::fs::hard_link(&partial, dest.path().join("fs-link-probe")).is_err(),
        "DLMAN_TEST_OTHER_VOLUME must be a separate filesystem");
    assert_eq!(task.merge_segments().await.unwrap(), vec![3]);
    let output = dest.path().join(&task.download.filename);
    assert_eq!(tokio::fs::read(&output).await.unwrap(), b"abc");
    tokio::fs::write(&partial, b"xyz").await.unwrap();
    assert_eq!(tokio::fs::read(&output).await.unwrap(), b"abc");
    task.cleanup_segments().await;
    assert!(!partial.exists());
}

/// Whether this platform's temporary directory supports in-place files.
async fn in_place_supported(root: &Path) -> bool {
    let probe = root.join("in-place-probe.part");
    let supported = super::super::scratch::create_in_place(probe.clone(), 4 * MIN_SPLIT_SIZE)
        .await
        .unwrap();
    let _ = tokio::fs::remove_file(probe).await;
    supported
}

fn scratch_names(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|entries| entries.map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default()
}

#[tokio::test]
async fn in_place_transfer_publishes_exact_bytes_from_one_scratch_file() {
    let root = tempfile::tempdir().unwrap();
    if !in_place_supported(root.path()).await {
        return;
    }
    let fixture = serve(12 * MIN_SPLIT_SIZE as usize + 37, Mode::GatedDonor).await;
    let download = download(root.path(), &fixture.url);
    let id = download.id;
    let output = download.destination.join(&download.filename);
    let (task, _) = make_task(root.path(), download, 2).await;
    let task = task.with_in_place_writes(true);
    let cache = task.temp_dir.clone();
    let db = task.db.clone();
    let work = tokio::spawn(task.run());
    timeout(Duration::from_secs(10), fixture.helper.notified()).await.unwrap();
    // While ranges are live, every worker writes into the one in-place file.
    assert_eq!(scratch_names(&cache), vec![format!("{id}.part")]);
    assert_eq!(
        std::fs::metadata(cache.join(format!("{id}.part"))).unwrap().len(),
        fixture.body.len() as u64
    );
    fixture.release.notify_one();
    timeout(Duration::from_secs(10), work).await.unwrap().unwrap().unwrap();
    assert_eq!(tokio::fs::read(&output).await.unwrap(), *fixture.body);
    assert!(scratch_names(&cache).is_empty(), "scratch must be removed after publication");
    let saved = db.load_download(id).await.unwrap().unwrap();
    assert_eq!(saved.status, DownloadStatus::Completed);
    validate_map(&saved.segments, saved.size, true).unwrap();
}

#[tokio::test]
async fn in_place_pause_after_split_resumes_to_exact_bytes() {
    let root = tempfile::tempdir().unwrap();
    if !in_place_supported(root.path()).await {
        return;
    }
    let fixture = serve(12 * MIN_SPLIT_SIZE as usize + 37, Mode::GatedDonor).await;
    let download = download(root.path(), &fixture.url);
    let output = download.destination.join(&download.filename);
    let id = download.id;
    let (task, _) = make_task(root.path(), download, 2).await;
    let task = task.with_in_place_writes(true);
    let cache = task.temp_dir.clone();
    let paused = task.paused();
    let db = task.db.clone();
    let work = tokio::spawn(task.run());
    timeout(Duration::from_secs(10), fixture.helper.notified()).await.unwrap();
    paused.store(true, Ordering::Release);
    timeout(Duration::from_secs(10), work).await.unwrap().unwrap().unwrap();
    assert!(!output.exists());
    assert_eq!(scratch_names(&cache), vec![format!("{id}.part")]);
    let saved = db.load_download(id).await.unwrap().unwrap();
    assert!(saved.segments.len() > 2);
    validate_map(&saved.segments, saved.size, false).unwrap();
    fixture.release.notify_one();
    let (task, _) = make_task(root.path(), saved, 3).await;
    timeout(Duration::from_secs(10), task.with_in_place_writes(true).run())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tokio::fs::read(output).await.unwrap(), *fixture.body);
    assert!(scratch_names(&cache).is_empty());
}

#[tokio::test]
async fn in_place_resume_rewrites_bytes_beyond_the_saved_checkpoint() {
    let root = tempfile::tempdir().unwrap();
    if !in_place_supported(root.path()).await {
        return;
    }
    let size = 8 * MIN_SPLIT_SIZE;
    let fixture = serve(size as usize, Mode::Normal).await;
    let mut download = download(root.path(), &fixture.url);
    let output = download.destination.join(&download.filename);
    download.size = Some(size);
    download.supports_range = true;
    download.etag = Some("\"stable\"".into());
    download.status = DownloadStatus::Paused;
    let mut first = Segment::new(0, 0, size / 2 - 1);
    first.downloaded = MIN_SPLIT_SIZE;
    download.segments = vec![first, Segment::new(1, size / 2, size - 1)];
    let (task, _) = make_task(root.path(), download.clone(), 2).await;
    task.db.save_transfer(&download).await.unwrap();
    // A crash left synced bytes up to the checkpoint and garbage after it.
    tokio::fs::create_dir_all(&task.temp_dir).await.unwrap();
    let mut scratch = vec![0xA5u8; size as usize];
    scratch[..MIN_SPLIT_SIZE as usize].copy_from_slice(&fixture.body[..MIN_SPLIT_SIZE as usize]);
    tokio::fs::write(task.temp_dir.join(format!("{}.part", download.id)), &scratch).await.unwrap();
    timeout(Duration::from_secs(10), task.with_in_place_writes(true).run())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tokio::fs::read(output).await.unwrap(), *fixture.body);
    let ranges = fixture.ranges.lock().await.clone();
    assert!(
        ranges.contains(&(MIN_SPLIT_SIZE, size / 2 - 1)),
        "the saved prefix must not be requested again: {ranges:?}"
    );
}

#[tokio::test]
async fn legacy_part_files_keep_their_layout_when_in_place_is_enabled() {
    let root = tempfile::tempdir().unwrap();
    let size = 8 * MIN_SPLIT_SIZE;
    let fixture = serve(size as usize, Mode::Normal).await;
    let mut download = download(root.path(), &fixture.url);
    let output = download.destination.join(&download.filename);
    download.size = Some(size);
    download.supports_range = true;
    download.etag = Some("\"stable\"".into());
    download.status = DownloadStatus::Paused;
    let mut first = Segment::new(0, 0, size / 2 - 1);
    first.downloaded = MIN_SPLIT_SIZE;
    download.segments = vec![first, Segment::new(1, size / 2, size - 1)];
    let (task, _) = make_task(root.path(), download.clone(), 2).await;
    task.db.save_transfer(&download).await.unwrap();
    tokio::fs::create_dir_all(&task.temp_dir).await.unwrap();
    let part = task.temp_dir.join(format!("{}_segment_0.part", download.id));
    tokio::fs::write(&part, &fixture.body[..MIN_SPLIT_SIZE as usize]).await.unwrap();
    let cache = task.temp_dir.clone();
    timeout(Duration::from_secs(10), task.with_in_place_writes(true).run())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tokio::fs::read(output).await.unwrap(), *fixture.body);
    assert!(scratch_names(&cache).is_empty());
}


async fn streaming_task(
    root: &Path,
    download: Download,
    connections: u32,
) -> (DownloadTask, broadcast::Receiver<CoreEvent>) {
    let (task, events) = make_task(root, download, connections).await;
    (task.with_streaming_probe(true).with_in_place_writes(true), events)
}

#[tokio::test]
async fn streaming_probe_becomes_the_first_range() {
    let root = tempfile::tempdir().unwrap();
    let fixture = serve(12 * MIN_SPLIT_SIZE as usize + 37, Mode::Normal).await;
    let download = download(root.path(), &fixture.url);
    let output = download.destination.join(&download.filename);
    let (task, _) = streaming_task(root.path(), download, 4).await;
    timeout(Duration::from_secs(10), task.run()).await.unwrap().unwrap();
    assert_eq!(tokio::fs::read(&output).await.unwrap(), *fixture.body);
    let ranges = fixture.ranges.lock().await.clone();
    let last = fixture.body.len() as u64 - 1;
    assert_eq!(ranges[0], (0, last), "the probe must request the open range");
    assert_eq!(
        ranges.iter().filter(|(start, _)| *start == 0).count(),
        1,
        "byte zero must be requested once: {ranges:?}"
    );
}

#[tokio::test]
async fn streaming_probe_response_can_be_split_while_it_streams() {
    let root = tempfile::tempdir().unwrap();
    let fixture = serve(12 * MIN_SPLIT_SIZE as usize + 37, Mode::GatedDonor).await;
    let download = download(root.path(), &fixture.url);
    let output = download.destination.join(&download.filename);
    let (task, _) = streaming_task(root.path(), download, 2).await;
    let work = tokio::spawn(task.run());
    timeout(Duration::from_secs(10), fixture.helper.notified()).await.unwrap();
    fixture.release.notify_one();
    timeout(Duration::from_secs(10), work).await.unwrap().unwrap().unwrap();
    assert_eq!(tokio::fs::read(&output).await.unwrap(), *fixture.body);
    assert!(fixture.max_active.load(Ordering::Acquire) <= 2);
}

#[tokio::test]
async fn streaming_probe_without_ranges_downloads_one_stream() {
    for mode in [Mode::NoRanges, Mode::UnknownSize] {
        let root = tempfile::tempdir().unwrap();
        let fixture = serve(3 * MIN_SPLIT_SIZE as usize + 11, mode).await;
        let download = download(root.path(), &fixture.url);
        let output = download.destination.join(&download.filename);
        let (task, _) = streaming_task(root.path(), download, 4).await;
        timeout(Duration::from_secs(10), task.run()).await.unwrap().unwrap();
        assert_eq!(tokio::fs::read(&output).await.unwrap(), *fixture.body);
        assert_eq!(fixture.ranges.lock().await.len(), 1, "one GET serves the whole body");
    }
}

#[tokio::test]
async fn pause_interrupts_a_streaming_probe_waiting_for_headers() {
    let root = tempfile::tempdir().unwrap();
    let fixture = serve(65536, Mode::StalledHeaders).await;
    let download = download(root.path(), &fixture.url);
    let id = download.id;
    let (task, _) = streaming_task(root.path(), download, 2).await;
    let paused = task.paused();
    let db = task.db.clone();
    let work = tokio::spawn(task.run());
    timeout(Duration::from_secs(10), async {
        while fixture.ranges.lock().await.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    paused.store(true, Ordering::Release);
    timeout(Duration::from_secs(5), work).await.unwrap().unwrap().unwrap();
    assert_eq!(db.load_download(id).await.unwrap().unwrap().status, DownloadStatus::Paused);
}

#[tokio::test]
async fn streaming_probe_falls_back_to_head_for_an_empty_file() {
    // An empty file cannot satisfy `bytes=0-`: servers answer 416.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::<String>::new()));
    let server = {
        let requests = requests.clone();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let requests = requests.clone();
                tokio::spawn(async move {
                    let mut bytes = Vec::new();
                    while !bytes.windows(4).any(|w| w == b"\r\n\r\n") {
                        let mut buffer = [0; 1024];
                        let n = socket.read(&mut buffer).await.unwrap();
                        if n == 0 { return; }
                        bytes.extend_from_slice(&buffer[..n]);
                    }
                    let request = String::from_utf8(bytes).unwrap();
                    let line = request.lines().next().unwrap().to_owned();
                    let ranged = request.to_ascii_lowercase().contains("\r\nrange:");
                    requests.lock().await.push(format!("{line} ranged={ranged}"));
                    let response = if ranged {
                        "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    } else {
                        "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    };
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        })
    };
    let root = tempfile::tempdir().unwrap();
    let download = download(root.path(), &format!("http://{address}/empty"));
    let output = download.destination.join(&download.filename);
    let (task, _) = streaming_task(root.path(), download, 4).await;
    timeout(Duration::from_secs(10), task.run()).await.unwrap().unwrap();
    server.abort();
    assert_eq!(tokio::fs::read(&output).await.unwrap(), Vec::<u8>::new());
    let requests = requests.lock().await.clone();
    assert!(requests[0].starts_with("GET ") && requests[0].ends_with("ranged=true"), "{requests:?}");
    assert!(requests.iter().any(|r| r.starts_with("HEAD ")), "{requests:?}");
}
