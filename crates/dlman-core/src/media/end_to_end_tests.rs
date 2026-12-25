//! Complete video downloads with the real media tools, from a local server.
//!
//! `DLMAN_TOOLS_TEST_DIR` is a folder with installed tools, as the ignored test
//! `real_pinned_tools_install_and_run` leaves it. Run with
//! `cargo test -p dlman-core --lib media::end_to_end -- --ignored`.

use crate::DlmanCore;
use dlman_types::*;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

/// What the server is asked to do wrong, and what it saw.
#[derive(Default)]
struct State {
    delay: Duration,
    /// Requests for paths that contain this are refused.
    broken: Option<&'static str>,
    /// Connections allowed at a time; 0 is any number.
    allowed: usize,
    active: usize,
    peak: usize,
    requests: Vec<String>,
}

struct Server {
    base: String,
    state: Arc<Mutex<State>>,
}

impl Server {
    async fn start(files: HashMap<String, Vec<u8>>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(State::default()));
        let (shared, files) = (state.clone(), Arc::new(files));
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(answer(socket, files.clone(), shared.clone()));
            }
        });
        Self { base, state }
    }

    fn reset(&self, change: impl FnOnce(&mut State)) {
        let mut state = self.state.lock().unwrap();
        // Requests of a process that was just stopped may still be ending.
        *state = State { active: state.active, ..State::default() };
        change(&mut state);
    }

    fn requests(&self, part: &str) -> usize {
        self.state.lock().unwrap().requests.iter().filter(|path| path.contains(part)).count()
    }
}

async fn answer(mut socket: tokio::net::TcpStream, files: Arc<HashMap<String, Vec<u8>>>, state: Arc<Mutex<State>>) {
    let mut request = Vec::new();
    let mut buffer = [0u8; 4096];
    while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
        match socket.read(&mut buffer).await {
            Ok(n) if n > 0 => request.extend_from_slice(&buffer[..n]),
            _ => return,
        }
    }
    let request = String::from_utf8_lossy(&request).into_owned();
    let path = request.split(' ').nth(1).unwrap_or("/").trim_start_matches('/').to_owned();
    let range = request.lines().find_map(|line| {
        let (start, end) = line.to_ascii_lowercase().strip_prefix("range: bytes=")?.trim().split_once('-').map(|(a, b)| (a.to_owned(), b.to_owned()))?;
        Some((start.parse::<usize>().ok()?, end.parse::<usize>().ok()))
    });
    let media = path.ends_with(".ts") || path.ends_with(".mp4");
    let (delay, broken, refused) = {
        let mut state = state.lock().unwrap();
        state.requests.push(path.clone());
        if media {
            state.active += 1;
            state.peak = state.peak.max(state.active);
        }
        (state.delay, state.broken.is_some_and(|part| path.contains(part)), state.allowed > 0 && state.active > state.allowed)
    };
    if media {
        tokio::time::sleep(delay).await;
    }
    let mime = match path.rsplit('.').next() {
        Some("m3u8") => "application/vnd.apple.mpegurl",
        Some("mp4") => "video/mp4",
        Some("ts") => "video/mp2t",
        _ => "text/html",
    };
    let (status, extra, body) = match files.get(&path) {
        _ if broken => ("500 Internal Server Error", String::new(), &[][..]),
        None => ("404 Not Found", String::new(), &[][..]),
        Some(_) if refused => ("503 Service Unavailable", String::new(), &[][..]),
        Some(body) => match range {
            Some((start, end)) if start < body.len() => {
                let end = end.unwrap_or(usize::MAX).min(body.len() - 1);
                ("206 Partial Content", format!("Content-Range: bytes {start}-{end}/{}\r\n", body.len()), &body[start..=end])
            }
            _ => ("200 OK", String::new(), &body[..]),
        },
    };
    let head = format!("HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nAccept-Ranges: bytes\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n", body.len());
    let _ = socket.write_all(head.as_bytes()).await;
    let _ = socket.write_all(body).await;
    let _ = socket.shutdown().await;
    if media {
        state.lock().unwrap().active -= 1;
    }
}

struct Fixture {
    root: tempfile::TempDir,
    core: DlmanCore,
    server: Server,
    ffprobe: PathBuf,
}

fn tool(dir: &Path, name: &str) -> PathBuf {
    dir.join(if cfg!(windows) { format!("{name}.exe") } else { name.into() })
}

impl Fixture {
    async fn new() -> Self {
        let tools = PathBuf::from(std::env::var_os("DLMAN_TOOLS_TEST_DIR").expect("DLMAN_TOOLS_TEST_DIR"));
        let installed = std::fs::read_dir(&tools)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| tool(path, "yt-dlp").is_file())
            .expect("installed media tools");
        let root = tempfile::tempdir().unwrap();
        let media = root.path().join("site");
        std::fs::create_dir_all(&media).unwrap();
        let ffmpeg = |args: &[&str]| {
            let status = std::process::Command::new(tool(&installed, "ffmpeg"))
                .args(["-v", "error", "-y"])
                .args(args)
                .current_dir(&media)
                .status()
                .unwrap();
            assert!(status.success());
        };
        ffmpeg(&[
            "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=25", "-f", "lavfi", "-i", "sine=frequency=440",
            "-t", "40", "-c:v", "libx264", "-preset", "ultrafast", "-b:v", "5M", "-minrate", "5M", "-bufsize", "5M",
            "-g", "50", "-c:a", "aac", "whole.mp4",
        ]);
        for (map, name) in [("0", "muxed"), ("0:v", "video"), ("0:a", "audio")] {
            let segments = format!("{name}%02d.ts");
            let list = format!("{name}.m3u8");
            ffmpeg(&["-i", "whole.mp4", "-map", map, "-c", "copy", "-f", "hls", "-hls_time", "2",
                "-hls_list_size", "0", "-hls_segment_filename", &segments, &list]);
        }
        std::fs::write(media.join("key.bin"), [7u8; 16]).unwrap();
        std::fs::write(media.join("key.txt"), "key.bin\nkey.bin\n").unwrap();
        ffmpeg(&["-i", "whole.mp4", "-c", "copy", "-f", "hls", "-hls_time", "2", "-hls_list_size", "0",
            "-hls_key_info_file", "key.txt", "-hls_segment_filename", "secret%02d.ts", "secret.m3u8"]);
        let mut files: HashMap<String, Vec<u8>> = std::fs::read_dir(&media)
            .unwrap()
            .map(|entry| entry.unwrap())
            .map(|entry| (entry.file_name().into_string().unwrap(), std::fs::read(entry.path()).unwrap()))
            .collect();
        files.insert("watch".into(), b"<html><head><title>A clip</title></head><body><video src=\"/whole.mp4\"></video></body></html>".to_vec());
        files.insert("tracks.m3u8".into(), b"#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=YES,URI=\"audio.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=6000000,RESOLUTION=640x360\nvideo.m3u8\n".to_vec());
        // yt-dlp leaves a list with this kind of key to ffmpeg. It applies to nothing here.
        let special = String::from_utf8(files["muxed.m3u8"].clone()).unwrap()
            .replace("#EXT-X-ENDLIST", "#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"key.bin\"\n#EXT-X-ENDLIST");
        files.insert("special.m3u8".into(), special.into_bytes());
        let server = Server::start(files).await;
        let core = DlmanCore::new(root.path().join("data")).await.unwrap();
        core.scheduler.stop().await;
        core.youtube.configure_downloads(tools);
        let mut settings = core.get_settings().await;
        settings.proxy.mode = "none".into();
        settings.max_retries = 1;
        settings.retry_delay_seconds = 1;
        settings.temp_storage.mode = "appdata".into();
        core.update_settings(settings).await.unwrap();
        Self { ffprobe: tool(&installed, "ffprobe"), root, core, server }
    }

    fn out(&self) -> PathBuf {
        self.root.path().join("out")
    }

    async fn add(&self, path: &str) -> Uuid {
        let url = format!("{}/{path}", self.server.base);
        self.core
            .add_web_stream_download(&url, self.out(), Uuid::nil(), None, None, None, true)
            .await
            .unwrap()
            .id
    }

    /// Wait until the download reaches a final state.
    async fn finish(&self, id: Uuid) -> Download {
        tokio::time::timeout(Duration::from_secs(120), async {
            loop {
                let download = self.core.get_download(id).await.unwrap();
                if matches!(download.status, DownloadStatus::Completed | DownloadStatus::Failed) {
                    return download;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap()
    }

    fn file(&self, download: &Download) -> PathBuf {
        assert_eq!(download.status, DownloadStatus::Completed, "{:?}", download.error);
        download.destination.join(&download.filename)
    }

    /// The stream types and the duration in seconds.
    fn probe(&self, file: &Path) -> (Vec<String>, f64) {
        let output = std::process::Command::new(&self.ffprobe)
            .args(["-v", "error", "-show_entries", "stream=codec_type:format=duration", "-of", "json"])
            .arg(file)
            .output()
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let mut types: Vec<String> = value["streams"]
            .as_array()
            .unwrap()
            .iter()
            .map(|stream| stream["codec_type"].as_str().unwrap().to_owned())
            .collect();
        types.sort();
        (types, value["format"]["duration"].as_str().unwrap().parse().unwrap())
    }

    fn assert_complete(&self, download: &Download) {
        let (types, duration) = self.probe(&self.file(download));
        assert_eq!(types, ["audio", "video"]);
        assert!((duration - 40.0).abs() < 1.0, "{duration}");
        assert!(!self.root.path().join("data/temp").join(format!("web-media-{}", download.id)).exists());
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the media tools"]
async fn streams_download_in_parallel_with_every_part_and_continue_after_a_pause() {
    let fixture = Fixture::new().await;
    // No CODECS attribute, muxed and with a separate audio track.
    for list in ["muxed.m3u8", "tracks.m3u8"] {
        fixture.server.reset(|state| state.delay = Duration::from_millis(100));
        let id = fixture.add(list).await;
        let download = fixture.finish(id).await;
        fixture.assert_complete(&download);
        assert!(fixture.server.state.lock().unwrap().peak >= 4, "{list}");
        assert_eq!(fixture.server.requests("video05.ts") + fixture.server.requests("muxed05.ts"), 1);
    }

    fixture.server.reset(|state| state.delay = Duration::from_millis(1500));
    let id = fixture.add("muxed.m3u8").await;
    while fixture.server.requests(".ts") < 12 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    fixture.core.pause_download(id).await.unwrap();
    assert_eq!(fixture.core.get_download(id).await.unwrap().status, DownloadStatus::Paused);
    let first = fixture.server.requests("muxed00.ts");
    fixture.server.reset(|state| state.delay = Duration::ZERO);
    fixture.core.resume_download(id).await.unwrap();
    let download = fixture.finish(id).await;
    fixture.assert_complete(&download);
    assert_eq!((first, fixture.server.requests("muxed00.ts")), (1, 0), "received parts are kept");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the media tools"]
async fn a_stream_stopped_at_any_moment_continues_exactly_where_it_was() {
    let fixture = Fixture::new().await;
    for list in ["muxed.m3u8", "secret.m3u8"] {
        fixture.server.reset(|_| {});
        let id = fixture.add(list).await;
        let whole = std::fs::read(fixture.file(&fixture.finish(id).await)).unwrap();
        fixture.server.reset(|state| state.delay = Duration::from_millis(300));
        let id = fixture.add(list).await;
        for pause in 0..3 {
            let before = fixture.server.requests(".ts");
            // The ninth request comes when the first eight parts are being put together.
            while fixture.server.requests(".ts") < before + 9 {
                if fixture.core.get_download(id).await.unwrap().status == DownloadStatus::Completed {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            tokio::time::sleep(Duration::from_millis(pause * 7)).await;
            fixture.core.pause_download(id).await.unwrap();
            fixture.core.resume_download(id).await.ok();
        }
        let download = fixture.finish(id).await;
        fixture.assert_complete(&download);
        assert!(std::fs::read(fixture.file(&download)).unwrap() == whole, "{list}");
        for index in 0..20 {
            let requests = fixture.server.requests(&format!("{}{index:02}.ts", &list[..list.len() - 5]));
            assert!((1..=4).contains(&requests), "{list} {index} {requests}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the media tools"]
async fn a_part_that_ffmpeg_leaves_out_fails_the_download() {
    let fixture = Fixture::new().await;
    let mut settings = fixture.core.get_settings().await;
    settings.max_retries = 0;
    fixture.core.update_settings(settings).await.unwrap();
    fixture.server.reset(|state| state.broken = Some("muxed07"));
    let id = fixture.add("special.m3u8").await;
    let download = fixture.finish(id).await;
    assert_eq!(download.status, DownloadStatus::Failed);
    assert_eq!(download.downloaded, 0);
    assert!(!fixture.out().join(&download.filename).exists());
    fixture.server.reset(|_| {});
    fixture.core.retry_download(id).await.unwrap();
    let download = fixture.finish(id).await;
    fixture.assert_complete(&download);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the media tools"]
async fn a_missing_part_fails_the_download_until_it_is_available() {
    let fixture = Fixture::new().await;
    let mut settings = fixture.core.get_settings().await;
    settings.max_retries = 0;
    fixture.core.update_settings(settings).await.unwrap();
    fixture.server.reset(|state| state.broken = Some("muxed07"));
    let id = fixture.add("muxed.m3u8").await;
    let download = fixture.finish(id).await;
    assert_eq!(download.status, DownloadStatus::Failed);
    assert!(!fixture.out().join(&download.filename).exists());
    fixture.server.reset(|_| {});
    fixture.core.retry_download(id).await.unwrap();
    let download = fixture.finish(id).await;
    fixture.assert_complete(&download);
    assert_eq!(fixture.server.requests("muxed00.ts"), 0, "received parts are kept");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the media tools"]
async fn an_unavailable_site_is_tried_again_without_the_user() {
    let fixture = Fixture::new().await;
    let id = fixture.add("muxed.m3u8").await;
    fixture.core.pause_download(id).await.unwrap();
    let mut settings = fixture.core.get_settings().await;
    settings.max_retries = 5;
    fixture.core.update_settings(settings).await.unwrap();
    fixture.server.reset(|state| state.broken = Some("m3u8"));
    fixture.core.resume_download(id).await.unwrap();
    while fixture.server.requests("m3u8") < 2 {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(fixture.core.get_download(id).await.unwrap().status, DownloadStatus::Downloading);
    fixture.server.reset(|_| {});
    let download = fixture.finish(id).await;
    fixture.assert_complete(&download);

    // Waiting for the next attempt does not delay a pause.
    let id = fixture.add("tracks.m3u8").await;
    fixture.core.pause_download(id).await.unwrap();
    fixture.server.reset(|state| state.broken = Some("m3u8"));
    fixture.core.resume_download(id).await.unwrap();
    while fixture.server.requests("m3u8") < 2 {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let started = std::time::Instant::now();
    fixture.core.pause_download(id).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(fixture.core.get_download(id).await.unwrap().status, DownloadStatus::Paused);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the media tools"]
async fn one_file_downloads_in_ranges_or_whole_and_is_identical() {
    let fixture = Fixture::new().await;
    let original = std::fs::read(fixture.root.path().join("site/whole.mp4")).unwrap();
    assert!(original.len() > 12 << 20);
    for allowed in [0, 1] {
        fixture.server.reset(|state| {
            state.delay = Duration::from_millis(300);
            state.allowed = allowed;
        });
        let id = fixture.add("watch").await;
        let download = fixture.finish(id).await;
        assert!(std::fs::read(fixture.file(&download)).unwrap() == original);
        let peak = fixture.server.state.lock().unwrap().peak;
        assert!(peak >= 3, "{peak}");
        // The page and the size, eight connections at once, and then the file itself.
        let requests = fixture.server.requests("whole.mp4");
        let ranges = original.len().div_ceil(4 << 20);
        assert_eq!(requests >= 9 + ranges, allowed == 0, "{requests}");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the media tools"]
async fn a_changed_limit_restarts_only_videos_it_affects() {
    let fixture = Fixture::new().await;
    let queue = |limit: Option<u64>| -> QueueOptions { serde_json::from_value(serde_json::json!({ "speed_limit": limit })).unwrap() };
    fixture.core.update_queue(Uuid::nil(), queue(Some(1 << 20))).await.unwrap();
    let id = fixture.add("muxed.m3u8").await;
    while fixture.server.requests(".ts") < 4 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let lists = fixture.server.requests(".m3u8");
    let rename: QueueOptions = serde_json::from_value(serde_json::json!({ "name": "Renamed" })).unwrap();
    fixture.core.update_queue(Uuid::nil(), rename).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(fixture.server.requests(".m3u8"), lists, "nothing was restarted");
    let started = std::time::Instant::now();
    fixture.core.update_queue(Uuid::nil(), queue(None)).await.unwrap();
    let download = fixture.finish(id).await;
    fixture.assert_complete(&download);
    assert!(started.elapsed() < Duration::from_secs(15), "{:?}", started.elapsed());
    assert!(fixture.server.requests(".m3u8") > lists);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the media tools"]
async fn a_stream_from_an_earlier_version_becomes_a_playable_file_in_its_own_folder() {
    let fixture = Fixture::new().await;
    let mut old = Download::new(format!("{}/muxed.m3u8", fixture.server.base), fixture.out(), Uuid::nil());
    old.filename = "My stream.ts".into();
    old.status = DownloadStatus::Paused;
    fixture.core.download_manager.db().upsert_download(&old).await.unwrap();
    let segments = fixture.out().join(format!(".dlman_hls_{}", old.id));
    std::fs::create_dir_all(&segments).unwrap();
    fixture.core.resume_download(old.id).await.unwrap();
    let download = fixture.finish(old.id).await;
    assert_eq!(download.filename, "My stream.mp4");
    fixture.assert_complete(&download);
    assert_eq!(fixture.file(&download).parent().unwrap(), fixture.out());
    assert!(!segments.exists());
}
