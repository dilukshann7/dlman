//! Transfers from servers that punish or neglect parallel connections.
//!
//! A download manager must never lose to a browser's single stream, so each
//! case bounds the transfer by what one plain connection would need.

use super::*;
use std::sync::atomic::AtomicUsize;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use uuid::Uuid;

const MIB: u64 = 1024 * 1024;

/// What happens to a request beyond the server's connection allowance.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Excess {
    Status(u16),
    /// The connection is closed without an answer.
    Close,
    /// The request is accepted but not answered until a slot is free.
    Queue,
    /// This whole response is sent.
    Answer(&'static str),
}

#[derive(Clone, Copy)]
struct Host {
    size: u64,
    /// Bytes per second shared by all connections of this client.
    total_rate: u64,
    /// Simultaneous transfers allowed for this client.
    allowance: usize,
    excess: Excess,
    /// The n-th transfer (1-based) runs at this many bytes per second.
    slow: Option<(usize, u64)>,
    /// The n-th transfer (1-based) goes silent after this many bytes.
    silent: Option<(usize, u64)>,
    /// `/file` redirects to a differently tagged copy after this delay.
    redirect: Option<Duration>,
    /// Redirects lead to one file through addresses that serve this many requests.
    link_uses: Option<usize>,
    /// Whether byte ranges are supported.
    ranges: bool,
    /// The first transfer is cut after this many bytes.
    cut_first: Option<u64>,
    /// This many connections are closed unanswered before any is served.
    outage: usize,
    /// After this time every connection is cut and none is accepted any more.
    dies: Option<Duration>,
    /// The most bytes one range response carries.
    piece: Option<u64>,
    /// How HEAD requests are answered: status and Content-Length.
    head: Option<(u16, u64)>,
    /// Further response headers.
    headers: &'static str,
    /// Requests without this Authorization header are refused.
    login: Option<&'static str>,
    /// Accepted requests are answered after this delay, refusals at once.
    thinking: Duration,
    /// The n-th transfer (1-based) is accepted but never answered.
    mute: Option<usize>,
    /// After this time another file of the same size is served. Neither version
    /// has a strong ETag.
    replaced: Option<Duration>,
    /// The other version has the same bytes; every response has its own date.
    relabelled: bool,
    /// Connections reach two nodes in turn, each with its own ETag.
    nodes: bool,
    /// Requests after this time are denied; accepted ones go on.
    expires: Option<Duration>,
    /// Between these times all transfers together get only this rate.
    fades: Option<(Duration, Duration, u64)>,
    /// After this time the first mirror is down.
    down: Option<Duration>,
    /// How an address answers that has served its `link_uses`.
    expired: u16,
    /// This many requests for `/file` are answered 503, after the first.
    busy_redirector: usize,
    /// Redirects lead to another origin.
    elsewhere: bool,
    /// Appended to the address of a mirror as it is.
    suffix: &'static str,
    /// Redirects set a cookie, without which mirrors redirect back.
    cookie: bool,
    /// After this time every connection is cut, one after another, and new ones
    /// are closed after a while.
    vanishes: Option<Duration>,
    /// After this time requests are accepted, but one connection after another
    /// sends no more data.
    hollow: Option<Duration>,
    /// They delete that cookie instead.
    deletes_cookie: bool,
    /// How long a closed connection still counts as open.
    lingers: Duration,
    /// Range responses have an invalid Content-Range.
    malformed: bool,
    /// All transfers but the first together run at this many bytes per second.
    favoured_first: Option<u64>,
    /// All transfers but the first are answered after this delay.
    hesitant: Duration,
    /// Transfers that start while another runs are cut after this many bytes.
    cut_extra: Option<u64>,
    /// Parallel transfers cost this many times the bandwidth, as disk seeks do.
    seeking: Option<u64>,
}

impl Default for Host {
    fn default() -> Self {
        Self {
            size: 24 * MIB,
            total_rate: 12 * MIB,
            allowance: usize::MAX,
            excess: Excess::Queue,
            slow: None,
            silent: None,
            redirect: None,
            link_uses: None,
            ranges: true,
            cut_first: None,
            outage: 0,
            dies: None,
            piece: None,
            head: None,
            headers: "",
            login: None,
            thinking: Duration::ZERO,
            mute: None,
            replaced: None,
            relabelled: false,
            nodes: false,
            expires: None,
            fades: None,
            down: None,
            expired: 403,
            busy_redirector: 0,
            elsewhere: false,
            suffix: "",
            cookie: false,
            malformed: false,
            favoured_first: None,
            hesitant: Duration::ZERO,
            cut_extra: None,
            seeking: None,
            deletes_cookie: false,
            vanishes: None,
            hollow: None,
            lingers: Duration::ZERO,
        }
    }
}

struct State {
    host: Host,
    started: Instant,
    bandwidth: RateLimiter,
    /// For the transfers after the first; see `favoured_first`.
    neglected: RateLimiter,
    active: AtomicUsize,
    transfers: AtomicUsize,
    refused: AtomicUsize,
    redirects: AtomicUsize,
    connections: AtomicUsize,
    outages: AtomicUsize,
    link_uses: std::sync::Mutex<std::collections::HashMap<String, usize>>,
    /// When each connection last sent data.
    sending: std::sync::Mutex<std::collections::HashMap<usize, Instant>>,
    /// Another origin served by the same host.
    elsewhere: std::net::SocketAddr,
}

struct Fixture {
    url: String,
    state: Arc<State>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Slot(Arc<State>);
impl Drop for Slot {
    fn drop(&mut self) {
        let state = self.0.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) if !state.host.lingers.is_zero() => {
                runtime.spawn(async move {
                    tokio::time::sleep(state.host.lingers).await;
                    state.active.fetch_sub(1, Ordering::AcqRel);
                });
            }
            _ => { state.active.fetch_sub(1, Ordering::AcqRel); }
        }
    }
}

fn byte_at(offset: u64) -> u8 {
    (offset % 251) as u8
}

async fn serve(host: Host) -> Fixture {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bandwidth = RateLimiter::new(host.total_rate);
    bandwidth.acquire(host.total_rate).await; // No free first second.
    let state = Arc::new(State {
        host,
        started: Instant::now(),
        bandwidth,
        neglected: RateLimiter::new(host.favoured_first.unwrap_or(0)),
        active: AtomicUsize::new(0),
        transfers: AtomicUsize::new(0),
        refused: AtomicUsize::new(0),
        redirects: AtomicUsize::new(0),
        connections: AtomicUsize::new(0),
        outages: AtomicUsize::new(0),
        link_uses: Default::default(),
        sending: Default::default(),
        elsewhere: other.local_addr().unwrap(),
    });
    let shared = state.clone();
    let task = tokio::spawn(async move {
        let mut handlers = JoinSet::new();
        if let Some((from, to, rate)) = shared.host.fades {
            let state = shared.clone();
            handlers.spawn(async move {
                tokio::time::sleep(from).await;
                state.bandwidth.set_limit(rate).await;
                tokio::time::sleep(to - from).await;
                state.bandwidth.set_limit(state.host.total_rate).await;
            });
        }
        loop {
            let (socket, _) = tokio::select! {
                accepted = listener.accept() => accepted.unwrap(),
                accepted = other.accept() => accepted.unwrap(),
                _ = handlers.join_next(), if !handlers.is_empty() => continue,
            };
            let state = shared.clone();
            let id = state.connections.fetch_add(1, Ordering::AcqRel);
            handlers.spawn(async move { let _ = connection(socket, &state, id).await; });
        }
    });
    Fixture { url: format!("http://{address}/file"), state, task }
}

async fn connection(mut socket: TcpStream, state: &Arc<State>, id: usize) -> std::io::Result<()> {
    let _ = socket.set_nodelay(true);
    let host = state.host;
    let mut buffer = Vec::new();
    loop {
        let end = loop {
            if let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                break end + 4;
            }
            let mut chunk = [0u8; 4096];
            let read = socket.read(&mut chunk).await?;
            if read == 0 {
                return Ok(());
            }
            buffer.extend_from_slice(&chunk[..read]);
        };
        let head = String::from_utf8_lossy(&buffer[..end]).into_owned();
        buffer.drain(..end);
        if host.vanishes.is_some_and(|after| state.started.elapsed() >= after) {
            tokio::time::sleep(Duration::from_millis(2500)).await;
            return Ok(());
        }
        let is_dead = || host.dies.is_some_and(|after| state.started.elapsed() >= after);
        if is_dead() || state.outages.fetch_add(1, Ordering::AcqRel) < host.outage {
            return Ok(());
        }
        if let (Some(delay), true) = (host.redirect, head.contains(" /file")) {
            tokio::time::sleep(delay).await;
            let mirror = state.redirects.fetch_add(1, Ordering::AcqRel);
            if (1..=host.busy_redirector).contains(&mirror) {
                socket.write_all(b"HTTP/1.1 503 Busy\r\nContent-Length: 0\r\n\r\n").await?;
                continue;
            }
            let origin = if host.elsewhere { format!("http://{}", state.elsewhere) } else { String::new() };
            let cookie = match (host.cookie, host.deletes_cookie) {
                (true, false) => "Set-Cookie: seen=1; Path=/; HttpOnly\r\n",
                (true, true) => "Set-Cookie: seen=deleted; expires=Thu, 01-Jan-1970 00:00:01 GMT; Path=/\r\n",
                _ => "",
            };
            socket
                .write_all(format!("HTTP/1.1 302 Found\r\nLocation: {origin}/mirror{mirror}{}\r\n{cookie}Content-Length: 0\r\n\r\n", host.suffix).as_bytes())
                .await?;
            continue;
        }
        if host.cookie && !head.contains("seen=1") {
            socket.write_all(b"HTTP/1.1 302 Found\r\nLocation: /file\r\nContent-Length: 0\r\n\r\n").await?;
            continue;
        }
        if host.expires.is_some_and(|after| state.started.elapsed() >= after) {
            socket.write_all(b"HTTP/1.1 403 Expired\r\nContent-Length: 0\r\n\r\n").await?;
            continue;
        }
        // Mirrors of one file rarely agree on its ETag.
        let path = head.split(' ').nth(1).unwrap_or("").to_owned();
        let etag = if host.nodes { format!("node{}", id % 2) } else if host.link_uses.is_some() { "same".into() } else { path.replace('/', "") };
        if path.contains("expired") {
            socket.write_all(b"HTTP/1.1 403 Expired\r\nContent-Length: 0\r\n\r\n").await?;
            continue;
        }
        let is_down = || path == "/mirror0" && host.down.is_some_and(|after| state.started.elapsed() >= after);
        if is_down() {
            socket.write_all(b"HTTP/1.1 502 Down\r\nContent-Length: 0\r\n\r\n").await?;
            continue;
        }
        if let Some(allowed) = host.link_uses {
            let uses = {
                let mut uses = state.link_uses.lock().unwrap();
                let uses = uses.entry(path.clone()).or_default();
                *uses += 1;
                *uses
            };
            if uses > allowed {
                socket.write_all(format!("HTTP/1.1 {} Expired\r\nContent-Length: 0\r\n\r\n", host.expired).as_bytes()).await?;
                continue;
            }
        }
        if let (Some((status, length)), true) = (host.head, head.starts_with("HEAD ")) {
            socket
                .write_all(format!("HTTP/1.1 {status} Answer\r\nContent-Type: text/html\r\nContent-Length: {length}\r\n\r\n").as_bytes())
                .await?;
            continue;
        }
        if host.login.is_some_and(|login| !head.to_ascii_lowercase().contains(&login.to_ascii_lowercase())) {
            socket.write_all(b"HTTP/1.1 401 Login\r\nContent-Length: 0\r\n\r\n").await?;
            continue;
        }
        if head.starts_with("HEAD ") {
            socket
                .write_all(format!("HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nETag: \"{etag}\"\r\nContent-Length: {}\r\n\r\n", host.size).as_bytes())
                .await?;
            continue;
        }
        while state.active.fetch_add(1, Ordering::AcqRel) >= host.allowance {
            state.active.fetch_sub(1, Ordering::AcqRel);
            match host.excess {
                Excess::Status(status) => {
                    state.refused.fetch_add(1, Ordering::AcqRel);
                    socket
                        .write_all(format!("HTTP/1.1 {status} Refused\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes())
                        .await?;
                    return Ok(());
                }
                Excess::Close => {
                    state.refused.fetch_add(1, Ordering::AcqRel);
                    return Ok(());
                }
                Excess::Answer(answer) => {
                    state.refused.fetch_add(1, Ordering::AcqRel);
                    socket.write_all(answer.as_bytes()).await?;
                    return Ok(());
                }
                Excess::Queue => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
        let _slot = Slot(state.clone());
        let number = state.transfers.fetch_add(1, Ordering::AcqRel) + 1;
        if host.mute == Some(number) {
            std::future::pending::<()>().await;
        }
        tokio::time::sleep(if number > 1 { host.thinking.max(host.hesitant) } else { host.thinking }).await;
        let range = head.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case("range").then(|| value.trim().trim_start_matches("bytes=").to_owned())
        });
        let range = range.filter(|_| host.ranges);
        let (start, last) = match range.as_deref().and_then(|r| r.split_once('-')) {
            Some((a, b)) => (a.parse().unwrap(), b.parse::<u64>().unwrap_or(host.size - 1)),
            None => (0, host.size - 1),
        };
        let last = host.piece.filter(|_| range.is_some()).map_or(last, |piece| last.min(start + piece - 1));
        let status = if range.is_some() { "206 Partial Content" } else { "200 OK" };
        let version = host.replaced.map(|after| u8::from(state.started.elapsed() >= after));
        let version = if host.relabelled { Some((number % 9) as u8) } else { version };
        let validators = match version {
            Some(version) => format!("ETag: W/\"v{version}\"\r\nLast-Modified: Thu, 0{} Jan 2026 00:00:00 GMT\r\n", version + 1),
            None => format!("ETag: \"{etag}\"\r\n"),
        };
        socket
            .write_all(
                format!(
                    "HTTP/1.1 {status}\r\n{validators}{}{}Content-Length: {}\r\n\r\n",
                    host.headers,
                    if range.is_some() { format!("Content-Range: bytes{}{start}-{last}/{}\r\n", if host.malformed { "=" } else { " " }, host.size) } else { String::new() },
                    last + 1 - start
                )
                .as_bytes(),
            )
            .await?;
        let own = match host.slow {
            Some((n, rate)) if n == number => {
                let own = RateLimiter::new(rate);
                own.acquire(rate).await;
                own
            }
            _ if number > 1 => state.neglected.clone(),
            _ => RateLimiter::unlimited(),
        };
        let extra = state.active.load(Ordering::Acquire) > 1;
        let mut offset = start;
        while offset <= last {
            if let Some((n, after)) = host.silent {
                if n == number && offset - start >= after {
                    // Keep the socket open, as a dead NAT mapping would.
                    std::future::pending::<()>().await;
                }
            }
            if extra && host.cut_extra.is_some_and(|after| offset - start >= after) {
                return Ok(());
            }
            if is_dead() || is_down() || number == 1 && host.cut_first.is_some_and(|after| offset - start >= after) {
                return Ok(());
            }
            if host.vanishes.is_some_and(|after| state.started.elapsed() >= after + Duration::from_millis(300 * (number as u64 % 8))) {
                return Ok(());
            }
            if host.hollow.is_some_and(|after| state.started.elapsed() >= after + Duration::from_millis(500 * (number as u64 % 8))) {
                std::future::pending::<()>().await;
            }
            let length = (last + 1 - offset).min(16 * 1024);
            own.acquire(length).await;
            // A connection that nobody reads from does not occupy the disk.
            let shared = {
                let mut sending = state.sending.lock().unwrap();
                sending.insert(id, Instant::now());
                sending.iter().any(|(other, at)| *other != id && at.elapsed() < Duration::from_millis(400))
            };
            let cost = host.seeking.filter(|_| shared).unwrap_or(1);
            state.bandwidth.acquire(length * cost).await;
            let chunk: Vec<u8> = (offset..offset + length).map(|i| byte_at(i).wrapping_add(if host.relabelled { 0 } else { version.unwrap_or(0) })).collect();
            socket.write_all(&chunk).await?;
            offset += length;
        }
    }
}

struct Outcome {
    elapsed: Duration,
    result: Result<(), DlmanError>,
    state: Arc<State>,
}

/// Run one download with the application's default settings.
async fn fetch(host: Host, connections: u32) -> Outcome {
    let fixture = serve(host).await;
    fetch_from(&fixture, connections, &crate::engine::HostGates::default()).await
}

async fn fetch_from(fixture: &Fixture, connections: u32, gates: &crate::engine::HostGates) -> Outcome {
    fetch_limited(fixture, connections, gates, RateLimiter::unlimited()).await
}

async fn fetch_limited(
    fixture: &Fixture,
    connections: u32,
    gates: &crate::engine::HostGates,
    limiter: RateLimiter,
) -> Outcome {
    let host = fixture.state.host;
    let root = tempfile::tempdir().unwrap();
    let db = DownloadDatabase::new(root.path().join("downloads.db")).await.unwrap();
    let mut download = Download::new(fixture.url.clone(), root.path().join("output"), Uuid::nil());
    download.filename = "payload.bin".into();
    let output = download.destination.join(&download.filename);
    db.upsert_download(&download).await.unwrap();
    let (events, _) = broadcast::channel(4096);
    let defaults = dlman_types::Settings::default();
    let task = DownloadTask::new(
        download,
        root.path().join("cache"),
        super::super::manager::transfer_client_for_tests(),
        limiter,
        db,
        events,
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        connections,
        defaults.max_retries,
        defaults.retry_delay_seconds,
    )
    .with_host_gates(gates)
    .with_in_place_writes(true)
    .with_streaming_probe(true);
    let mut task = task;
    if host.seeking.is_some() { task.trial_after = 3.0; }
    let started = Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(50), task.run())
        .await
        .unwrap_or(Err(DlmanError::Timeout));
    let elapsed = started.elapsed();
    if result.is_ok() {
        let bytes = tokio::fs::read(output).await.unwrap();
        assert_eq!(bytes.len() as u64, host.size);
        let foreign = bytes.iter().enumerate().filter(|(i, byte)| **byte != byte_at(*i as u64)).count();
        assert_eq!(foreign, 0, "bytes that do not belong to the file");
    }
    Outcome { elapsed, result, state: fixture.state.clone() }
}

/// A 6 MiB file that one plain connection would fetch in a second. Every case
/// must finish without sitting out the default 30 s retry delay.
fn small() -> Host {
    Host { size: 6 * MIB, total_rate: 6 * MIB, ..Host::default() }
}

fn assert_fast(outcome: &Outcome, seconds: u64) {
    assert!(outcome.result.is_ok(), "{:?}", outcome.result);
    assert!(outcome.elapsed < Duration::from_secs(seconds), "took {:?}", outcome.elapsed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_extra_connections_neither_fail_nor_delay_the_download() {
    for excess in [Excess::Status(403), Excess::Status(429), Excess::Status(503), Excess::Close, Excess::Queue] {
        for allowance in [1, 3] {
            let outcome = fetch(Host { allowance, excess, ..small() }, 8).await;
            assert_fast(&outcome, 10);
            // The host is not pestered with connections it does not want.
            assert!(outcome.state.refused.load(Ordering::Acquire) <= 14);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_or_dead_connection_is_replaced() {
    for host in [
        Host { slow: Some((3, 16 * 1024)), ..small() },
        Host { silent: Some((3, 64 * 1024)), ..small() },
        // Also when it is the first, which continues the probe's response.
        Host { silent: Some((1, 64 * 1024)), ..small() },
    ] {
        assert_fast(&fetch(host, 8).await, 14);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn all_ranges_use_the_mirror_that_answered_first() {
    let outcome = fetch(Host { redirect: Some(Duration::from_millis(50)), ..small() }, 8).await;
    assert_fast(&outcome, 10);
    assert_eq!(outcome.state.redirects.load(Ordering::Acquire), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_link_is_resolved_again() {
    let host = Host { redirect: Some(Duration::ZERO), link_uses: Some(2), ..small() };
    let outcome = fetch(host, 8).await;
    assert_fast(&outcome, 10);
    assert!(outcome.state.redirects.load(Ordering::Acquire) > 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn downloads_share_the_connections_a_host_allows() {
    let fixture = serve(Host { allowance: 2, excess: Excess::Status(503), ..small() }).await;
    let gates = crate::engine::HostGates::default();
    let started = Instant::now();
    let (first, second, third) = tokio::join!(
        fetch_from(&fixture, 8, &gates),
        async {
            tokio::time::sleep(Duration::from_millis(400)).await;
            fetch_from(&fixture, 8, &gates).await
        },
        async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            fetch_from(&fixture, 8, &gates).await
        },
    );
    for outcome in [first, second, third] {
        assert!(outcome.result.is_ok(), "{:?}", outcome.result);
    }
    assert!(started.elapsed() < Duration::from_secs(25), "took {:?}", started.elapsed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transfer_that_cannot_resume_starts_over() {
    let outcome = fetch(Host { ranges: false, cut_first: Some(3 * MIB), ..small() }, 8).await;
    assert_fast(&outcome, 12);
    assert_eq!(outcome.state.transfers.load(Ordering::Acquire), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_first_request_is_repeated() {
    assert_fast(&fetch(Host { outage: 2, ..small() }, 8).await, 15);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_address_is_reported_soon() {
    let outcome = fetch(Host { outage: usize::MAX, ..small() }, 8).await;
    assert!(matches!(outcome.result, Err(DlmanError::Network(_))), "{:?}", outcome.result);
    assert!(outcome.elapsed < Duration::from_secs(40), "took {:?}", outcome.elapsed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn responses_shorter_than_requested_are_continued() {
    for connections in [1, 8] {
        let outcome = fetch(Host { piece: Some(700 * 1024), ..small() }, connections).await;
        assert_fast(&outcome, 10);
        // Each piece costs one request, without verification or failures.
        assert!(outcome.state.transfers.load(Ordering::Acquire) <= 24);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stored_archives_may_be_labelled_as_encoded() {
    let mut fixture = serve(Host { headers: "Content-Encoding: gzip\r\n", ..small() }).await;
    let gates = crate::engine::HostGates::default();
    let refused = fetch_from(&fixture, 8, &gates).await;
    assert!(matches!(refused.result, Err(DlmanError::InvalidOperation(_))), "{:?}", refused.result);
    fixture.url = fixture.url.replace("/file", "/file.tar.gz?token=1");
    assert_fast(&fetch_from(&fixture, 8, &gates).await, 10);
}

/// The application's download manager with one download from `fixture`.
struct Managed {
    _root: tempfile::TempDir,
    manager: crate::engine::DownloadManager,
    events: broadcast::Receiver<dlman_types::CoreEvent>,
    id: Uuid,
}

impl Managed {
    async fn new(fixture: &Fixture, change: impl FnOnce(&mut Download)) -> Self {
        let root = tempfile::tempdir().unwrap();
        let (sender, events) = broadcast::channel(4096);
        let manager = crate::engine::DownloadManager::new(root.path().join("data"), sender).await.unwrap();
        let mut download = Download::new(fixture.url.clone(), root.path().join("output"), Uuid::nil());
        download.filename = "payload.bin".into();
        change(&mut download);
        manager.db().upsert_download(&download).await.unwrap();
        Self { _root: root, manager, events, id: download.id }
    }

    async fn resume(&self) {
        self.manager.resume(self.id, None, 8, 5, 30, None).await.unwrap();
    }

    async fn saved(&self) -> Download {
        self.manager.db().load_download(self.id).await.unwrap().unwrap()
    }

    async fn finish(&self, size: u64) {
        let ended = async {
            while self.manager.is_active(self.id).await {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), ended).await.expect("download did not end");
        let saved = self.saved().await;
        assert_eq!(saved.status, dlman_types::DownloadStatus::Completed, "{:?}", saved.error);
        assert_eq!(saved.size, Some(size));
        assert!(saved.completed_at.is_some());
        let bytes = tokio::fs::read(saved.destination.join(&saved.filename)).await.unwrap();
        assert_eq!(bytes.len() as u64, size);
        assert!(bytes.iter().enumerate().all(|(i, byte)| *byte == byte_at(i as u64)));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wrong_size_from_an_earlier_probe_is_corrected() {
    for (ranges, wrong) in [(false, 0), (false, 1234), (true, 1234)] {
        let fixture = serve(Host { ranges, head: Some((404, 1234)), ..small() }).await;
        let managed = Managed::new(&fixture, |download| download.size = Some(wrong)).await;
        managed.resume().await;
        managed.finish(6 * MIB).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_download_continues_when_resumed_right_after_a_pause() {
    use dlman_types::DownloadStatus;
    let fixture = serve(small()).await;
    let managed = Managed::new(&fixture, |_| {}).await;
    managed.resume().await;
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_millis(150)).await;
        let (paused, ()) = tokio::join!(managed.manager.pause(managed.id), async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            managed.resume().await;
        });
        paused.unwrap();
    }
    managed.manager.pause(managed.id).await.unwrap();
    // The pause is recorded by the time the call returns.
    assert!(!managed.manager.is_active(managed.id).await);
    assert_eq!(managed.saved().await.status, DownloadStatus::Paused);
    managed.resume().await;
    managed.finish(6 * MIB).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resuming_survives_refusals_that_arrive_before_the_first_answer() {
    let fixture = serve(Host {
        size: 24 * MIB,
        allowance: 1,
        excess: Excess::Status(403),
        thinking: Duration::from_millis(250),
        ..small()
    }).await;
    let managed = Managed::new(&fixture, |_| {}).await;
    managed.resume().await;
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_millis(700)).await;
        managed.manager.pause(managed.id).await.unwrap();
        let saved = managed.saved().await;
        assert_eq!(saved.status, dlman_types::DownloadStatus::Paused, "{:?}", saved.error);
        managed.resume().await;
    }
    managed.finish(24 * MIB).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_download_that_is_denied_everywhere_fails_at_once() {
    let fixture = serve(Host { allowance: 0, excess: Excess::Status(403), ..small() }).await;
    let managed = Managed::new(&fixture, |download| {
        download.size = Some(6 * MIB);
        download.supports_range = true;
        download.segments = (0..3).map(|i| dlman_types::Segment::new(i, u64::from(i) * 2 * MIB, (u64::from(i) + 1) * 2 * MIB - 1)).collect();
    }).await;
    managed.resume().await;
    let started = Instant::now();
    while managed.manager.is_active(managed.id).await {
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(started.elapsed() < Duration::from_secs(8));
    }
    assert_eq!(managed.saved().await.status, dlman_types::DownloadStatus::Failed);
}

/// The link's details name the address it leads to. A new download goes there
/// directly, without asking the redirecting server again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_download_starts_at_the_address_its_details_named() {
    let (link, storage) = (serve(small()).await, serve(small()).await);
    let managed = Managed::new(&link, |download| download.final_url = Some(storage.url.clone())).await;
    managed.resume().await;
    managed.finish(6 * MIB).await;
    assert_eq!(link.state.transfers.load(Ordering::Acquire), 0);
}

/// By the time the download starts, that address may have expired or answer
/// with something else. The link itself then decides, whatever it can do.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_download_does_not_depend_on_the_address_its_details_named() {
    let page = Host { size: 5000, ranges: false, headers: "Content-Type: text/html\r\n", ..small() };
    let denied = |status| Host { allowance: 0, excess: Excess::Status(status), ..small() };
    for stale in [page, denied(403), denied(404), denied(503), denied(429), Host { outage: usize::MAX, ..small() }] {
        for ranges in [true, false] {
            let (link, storage) = (serve(Host { ranges, ..small() }).await, serve(stale).await);
            let managed = Managed::new(&link, |download| download.final_url = Some(storage.url.clone())).await;
            managed.resume().await;
            managed.finish(6 * MIB).await;
        }
    }
}

/// The server's name replaces one that was only taken from the address.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_guessed_name_gives_way_to_the_name_the_server_sends() {
    let headers = "Content-Disposition: attachment; filename=\"Report 5.pdf\"\r\n";
    let hostile = "Content-Disposition: attachment; filename=\"..\\..\\../../escaped.pdf\"\r\n";
    for (name, headers, expected) in [
        ("file", headers, "Report 5.pdf"),
        ("file (2)", headers, "Report 5.pdf"),
        ("file.bin", headers, "Report 5.pdf"),
        ("mine.bin", headers, "mine.bin"),
        ("file", hostile, "escaped.pdf"),
    ] {
        let fixture = serve(Host { headers, ..small() }).await;
        let managed = Managed::new(&fixture, |download| download.filename = name.into()).await;
        managed.resume().await;
        managed.finish(6 * MIB).await;
        assert_eq!(managed.saved().await.filename, expected);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_download_can_be_paused_while_its_first_request_is_repeated() {
    use dlman_types::DownloadStatus;
    for host in [Host { outage: usize::MAX, ..small() }, Host { allowance: 0, excess: Excess::Status(503), ..small() }] {
        let fixture = serve(host).await;
        let managed = Managed::new(&fixture, |_| {}).await;
        managed.resume().await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        managed.manager.pause(managed.id).await.unwrap();
        assert_eq!(managed.saved().await.status, DownloadStatus::Paused);
        // It can be continued.
        managed.manager.resume(managed.id, None, 8, 5, 30, None).await.unwrap();
        managed.manager.pause(managed.id).await.unwrap();
        assert_eq!(managed.saved().await.status, DownloadStatus::Paused);
    }
}

/// The other ranges are finished before the patience with it is over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unanswered_request_does_not_hold_up_the_end() {
    assert_fast(&fetch(Host { mute: Some(5), ..Host::default() }, 8).await, 20);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dead_connection_is_replaced_although_a_limit_is_set() {
    let gates = crate::engine::HostGates::default();
    let fixture = serve(Host { silent: Some((5, 256 * 1024)), ..Host::default() }).await;
    assert_fast(&fetch_limited(&fixture, 8, &gates, RateLimiter::new(1024 * MIB)).await, 14);
}

/// Waiting for a low limit is no silence of the server.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_low_limit_does_not_cause_reconnects() {
    let fixture = serve(Host { size: 40 * MIB, total_rate: 100 * MIB, ..Host::default() }).await;
    let gates = crate::engine::HostGates::default();
    let limiter = RateLimiter::new(8 * 1024);
    limiter.acquire(8 * 1024).await;
    let _ = tokio::time::timeout(Duration::from_secs(18), fetch_limited(&fixture, 8, &gates, limiter)).await;
    assert!(fixture.state.transfers.load(Ordering::Acquire) <= 8);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_finished_download_stays_completed_when_cancelled() {
    let fixture = serve(small()).await;
    let managed = Managed::new(&fixture, |_| {}).await;
    managed.resume().await;
    managed.finish(6 * MIB).await;
    managed.manager.cancel(managed.id).await.unwrap();
    let saved = managed.saved().await;
    assert_eq!(saved.status, dlman_types::DownloadStatus::Completed);
    managed.manager.delete(managed.id, true).await.unwrap();
    assert!(!saved.destination.join(&saved.filename).exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleting_while_the_transfer_completes_removes_the_file() {
    for _ in 0..20 {
        let fixture = serve(Host { size: 3 * MIB, total_rate: 200 * MIB, ..Host::default() }).await;
        let managed = Managed::new(&fixture, |_| {}).await;
        let saved = managed.saved().await;
        let file = saved.destination.join(&saved.filename);
        managed.resume().await;
        while !file.exists() { tokio::task::yield_now().await; }
        managed.manager.delete(managed.id, true).await.unwrap();
        assert!(!file.exists());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pause_overrides_a_resume_that_is_still_waiting() {
    let fixture = serve(Host { size: 60 * MIB, ..small() }).await;
    let managed = Managed::new(&fixture, |_| {}).await;
    managed.resume().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    managed.manager.pause(managed.id).await.unwrap();
    // Another download is being deleted.
    let guard = managed.manager.edit_guard(Uuid::new_v4()).await.unwrap();
    tokio::join!(managed.resume(), async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        managed.manager.pause(managed.id).await.unwrap();
        drop(guard);
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!managed.manager.is_active(managed.id).await);
    assert_eq!(managed.saved().await.status, dlman_types::DownloadStatus::Paused);
    // A later resume works as usual.
    managed.resume().await;
    assert!(managed.manager.is_active(managed.id).await);
    managed.manager.pause(managed.id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replacement_link_uses_the_login_entered_for_the_download() {
    // "user:pass"; every address names the same ETag.
    let fixture = serve(Host {
        size: 24 * MIB,
        login: Some("Authorization: Basic dXNlcjpwYXNz"),
        link_uses: Some(1000),
        ..small()
    }).await;
    let managed = Managed::new(&fixture, |_| {}).await;
    managed.manager.set_session_login(managed.id, "user".into(), "pass".into()).await.unwrap();
    managed.resume().await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    managed.manager.pause(managed.id).await.unwrap();
    assert!(managed.saved().await.downloaded > 0);
    let session = managed.manager.begin_refresh(managed.id).await.unwrap();
    managed.manager.refresh_address(session.session_id, Some(format!("{}?new=1", fixture.url)), None).await.unwrap();
    managed.resume().await;
    managed.finish(24 * MIB).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rejected_login_does_not_hide_one_that_is_saved_afterwards() {
    // "user:pass"
    let fixture = serve(Host { login: Some("Authorization: Basic dXNlcjpwYXNz"), ..small() }).await;
    let managed = Managed::new(&fixture, |_| {}).await;
    managed.manager.set_session_login(managed.id, "user".into(), "wrong".into()).await.unwrap();
    managed.resume().await;
    while managed.manager.is_active(managed.id).await {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(managed.saved().await.status, dlman_types::DownloadStatus::Failed);
    let login = dlman_types::SiteCredential::new("127.0.0.1".into(), "user".into(), "pass".into());
    managed.manager.db().upsert_credential(&login).await.unwrap();
    managed.resume().await;
    managed.finish(6 * MIB).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_limit_set_while_a_resume_waits_applies() {
    let fixture = serve(Host { size: 60 * MIB, total_rate: 20 * MIB, ..Host::default() }).await;
    let managed = Managed::new(&fixture, |_| {}).await;
    managed.manager.update_speed_limit(managed.id, Some(MIB)).await.unwrap();
    // Its caller resolved the limit (none) before that change.
    managed.resume().await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    managed.manager.pause(managed.id).await.unwrap();
    let received = managed.saved().await.downloaded;
    assert!(received < 6 * MIB, "{received}");
}

/// Whatever a server answers to one connection too many, the accepted ones go on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_accepted_connection_survives_the_refusals_of_the_others() {
    // The host never notices that a connection was closed.
    let host = Host { allowance: 1, excess: Excess::Status(403), lingers: Duration::from_secs(60), ..small() };
    let outcomes = futures::future::join_all((0..12).map(|_| fetch(host, 8))).await;
    for outcome in outcomes {
        assert_fast(&outcome, 10);
        assert_eq!(outcome.state.transfers.load(Ordering::Acquire), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unusual_refusals_of_extra_connections_do_not_end_the_download() {
    for answer in [
        "HTTP/1.1 429 Busy\r\nRetry-After: 18446744073709551615\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 8\r\nConnection: close\r\n\r\nToo many",
        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    ] {
        for allowance in [1, 3] {
            let outcome = fetch(Host { allowance, excess: Excess::Answer(answer), ..small() }, 8).await;
            assert_fast(&outcome, 10);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nodes_with_their_own_etags_serve_one_download() {
    assert_fast(&fetch(Host { nodes: true, ..small() }, 8).await, 10);
}

/// Requests that were accepted go on after a signed link has expired, however
/// slow they become. A new one in their place would be denied.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn working_connections_are_kept_when_the_link_has_expired() {
    let second = Duration::from_secs(1);
    let host = Host { size: 40 * MIB, expires: Some(second), fades: Some((second, 9 * second, 512 * 1024)), ..Host::default() };
    assert_fast(&fetch(host, 8).await, 20);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_download_waits_for_a_host_that_denies_extra_connections() {
    for (allowance, size) in [(1, 6 * MIB), (2, 24 * MIB), (8, 24 * MIB)] {
        let fixture = serve(Host { size, allowance, excess: Excess::Status(403), ..small() }).await;
        let gates = crate::engine::HostGates::default();
        let (first, second) = tokio::join!(fetch_from(&fixture, 8, &gates), async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            fetch_from(&fixture, 8, &gates).await
        });
        assert_fast(&first, 20);
        assert_fast(&second, 20);
    }
}

/// The host notices late that a connection is closed, just when it is B's turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_download_takes_over_when_the_other_one_ends() {
    let host = Host { size: 27 * MIB, allowance: 1, excess: Excess::Status(403), lingers: Duration::from_millis(2500), ..small() };
    let fixture = serve(host).await;
    let gates = crate::engine::HostGates::default();
    let (first, second) = tokio::join!(fetch_from(&fixture, 8, &gates), async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        fetch_from(&fixture, 8, &gates).await
    });
    assert_fast(&first, 20);
    assert_fast(&second, 20);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resumed_download_waits_for_a_host_that_denies_extra_connections() {
    let fixture = serve(Host { size: 24 * MIB, total_rate: 4 * MIB, allowance: 1, excess: Excess::Status(403), ..Host::default() }).await;
    let managed = Managed::new(&fixture, |_| {}).await;
    managed.resume().await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    managed.manager.pause(managed.id).await.unwrap();
    assert!(managed.saved().await.downloaded > 0);
    let mut other = Download::new(fixture.url.clone(), managed._root.path().join("other"), Uuid::nil());
    other.filename = "other.bin".into();
    managed.manager.db().upsert_download(&other).await.unwrap();
    managed.manager.resume(other.id, None, 8, 5, 30, None).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    managed.manager.resume(managed.id, None, 8, 5, 1, None).await.unwrap();
    managed.finish(24 * MIB).await;
}

/// A dead link says nothing about the connections of other downloads.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_denied_link_takes_no_connections_from_another_download() {
    let fixture = serve(Host::default()).await;
    let expired = Fixture {
        url: format!("{}/expired", fixture.url), state: fixture.state.clone(), task: tokio::spawn(async {}),
    };
    let gates = crate::engine::HostGates::default();
    let (first, second) = tokio::join!(fetch_from(&fixture, 8, &gates), async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        fetch_from(&expired, 8, &gates).await
    });
    assert_fast(&first, 10);
    assert!(matches!(second.result, Err(DlmanError::AuthenticationRequired { status: 403, .. })), "{:?}", second.result);
    assert!(!gates.join(&fixture.url).is_limited());
}

/// The answer that is open while the link is asked again is the only one allowed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_server_without_ranges_that_allows_one_connection_is_used() {
    for excess in [Excess::Status(503), Excess::Close] {
        let host = Host { ranges: false, allowance: 1, excess, redirect: Some(Duration::ZERO), elsewhere: true, ..small() };
        let fixture = serve(host).await;
        let served_by = format!("http://{}/mirror9", fixture.state.elsewhere);
        let managed = Managed::new(&fixture, |download| download.final_url = Some(served_by)).await;
        managed.resume().await;
        managed.finish(6 * MIB).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cookie_that_a_redirect_deletes_is_not_sent_as_a_value() {
    let fixture = serve(Host { redirect: Some(Duration::ZERO), cookie: true, deletes_cookie: true, ..small() }).await;
    let managed = Managed::new(&fixture, |download| download.cookies = Some("seen=1".into())).await;
    managed.resume().await;
    managed.finish(6 * MIB).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_address_is_verified_with_the_login_of_the_site_it_leads_to() {
    // "user:pass"
    let fixture = serve(Host {
        size: 24 * MIB, redirect: Some(Duration::ZERO), elsewhere: true, link_uses: Some(1000),
        login: Some("Authorization: Basic dXNlcjpwYXNz"), ..small()
    }).await;
    let managed = Managed::new(&fixture, |_| {}).await;
    for (protocol, password) in [("any", "wrong"), ("http", "pass")] {
        let mut login = dlman_types::SiteCredential::new("127.0.0.1".into(), "user".into(), password.into());
        login.protocol = protocol.into();
        managed.manager.db().upsert_credential(&login).await.unwrap();
    }
    managed.resume().await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    managed.manager.pause(managed.id).await.unwrap();
    assert!(managed.saved().await.downloaded > 0);
    let session = managed.manager.begin_refresh(managed.id).await.unwrap();
    managed.manager.refresh_address(session.session_id, Some(format!("{}?new=1", fixture.url)), None).await.unwrap();
    managed.resume().await;
    managed.finish(24 * MIB).await;
}

/// The login prompt saves a login for the protocol of the site that asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_login_saved_for_one_protocol_goes_before_one_for_any() {
    let fixture = serve(Host { login: Some("Authorization: Basic dXNlcjpwYXNz"), ..small() }).await;
    for order in [["any", "http"], ["http", "any"]] {
        let managed = Managed::new(&fixture, |_| {}).await;
        for protocol in order {
            let password = if protocol == "http" { "pass" } else { "wrong" };
            let mut login = dlman_types::SiteCredential::new("127.0.0.1".into(), "user".into(), password.into());
            login.protocol = protocol.into();
            managed.manager.db().upsert_credential(&login).await.unwrap();
        }
        managed.resume().await;
        managed.finish(6 * MIB).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mirror_that_goes_down_is_left() {
    let host = Host {
        redirect: Some(Duration::ZERO), link_uses: Some(usize::MAX), down: Some(Duration::from_millis(500)), ..small()
    };
    assert_fast(&fetch(host, 8).await, 20);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_busy_redirector_is_asked_again_for_an_expired_link() {
    let host = Host { redirect: Some(Duration::ZERO), link_uses: Some(2), expired: 410, busy_redirector: 3, ..small() };
    assert_fast(&fetch(host, 8).await, 14);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn redirects_are_followed_as_browsers_do() {
    assert_fast(&fetch(Host { redirect: Some(Duration::ZERO), suffix: "/\u{444}\u{430}\u{439}\u{43b}", ..small() }, 8).await, 10);
    let outcome = fetch(Host { redirect: Some(Duration::ZERO), cookie: true, ..small() }, 8).await;
    assert_fast(&outcome, 10);
    assert_eq!(outcome.state.redirects.load(Ordering::Acquire), 1);
}

/// PHP labels every download as HTML unless told otherwise.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_attachment_labelled_as_html_is_a_file() {
    let headers = "Content-Type: text/html; charset=UTF-8\r\nContent-Disposition: attachment; filename=\"backup.zip\"\r\n";
    assert_fast(&fetch(Host { headers, ..small() }, 8).await, 10);
    assert!(fetch(Host { headers: "Content-Type: text/html\r\n", ..small() }, 8).await.result.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_login_is_asked_for_and_used_where_a_redirect_leads() {
    // "user:pass"
    let host = Host { redirect: Some(Duration::ZERO), elsewhere: true, login: Some("Authorization: Basic dXNlcjpwYXNz"), ..small() };
    let fixture = serve(host).await;
    // Entered when asked.
    let mut managed = Managed::new(&fixture, |_| {}).await;
    managed.resume().await;
    let asked = loop {
        if let dlman_types::CoreEvent::CredentialRequired { url, .. } = managed.events.recv().await.unwrap() { break url; }
    };
    assert!(asked.starts_with(&format!("http://{}/", fixture.state.elsewhere)), "{asked}");
    while managed.manager.is_active(managed.id).await { tokio::time::sleep(Duration::from_millis(20)).await; }
    managed.manager.set_session_login(managed.id, "user".into(), "pass".into()).await.unwrap();
    managed.resume().await;
    managed.finish(6 * MIB).await;
    // Saved for that site.
    let managed = Managed::new(&fixture, |_| {}).await;
    let mut login = dlman_types::SiteCredential::new("127.0.0.1".into(), "user".into(), "pass".into());
    login.protocol = "http".into();
    managed.manager.db().upsert_credential(&login).await.unwrap();
    managed.resume().await;
    managed.finish(6 * MIB).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_with_unusable_range_answers_is_asked_for_the_whole_file() {
    assert_fast(&fetch(Host { malformed: true, ..small() }, 8).await, 10);
}

/// The first connection alone is what a browser uses. It must not be given up
/// for others that are worse. One stream needs two seconds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_favoured_first_connection_delivers_the_whole_file() {
    assert_fast(&fetch(Host { favoured_first: Some(256 * 1024), ..Host::default() }, 8).await, 5);
    assert_fast(&fetch(Host { hesitant: Duration::from_secs(6), ..Host::default() }, 8).await, 4);
}

/// One stream needs 5 s, and eight together 40 s.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_connection_is_used_where_several_are_slower() {
    assert_fast(&fetch(Host { size: 60 * MIB, seeking: Some(8), ..Host::default() }, 8).await, 15);
}

/// Finding out which way is faster must not cost connections that the server
/// would not accept again. One stream needs 8 s.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trial_of_one_connection_keeps_the_others() {
    let host = Host { size: 96 * MIB, seeking: Some(1), expires: Some(Duration::from_millis(3300)), ..Host::default() };
    let outcome = fetch(host, 8).await;
    assert_fast(&outcome, 13);
}

/// Requests that fail one after another must not keep each other alive.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_that_vanishes_ends_the_download() {
    let fixture = serve(Host { size: 96 * MIB, vanishes: Some(Duration::from_secs(1)), ..Host::default() }).await;
    let managed = Managed::new(&fixture, |_| {}).await;
    managed.manager.resume(managed.id, None, 8, 1, 1, None).await.unwrap();
    let ended = async { while managed.manager.is_active(managed.id).await { tokio::time::sleep(Duration::from_millis(50)).await; } };
    tokio::time::timeout(Duration::from_secs(40), ended).await.expect("it retries for ever");
    assert_eq!(managed.saved().await.status, dlman_types::DownloadStatus::Failed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "sits out several idle limits of 30 s"]
async fn a_host_that_sends_no_data_ends_the_download() {
    let fixture = serve(Host { size: 96 * MIB, hollow: Some(Duration::from_secs(1)), ..Host::default() }).await;
    let managed = Managed::new(&fixture, |_| {}).await;
    managed.manager.resume(managed.id, None, 8, 1, 1, None).await.unwrap();
    let ended = async { while managed.manager.is_active(managed.id).await { tokio::time::sleep(Duration::from_millis(50)).await; } };
    let ended = tokio::time::timeout(Duration::from_secs(130), ended).await;
    let requests = fixture.state.transfers.load(Ordering::Acquire);
    ended.unwrap_or_else(|_| panic!("it retries for ever: {requests} requests"));
    assert_eq!(managed.saved().await.status, dlman_types::DownloadStatus::Failed);
    assert!(requests < 60, "{requests} requests");
}

/// Progress before the outage does not make it endless.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_that_is_gone_for_good_ends_the_download() {
    let fixture = serve(Host { dies: Some(Duration::from_secs(1)), ..Host::default() }).await;
    let managed = Managed::new(&fixture, |_| {}).await;
    managed.manager.resume(managed.id, None, 8, 2, 1, None).await.unwrap();
    let ended = async { while managed.manager.is_active(managed.id).await { tokio::time::sleep(Duration::from_millis(50)).await; } };
    tokio::time::timeout(Duration::from_secs(25), ended).await.expect("it retries for ever");
    let saved = managed.saved().await;
    assert_eq!(saved.status, dlman_types::DownloadStatus::Failed);
    assert!(saved.downloaded > 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connections_that_are_cut_do_not_end_a_download_that_goes_on() {
    let fixture = serve(Host { cut_extra: Some(16 * 1024), size: 48 * MIB, ..Host::default() }).await;
    let managed = Managed::new(&fixture, |_| {}).await;
    managed.manager.resume(managed.id, None, 8, 1, 1, None).await.unwrap();
    managed.finish(48 * MIB).await;
}

/// The refusals of a busy host arrive before its first answer, and ask for more
/// patience than its other connections need.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resuming_does_not_sit_out_the_delay_of_early_refusals() {
    let answer = "HTTP/1.1 503 Busy\r\nRetry-After: 60\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let host = Host { allowance: 1, excess: Excess::Answer(answer), thinking: Duration::from_millis(300), size: 16 * MIB, ..Host::default() };
    let fixture = serve(host).await;
    let managed = Managed::new(&fixture, |download| {
        download.size = Some(16 * MIB);
        download.etag = Some("\"file\"".into());
        download.supports_range = true;
        download.segments = (0..8).map(|i| Segment::new(i, u64::from(i) * 2 * MIB, u64::from(i + 1) * 2 * MIB - 1)).collect();
    }).await;
    managed.resume().await;
    managed.finish(16 * MIB).await;
}

/// Windows limits plain paths to 260 characters.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_with_a_long_path_is_published() {
    let fixture = serve(small()).await;
    let managed = Managed::new(&fixture, |download| {
        for letter in ["a", "b", "c"] {
            download.destination.push(letter.repeat(100));
        }
    }).await;
    managed.resume().await;
    managed.finish(6 * MIB).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_finished_download_cannot_be_paused() {
    let fixture = serve(small()).await;
    let mut managed = Managed::new(&fixture, |_| {}).await;
    managed.resume().await;
    managed.finish(6 * MIB).await;
    while managed.events.try_recv().is_ok() {}
    managed.manager.pause(managed.id).await.unwrap();
    assert_eq!(managed.saved().await.status, dlman_types::DownloadStatus::Completed);
    match managed.events.try_recv() {
        Ok(dlman_types::CoreEvent::DownloadUpdated { download }) => {
            assert_eq!(download.status, dlman_types::DownloadStatus::Completed);
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_first_request_asks_for_a_login() {
    let fixture = serve(Host { allowance: 0, excess: Excess::Status(401), ..small() }).await;
    let mut managed = Managed::new(&fixture, |_| {}).await;
    managed.resume().await;
    let asked = async {
        loop {
            if let dlman_types::CoreEvent::CredentialRequired { status_code, .. } = managed.events.recv().await.unwrap() {
                break status_code;
            }
        }
    };
    assert_eq!(tokio::time::timeout(Duration::from_secs(5), asked).await.unwrap(), 401);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_login_can_be_used_without_saving_it() {
    // "user:pass"
    let fixture = serve(Host { login: Some("Authorization: Basic dXNlcjpwYXNz"), ..small() }).await;
    let managed = Managed::new(&fixture, |_| {}).await;
    let saved = dlman_types::SiteCredential::new("127.0.0.1".into(), "old".into(), "wrong".into());
    managed.manager.db().upsert_credential(&saved).await.unwrap();
    managed.manager.set_session_login(managed.id, "user".into(), "pass".into()).await.unwrap();
    managed.resume().await;
    managed.finish(6 * MIB).await;
    let stored = managed.manager.db().load_all_credentials().await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].username, "old");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn link_details_do_not_depend_on_head_requests() {
    for head in [(403, 300), (404, 300), (405, 0), (200, 0)] {
        let fixture = serve(Host { head: Some(head), ..small() }).await;
        let managed = Managed::new(&fixture, |_| {}).await;
        let info = managed.manager.probe_url(&fixture.url.parse().unwrap()).await.unwrap();
        assert_eq!((info.size, info.resumable, info.requires_auth), (Some(6 * MIB), true, false), "{head:?}");
        assert!(!info.filename.ends_with("html"), "{}", info.filename);
    }
    // The transfer continues on the connection opened for the details.
    for head in [None, Some((405, 0))] {
        let fixture = serve(Host { head, ..small() }).await;
        let managed = Managed::new(&fixture, |_| {}).await;
        managed.manager.probe_url(&fixture.url.parse().unwrap()).await.unwrap();
        managed.manager.resume(managed.id, None, 1, 5, 30, None).await.unwrap();
        managed.finish(6 * MIB).await;
        assert_eq!(fixture.state.connections.load(Ordering::Acquire), 1, "{head:?}");
    }
    let fixture = serve(Host { head: Some((401, 300)), allowance: 0, excess: Excess::Status(401), ..small() }).await;
    let managed = Managed::new(&fixture, |_| {}).await;
    let info = managed.manager.probe_url(&fixture.url.parse().unwrap()).await.unwrap();
    assert_eq!((info.size, info.requires_auth), (None, true));
}

#[tokio::test]
async fn saved_logins_and_dates_are_read_back_usefully() {
    let fixture = serve(small()).await;
    let managed = Managed::new(&fixture, |_| {}).await;
    let db = managed.manager.db();
    for domain in ["*.files.example.com", "example.com", "files.example.com"] {
        let login = dlman_types::SiteCredential::new(domain.into(), domain.into(), "secret".into());
        db.upsert_credential(&login).await.unwrap();
    }
    let found = db.find_credentials_for_url("https://files.example.com/a").await.unwrap();
    let order: Vec<_> = found.iter().map(|login| login.domain.as_str()).collect();
    assert_eq!(order, ["files.example.com", "*.files.example.com", "example.com"]);

    let mut download = managed.saved().await;
    download.user_agent = Some("Browser/1".into());
    db.upsert_download(&download).await.unwrap();
    db.update_download_status(managed.id, dlman_types::DownloadStatus::Completed, None).await.unwrap();
    let saved = managed.saved().await;
    assert!(saved.completed_at.is_some());
    assert_eq!(saved.user_agent.as_deref(), Some("Browser/1"));
    db.update_download_status(managed.id, dlman_types::DownloadStatus::Completed, None).await.unwrap();
    assert_eq!(managed.saved().await.completed_at, saved.completed_at);
}

/// The transfer client must negotiate TLS 1.3, which saves a round trip per
/// connection and which some hosts require. Needs the internet.
#[tokio::test]
#[ignore]
async fn online_transfer_client_negotiates_tls_1_3() {
    let client = super::super::manager::transfer_client_for_tests();
    let report = client.get("https://www.howsmyssl.com/a/check").send().await.unwrap().text().await.unwrap();
    assert!(report.contains("\"tls_version\":\"TLS 1.3\""), "{report}");
    let bytes = client.get("https://speed.cloudflare.com/__down?bytes=3000000").send().await.unwrap().bytes().await.unwrap();
    assert_eq!(bytes.len(), 3_000_000);
}

/// Compare the manager with one plain stream on a real link:
/// `DLMAN_BENCH_URL=... cargo test -p dlman-core --lib online_compare -- --ignored --nocapture`
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn online_compare_with_one_plain_stream() {
    let Ok(url) = std::env::var("DLMAN_BENCH_URL") else { return };
    for round in 1..=2 {
        let started = Instant::now();
        let client = super::super::manager::transfer_client_for_tests();
        let mut response = client.get(&url).send().await.unwrap();
        let first = started.elapsed();
        let mut size = 0;
        while let Some(chunk) = response.chunk().await.unwrap() {
            size += chunk.len() as u64;
        }
        println!("round {round}: plain stream {:5.1} s, first byte after {:.1} s", started.elapsed().as_secs_f64(), first.as_secs_f64());

        let root = tempfile::tempdir().unwrap();
        let (sender, mut events) = broadcast::channel(65536);
        let manager = crate::engine::DownloadManager::new(root.path().join("data"), sender).await.unwrap();
        let started = Instant::now();
        let info = manager.probe_url(&url.parse().unwrap()).await.unwrap();
        let probed = started.elapsed();
        let mut download = Download::new(url.clone(), root.path().join("output"), Uuid::nil());
        download.filename = info.filename;
        manager.db().upsert_download(&download).await.unwrap();
        let id = download.id;
        manager.start(download, None, 8, 5, 30, None).await.unwrap();
        let mut first = None;
        let mut timeline = Vec::new();
        while manager.is_active(id).await {
            tokio::time::sleep(Duration::from_millis(50)).await;
            while let Ok(event) = events.try_recv() {
                if let dlman_types::CoreEvent::DownloadProgress { downloaded, .. } = event {
                    if downloaded > 0 { first.get_or_insert(started.elapsed()); }
                    timeline.push(format!("{:.1}:{}", started.elapsed().as_secs_f64(), downloaded * 100 / size));
                }
            }
        }
        let saved = manager.db().load_download(id).await.unwrap().unwrap();
        assert_eq!(saved.status, dlman_types::DownloadStatus::Completed, "{:?}", saved.error);
        assert_eq!(saved.size, Some(size));
        println!("round {round}: manager      {:5.1} s, probed after {:.1} s, first progress after {:.1} s\n  s:percent {}",
            started.elapsed().as_secs_f64(), probed.as_secs_f64(), first.unwrap_or_default().as_secs_f64(), timeline.join(" "));
    }
}

async fn report(name: &str, host: Host) {
    let outcome = fetch(host, 8).await;
    println!(
        "{name:<34} {:>6.1} s (one stream {:.1} s) {} | {} transfers, {} refused, {} redirects",
        outcome.elapsed.as_secs_f64(),
        host.size as f64 / host.total_rate as f64,
        match &outcome.result {
            Ok(()) => "ok".to_string(),
            Err(error) => format!("FAILED: {error}"),
        },
        outcome.state.transfers.load(Ordering::Acquire),
        outcome.state.refused.load(Ordering::Acquire),
        outcome.state.redirects.load(Ordering::Acquire),
    );
}

macro_rules! benchmark {
    ($($name:ident: $host:expr;)*) => {$(
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[ignore = "explicit comparison with a single browser stream"]
        async fn $name() { report(stringify!($name), $host).await; }
    )*};
}

benchmark! {
    adverse_bench_unrestricted: Host::default();
    adverse_bench_limit_503: Host { allowance: 2, excess: Excess::Status(503), ..Host::default() };
    adverse_bench_limit_429: Host { allowance: 2, excess: Excess::Status(429), ..Host::default() };
    adverse_bench_limit_403: Host { allowance: 2, excess: Excess::Status(403), ..Host::default() };
    adverse_bench_limit_close: Host { allowance: 2, excess: Excess::Close, ..Host::default() };
    adverse_bench_limit_queue: Host { allowance: 1, excess: Excess::Queue, ..Host::default() };
    adverse_bench_one_slow: Host { slow: Some((5, 32 * 1024)), ..Host::default() };
    adverse_bench_one_silent: Host { silent: Some((5, 256 * 1024)), ..Host::default() };
    adverse_bench_mirrors: Host { redirect: Some(Duration::from_millis(700)), ..Host::default() };
}

/// A folder chosen while nothing was saved is recorded before bytes go there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dur1_a_newly_chosen_scratch_folder_is_recorded() {
    let fixture = serve(Host { size: 24 * MIB, ..small() }).await;
    let managed = Managed::new(&fixture, |download| {
        download.size = Some(24 * MIB);
        download.supports_range = true;
        download.segments = (0..8).map(|i| dlman_types::Segment::new(i, u64::from(i) * 3 * MIB, (u64::from(i) + 1) * 3 * MIB - 1)).collect();
        download.segment_cache_dir = Some(download.destination.join("old"));
    }).await;
    let folder = managed.saved().await.destination.with_file_name("new");
    managed.manager.set_temp_storage(TempStorageSettings { mode: "custom".into(), custom_path: Some(folder.clone()) }).await;
    managed.resume().await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    managed.manager.pause(managed.id).await.unwrap();
    let saved = managed.saved().await;
    assert!(saved.segments.iter().any(|segment| segment.downloaded > 0));
    let files: Vec<_> = std::fs::read_dir(&folder).unwrap().map(|f| f.unwrap().file_name()).collect();
    println!("recorded {:?}; files in new folder {files:?}", saved.segment_cache_dir);
    managed.resume().await;
    while managed.manager.is_active(managed.id).await { tokio::time::sleep(Duration::from_millis(20)).await; }
    let end = managed.saved().await;
    println!("after resume: {:?} {:?}", end.status, end.error);
    assert_eq!(saved.segment_cache_dir, Some(folder));
    managed.finish(24 * MIB).await;
}

/// The state left by a full disk: ranges are planned, nothing is saved.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dur1b_state_after_a_full_disk() {
    let fixture = serve(Host { size: 1 << 50, ..small() }).await;
    let managed = Managed::new(&fixture, |_| {}).await;
    managed.resume().await;
    while managed.manager.is_active(managed.id).await { tokio::time::sleep(Duration::from_millis(20)).await; }
    let saved = managed.saved().await;
    println!("{:?} {:?} ranges={} bytes={} dir={:?}", saved.status, saved.error, saved.segments.len(),
        saved.segments.iter().map(|s| s.downloaded).sum::<u64>(), saved.segment_cache_dir);
}

/// The file is replaced on the server while it is downloaded, and only weak
/// validators tell. Two versions must never be joined: `fetch` checks every byte
/// of a finished download, which a response opened before may still complete.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dur2_two_versions_of_a_file_are_not_joined() {
    let host = Host { size: 24 * MIB, replaced: Some(Duration::from_millis(1200)), slow: Some((3, MIB)), ..Host::default() };
    let outcome = fetch(host, 4).await;
    println!("whole ranges: {:?}", outcome.result);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dur2b_two_versions_of_a_file_are_not_joined_from_pieces() {
    let host = Host { size: 24 * MIB, replaced: Some(Duration::from_millis(1200)), piece: Some(512 * 1024), ..Host::default() };
    let outcome = fetch(host, 4).await;
    println!("pieces: {:?}", outcome.result);
    assert!(outcome.result.is_err());
}

impl Managed {
    /// The part file of the only range, once it holds data.
    async fn scratch_part(&self) -> PathBuf {
        let filled = async {
            loop {
                if let Some(folder) = self.saved().await.segment_cache_dir {
                    let part = crate::engine::scratch::part_path(&folder, self.id, 0);
                    if part.metadata().is_ok_and(|meta| meta.len() >= MIB) { return part; }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), filled).await.expect("no data arrived")
    }
}

/// A power failure can leave a part file longer than what was written to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dur3_bytes_after_the_last_checkpoint_are_not_trusted() {
    for refresh in [false, true] {
        let fixture = serve(small()).await;
        let managed = Managed::new(&fixture, |_| {}).await;
        managed.manager.resume(managed.id, None, 1, 5, 30, None).await.unwrap();
        let part = managed.scratch_part().await;
        managed.manager.pause(managed.id).await.unwrap();
        let saved = managed.saved().await;
        let file = std::fs::OpenOptions::new().write(true).open(part).unwrap();
        let progress = saved.segments[0].downloaded;
        assert!(progress > 0 && progress == file.metadata().unwrap().len() && progress + MIB < 6 * MIB);
        file.set_len(progress + MIB).unwrap();
        drop(file);
        if refresh {
            let session = managed.manager.begin_refresh(managed.id).await.unwrap();
            let updated = managed.manager.refresh_address(session.session_id, Some(fixture.url.clone()), None).await.unwrap();
            assert_eq!(updated.segments[0].downloaded, progress);
        }
        managed.manager.resume(managed.id, None, 1, 5, 30, None).await.unwrap();
        managed.finish(6 * MIB).await;
    }
}

/// A server that limits both the length of a response and the connections.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dur4_a_refusal_between_two_pieces_does_not_fail_the_download() {
    for excess in [Excess::Status(403), Excess::Status(503), Excess::Close] {
        let host = Host { size: 12 * MIB, total_rate: 3 * MIB, allowance: 2, excess, piece: Some(256 * 1024), ..Host::default() };
        let outcome = fetch(host, 4).await;
        println!("{:?} after {:?}, refused {}", outcome.result, outcome.elapsed, outcome.state.refused.load(Ordering::Acquire));
        assert_fast(&outcome, 12);
    }
}

/// Ranges are numbered in the order they were split off, not by position.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dur5_a_download_with_split_ranges_can_get_a_new_address() {
    // The slow range is not split if it happens to follow the first one, whose
    // response goes on into it.
    let mut attempts = 0;
    let (fixture, managed) = loop {
        attempts += 1;
        assert!(attempts <= 10, "no range was split");
        let fixture = serve(Host { slow: Some((2, 256 * 1024)), ..Host::default() }).await;
        let managed = Managed::new(&fixture, |_| {}).await;
        managed.resume().await;
        let mut split = false;
        while !split && managed.manager.is_active(managed.id).await {
            tokio::time::sleep(Duration::from_millis(20)).await;
            split = managed.saved().await.segments.windows(2).any(|pair| pair[0].start > pair[1].start);
        }
        if split && managed.manager.is_active(managed.id).await { break (fixture, managed); }
    };
    managed.manager.pause(managed.id).await.unwrap();
    let before = managed.saved().await;
    println!("{:?} {:?}", before.status, before.segments.iter().map(|s| (s.index, s.start)).collect::<Vec<_>>());
    let session = managed.manager.begin_refresh(managed.id).await.unwrap();
    managed.manager.refresh_address(session.session_id, Some(fixture.url.clone()), None).await.unwrap();
    let after = managed.saved().await;
    for (a, b) in before.segments.iter().zip(&after.segments) {
        assert_eq!((a.index, a.start, a.end, a.downloaded, a.complete), (b.index, b.start, b.end, b.downloaded, b.complete));
    }
    managed.resume().await;
    managed.finish(24 * MIB).await;
}

/// The state left by a crash between truncating a part and saving that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dur6b_state_with_a_part_shorter_than_its_record() {
    let fixture = serve(small()).await;
    let managed = Managed::new(&fixture, |_| {}).await;
    managed.manager.resume(managed.id, None, 1, 5, 30, None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    managed.manager.pause(managed.id).await.unwrap();
    let saved = managed.saved().await;
    let part = crate::engine::scratch::part_path(saved.segment_cache_dir.as_ref().unwrap(), managed.id, 0);
    std::fs::OpenOptions::new().write(true).open(part).unwrap().set_len(0).unwrap();
    for _ in 0..2 {
        managed.manager.resume(managed.id, None, 1, 5, 30, None).await.unwrap();
        while managed.manager.is_active(managed.id).await { tokio::time::sleep(Duration::from_millis(20)).await; }
        let saved = managed.saved().await;
        println!("{:?} {:?}", saved.status, saved.error);
    }
}

/// Another process, or this one under another spelling of the path, may remove
/// the hidden folder while it is empty.
async fn finish_after_removing_the_scratch_folder(connections: u32, remove: impl AsyncFnOnce(PathBuf)) {
    let fixture = serve(Host { thinking: Duration::from_millis(600), ..small() }).await;
    let managed = Managed::new(&fixture, |_| {}).await;
    managed.manager.set_temp_storage(TempStorageSettings { mode: "destination".into(), custom_path: None }).await;
    managed.manager.resume(managed.id, None, connections, 5, 30, None).await.unwrap();
    let folder = managed.saved().await.destination.join(crate::engine::scratch::HIDDEN_DIR);
    while !folder.exists() { tokio::time::sleep(Duration::from_millis(10)).await; }
    remove(folder.clone()).await;
    assert!(!folder.exists());
    managed.finish(6 * MIB).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dur8_a_removed_scratch_folder_is_created_again() {
    finish_after_removing_the_scratch_folder(8, async |folder| std::fs::remove_dir(folder).unwrap()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dur8b_a_removed_scratch_folder_is_created_again_for_one_connection() {
    finish_after_removing_the_scratch_folder(1, async |folder| std::fs::remove_dir(folder).unwrap()).await;
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dur8c_a_job_with_another_spelling_of_the_folder_does_no_harm() {
    finish_after_removing_the_scratch_folder(8, async |folder| {
        let other = folder.parent().unwrap().with_file_name("OUTPUT").join(crate::engine::scratch::HIDDEN_DIR);
        drop(crate::engine::scratch::ScratchDir::open(other).await.unwrap());
    }).await;
}

/// The app may end after recording a completion and before removing its files.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dur9_leftovers_of_completed_downloads_are_removed_at_startup() {
    for published in [true, false] {
        let fixture = serve(small()).await;
        let managed = Managed::new(&fixture, |_| {}).await;
        managed.resume().await;
        managed.finish(6 * MIB).await;
        let saved = managed.saved().await;
        let output = saved.destination.join(&saved.filename);
        let leftover = crate::engine::scratch::in_place_path(saved.segment_cache_dir.as_ref().unwrap(), managed.id);
        std::fs::hard_link(&output, &leftover).unwrap();
        if !published { std::fs::remove_file(&output).unwrap(); }
        managed.manager.restore_downloads().await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        // Without the published file, the leftover is the only copy.
        assert_eq!(leftover.exists(), !published);
        assert_eq!(output.exists(), published);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dur2c_copies_that_are_only_labelled_differently_are_accepted() {
    for piece in [None, Some(512 * 1024)] {
        for allowance in [usize::MAX, 2] {
            let host = Host { relabelled: true, piece, allowance, excess: Excess::Status(503), slow: Some((3, MIB)), ..small() };
            let outcome = fetch(host, 4).await;
            println!("relabelled piece {piece:?} allowance {allowance}: {:?} {:?} transfers {} refused {}", outcome.result, outcome.elapsed,
                outcome.state.transfers.load(Ordering::Acquire), outcome.state.refused.load(Ordering::Acquire));
            assert_fast(&outcome, 12);
        }
    }
}
