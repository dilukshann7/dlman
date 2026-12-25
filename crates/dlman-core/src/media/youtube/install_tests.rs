//! First-use media tool installs, against a local server.

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn exe(name: &str) -> String {
    if cfg!(windows) { format!("{name}.exe") } else { name.into() }
}

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn zip_of(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, body) in files {
        writer.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
        writer.write_all(body).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

/// Serves `/name` from a fixed map and counts the requests per path.
async fn serve(files: Vec<(&'static str, Vec<u8>)>) -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let files = Arc::new(files);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let (files, counter) = (files.clone(), counter.clone());
            tokio::spawn(async move {
                let mut request = vec![0; 2048];
                let n = socket.read(&mut request).await.unwrap_or(0);
                let line = String::from_utf8_lossy(&request[..n]).lines().next().unwrap_or_default().to_owned();
                let path = line.split(' ').nth(1).unwrap_or_default().trim_start_matches('/').to_owned();
                counter.fetch_add(1, Ordering::SeqCst);
                let body = files.iter().find(|(name, _)| *name == path).map(|(_, body)| body.clone());
                let response = match body {
                    Some(body) => [format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).into_bytes(), body].concat(),
                    None => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
                };
                let _ = socket.write_all(&response).await;
            });
        }
    });
    (base, hits)
}

struct Fixture {
    catalog: Catalog,
    hits: Arc<AtomicUsize>,
    ytdlp: Vec<u8>,
}

async fn fixture(lock: &str, ytdlp: &[u8]) -> Fixture {
    let bundle = zip_of(&[
        ("pkg/bin/ffmpeg", b"ffmpeg build"),
        ("pkg/bin/ffprobe", b"ffprobe build"),
        ("pkg/doc/readme.txt", b"not a tool"),
    ]);
    let deno = zip_of(&[("deno", b"deno runtime")]);
    let (base, hits) = serve(vec![("yt", ytdlp.to_vec()), ("ff.zip", bundle.clone()), ("deno.zip", deno.clone())]).await;
    let entry = |name: &str, path: &str, body: &[u8], archive: &str, outputs: &[(&str, String)]| Entry {
        name: name.into(),
        url: format!("{base}/{path}"),
        sha256: sha(body),
        size: body.len() as u64,
        archive: archive.into(),
        outputs: outputs.iter().map(|(member, name)| ((*member).to_owned(), name.clone())).collect(),
    };
    Fixture {
        catalog: Catalog {
            platform: super::super::tools::platform().unwrap_or("test").into(),
            lock_sha256: lock.into(),
            tools: vec![
                entry("yt-dlp", "yt", ytdlp, "raw", &[("yt-dlp", exe("yt-dlp"))]),
                entry("ffmpeg", "ff.zip", &bundle, "zip", &[("ffmpeg", exe("ffmpeg")), ("ffprobe", exe("ffprobe"))]),
                entry("deno", "deno.zip", &deno, "zip", &[("deno", exe("deno"))]),
            ],
        },
        hits,
        ytdlp: ytdlp.to_vec(),
    }
}

fn quiet(_: InstallProgress) {}

#[tokio::test]
async fn install_verifies_extracts_and_records_every_tool() {
    let root = tempfile::tempdir().unwrap();
    let fixture = fixture("aaaaaaaaaaaaaaaaaaaa", b"yt-dlp v1").await;
    let seen = std::sync::Mutex::new(Vec::new());
    let report = |progress: InstallProgress| seen.lock().unwrap().push(progress);
    let dir = install(&fixture.catalog, &reqwest::Client::new(), root.path(), &report, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(dir, fixture.catalog.install_dir(root.path()));
    assert_eq!(std::fs::read(dir.join(exe("yt-dlp"))).unwrap(), fixture.ytdlp);
    assert_eq!(std::fs::read(dir.join(exe("ffprobe"))).unwrap(), b"ffprobe build");
    assert!(!dir.join("readme.txt").exists(), "only pinned outputs are written");
    let receipt = read_receipt(&dir).unwrap();
    assert_eq!(receipt.files.len(), 4);
    assert_eq!(receipt.files[&exe("deno")], sha(b"deno runtime"));
    let progress = seen.into_inner().unwrap();
    assert_eq!(progress.last().unwrap().phase, "done");
    assert!(progress.windows(2).all(|pair| pair[0].downloaded <= pair[1].downloaded));
    // Only the install directory remains: no staging or archives.
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_ne!(std::fs::metadata(dir.join("ffmpeg")).unwrap().permissions().mode() & 0o111, 0);
    }
}

#[tokio::test]
async fn an_update_downloads_only_changed_tools_and_removes_the_old_install() {
    let root = tempfile::tempdir().unwrap();
    let first = fixture("1111111111111111aaaa", b"yt-dlp v1").await;
    let old = install(&first.catalog, &reqwest::Client::new(), root.path(), &quiet, &CancellationToken::new()).await.unwrap();
    // The next release pins a new yt-dlp; FFmpeg and Deno are unchanged.
    let mut second = fixture("2222222222222222bbbb", b"yt-dlp v2").await;
    for (entry, previous) in second.catalog.tools.iter_mut().zip(&first.catalog.tools).skip(1) {
        entry.url = previous.url.replace("127.0.0.1", "unreachable.invalid");
    }
    let new = install(&second.catalog, &reqwest::Client::new(), root.path(), &quiet, &CancellationToken::new()).await.unwrap();
    assert_eq!(second.hits.load(Ordering::SeqCst), 1, "only yt-dlp is downloaded");
    assert_eq!(std::fs::read(new.join(exe("yt-dlp"))).unwrap(), b"yt-dlp v2");
    assert_eq!(std::fs::read(new.join(exe("ffmpeg"))).unwrap(), b"ffmpeg build");
    assert!(!old.exists(), "installs for older pins are removed");
}

/// Serves one file with range support, but closes every connection after `limit`
/// bytes of the body. Returns the ranges that were requested.
async fn unreliable(body: Vec<u8>, limit: usize) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/file", listener.local_addr().unwrap());
    let ranges = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = ranges.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut request = vec![0; 2048];
            let n = socket.read(&mut request).await.unwrap_or(0);
            let request = String::from_utf8_lossy(&request[..n]).to_lowercase();
            let start = request
                .lines()
                .find_map(|line| line.strip_prefix("range: bytes=")?.trim_end_matches('-').parse::<usize>().ok());
            seen.lock().unwrap().push(start.map_or("all".into(), |start| start.to_string()));
            let from = start.unwrap_or(0);
            let head = match start {
                Some(start) => format!("206 Partial Content\r\nContent-Range: bytes {start}-{}/{}", body.len() - 1, body.len()),
                None => "200 OK".into(),
            };
            let head = format!("HTTP/1.1 {head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len() - from);
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(&body[from..body.len().min(from + limit)]).await;
        }
    });
    (url, ranges)
}

#[tokio::test]
async fn an_interrupted_archive_is_continued_not_started_over() {
    let root = tempfile::tempdir().unwrap();
    let mut fixture = fixture("abababababababababab", &[7u8; 250]).await;
    let (url, ranges) = unreliable(fixture.ytdlp.clone(), 100).await;
    fixture.catalog.tools[0].url = url;
    let dir = install(&fixture.catalog, &reqwest::Client::new(), root.path(), &quiet, &CancellationToken::new()).await.unwrap();
    assert_eq!(*ranges.lock().unwrap(), ["all", "100", "200"]);
    assert_eq!(std::fs::read(dir.join(exe("yt-dlp"))).unwrap(), fixture.ytdlp);
}

#[tokio::test]
async fn a_failed_install_keeps_its_archives_for_the_next_one() {
    let root = tempfile::tempdir().unwrap();
    let mut fixture = fixture("cdcdcdcdcdcdcdcdcdcd", &[7u8; 250]).await;
    let (url, ranges) = unreliable(fixture.ytdlp.clone(), 1000).await;
    fixture.catalog.tools[0].url = url;
    let working = fixture.catalog.tools[2].url.clone();
    let closing = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    fixture.catalog.tools[2].url = format!("http://{}/deno.zip", closing.local_addr().unwrap());
    tokio::spawn(async move { while closing.accept().await.is_ok() {} });
    let run = |catalog: Catalog| {
        let root = root.path().to_owned();
        async move { install(&catalog, &reqwest::Client::new(), &root, &quiet, &CancellationToken::new()).await }
    };
    assert!(run(fixture.catalog.clone()).await.is_err());
    let staging = fixture.catalog.staging_dir(root.path());
    assert!(staging.join("yt-dlp.download").is_file());
    assert!(!staging.join("tools").exists());

    // A damaged part is noticed and fetched again.
    std::fs::write(staging.join("ffmpeg.download"), b"damaged").unwrap();
    fixture.catalog.tools[2].url = working;
    let dir = run(fixture.catalog.clone()).await.unwrap();
    assert_eq!(*ranges.lock().unwrap(), ["all"], "yt-dlp is downloaded once");
    assert_eq!(std::fs::read(dir.join(exe("ffmpeg"))).unwrap(), b"ffmpeg build");
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn a_checksum_mismatch_installs_nothing() {
    let root = tempfile::tempdir().unwrap();
    let mut fixture = fixture("cccccccccccccccccccc", b"yt-dlp v1").await;
    fixture.catalog.tools[2].sha256 = sha(b"something else");
    let error = install(&fixture.catalog, &reqwest::Client::new(), root.path(), &quiet, &CancellationToken::new())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("checksum"), "{error}");
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0, "no install or staging is left");
}

#[tokio::test]
async fn a_size_mismatch_is_rejected_before_the_body_is_read() {
    let root = tempfile::tempdir().unwrap();
    let mut fixture = fixture("dddddddddddddddddddd", b"yt-dlp v1").await;
    fixture.catalog.tools[0].size += 1;
    let error = install(&fixture.catalog, &reqwest::Client::new(), root.path(), &quiet, &CancellationToken::new())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("size"), "{error}");
}

#[tokio::test]
async fn a_cancelled_install_leaves_no_files() {
    let root = tempfile::tempdir().unwrap();
    let fixture = fixture("eeeeeeeeeeeeeeeeeeee", b"yt-dlp v1").await;
    let cancel = CancellationToken::new();
    cancel.cancel();
    let error = install(&fixture.catalog, &reqwest::Client::new(), root.path(), &quiet, &cancel).await.unwrap_err();
    assert!(matches!(error, DlmanError::Cancelled));
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn installed_tools_load_only_with_a_matching_receipt() {
    let root = tempfile::tempdir().unwrap();
    let fixture = fixture("ffffffffffffffffffff", b"yt-dlp v1").await;
    let dir = install(&fixture.catalog, &reqwest::Client::new(), root.path(), &quiet, &CancellationToken::new()).await.unwrap();
    if super::super::tools::platform().is_none() {
        return;
    }
    let tools = super::super::tools::MediaTools::load_installed(&dir, &fixture.catalog).unwrap();
    assert_eq!(tools.yt_dlp, dir.join(exe("yt-dlp")));
    // A tampered tool fails verification (the cache notices the new size).
    std::fs::write(dir.join(exe("ffprobe")), b"tampered!!!!!").unwrap();
    assert!(super::super::tools::MediaTools::load_installed(&dir, &fixture.catalog).is_err());
    let mut other = fixture.catalog.clone();
    other.lock_sha256 = "0000000000000000".into();
    assert!(super::super::tools::MediaTools::load_installed(&dir, &other).is_err());
}

#[test]
fn this_build_has_a_catalog_for_supported_targets() {
    if super::super::tools::platform().is_some() {
        let catalog = catalog().expect("the build script bakes this target's pins");
        assert_eq!(catalog.tools.len() >= 3, true);
        assert!(catalog.download_size() > 50 * 1024 * 1024);
        assert!(catalog.tools.iter().all(|entry| entry.url.starts_with("https://") && entry.sha256.len() == 64));
    }
}

/// Downloads the real pinned archives (hundreds of megabytes). Run with
/// `DLMAN_TOOLS_TEST_DIR=<dir> cargo test -p dlman-core --lib real_pinned -- --ignored`.
#[tokio::test]
#[ignore = "downloads the real media tools"]
async fn real_pinned_tools_install_and_run() {
    let Some(catalog) = catalog() else { return };
    let base = std::env::var_os("DLMAN_TOOLS_TEST_DIR").map(PathBuf::from).expect("DLMAN_TOOLS_TEST_DIR");
    let started = std::time::Instant::now();
    let last = std::sync::Mutex::new(0u64);
    let report = |progress: InstallProgress| {
        let mut last = last.lock().unwrap();
        if progress.downloaded >= *last + 25 * 1024 * 1024 || progress.phase != "download" {
            *last = progress.downloaded;
            println!("{:>8} {:<8} {:>5} / {} MiB", progress.phase, progress.tool, progress.downloaded >> 20, progress.total >> 20);
        }
    };
    let client = crate::engine::build_http_client(None).unwrap();
    let dir = install(&catalog, &client, &base, &report, &CancellationToken::new()).await.unwrap();
    println!("installed in {:.1?}", started.elapsed());
    let tools = super::super::tools::MediaTools::load_installed(&dir, &catalog).unwrap();
    for (tool, flag) in [(&tools.yt_dlp, "--version"), (&tools.ffprobe, "-version")] {
        let output = std::process::Command::new(tool).arg(flag).output().unwrap();
        assert!(output.status.success(), "{}", tool.display());
        println!("{}", String::from_utf8_lossy(&output.stdout).lines().next().unwrap_or_default());
    }
}
