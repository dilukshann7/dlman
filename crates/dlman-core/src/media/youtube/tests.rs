use super::*;
use serde_json::json;

fn fixture() -> serde_json::Value {
    json!({"id":"abcdefghijk", "extractor_key":"Youtube", "title":"Example", "formats":[
        {"format_id":"137", "ext":"mp4", "height":1080, "width":1920, "fps":59.94,
         "format_note":"1080p60", "vcodec":"avc1", "acodec":"none", "filesize":1000},
        {"format_id":"140", "ext":"m4a", "vcodec":"none", "acodec":"mp4a.40.2", "abr":128, "filesize":100},
        {"format_id":"251", "ext":"webm", "vcodec":"none", "acodec":"opus", "abr":160, "filesize":120}
    ]})
}

#[test]
fn canonicalizes_single_video_and_rejects_unsupported_urls() {
    for url in [
        "https://youtu.be/abcdefghijk",
        "https://m.youtube.com/shorts/abcdefghijk",
        "https://youtube.com/watch?v=abcdefghijk&list=x",
    ] {
        assert_eq!(
            canonical_url(url).unwrap(),
            "https://www.youtube.com/watch?v=abcdefghijk"
        );
    }
    for url in [
        "https://evil.youtube.com/watch?v=abcdefghijk",
        "https://youtube.com/live/abcdefghijk",
        "https://youtube.com/playlist?list=x",
        "https://user@youtube.com/watch?v=abcdefghijk",
    ] {
        assert!(canonical_url(url).is_err());
    }
}

#[test]
fn pairs_compatible_audio_and_adds_explicit_mp3_conversion() {
    let preview = parse_preview("https://youtu.be/abcdefghijk", &fixture()).unwrap();
    assert_eq!(preview.variants.len(), 2);
    assert_eq!(preview.variants[0].id, "137+140");
    assert_eq!(preview.variants[0].quality, "1080p60");
    assert_eq!(preview.variants[0].fps, Some(60));
    assert_eq!(preview.variants[1].id, "251");
    assert_eq!(preview.variants[1].output_mode, YoutubeOutput::Mp3);
    assert_eq!(preview.variants[1].size, None);
}

#[test]
fn video_size_estimates_both_streams_when_byte_sizes_are_missing() {
    let mut data = fixture();
    data["duration"] = json!(60);
    data["formats"][0]["filesize"] = json!(null);
    data["formats"][0]["tbr"] = json!(800);
    data["formats"][1]["filesize"] = json!(null);
    let preview = parse_preview("https://youtu.be/abcdefghijk", &data).unwrap();
    // 60 seconds of 800 kbps video plus 128 kbps audio, in bytes.
    assert_eq!(preview.variants[0].size, Some(6_960_000));
    assert_eq!(preview.variants[1].size, None);
}

#[test]
fn video_size_prefers_reported_bytes_and_accepts_fractional_estimates() {
    let mut data = fixture();
    data["duration"] = json!(60);
    data["formats"][0]["filesize"] = json!(0);
    data["formats"][0]["filesize_approx"] = json!(1000.5);
    data["formats"][0]["tbr"] = json!(800);
    let preview = parse_preview("https://youtu.be/abcdefghijk", &data).unwrap();
    assert_eq!(preview.variants[0].size, Some(1101));
    data["formats"][0]["filesize"] = json!(2000);
    let preview = parse_preview("https://youtu.be/abcdefghijk", &data).unwrap();
    assert_eq!(preview.variants[0].size, Some(2100));
}

#[test]
fn video_size_stays_unknown_without_a_valid_duration_or_rate() {
    for duration in [json!(null), json!(0), json!(-1)] {
        let mut data = fixture();
        data["duration"] = duration;
        data["formats"][0]["filesize"] = json!(null);
        data["formats"][0]["tbr"] = json!(800);
        let preview = parse_preview("https://youtu.be/abcdefghijk", &data).unwrap();
        assert_eq!(preview.variants[0].size, None);
    }
    for rate in [json!(null), json!(0), json!(-1), json!("800"), json!(1e308)] {
        let mut data = fixture();
        data["duration"] = json!(60);
        data["formats"][0]["filesize"] = json!(null);
        data["formats"][0]["tbr"] = rate;
        let preview = parse_preview("https://youtu.be/abcdefghijk", &data).unwrap();
        assert_eq!(preview.variants[0].size, None);
    }
}

#[test]
fn video_size_uses_the_muxed_bitrate_without_counting_audio_twice() {
    let data = json!({"id":"abcdefghijk", "title":"Example", "duration":60, "formats":[
        {"format_id":"18", "ext":"mp4", "width":640, "height":360,
         "vcodec":"avc1", "acodec":"mp4a", "tbr":928, "abr":128}
    ]});
    let preview = parse_preview("https://youtu.be/abcdefghijk", &data).unwrap();
    assert_eq!(preview.variants[0].size, Some(6_960_000));
}

#[test]
fn rejects_live_drm_auth_playlist_and_changed_identity() {
    for (key, value) in [
        ("is_live", json!(true)),
        ("has_drm", json!(true)),
        ("availability", json!("needs_auth")),
        ("entries", json!([])),
        ("id", json!("otherxxxxxx")),
    ] {
        let mut data = fixture();
        data[key] = value;
        assert!(parse_preview("https://youtu.be/abcdefghijk", &data).is_err());
    }
}

#[test]
fn mp3_args_convert_only_audio_and_keep_speed_limit() {
    let selection = YoutubeSelection {
        identity: "Youtube:abcdefghijk".into(),
        format_id: "251".into(),
        container: "mp3".into(),
        quality: "Audio only · MP3".into(),
        output_mode: YoutubeOutput::Mp3,
    };
    let args = transfer::download_args(&selection, std::path::Path::new("/staging"), Some(1000));
    assert!(args
        .windows(2)
        .any(|pair| pair == ["--audio-format", "mp3"]));
    assert!(args.windows(2).any(|pair| pair == ["--audio-quality", "0"]));
    assert!(args.windows(2).any(|pair| pair == ["--limit-rate", "1000"]));
    assert!(!args.iter().any(|arg| arg == "--merge-output-format"));
    assert!(transfer::verify_streams(
        &json!({"streams":[{"codec_type":"audio", "codec_name":"mp3"}]}),
        YoutubeOutput::Mp3
    )
    .is_ok());
    assert!(transfer::verify_streams(
        &json!({"streams":[{"codec_type":"video"},{"codec_type":"audio"}]}),
        YoutubeOutput::Mp3
    )
    .is_err());
}

#[tokio::test]
async fn inspection_tokens_expire_without_invalidating_stored_selections() {
    let service = YoutubeService::default();
    let id = Uuid::new_v4();
    service.inspections.lock().await.insert(
        id,
        InspectionEntry {
            url: "x".into(),
            session_id: None,
            created: Instant::now() - Duration::from_secs(121),
            result: YoutubeInspection {
                id,
                status: "ready".into(),
                preview: None,
                error: None,
            },
        },
    );
    assert!(service.inspection(id).await.is_err());
    let mut download = Download::new(
        "https://www.youtube.com/watch?v=abcdefghijk".into(),
        PathBuf::from("/downloads"),
        Uuid::nil(),
    );
    download.youtube = Some(json!({"unexpected":"metadata"}));
    let encoded = serde_json::to_string(&download).unwrap();
    let decoded: Download = serde_json::from_str(&encoded).unwrap();
    assert!(serde_json::from_value::<YoutubeJob>(decoded.youtube.unwrap()).is_err());
}

#[tokio::test]
async fn migrated_download_history_round_trips_provider_data_independently() {
    let path = std::env::temp_dir().join(format!("dlman-youtube-{}.sqlite", Uuid::new_v4()));
    let db = crate::DownloadDatabase::new(&path).await.unwrap();
    let ordinary = Download::new(
        "https://example.com/file.zip".into(),
        PathBuf::from("/downloads"),
        Uuid::nil(),
    );
    db.upsert_download(&ordinary).await.unwrap();
    let mut provider = ordinary.clone();
    provider.id = Uuid::new_v4();
    provider.youtube =
        Some(json!({"selection": {"identity":"Youtube:abcdefghijk"}, "stage_dir":"/retained"}));
    db.upsert_download(&provider).await.unwrap();
    assert_eq!(
        db.load_download(ordinary.id)
            .await
            .unwrap()
            .unwrap()
            .youtube,
        None
    );
    let recovered = db.load_download(provider.id).await.unwrap().unwrap();
    assert_eq!(recovered.youtube, provider.youtube);
    // Invalid provider fields do not stop normal history enumeration.
    assert_eq!(db.load_all_downloads().await.unwrap().len(), 2);
    assert!(serde_json::from_value::<YoutubeJob>(recovered.youtube.unwrap()).is_err());
    drop(db);
    let _ = std::fs::remove_file(path);
}

#[test]
fn collision_suffix_on_a_long_title_remains_resumable() {
    let generated = format!("{} (1).mp4", "a".repeat(160));
    assert!(validate_stored_filename(&generated, "mp4").is_ok());
    assert!(validate_stored_filename("../escape.mp4", "mp4").is_err());
}

#[test]
fn progressive_only_videos_still_offer_mp3() {
    let data = json!({"id":"abcdefghijk", "title":"Example", "formats":[
        {"format_id":"18", "ext":"mp4", "width":640, "height":360, "vcodec":"avc1", "acodec":"mp4a", "abr":96}
    ]});
    let preview = parse_preview("https://youtu.be/abcdefghijk", &data).unwrap();
    assert!(preview
        .variants
        .iter()
        .any(|v| v.output_mode == YoutubeOutput::Mp3 && v.id == "18"));
}

#[tokio::test]
async fn malformed_provider_job_fails_without_becoming_an_http_transfer() {
    let root = std::env::temp_dir().join(format!("dlman-youtube-routing-{}", Uuid::new_v4()));
    let core = DlmanCore::new(root.clone()).await.unwrap();
    let mut download = Download::new(
        "https://www.youtube.com/watch?v=abcdefghijk".into(),
        root.join("downloads"),
        Uuid::nil(),
    );
    download.youtube = Some(json!({"invalid":"selection"}));
    core.download_manager
        .db()
        .upsert_download(&download)
        .await
        .unwrap();
    assert!(core.resume_download(download.id).await.is_err());
    assert_eq!(
        core.get_download(download.id).await.unwrap().status,
        DownloadStatus::Failed
    );
    assert!(!core.download_manager.is_active(download.id).await);
    core.youtube.shutdown().await;
    core.scheduler.stop().await;
}

#[tokio::test]
async fn pause_all_waits_for_the_managed_task_and_preserves_its_identity() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let root = std::env::temp_dir().join(format!("dlman-youtube-controls-{}", Uuid::new_v4()));
    let core = DlmanCore::new(root.clone()).await.unwrap();
    let mut download = Download::new(
        "https://www.youtube.com/watch?v=abcdefghijk".into(),
        root.join("downloads"),
        Uuid::nil(),
    );
    download.status = DownloadStatus::Downloading;
    download.youtube = Some(json!({"retained":"metadata"}));
    core.download_manager
        .db()
        .upsert_download(&download)
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let stopped = Arc::new(AtomicBool::new(false));
    let observed = stopped.clone();
    let join = tokio::spawn(async move {
        token.cancelled().await;
        observed.store(true, Ordering::Release);
        Ok(())
    });
    core.youtube
        .tasks
        .lock()
        .await
        .insert(download.id, YoutubeTask { cancel, join, limit: AppliedLimit::default() });
    core.pause_all_downloads().await.unwrap();
    assert!(stopped.load(Ordering::Acquire));
    let paused = core.get_download(download.id).await.unwrap();
    assert_eq!(paused.status, DownloadStatus::Paused);
    assert_eq!(paused.id, download.id);
    assert_eq!(paused.youtube, download.youtube);
    assert!(!core.youtube.tasks.lock().await.contains_key(&download.id));
    core.youtube.shutdown().await;
    core.scheduler.stop().await;
}


async fn test_core(root: &std::path::Path) -> DlmanCore {
    let core = DlmanCore::new(root.join("data")).await.unwrap();
    core.scheduler.stop().await;
    core
}

/// A row in the state of a running video, with a task that ends as `result` says.
async fn running(core: &DlmanCore, stage: &std::path::Path, limit: Option<u64>, result: Result<(), DlmanError>) -> (Download, CancellationToken) {
    let mut download = Download::new(
        "https://www.youtube.com/watch?v=abcdefghijk".into(),
        stage.join("out"),
        Uuid::nil(),
    );
    download.status = DownloadStatus::Downloading;
    download.filename = "Clip.mp4".into();
    download.youtube = Some(json!({
        "selection": {"identity":"Youtube:abcdefghijk", "format_id":"137+140", "container":"mp4", "quality":"1080p", "output_mode":"video"},
        "stage_dir": stage.join(format!("youtube-{}", download.id)),
    }));
    core.download_manager.db().upsert_download(&download).await.unwrap();
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let join = tokio::spawn(async move {
        token.cancelled().await;
        result
    });
    let applied = AppliedLimit::default();
    if let Some(limit) = limit {
        applied.set(limit);
    }
    core.youtube.tasks.lock().await.insert(download.id, YoutubeTask { cancel: cancel.clone(), join, limit: applied });
    (download, cancel)
}

#[tokio::test]
async fn a_process_that_does_not_stop_cleanly_leaves_no_row_downloading() {
    let root = tempfile::tempdir().unwrap();
    let core = test_core(root.path()).await;
    let (broken, _) = running(&core, root.path(), None, Err(media_error("did not stop"))).await;
    let (other, _) = running(&core, root.path(), None, Ok(())).await;
    assert!(core.pause_all_downloads().await.is_err());
    for id in [broken.id, other.id] {
        assert_eq!(core.get_download(id).await.unwrap().status, DownloadStatus::Paused);
    }
}

#[tokio::test]
async fn a_new_limit_restarts_only_videos_that_download_with_another_one() {
    let root = tempfile::tempdir().unwrap();
    let core = test_core(root.path()).await;
    let limit = |limit: u64| -> QueueOptions { serde_json::from_value(json!({ "speed_limit": limit })).unwrap() };
    core.update_queue(Uuid::nil(), limit(5000)).await.unwrap();
    let (follows, follows_token) = running(&core, root.path(), Some(5000), Ok(())).await;
    let (own, own_token) = running(&core, root.path(), Some(1000), Ok(())).await;
    core.download_manager.db().update_download_speed_limit(own.id, Some(1000)).await.unwrap();
    // Between downloading and publishing there is nothing a limit applies to.
    let (converting, converting_token) = running(&core, root.path(), None, Ok(())).await;
    // Its browser session is gone: it can finish, but not start again.
    let (bound, bound_token) = running(&core, root.path(), Some(5000), Ok(())).await;
    let mut row = core.get_download(bound.id).await.unwrap();
    row.youtube.as_mut().unwrap()["requires_browser_session"] = json!(true);
    core.download_manager.db().upsert_download(&row).await.unwrap();

    let options: QueueOptions = serde_json::from_value(json!({ "name": "Other name" })).unwrap();
    core.update_queue(Uuid::nil(), options).await.unwrap();
    let mut settings = core.get_settings().await;
    settings.global_speed_limit = Some(9000);
    core.update_settings(settings.clone()).await.unwrap();
    core.refresh_media_limits(None).await;
    assert!(!follows_token.is_cancelled(), "the queue is still the stricter limit");

    // The stricter global limit applies in the background, without failing the save.
    settings.global_speed_limit = Some(4000);
    core.update_settings(settings).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), follows_token.cancelled()).await.unwrap();
    assert!(!own_token.is_cancelled() && !converting_token.is_cancelled() && !bound_token.is_cancelled());

    core.update_download_speed_limit(own.id, Some(2000)).await.unwrap();
    assert!(own_token.is_cancelled());
    assert_eq!(core.get_download(own.id).await.unwrap().speed_limit, Some(2000));
    assert_eq!(core.get_download(converting.id).await.unwrap().status, DownloadStatus::Downloading);
    let _ = follows;
}

#[tokio::test]
async fn deleting_an_unfinished_video_deletes_its_partial_files_only() {
    let root = tempfile::tempdir().unwrap();
    let core = test_core(root.path()).await;
    let (download, _) = running(&core, root.path(), None, Ok(())).await;
    let stage = root.path().join(format!("youtube-{}", download.id));
    std::fs::create_dir_all(&stage).unwrap();
    std::fs::write(stage.join("media.mp4.part"), b"part").unwrap();
    core.delete_download(download.id, false).await.unwrap();
    assert!(!stage.exists());
    assert!(core.get_download(download.id).await.is_err());

    // A folder with any other name is not one this app made for the download.
    let (mut download, _) = running(&core, root.path(), None, Ok(())).await;
    let foreign = root.path().join("videos");
    std::fs::create_dir_all(&foreign).unwrap();
    for value in [foreign.to_str().unwrap(), "youtube-relative"] {
        download.youtube.as_mut().unwrap()["stage_dir"] = json!(value);
        assert!(owned_stage(&download).is_none());
    }
    core.download_manager.db().upsert_download(&download).await.unwrap();
    core.delete_download(download.id, true).await.unwrap();
    assert!(foreign.exists());
}

#[tokio::test]
async fn partial_files_without_a_download_are_deleted_once() {
    let root = tempfile::tempdir().unwrap();
    let core = test_core(root.path()).await;
    let (known, _) = running(&core, root.path(), None, Ok(())).await;
    let temp = root.path().join("data").join("temp");
    let folder = |name: String| {
        let path = temp.join(name);
        std::fs::create_dir_all(&path).unwrap();
        path
    };
    let orphan = folder(format!("youtube-{}", Uuid::new_v4()));
    let web_orphan = folder(format!("web-media-{}", Uuid::new_v4()));
    let kept = [folder(format!("youtube-{}", known.id)), folder("youtube-notes".into()), folder(Uuid::new_v4().to_string())];
    core.remove_orphaned_stages().await;
    assert!(!orphan.exists() && !web_orphan.exists());
    assert!(kept.iter().all(|path| path.exists()));
}

#[tokio::test]
async fn media_tools_can_be_removed_once_nothing_uses_them() {
    let root = tempfile::tempdir().unwrap();
    let service = YoutubeService::default();
    let base = root.path().join("media-tools");
    std::fs::create_dir_all(&base).unwrap();
    service.configure_downloads(base.clone());
    let inspection = tokio::spawn(async {});
    while !inspection.is_finished() {
        tokio::task::yield_now().await;
    }
    service.inspection_tasks.lock().await.insert(Uuid::new_v4(), inspection);
    let in_use = service.in_use.read().await;
    assert!(service.remove_tools().await.is_err());
    assert!(base.exists());
    drop(in_use);
    service.remove_tools().await.unwrap();
    assert!(!base.exists());
}
