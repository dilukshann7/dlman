//! Queues, schedules and restarts, against local servers.

use crate::queue::Advance;
use crate::{DlmanCore, KnownFile};
use dlman_types::{CoreEvent, Download, DownloadStatus, Queue, QueueOptions, Schedule};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

/// A server that accepts connections and never answers, so started downloads
/// stay active until they are stopped.
async fn stalled() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            held.push(socket);
        }
    });
    url
}

/// A server that sends `size` bytes for any address, as fast as possible.
async fn fast(size: usize) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = vec![0; 8192];
                while socket.read(&mut request).await.is_ok_and(|read| read > 0) {
                    let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {size}\r\n\r\n");
                    if socket.write_all(head.as_bytes()).await.is_err() { return }
                    if request.starts_with(b"HEAD") { continue }
                    if socket.write_all(&vec![7; size]).await.is_err() { return }
                }
            });
        }
    });
    url
}

struct Fixture {
    root: tempfile::TempDir,
    core: DlmanCore,
    server: String,
    added: std::cell::Cell<i64>,
}

impl Fixture {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let core = DlmanCore::new(root.path().join("data")).await.unwrap();
        Self { root, core, server: stalled().await, added: Default::default() }
    }

    /// As after the application was closed, or crashed, and started again.
    async fn reopen(&mut self) {
        self.core = DlmanCore::new(self.root.path().join("data")).await.unwrap();
    }

    /// Later downloads are newer.
    async fn add(&self, queue: Uuid, status: DownloadStatus) -> Uuid {
        let number = self.added.get();
        self.added.set(number + 1);
        let mut download = Download::new(format!("{}/{number}.bin", self.server), self.root.path().join("out"), queue);
        download.filename = format!("{number}.bin");
        download.status = status;
        download.created_at = chrono::Utc::now() - chrono::Duration::seconds(1000 - number);
        self.core.download_manager.db().upsert_download(&download).await.unwrap();
        download.id
    }

    async fn queue(&self, max_concurrent: u32) -> Queue {
        let options = QueueOptions { max_concurrent: Some(max_concurrent), ..Default::default() };
        self.core.create_queue("Night", options).await.unwrap()
    }

    async fn status(&self, id: Uuid) -> DownloadStatus {
        self.core.get_download(id).await.unwrap().status
    }

    async fn active(&self, ids: &[Uuid]) -> Vec<bool> {
        let mut active = Vec::new();
        for id in ids {
            active.push(self.core.download_manager.is_active(*id).await);
        }
        active
    }

    async fn expect_active(&self, ids: &[Uuid], expected: &[bool]) {
        for _ in 0..250 {
            if self.active(ids).await == expected { break; }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Nothing else may start a moment later.
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(self.active(ids).await, expected);
    }

    async fn limit(&self, downloads: u32) {
        let mut settings = self.core.get_settings().await;
        settings.max_concurrent_downloads = downloads;
        self.core.update_settings(settings).await.unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // Lets the transfers end before their folder is removed.
        let core = self.core.clone();
        tokio::spawn(async move { core.download_manager.pause_all().await });
    }
}

const QUEUED: DownloadStatus = DownloadStatus::Queued;
const PAUSED: DownloadStatus = DownloadStatus::Paused;

#[tokio::test]
async fn stopping_a_queue_and_starting_it_at_once_continues_its_downloads() {
    let test = Fixture::new().await;
    let queue = test.queue(4).await.id;
    let ids = [test.add(queue, QUEUED).await, test.add(queue, QUEUED).await];
    test.core.start_queue(queue).await.unwrap();
    test.expect_active(&ids, &[true, true]).await;
    // Both at the same time, as with two quick clicks.
    let stopping = test.core.clone();
    let stop = tokio::spawn(async move { stopping.stop_queue(queue).await });
    tokio::task::yield_now().await;
    test.core.start_queue(queue).await.unwrap();
    stop.await.unwrap().unwrap();
    test.expect_active(&ids, &[true, true]).await;
    assert!(test.core.is_queue_running(queue).await);
}

#[tokio::test]
async fn a_download_that_ends_while_its_queue_starts_does_not_end_the_queue() {
    let test = Fixture::new().await;
    let queue = test.queue(1).await.id;
    let mut ids = Vec::new();
    for _ in 0..20 {
        ids.push(test.add(queue, PAUSED).await);
    }
    let ending = {
        let core = test.core.clone();
        tokio::spawn(async move {
            loop {
                core.advance_queues(Advance { queue: Some(queue), may_finish: true });
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    test.core.start_queue(queue).await.unwrap();
    ending.abort();
    assert!(test.core.is_queue_running(queue).await);
    assert!(test.core.download_manager.is_active(ids[0]).await);
}

#[tokio::test]
async fn a_download_that_can_never_start_fails_and_lets_the_queue_end() {
    let test = Fixture::new().await;
    let queue = test.queue(1).await.id;
    let id = test.add(queue, QUEUED).await;
    let mut download = test.core.get_download(id).await.unwrap();
    // A media job without its selection.
    download.url = "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into();
    test.core.download_manager.db().upsert_download(&download).await.unwrap();
    test.core.start_queue(queue).await.unwrap();
    for _ in 0..250 {
        if !test.core.is_queue_running(queue).await { break; }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!test.core.is_queue_running(queue).await);
    let failed = test.core.get_download(id).await.unwrap();
    assert_eq!(failed.status, DownloadStatus::Failed);
    assert!(failed.error.is_some());
}

#[tokio::test]
async fn a_download_whose_address_is_being_replaced_waits_for_that() {
    let test = Fixture::new().await;
    let queue = test.queue(1).await.id;
    let id = test.add(queue, PAUSED).await;
    let session = test.core.download_manager.begin_refresh(id).await.unwrap();
    test.core.download_manager.db().update_download_status(id, QUEUED, None).await.unwrap();
    test.core.start_queue(queue).await.unwrap();
    test.expect_active(&[id], &[false]).await;
    assert_eq!(test.status(id).await, QUEUED);
    assert!(test.core.is_queue_running(queue).await);
    test.core.download_manager.cancel_refresh(session.session_id).await;
    test.expect_active(&[id], &[true]).await;
}

#[tokio::test]
async fn pausing_one_download_lets_the_next_one_run() {
    let test = Fixture::new().await;
    let queue = test.queue(1).await.id;
    let ids = [test.add(queue, QUEUED).await, test.add(queue, QUEUED).await];
    test.core.start_queue(queue).await.unwrap();
    test.expect_active(&ids, &[true, false]).await;
    test.core.pause_download(ids[0]).await.unwrap();
    test.expect_active(&ids, &[false, true]).await;
    assert_eq!(test.status(ids[0]).await, PAUSED);
    assert!(test.core.is_queue_running(queue).await);

    // Pausing everything, or stopping the queue, must not start the others.
    let last = test.add(queue, QUEUED).await;
    test.core.pause_all_downloads().await.unwrap();
    test.expect_active(&[ids[0], ids[1], last], &[false; 3]).await;
    test.core.start_queue(queue).await.unwrap();
    test.expect_active(&[ids[0], ids[1], last], &[true, false, false]).await;
    test.core.stop_queue(queue).await.unwrap();
    test.expect_active(&[ids[0], ids[1], last], &[false; 3]).await;
}

/// As "Pause selected" does it: each pause frees a slot for the next one, which
/// is about to be paused as well.
#[tokio::test]
async fn pausing_the_downloads_of_a_running_queue_one_by_one_pauses_them_all() {
    let test = Fixture::new().await;
    let queue = test.queue(1).await.id;
    let mut ids = Vec::new();
    for _ in 0..40 {
        ids.push(test.add(queue, QUEUED).await);
    }
    test.core.start_queue(queue).await.unwrap();
    for (number, id) in ids.iter().enumerate() {
        test.core.pause_download(*id).await.unwrap();
        // The next request arrives a varying moment later.
        tokio::time::sleep(Duration::from_millis(number as u64 % 8)).await;
    }
    test.expect_active(&ids, &vec![false; ids.len()]).await;
    for id in ids {
        assert_eq!(test.status(id).await, PAUSED);
    }
}

#[tokio::test]
async fn several_downloads_start_within_the_limits_without_starting_their_queue() {
    let test = Fixture::new().await;
    test.limit(3).await;
    let queue = test.queue(2).await.id;
    let other = test.add(queue, QUEUED).await;
    let ids = [test.add(queue, PAUSED).await, test.add(queue, DownloadStatus::Failed).await, test.add(queue, QUEUED).await];
    let done = test.add(queue, DownloadStatus::Completed).await;
    let refused = test.core.start_within_limits(&[ids[0], ids[1], ids[2], done]).await;
    assert_eq!(refused.iter().map(|(id, _)| *id).collect::<Vec<_>>(), [done]);
    test.expect_active(&ids, &[true, true, false]).await;
    assert_eq!(test.status(ids[2]).await, QUEUED);
    assert!(!test.core.is_queue_running(queue).await);

    // The third takes the first free slot; the other was never asked for.
    test.core.cancel_download(ids[1]).await.unwrap();
    test.expect_active(&[ids[0], ids[2], other], &[true, true, false]).await;
    test.core.pause_download(ids[0]).await.unwrap();
    test.expect_active(&[ids[0], ids[2], other], &[false, true, false]).await;
}

#[tokio::test]
async fn a_higher_limit_starts_waiting_downloads() {
    let test = Fixture::new().await;
    test.limit(1).await;
    let queue = test.queue(4).await.id;
    let ids = [test.add(queue, QUEUED).await, test.add(queue, QUEUED).await, test.add(queue, QUEUED).await];
    test.core.start_queue(queue).await.unwrap();
    test.expect_active(&ids, &[true, false, false]).await;
    test.limit(2).await;
    test.expect_active(&ids, &[true, true, false]).await;
    test.limit(0).await;
    test.expect_active(&ids, &[true, true, true]).await;
}

#[tokio::test]
async fn lost_events_do_not_leave_a_queue_waiting() {
    let test = Fixture::new().await;
    let queue = test.queue(1).await.id;
    let ids = [test.add(queue, QUEUED).await, test.add(queue, QUEUED).await];
    test.core.start_queue(queue).await.unwrap();
    test.expect_active(&ids, &[true, false]).await;
    // The listener cannot run in between, so it loses the first events. The
    // end of the first download is not even announced.
    test.core.download_manager.pause(ids[0]).await.unwrap();
    for segment_index in 0..3000 {
        test.core.emit(CoreEvent::SegmentProgress { download_id: ids[0], segment_index, downloaded: 1 });
    }
    test.expect_active(&ids, &[false, true]).await;
}

#[tokio::test]
async fn a_crash_continues_what_was_running_and_leaves_paused_downloads_alone() {
    let mut test = Fixture::new().await;
    test.limit(3).await;
    let night = test.queue(2).await.id;
    let running = [test.add(night, DownloadStatus::Downloading).await, test.add(night, QUEUED).await, test.add(night, QUEUED).await];
    let paused = test.add(night, PAUSED).await;
    // Started one by one in a queue that does not run.
    let single = test.add(Uuid::nil(), DownloadStatus::Downloading).await;
    let later = test.add(Uuid::nil(), QUEUED).await;
    let requested = test.add(Uuid::nil(), QUEUED).await;
    let video = test.add(Uuid::nil(), DownloadStatus::Downloading).await;
    let mut download = test.core.get_download(video).await.unwrap();
    download.web_media = Some(serde_json::json!({ "source_key": "captured" }));
    test.core.download_manager.db().upsert_download(&download).await.unwrap();
    test.core.queue_manager.state.update(|state| {
        state.running.insert(night);
        state.requested.insert(requested);
    }).await;

    // A command that only opens the data directory starts nothing, and does
    // not use up the record either.
    test.reopen().await;
    let all = [running[0], running[1], running[2], paused, single, later, requested, video];
    test.expect_active(&all, &[false; 8]).await;
    assert_eq!(test.status(running[0]).await, PAUSED);

    test.reopen().await;
    test.core.start_automation().await;
    test.expect_active(&all, &[true, true, false, false, true, false, false, false]).await;
    assert!(test.core.is_queue_running(night).await);
    assert_eq!(test.status(paused).await, PAUSED);
    assert_eq!(test.status(video).await, PAUSED, "its browser session is gone");
    // The global limit holds the others back, not the end of the last run.
    test.limit(0).await;
    test.expect_active(&all, &[true, true, false, false, true, false, true, false]).await;
    test.core.scheduler.stop().await;
}

#[tokio::test]
async fn closing_the_application_continues_later_what_it_interrupted() {
    let mut test = Fixture::new().await;
    let queue = test.queue(2).await.id;
    let ids = [test.add(queue, QUEUED).await, test.add(queue, QUEUED).await, test.add(queue, QUEUED).await];
    let single = test.add(Uuid::nil(), PAUSED).await;
    test.core.start_queue(queue).await.unwrap();
    test.core.resume_download(single).await.unwrap();
    test.expect_active(&[ids[0], ids[1], ids[2], single], &[true, true, false, true]).await;
    test.core.pause_download(ids[0]).await.unwrap();
    test.expect_active(&[ids[0], ids[1], ids[2], single], &[false, true, true, true]).await;
    test.core.shutdown().await.unwrap();
    test.expect_active(&[ids[0], ids[1], ids[2], single], &[false; 4]).await;

    test.reopen().await;
    test.core.start_automation().await;
    test.expect_active(&[ids[0], ids[1], ids[2], single], &[false, true, true, true]).await;
    assert_eq!(test.status(ids[0]).await, PAUSED, "the user paused this one");

    // What the user stops is not continued by the next start.
    test.core.stop_queue(queue).await.unwrap();
    test.core.pause_download(single).await.unwrap();
    test.core.shutdown().await.unwrap();
    test.reopen().await;
    test.core.start_automation().await;
    test.expect_active(&[ids[0], ids[1], ids[2], single], &[false; 4]).await;
    test.core.scheduler.stop().await;
}

#[tokio::test]
async fn a_schedule_makes_up_for_what_it_missed_and_respects_a_manual_stop() {
    use chrono::{Datelike, NaiveTime};
    let test = Fixture::new().await;
    let queue = test.queue(1).await.id;
    let id = test.add(queue, QUEUED).await;
    let day = chrono::Local::now().date_naive() + chrono::Duration::days(1);
    let at = |hour, minute| NaiveTime::from_hms_opt(hour, minute, 0).unwrap();
    let schedule = Schedule {
        enabled: true, start_time: Some(at(2, 0)), stop_time: Some(at(6, 0)), days: vec![day.weekday()],
    };
    let options = QueueOptions { schedule: Some(Some(schedule)), ..Default::default() };
    test.core.update_queue(queue, options).await.unwrap();
    let check = |hour, minute| {
        let core = test.core.clone();
        async move { crate::scheduler::check_schedules(&core.queue_manager, &core, day.and_time(at(hour, minute))).await }
    };

    check(1, 59).await;
    assert!(!test.core.is_queue_running(queue).await);
    let mut events = test.core.subscribe();
    check(2, 5).await; // it was asleep at two
    assert!(test.core.is_queue_running(queue).await);
    test.expect_active(&[id], &[true]).await;
    let mut announced = 0;
    while let Ok(event) = events.try_recv() {
        announced += matches!(event, CoreEvent::QueueStarted { .. }) as u32;
    }
    assert_eq!(announced, 1);

    test.core.stop_queue(queue).await.unwrap();
    check(2, 6).await;
    assert!(!test.core.is_queue_running(queue).await, "the user stopped it");

    test.core.start_queue(queue).await.unwrap();
    check(9, 0).await; // and at six
    assert!(!test.core.is_queue_running(queue).await);
    assert_eq!(test.status(id).await, PAUSED);
}

#[tokio::test]
async fn a_scheduled_start_is_followed_after_the_last_download_was_paused() {
    use chrono::{Datelike, NaiveTime};
    let test = Fixture::new().await;
    let queue = test.queue(1).await.id;
    let paused = test.add(queue, QUEUED).await;
    let day = chrono::Local::now().date_naive() + chrono::Duration::days(1);
    let at = |hour| NaiveTime::from_hms_opt(hour, 0, 0).unwrap();
    let schedule = Schedule { enabled: true, start_time: Some(at(22)), stop_time: None, days: vec![day.weekday()] };
    let options = QueueOptions { schedule: Some(Some(schedule)), ..Default::default() };
    test.core.update_queue(queue, options).await.unwrap();
    test.core.start_queue(queue).await.unwrap();
    test.expect_active(&[paused], &[true]).await;
    test.core.pause_download(paused).await.unwrap();
    let added = test.add(queue, QUEUED).await;
    test.expect_active(&[paused, added], &[false, false]).await;
    let check = |hour| crate::scheduler::check_schedules(&test.core.queue_manager, &test.core, day.and_time(at(hour)));
    check(21).await;
    test.expect_active(&[paused, added], &[false, false]).await;
    check(22).await;
    test.expect_active(&[paused, added], &[true, false]).await;
}

#[tokio::test]
async fn retrying_a_running_download_leaves_it_alone() {
    let test = Fixture::new().await;
    let id = test.add(Uuid::nil(), PAUSED).await;
    test.core.resume_download(id).await.unwrap();
    for _ in 0..250 {
        if test.status(id).await == DownloadStatus::Downloading { break; }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    test.core.retry_download(id).await.unwrap();
    assert_eq!(test.status(id).await, DownloadStatus::Downloading);
    test.expect_active(&[id], &[true]).await;
}

#[tokio::test]
async fn stopping_a_queue_also_forgets_what_an_earlier_run_left_behind() {
    let mut test = Fixture::new().await;
    let queue = test.queue(1).await.id;
    let ids = [test.add(queue, DownloadStatus::Downloading).await, test.add(queue, QUEUED).await];
    test.core.queue_manager.state.update(|state| state.running.insert(queue)).await;
    // Stopped, from the command line for example, before anything continued it.
    test.reopen().await;
    test.core.stop_queue(queue).await.unwrap();
    test.reopen().await;
    test.core.start_automation().await;
    test.expect_active(&ids, &[false, false]).await;
    test.core.scheduler.stop().await;
}

#[tokio::test]
async fn a_schedule_that_ended_a_window_while_closed_wins_over_continuing() {
    use chrono::Datelike;
    let mut test = Fixture::new().await;
    let queue = test.queue(1).await.id;
    let id = test.add(queue, DownloadStatus::Downloading).await;
    // A window that ended a minute ago, after it was last looked at.
    let now = chrono::Local::now().naive_local();
    let (start, stop) = (now - chrono::Duration::minutes(3), now - chrono::Duration::minutes(1));
    let schedule = Schedule {
        enabled: true, start_time: Some(start.time()), stop_time: Some(stop.time()), days: vec![start.weekday()],
    };
    let options = QueueOptions { schedule: Some(Some(schedule)), ..Default::default() };
    test.core.update_queue(queue, options).await.unwrap();
    test.core.queue_manager.state.update(|state| {
        state.running.insert(queue);
        state.schedules.insert(queue, start);
    }).await;
    test.reopen().await;
    test.core.start_automation().await;
    test.expect_active(&[id], &[false]).await;
    assert!(!test.core.is_queue_running(queue).await);
    test.core.scheduler.stop().await;
}

#[tokio::test]
async fn deleting_a_queue_frees_its_running_downloads_from_its_limit() {
    const SIZE: usize = 4 << 20;
    let mut test = Fixture::new().await;
    test.server = fast(SIZE).await;
    let options = QueueOptions { speed_limit: Some(Some(100 * 1024)), ..Default::default() };
    let queue = test.core.create_queue("Slow", options).await.unwrap().id;
    let id = test.add(queue, QUEUED).await;
    let limited = test.add(queue, PAUSED).await;
    test.core.update_download_speed_limit(limited, Some(5000)).await.unwrap();
    test.core.start_queue(queue).await.unwrap();
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_ne!(test.status(id).await, DownloadStatus::Completed, "the limit is not in effect");

    let mut events = test.core.subscribe();
    let deleted = Instant::now();
    test.core.delete_queue(queue).await.unwrap();
    while test.status(id).await != DownloadStatus::Completed {
        assert!(deleted.elapsed() < Duration::from_secs(15), "still limited to 100 KiB/s");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let kept = test.core.get_download(limited).await.unwrap();
    assert_eq!((kept.queue_id, kept.speed_limit), (Uuid::nil(), Some(5000)), "its own limit stays");
    let mut moved = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let CoreEvent::DownloadUpdated { download } = event {
            if download.queue_id == Uuid::nil() && !moved.contains(&download.id) { moved.push(download.id); }
        }
    }
    assert!(moved.contains(&id) && moved.contains(&limited));
}

#[tokio::test]
async fn moving_downloads_continues_after_one_that_cannot_move_and_starts_the_others() {
    let test = Fixture::new().await;
    let night = test.queue(2).await.id;
    let keep = test.add(night, QUEUED).await;
    test.core.start_queue(night).await.unwrap();
    let busy = test.add(Uuid::nil(), PAUSED).await;
    let session = test.core.download_manager.begin_refresh(busy).await.unwrap();
    let moved = test.add(Uuid::nil(), QUEUED).await;
    assert!(test.core.move_downloads(vec![busy, moved], night).await.is_err());
    assert_eq!(test.core.get_download(moved).await.unwrap().queue_id, night);
    assert_eq!(test.core.get_download(busy).await.unwrap().queue_id, Uuid::nil());
    test.expect_active(&[keep, moved, busy], &[true, true, false]).await;

    // Nor does a queue lose some of its downloads when it cannot be deleted.
    let other = test.queue(1).await.id;
    test.core.download_manager.cancel_refresh(session.session_id).await;
    test.core.move_downloads(vec![moved, busy], other).await.unwrap();
    let session = test.core.download_manager.begin_refresh(busy).await.unwrap();
    assert!(test.core.delete_queue(other).await.is_err());
    assert_eq!(test.core.get_download(moved).await.unwrap().queue_id, other);
    test.core.download_manager.cancel_refresh(session.session_id).await;
}

#[tokio::test]
async fn a_silent_server_does_not_hold_up_adding_a_download() {
    let test = Fixture::new().await;
    let address = format!("{}/download?id=5", test.server);
    let out = test.root.path().join("out");
    let add = |known| test.core.add_known_download(&address, out.clone(), Uuid::nil(), None, None, known, false);
    let began = Instant::now();
    let known = KnownFile { filename: Some("a/b: report.pdf".into()), size: Some(5), ..Default::default() };
    let named = add(known.clone()).await.unwrap();
    assert!(began.elapsed() < Duration::from_secs(2), "a known name needs no request");
    assert_eq!((named.filename.as_str(), named.size), ("b_ report.pdf", Some(5)));
    // Added at the same time, each gets a name of its own.
    let (second, third) = tokio::join!(add(known.clone()), add(known));
    assert_ne!(second.unwrap().filename, third.unwrap().filename);

    let began = Instant::now();
    assert_eq!(add(KnownFile::default()).await.unwrap().filename, "download");
    assert!(began.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn a_login_for_one_download_is_used_but_not_saved() {
    let mut test = Fixture::new().await;
    // Asks everyone for a login, and answers "me" with "secret".
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    test.server = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = vec![0; 8192];
                while let Ok(read @ 1..) = socket.read(&mut request).await {
                    let request = String::from_utf8_lossy(&request[..read]).to_lowercase();
                    let answer = if request.contains("authorization: basic bwu6c2vjcmv0") {
                        "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\ndata"
                    } else {
                        "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic\r\nContent-Length: 0\r\n\r\n"
                    };
                    if socket.write_all(answer.as_bytes()).await.is_err() { return }
                }
            });
        }
    });
    let id = test.add(Uuid::nil(), PAUSED).await;
    let end = |id| {
        let core = test.core.clone();
        async move {
            for _ in 0..500 {
                let status = core.get_download(id).await.unwrap().status;
                if matches!(status, DownloadStatus::Completed | DownloadStatus::Failed) { return status; }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("the download did not end");
        }
    };
    test.core.resume_download(id).await.unwrap();
    assert_eq!(end(id).await, DownloadStatus::Failed);
    test.core.download_manager.set_session_login(id, "me".into(), "secret".into()).await.unwrap();
    test.core.retry_download(id).await.unwrap();
    test.core.wait_until_idle(id).await;
    assert_eq!(end(id).await, DownloadStatus::Completed);
    assert!(test.core.get_all_credentials().await.unwrap().is_empty());
    assert!(!test.core.export_data(true).await.unwrap().contains("secret"));
}

#[tokio::test]
async fn cancelled_downloads_do_not_keep_a_queue_from_being_finished() {
    let test = Fixture::new().await;
    let queue = test.queue(1).await.id;
    test.add(queue, DownloadStatus::Cancelled).await;
    assert!(test.core.finished_queue_action(queue).await.unwrap().is_none(), "it did nothing");
    test.add(queue, DownloadStatus::Completed).await;
    assert!(test.core.finished_queue_action(queue).await.unwrap().is_some());
    test.add(queue, PAUSED).await;
    assert!(test.core.finished_queue_action(queue).await.unwrap().is_none());
    test.core.advance_queues(Advance { queue: None, may_finish: true });
}
