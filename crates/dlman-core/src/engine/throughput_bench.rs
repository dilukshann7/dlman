//! End-to-end transfer benchmark; never runs as part of the normal test suite.
//!
//! ```text
//! cargo test -p dlman-core --lib --release throughput_benchmark -- --ignored --nocapture --test-threads=1
//! ```
//!
//! A local HTTP/1.1 keep-alive server serves a deterministic payload with byte
//! ranges. Optional per-connection bandwidth caps and round-trip delays emulate
//! a remote server. Each case reports the full `DownloadTask::run` wall time and,
//! from a second identical run, the probe/transfer/assembly phase split.

use super::*;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use uuid::Uuid;

const MIB: u64 = 1024 * 1024;
const PATTERN: usize = 251;

#[derive(Clone, Copy)]
struct Link {
    /// Bytes per second for each connection; 0 is unlimited.
    per_connection: u64,
    /// Emulated round trip; a new connection pays two (TCP + TLS 1.3).
    rtt: Duration,
}

struct Server {
    url: String,
    connections: Arc<AtomicU64>,
    requests: Arc<AtomicU64>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn byte_at(offset: u64) -> u8 {
    (offset % PATTERN as u64) as u8
}

async fn serve(size: u64, link: Link) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicU64::new(0));
    let requests = Arc::new(AtomicU64::new(0));
    // A window long enough to slice any 256 KiB chunk at any pattern phase.
    let window: Arc<Vec<u8>> = Arc::new((0..(256 * 1024 + PATTERN) as u64).map(byte_at).collect());
    let task = {
        let connections = connections.clone();
        let requests = requests.clone();
        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else { return };
                connections.fetch_add(1, Ordering::Relaxed);
                let window = window.clone();
                let requests = requests.clone();
                tokio::spawn(async move {
                    let _ = socket.set_nodelay(true);
                    tokio::time::sleep(link.rtt * 2).await;
                    let _ = handle(socket, size, link, &window, &requests).await;
                });
            }
        })
    };
    Server { url: format!("http://{address}/payload.bin"), connections, requests, task }
}

async fn handle(
    mut socket: TcpStream,
    size: u64,
    link: Link,
    window: &[u8],
    requests: &AtomicU64,
) -> std::io::Result<()> {
    let mut buffer = Vec::with_capacity(4096);
    loop {
        // Read one request head; the client never sends bodies.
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
        requests.fetch_add(1, Ordering::Relaxed);
        let head_only = head.starts_with("HEAD ");
        let range = head.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case("range").then(|| value.trim().to_owned())
        });
        let (start, last, partial) = match range.as_deref().and_then(|r| r.strip_prefix("bytes=")) {
            Some(spec) => {
                let (a, b) = spec.split_once('-').unwrap();
                let a: u64 = a.parse().unwrap();
                let b = if b.is_empty() { size - 1 } else { b.parse::<u64>().unwrap().min(size - 1) };
                (a, b, true)
            }
            None => (0, size - 1, false),
        };
        let length = last + 1 - start;
        let status = if partial { "206 Partial Content" } else { "200 OK" };
        let content_range = if partial { format!("Content-Range: bytes {start}-{last}/{size}\r\n") } else { String::new() };
        tokio::time::sleep(link.rtt).await;
        let headers = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/octet-stream\r\nAccept-Ranges: bytes\r\nETag: \"bench\"\r\n{content_range}Content-Length: {length}\r\nConnection: keep-alive\r\n\r\n"
        );
        socket.write_all(headers.as_bytes()).await?;
        if head_only {
            continue;
        }
        let began = Instant::now();
        let mut sent = 0u64;
        while sent < length {
            let offset = start + sent;
            let phase = (offset % PATTERN as u64) as usize;
            let n = (length - sent).min(256 * 1024) as usize;
            socket.write_all(&window[phase..phase + n]).await?;
            sent += n as u64;
            if link.per_connection > 0 {
                let due = Duration::from_secs_f64(sent as f64 / link.per_connection as f64);
                if let Some(wait) = due.checked_sub(began.elapsed()) {
                    tokio::time::sleep(wait).await;
                }
            }
        }
    }
}

fn client() -> Client {
    // One shared transfer client, as in the manager, so connections are reused.
    static CLIENT: std::sync::OnceLock<Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(super::super::manager::transfer_client_for_tests).clone()
}

async fn task(root: &Path, url: &str, connections: u32) -> (DownloadTask, PathBuf) {
    let db = DownloadDatabase::new(root.join("downloads.db")).await.unwrap();
    let mut download = Download::new(url.into(), root.join("output"), Uuid::nil());
    download.filename = format!("payload-{}.bin", Uuid::new_v4());
    let output = download.destination.join(&download.filename);
    db.upsert_download(&download).await.unwrap();
    let (events, _) = broadcast::channel(4096);
    let task = DownloadTask::new(
        download,
        root.join("cache"),
        client(),
        RateLimiter::unlimited(),
        db,
        events,
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        connections,
        3,
        0,
    )
    .with_in_place_writes(true)
    .with_streaming_probe(true);
    (task, output)
}

async fn verify(path: &Path, size: u64) {
    let mut file = tokio::fs::File::open(path).await.unwrap();
    assert_eq!(file.metadata().await.unwrap().len(), size);
    let mut buffer = vec![0u8; 4 * MIB as usize];
    let mut offset = 0u64;
    loop {
        let n = file.read(&mut buffer).await.unwrap();
        if n == 0 {
            break;
        }
        for (i, byte) in buffer[..n].iter().enumerate() {
            assert_eq!(*byte, byte_at(offset + i as u64), "corrupt byte at {}", offset + i as u64);
        }
        offset += n as u64;
    }
    assert_eq!(offset, size);
}

struct Phases {
    probe: Duration,
    transfer: Duration,
    assembly: Duration,
}

/// Mirrors `DownloadTask::run` with timers between the phases.
async fn phases(root: &Path, url: &str, size: u64, connections: u32) -> Phases {
    let (mut task, output) = task(root, url, connections).await;
    tokio::fs::create_dir_all(&task.temp_dir).await.unwrap();
    let started = Instant::now();
    task.initialize_transfer().await.unwrap();
    let probe = started.elapsed();
    let started = Instant::now();
    task.prepare_scratch().await.unwrap();
    if task.download.segments.len() == 1 && !task.can_rebalance() {
        task.download_single_segment().await.unwrap();
    } else {
        task.download_multi_segment().await.unwrap();
    }
    let transfer = started.elapsed();
    let started = Instant::now();
    task.merge_segments().await.unwrap();
    let assembly = started.elapsed();
    verify(&output, size).await;
    Phases { probe, transfer, assembly }
}

async fn case(name: &str, size: u64, connections: u32, link: Link) {
    let server = serve(size, link).await;
    let root = tempfile::tempdir().unwrap();
    let (task, output) = task(root.path(), &server.url, connections).await;
    let started = Instant::now();
    task.run().await.unwrap();
    let total = started.elapsed();
    verify(&output, size).await;
    let connections_used = server.connections.load(Ordering::Relaxed);
    let requests_used = server.requests.load(Ordering::Relaxed);
    drop(server);

    let server = serve(size, link).await;
    let root = tempfile::tempdir().unwrap();
    let split = phases(root.path(), &server.url, size, connections).await;
    let mibps = size as f64 / MIB as f64 / total.as_secs_f64();
    println!(
        "{name:<28} {:>8.2} s {:>9.1} MiB/s | probe {:>6.0} ms  transfer {:>7.2} s  assembly {:>6.2} s | {} conns {} reqs",
        total.as_secs_f64(),
        mibps,
        split.probe.as_secs_f64() * 1000.0,
        split.transfer.as_secs_f64(),
        split.assembly.as_secs_f64(),
        connections_used,
        requests_used,
    );
}

async fn small_files(name: &str, count: usize, size: u64, link: Link) {
    let server = serve(size, link).await;
    let root = tempfile::tempdir().unwrap();
    let started = Instant::now();
    for _ in 0..count {
        let (task, output) = task(root.path(), &server.url, 8).await;
        task.run().await.unwrap();
        verify(&output, size).await;
    }
    let total = started.elapsed();
    println!(
        "{name:<28} {:>8.2} s {:>9.1} ms/file | {} conns {} reqs",
        total.as_secs_f64(),
        total.as_secs_f64() * 1000.0 / count as f64,
        server.connections.load(Ordering::Relaxed),
        server.requests.load(Ordering::Relaxed),
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "explicit end-to-end benchmark; writes several GiB"]
async fn throughput_benchmark() {
    let local = Link { per_connection: 0, rtt: Duration::ZERO };
    let wan = Link { per_connection: 8 * MIB, rtt: Duration::from_millis(40) };
    case("local 1 GiB x1", 1024 * MIB, 1, local).await;
    case("local 1 GiB x8", 1024 * MIB, 8, local).await;
    case("local 1 GiB x16", 1024 * MIB, 16, local).await;
    case("wan 8MiB/s/conn 256 MiB x8", 256 * MIB, 8, wan).await;
    case("wan 8MiB/s/conn 256 MiB x16", 256 * MIB, 16, wan).await;
    case("wan 8MiB/s/conn 32 MiB x8", 32 * MIB, 8, wan).await;
    small_files("wan 40 x 512 KiB x8", 40, 512 * 1024, wan).await;
}
