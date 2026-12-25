use super::{
    media_error, metadata, parse_preview, plan,
    process::ProcessTree,
    tools::{capture, tail, transfer_failure, Failure},
    verification::{CookieFile, InfoFile},
    AppliedLimit,
};
use crate::{DlmanCore, DlmanError};
use dlman_types::*;
use serde_json::Value;
use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;

/// New bytes that make a failed attempt an interruption instead of a failure.
const PROGRESS: u64 = 1024 * 1024;

/// What ffmpeg says when it leaves out a part of a stream, or the end of one. It
/// still succeeds, and the file has a gap but its normal length. The last one is
/// from yt-dlp, which uses ffmpeg for streams it cannot read itself.
const FFMPEG_SIGNS: [&str; 3] = ["failed too many times, skipping", "Stream ends prematurely", "delegated to ffmpeg"];

/// Download, repeating attempts that failed because of the connection or the site
/// as often as the settings allow. The row stays `Downloading` meanwhile.
pub(super) async fn run(
    core: &DlmanCore,
    id: uuid::Uuid,
    mut job: Option<YoutubeJob>,
    limit: &AppliedLimit,
    cancel: &CancellationToken,
) -> Result<(), DlmanError> {
    let mut best = core.get_download(id).await?.downloaded;
    let mut failures = 0u32;
    let mut most = u64::MAX;
    let mut split = true;
    let mut supported = true;
    loop {
        let mut parallel = Parallel::new(most, split && supported);
        let result = attempt(core, id, &mut job, &mut parallel, limit, cancel).await;
        limit.clear();
        let Err(failure) = result else {
            return Ok(());
        };
        if !failure.retry {
            return Err(failure.error);
        }
        if cancel.is_cancelled() {
            return Err(DlmanError::Cancelled);
        }
        let received = core.get_download(id).await?.downloaded;
        let progressed = received >= best.saturating_add(PROGRESS);
        best = best.max(received);
        if parallel.broken.load(Ordering::Relaxed) {
            supported = false;
            continue;
        }
        if failure.refused && parallel.connections > 1 {
            // Some sites allow only a few connections at a time. After progress it
            // is as likely that the addresses expired.
            most = (parallel.connections / if progressed { 2 } else { 4 }).max(1);
            continue;
        }
        // Keep fetching one file in ranges, or whole, for as long as that works, and
        // try the other way when it does not.
        split = parallel.ranges == progressed;
        if parallel.ranges && !progressed {
            continue;
        }
        if progressed {
            failures = 0;
        }
        let settings = core.get_settings().await;
        if failures >= settings.max_retries {
            return Err(failure.error);
        }
        // Most interruptions are over within seconds.
        let delay = Duration::from_secs(4u64.saturating_pow(failures))
            .min(Duration::from_secs(settings.retry_delay_seconds.into()));
        failures += 1;
        tracing::warn!(%id, failures, ?delay, "Video transfer interrupted; retrying");
        core.emit(CoreEvent::DownloadProgress {
            id,
            downloaded: received,
            total: None,
            speed: 0,
            eta: None,
        });
        tokio::select! {
            _ = cancel.cancelled() => return Err(DlmanError::Cancelled),
            _ = tokio::time::sleep(delay) => {}
        }
    }
}

/// How an attempt may use, and did use, parallel connections.
struct Parallel {
    most: u64,
    split: bool,
    connections: u64,
    /// One file was fetched in ranges.
    ranges: bool,
    /// The server answered them with something else.
    broken: AtomicBool,
}

impl Parallel {
    fn new(most: u64, split: bool) -> Self {
        Self { most, split, connections: 0, ranges: false, broken: AtomicBool::new(false) }
    }
}

/// One extraction and one download. Received data stays in the stage.
async fn attempt(
    core: &DlmanCore,
    id: uuid::Uuid,
    stored_job: &mut Option<YoutubeJob>,
    parallel: &mut Parallel,
    limit: &AppliedLimit,
    cancel: &CancellationToken,
) -> Result<(), Failure> {
    let mut download = core.get_download(id).await?;
    let output = |job: &YoutubeJob| {
        job.stage_dir
            .join(format!("media.{}", job.selection.container))
    };
    if let Some(job) = stored_job.as_ref() {
        if plan::is_ready(&job.stage_dir, &output(job)) {
            // Only publishing failed or was interrupted.
            return Ok(publish(core, &mut download, &output(job), &job.stage_dir, cancel).await?);
        }
    }
    let tools = core.youtube.tools()?;
    let settings = core.get_settings().await;
    let web_job: Option<WebMediaJob> = download
        .web_media
        .clone()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| media_error("Invalid stored webpage video selection."))?;
    // Rows without a job are manifests from before these jobs existed.
    let web = web_job.is_some() || stored_job.is_none();
    let web_context = if web {
        Some(
            core.web_media
                .context_for_download(
                    &download,
                    web_job.as_ref().and_then(|web| web.source_key.as_deref()),
                )
                .await?,
        )
    } else {
        None
    };
    if let Some(key) = web_job.as_ref().and_then(|web| web.source_key.as_deref()) {
        // Captured again after an app restart, it must last as long as before.
        core.web_media.hold(id, key).await;
    }
    let requires_session = stored_job.as_ref().is_some_and(|job| job.requires_browser_session);
    let session = if web {
        None
    } else {
        core.youtube
            .browser_session(&download.url, requires_session)
            .await?
    };
    if let Some(job) = stored_job.as_mut().filter(|_| session.is_some() && !requires_session) {
        // A failed anonymous job can be retried after explicit verification of this video.
        // Persist the requirement before using credentials so restart cannot silently downgrade it.
        job.requires_browser_session = true;
        download.youtube = Some(
            serde_json::to_value(&*job)
                .map_err(|_| media_error("Cannot persist YouTube verification requirement."))?,
        );
        core.download_manager
            .db()
            .upsert_download(&download)
            .await?;
    }
    // A queued job outlives its preview. Re-extract and validate the exact stored selection.
    let job_slot = tokio::select! {
        _ = cancel.cancelled() => return Err(DlmanError::Cancelled.into()),
        permit = core.youtube.job_slots.acquire() => permit.map_err(|_| media_error("Video inspection service stopped."))?,
    };
    let value = if let Some(context) = &web_context {
        tools
            .metadata_context(context, &settings.proxy, cancel.clone())
            .await?
    } else {
        tools
            .metadata(
                &download.url,
                &settings.proxy,
                cancel.clone(),
                session.as_deref(),
            )
            .await?
    };
    drop(job_slot);
    let preview = if web {
        super::parse_web_preview(&download.url, &value)?
    } else {
        parse_preview(&download.url, &value)?
    };
    if cancel.is_cancelled() {
        return Err(DlmanError::Cancelled.into());
    }
    // The user can have changed the row during the extraction.
    download = core.get_download(id).await?;
    let job = match stored_job {
        Some(job) => job,
        None => stored_job.insert(core.adopt_stream(&mut download, &preview).await?),
    };
    let (selection, mut formats) = metadata::resolve(&value, &preview, &job.selection, web)
        .ok_or_else(|| media_error("The selected quality is no longer available. Add this video again to choose another format."))?;
    let selection_changed = selection.format_id != job.selection.format_id;
    if selection_changed {
        job.selection = selection;
        if web {
            download.web_media = Some(
                serde_json::to_value(WebMediaJob {
                    selection: job.selection.clone(),
                    stage_dir: job.stage_dir.clone(),
                    source_key: web_job.and_then(|web| web.source_key),
                })
                .map_err(|_| media_error("Cannot persist video selection."))?,
            );
        } else {
            download.youtube = Some(
                serde_json::to_value(&*job)
                    .map_err(|_| media_error("Cannot persist YouTube selection."))?,
            );
        }
    }
    // Inspection can discover a size that was unavailable when the job was queued.
    let refreshed_size = metadata::selected_size(&value, &formats)
        .filter(|_| job.selection.output_mode == YoutubeOutput::Video);
    if selection_changed || (refreshed_size.is_some() && refreshed_size != download.size) {
        download.size = refreshed_size;
        if selection_changed {
            core.download_manager.db().upsert_download(&download).await?;
        }
        core.download_manager
            .db()
            .update_media_progress(id, download.downloaded, download.size)
            .await?;
        core.emit(CoreEvent::DownloadUpdated {
            download: download.clone(),
        });
    }
    tokio::fs::create_dir_all(&job.stage_dir).await?;
    let info = tokio::fs::symlink_metadata(&job.stage_dir).await?;
    if !info.is_dir() || info.file_type().is_symlink() {
        return Err(media_error("Unsafe YouTube staging directory.").into());
    }
    let expects_audio = metadata::expects_audio(&formats);
    let mut components = plan::components(&formats, !web);
    // YouTube answers too many parallel requests from one address with errors.
    let mut connections = u64::from(settings.connections_per_download())
        .min(if web { 16 } else { 8 })
        .min(parallel.most);
    let useful = plan::affordable(connections, core.media_limit(id).await?);
    if parallel.split && useful > 1 {
        for (format, component) in formats.iter_mut().zip(&mut components) {
            if let Some(context) = web_context.as_ref().filter(|_| component.mode == plan::Mode::Plain) {
                let ranged = core
                    .web_media
                    .ranged_size(context, format, &settings.proxy, useful, cancel)
                    .await;
                let Some((size, accepted)) = ranged.filter(|(_, accepted)| *accepted > 1) else {
                    continue;
                };
                component.size = Some(size);
                connections = connections.min(accepted);
            }
            parallel.ranges |= plan::split(format, component, !web);
        }
    }
    let (dropped, components) = {
        let stage = job.stage_dir.clone();
        let container = job.selection.container.clone();
        tokio::task::spawn_blocking(move || {
            let dropped = plan::reconcile(&stage, &container, &components, selection_changed)?;
            for component in &mut components {
                component.ahead = plan::ahead(&stage, component);
            }
            Ok::<_, std::io::Error>((dropped, components))
        })
        .await
        .map_err(std::io::Error::other)??
    };
    if dropped {
        download.downloaded = 0;
        core.download_manager
            .db()
            .update_media_progress(id, 0, download.size)
            .await?;
    }
    let mut args = tools.args(&settings.proxy)?;
    let cookies = session.as_deref().map(CookieFile::create).transpose()?;
    if let Some(cookies) = &cookies {
        args.extend(["--cookies".into(), cookies.path().display().to_string()]);
    }
    let _web_cookie_file = if let Some(context) = &web_context {
        let (headers, cookie_file) = context.tool_args()?;
        args.extend(headers);
        cookie_file
    } else {
        None
    };
    // Reuse the extraction: repeating it costs seconds and can be refused.
    let source = InfoFile::create(&plan::info(&value, formats))?;
    args.extend(["--load-info-json".into(), source.path().display().to_string()]);
    // yt-dlp is a separate process and cannot share a budget or change its limit.
    // Whoever changes a limit compares it with the one recorded here, so it must
    // not change between reading and recording it.
    let total_limit = loop {
        let effective = core.media_limit(id).await?;
        limit.set(effective);
        if core.media_limit(id).await? == effective {
            break effective;
        }
    };
    let (connections, each_limit) = plan::share(&components, connections, total_limit);
    let single = components.iter().all(|part| part.mode == plan::Mode::Plain);
    parallel.connections = if single { 1 } else { connections };
    args.extend(["--concurrent-fragments".into(), connections.to_string()]);
    if components.iter().any(|part| part.mode == plan::Mode::Fragments) {
        // They show what an interrupted partial file holds; see `plan::reconcile`.
        args.push("--keep-fragments".into());
    }
    args.extend(download_args(&job.selection, &job.stage_dir, Some(each_limit)));
    if web {
        // A single HLS/TS format also needs a container conversion; merging alone
        // only changes the container when multiple audio/video inputs are selected.
        args.extend(["--remux-video".into(), job.selection.container.clone()]);
    }
    let mut process = ProcessTree::spawn(&tools.yt_dlp, &args)?;
    let stdout = process
        .child
        .stdout
        .take()
        .ok_or_else(|| media_error("Cannot read media progress."))?;
    let stderr = process
        .child
        .stderr
        .take()
        .ok_or_else(|| media_error("Cannot read media diagnostics."))?;
    let work = async {
        let (_, (diagnostics, signs), status) = tokio::try_join!(
            async {
                let received = progress(stdout, core, &download, &components, limit).await;
                if received.as_ref().is_err_and(|failure| failure.retry) {
                    parallel.broken.store(true, Ordering::Relaxed);
                }
                received
            },
            async { Ok(tail(stderr, 128 * 1024, FFMPEG_SIGNS).await?) },
            async { Ok(process.child.wait().await?) }
        )?;
        if !status.success() {
            return Err(transfer_failure(
                &diagnostics,
                "Video transfer failed. Partial files were retained; use Retry.",
            ));
        }
        Ok(signs)
    };
    let result = tokio::select! { _ = cancel.cancelled() => Err(DlmanError::Cancelled.into()), result = work => result };
    process.stop().await?;
    limit.clear();
    drop((cookies, source));
    if parallel.broken.load(Ordering::Relaxed) {
        start_over(core, id, &job.stage_dir, download.size).await?;
    }
    let [skipped, ended_early, by_ffmpeg] = result?;
    // Do not display completion when only the first audio/video component has finished.
    download = core.get_download(download.id).await?;
    core.emit(CoreEvent::DownloadProgress {
        id: download.id,
        downloaded: download.downloaded,
        total: None,
        speed: 0,
        eta: None,
    });
    let output = output(job);
    verify_file(&output).await?;
    let probe_args = [
        "-v",
        "error",
        "-protocol_whitelist",
        "file",
        "-show_entries",
        "stream=codec_type,codec_name:format=duration",
        "-of",
        "json",
        "-i",
    ]
    .into_iter()
    .map(str::to_owned)
    .chain(std::iter::once(output.display().to_string()))
    .collect::<Vec<_>>();
    let probe = capture(
        &tools.ffprobe,
        &probe_args,
        cancel.clone(),
        Duration::from_secs(30),
        1024 * 1024,
    )
    .await?;
    let probe: Value = serde_json::from_slice(&probe)
        .map_err(|_| media_error("Invalid media verification output."))?;
    if !expects_audio {
        if !probe["streams"].as_array().is_some_and(|streams| {
            streams.len() <= 128 && streams.iter().any(|stream| stream["codec_type"] == "video")
        }) {
            return Err(media_error(
                "Completed media does not contain the selected video stream.",
            )
            .into());
        }
    } else {
        verify_streams(&probe, job.selection.output_mode)?;
    }
    // yt-dlp fails when a part is missing, but ffmpeg does not. A webpage's own
    // duration is not reliable enough to reject any other file.
    let cut_short = (!web || by_ffmpeg) && is_cut_short(&probe, metadata::duration(&value));
    if skipped || ended_early || cut_short {
        start_over(core, id, &job.stage_dir, download.size).await?;
        return Err(Failure {
            error: media_error("Parts of the video could not be downloaded. Use Retry to download it again."),
            retry: true,
            refused: false,
        });
    }
    plan::mark_ready(&job.stage_dir, &output)?;
    // Reload destination: paused jobs may be redirected while retaining their original stage.
    download = core.get_download(download.id).await?;
    Ok(publish(core, &mut download, &output, &job.stage_dir, cancel).await?)
}

/// Drop data that cannot be continued, also from the progress that is shown.
async fn start_over(core: &DlmanCore, id: uuid::Uuid, stage: &Path, size: Option<u64>) -> Result<(), DlmanError> {
    plan::clear(stage)?;
    core.download_manager.db().update_media_progress(id, 0, size).await
}

/// Durations are rounded, and the last frames of the tracks rarely end together.
fn is_cut_short(probe: &Value, expected: Option<f64>) -> bool {
    let actual = probe["format"]["duration"]
        .as_str()
        .and_then(|value| value.parse::<f64>().ok());
    match (actual, expected) {
        (Some(actual), Some(expected)) => actual + (expected * 0.05).max(10.0) < expected,
        _ => false,
    }
}

pub(super) fn download_args(
    selection: &YoutubeSelection,
    stage: &Path,
    limit: Option<u64>,
) -> Vec<String> {
    let mut args: Vec<String> = [
        "--newline",
        "--progress",
        "--progress-delta",
        "0.5",
        "--progress-template",
        "download:DLMAN_PROGRESS:%(progress)j",
        "--no-overwrites",
        "--no-post-overwrites",
        "--continue",
        "--part",
        // About 25 seconds each. A longer interruption is left to `run`, which
        // follows the user's retry settings and can be cancelled.
        "--retries",
        "5",
        "--retry-sleep",
        "http:exp=1:10",
        "--fragment-retries",
        "5",
        "--retry-sleep",
        "fragment:exp=1:10",
        // Without this a part that cannot be downloaded is left out of the video.
        "--abort-on-unavailable-fragments",
        // Otherwise a download that was interrupted here is not repaired.
        "--fixup",
        "force",
        "--format",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    args.push(selection.format_id.clone());
    if selection.output_mode == YoutubeOutput::Mp3 {
        args.extend(
            [
                "--extract-audio",
                "--audio-format",
                "mp3",
                "--audio-quality",
                "0",
            ]
            .into_iter()
            .map(str::to_owned),
        );
    } else {
        args.extend(["--merge-output-format".into(), selection.container.clone()]);
    }
    if let Some(limit) = limit.filter(|v| *v > 0) {
        args.extend(["--limit-rate".into(), limit.to_string()]);
    }
    args.extend([
        "--paths".into(),
        format!("home:{}", stage.display()),
        "--paths".into(),
        format!("temp:{}", stage.display()),
        "--output".into(),
        "media.%(ext)s".into(),
    ]);
    args
}

#[cfg(test)]
mod size_tests {
    use super::*;
    use serde_json::json;

    async fn observed_progress(
        format_id: &str,
        initial_size: Option<u64>,
        records: &[Value],
    ) -> (Vec<(u64, Option<u64>)>, Download) {
        observed_parts(format_id, initial_size, &[], records).await
    }

    async fn observed_parts(
        format_id: &str,
        initial_size: Option<u64>,
        parts: &[Value],
        records: &[Value],
    ) -> (Vec<(u64, Option<u64>)>, Download) {
        let root = std::env::temp_dir().join(format!("dlman-video-size-{}", uuid::Uuid::new_v4()));
        let core = DlmanCore::new(root.clone()).await.unwrap();
        let mut download = Download::new(
            "https://www.youtube.com/watch?v=abcdefghijk".into(),
            root.join("downloads"),
            uuid::Uuid::nil(),
        );
        download.size = initial_size;
        download.youtube = Some(json!({
            "selection": { "identity": "Youtube:abcdefghijk", "format_id": format_id,
                "container": "mp4", "quality": "1080p", "output_mode": "video" },
            "stage_dir": root.join("staging")
        }));
        core.download_manager
            .db()
            .upsert_download(&download)
            .await
            .unwrap();
        let mut events = core.subscribe();
        let input = records
            .iter()
            .map(|value| format!("DLMAN_PROGRESS:{value}\n"))
            .collect::<String>();
        let parts = super::plan::components(parts, true);
        progress(input.as_bytes(), &core, &download, &parts, &AppliedLimit::default())
            .await
            .unwrap();
        let mut observed = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let CoreEvent::DownloadProgress {
                downloaded, total, ..
            } = event
            {
                observed.push((downloaded, total));
            }
        }
        let stored = core.get_download(download.id).await.unwrap();
        core.youtube.shutdown().await;
        core.scheduler.stop().await;
        (observed, stored)
    }

    #[tokio::test]
    async fn video_size_uses_runtime_estimates_then_exact_totals_and_persists_them() {
        let (observed, stored) = observed_progress("18", None, &[
            json!({"filename":"media.mp4", "downloaded_bytes":100, "total_bytes_estimate":1000.5}),
            json!({"filename":"media.mp4", "downloaded_bytes":200}),
            json!({"filename":"media.mp4", "downloaded_bytes":1200, "total_bytes":1200, "status":"finished"}),
        ]).await;
        assert_eq!(
            observed,
            vec![(100, Some(1001)), (200, Some(1001)), (1199, Some(1200))]
        );
        assert_eq!(stored.size, Some(1200));
        assert_eq!(stored.downloaded, 1199);
    }

    #[tokio::test]
    async fn video_size_never_treats_one_stream_as_the_whole_video() {
        let (observed, stored) = observed_progress("137+140", None, &[
            json!({"filename":"media.f137.mp4", "downloaded_bytes":1000, "total_bytes":1000, "status":"finished"}),
            json!({"filename":"media.f140.m4a", "downloaded_bytes":50, "total_bytes_estimate":100}),
            json!({"filename":"media.f140.m4a", "downloaded_bytes":100, "total_bytes":100, "status":"finished"}),
        ]).await;
        assert_eq!(
            observed,
            vec![(1000, None), (1050, Some(1100)), (1099, Some(1100))]
        );
        assert_eq!(stored.size, Some(1100));
    }

    #[tokio::test]
    async fn video_size_keeps_the_combined_preview_until_all_stream_totals_arrive() {
        let (observed, _) = observed_progress(
            "137+140",
            Some(1300),
            &[
                json!({"filename":"media.f137.mp4", "downloaded_bytes":500, "total_bytes":1000}),
                json!({"filename":"media.f137.mp4", "downloaded_bytes":1000, "total_bytes":1000}),
                json!({"filename":"media.f140.m4a", "downloaded_bytes":50, "total_bytes":100}),
            ],
        )
        .await;
        assert_eq!(
            observed,
            vec![(500, Some(1300)), (1000, Some(1300)), (1050, Some(1100))]
        );
    }

    #[tokio::test]
    async fn video_size_counts_reused_components_without_downloaded_bytes() {
        let (observed, stored) = observed_progress(
            "137+140",
            None,
            &[
                json!({"filename":"media.f137.mp4", "total_bytes":1000, "status":"finished"}),
                json!({"filename":"media.f140.m4a", "total_bytes":100, "status":"finished"}),
            ],
        )
        .await;
        assert_eq!(observed, vec![(1000, None), (1099, Some(1100))]);
        assert_eq!(stored.size, Some(1100));
    }

    #[tokio::test]
    async fn video_size_rejects_invalid_runtime_totals() {
        let (observed, stored) = observed_progress("18", None, &[
            json!({"filename":"media.mp4", "downloaded_bytes":100, "total_bytes":0}),
            json!({"filename":"media.mp4", "downloaded_bytes":200, "total_bytes":-1, "total_bytes_estimate":1e308}),
        ]).await;
        assert_eq!(observed, vec![(100, None), (200, None)]);
        assert_eq!(stored.size, None);
    }

    #[tokio::test]
    async fn video_size_ignores_the_first_estimates_of_parallel_fragments() {
        let (observed, _) = observed_progress("hls", Some(1000), &[
            json!({"filename":"media.mp4", "downloaded_bytes":300, "total_bytes_estimate":9000, "fragment_index":0, "fragment_count":10}),
            json!({"filename":"media.mp4", "downloaded_bytes":600, "total_bytes_estimate":1100, "fragment_index":5, "fragment_count":10}),
        ]).await;
        assert_eq!(observed, vec![(300, Some(1000)), (600, Some(1100))]);
    }

    #[tokio::test]
    async fn fragments_kept_from_an_earlier_attempt_count_as_received() {
        let root = tempfile::tempdir().unwrap();
        let core = DlmanCore::new(root.path().join("data")).await.unwrap();
        let mut download = Download::new("https://example.com/v".into(), root.path().into(), uuid::Uuid::nil());
        download.size = Some(2000);
        core.download_manager.db().upsert_download(&download).await.unwrap();
        let format = json!({"format_id":"hls", "ext":"mp4", "protocol":"m3u8_native"});
        let mut parts = plan::components(std::slice::from_ref(&format), false);
        parts[0].ahead = plan::Ahead { bytes: 1000, until: 10 };
        for (record, expected) in [
            // The kept ones are still being added, so an estimate is meaningless.
            (json!({"filename":"media.mp4", "downloaded_bytes":100, "total_bytes_estimate":50, "fragment_index":7, "fragment_count":20}), (1100, 2000)),
            (json!({"filename":"media.mp4", "downloaded_bytes":600, "total_bytes_estimate":700, "fragment_index":15, "fragment_count":20}), (1600, 1950)),
            (json!({"filename":"media.mp4", "downloaded_bytes":1900, "total_bytes":1900, "status":"finished"}), (1899, 1900)),
        ] {
            let line = format!("DLMAN_PROGRESS:{record}\n");
            progress(line.as_bytes(), &core, &download, &parts, &AppliedLimit::default()).await.unwrap();
            let stored = core.get_download(download.id).await.unwrap();
            assert_eq!((stored.downloaded, stored.size.unwrap()), expected, "{record}");
        }
    }

    #[tokio::test]
    async fn video_size_uses_the_exact_size_of_a_file_fetched_in_ranges() {
        let format = json!({"format_id":"mp4", "ext":"mp4", "filesize":1000});
        let (observed, _) = observed_parts("mp4", None, &[format], &[
            json!({"filename":"stage/media.mp4", "downloaded_bytes":300, "total_bytes_estimate":9000}),
        ]).await;
        assert_eq!(observed, vec![(300, Some(1000))]);
    }

    #[tokio::test]
    async fn ranges_that_do_not_add_up_to_the_file_are_rejected() {
        let root = tempfile::tempdir().unwrap();
        let core = DlmanCore::new(root.path().join("data")).await.unwrap();
        let download = Download::new("https://example.com/v".into(), root.path().into(), uuid::Uuid::nil());
        core.download_manager.db().upsert_download(&download).await.unwrap();
        let mut format = json!({"format_id":"mp4", "ext":"mp4", "url":"https://example.com/v.mp4", "filesize":50 << 20});
        let mut parts = plan::components(std::slice::from_ref(&format), true);
        assert!(plan::split(&mut format, &mut parts[0], false));
        for (record, valid) in [
            (json!({"filename":"media.mp4", "downloaded_bytes":50 << 20, "status":"finished"}), true),
            (json!({"filename":"media.mp4", "downloaded_bytes":25 << 20, "status":"finished"}), false),
            (json!({"filename":"media.mp4", "downloaded_bytes":120 << 20, "status":"downloading"}), false),
            // A complete file from an earlier attempt can have been repaired since.
            (json!({"filename":"media.mp4", "total_bytes":49 << 20, "status":"finished"}), true),
        ] {
            let line = format!("DLMAN_PROGRESS:{record}\n");
            let result = progress(line.as_bytes(), &core, &download, &parts, &AppliedLimit::default()).await;
            assert_eq!(result.is_ok(), valid, "{record}");
            assert!(result.err().is_none_or(|failure| failure.retry));
        }
    }

    #[test]
    fn only_a_clearly_shorter_file_counts_as_cut_short() {
        let probe = |duration: &str| json!({ "format": { "duration": duration } });
        assert!(!is_cut_short(&probe("595.2"), Some(600.0)));
        assert!(is_cut_short(&probe("540.0"), Some(600.0)));
        assert!(!is_cut_short(&probe("8.0"), Some(15.0)));
        assert!(!is_cut_short(&probe("700.0"), Some(600.0)));
        assert!(!is_cut_short(&probe("N/A"), Some(600.0)));
        assert!(!is_cut_short(&probe("5.0"), None));
    }
}

#[cfg(test)]
mod publish_tests {
    use super::*;

    async fn finished(root: &Path, destination: &Path) -> (DlmanCore, Download, std::path::PathBuf) {
        let core = DlmanCore::new(root.join("data")).await.unwrap();
        core.scheduler.stop().await;
        let mut download = Download::new("https://example.com/watch".into(), destination.into(), uuid::Uuid::nil());
        download.filename = "Clip.mp4".into();
        download.status = DownloadStatus::Downloading;
        core.download_manager.db().upsert_download(&download).await.unwrap();
        let stage = root.join("stage");
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::write(stage.join("media.mp4"), b"finished video").unwrap();
        (core, download, stage)
    }

    #[tokio::test]
    async fn a_finished_video_is_moved_next_to_a_file_that_has_its_name() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("out");
        let (core, mut download, stage) = finished(root.path(), &folder).await;
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("Clip.mp4"), b"the user's file").unwrap();
        let mut events = core.subscribe();
        publish(&core, &mut download, &stage.join("media.mp4"), &stage, &CancellationToken::new()).await.unwrap();
        assert_eq!(std::fs::read(folder.join("Clip.mp4")).unwrap(), b"the user's file");
        let stored = core.get_download(download.id).await.unwrap();
        assert_ne!(stored.filename, "Clip.mp4");
        assert_eq!(stored.status, DownloadStatus::Completed);
        assert_eq!(std::fs::read(folder.join(&stored.filename)).unwrap(), b"finished video");
        assert!(!stage.exists());
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 2);
        let CoreEvent::DownloadUpdated { download: shown } = events.try_recv().unwrap() else { panic!() };
        assert_eq!(shown.filename, stored.filename);
    }

    #[tokio::test]
    async fn a_cancelled_or_impossible_publication_keeps_the_stage() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("out");
        let (core, mut download, stage) = finished(root.path(), &folder).await;
        let source = stage.join("media.mp4");
        let cancel = CancellationToken::new();
        cancel.cancel();
        let result = publish(&core, &mut download, &source, &stage, &cancel).await;
        assert!(matches!(result, Err(DlmanError::Cancelled)));
        // The folder cannot be created, because a file has its name.
        download.destination = root.path().join("file");
        std::fs::write(&download.destination, b"").unwrap();
        assert!(publish(&core, &mut download, &source, &stage, &CancellationToken::new()).await.is_err());
        assert!(source.is_file());
        assert_eq!(core.get_download(download.id).await.unwrap().status, DownloadStatus::Downloading);
    }

    #[tokio::test]
    async fn a_rename_never_replaces_a_file_and_accepts_long_paths() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        std::fs::write(&source, b"new").unwrap();
        let folder = root.path().join("d".repeat(120)).join("e".repeat(120));
        std::fs::create_dir_all(&folder).unwrap();
        let destination = folder.join("Clip.mp4");
        assert!(destination.as_os_str().len() > 260);
        publish_noclobber(&source, &destination).unwrap();
        std::fs::write(&source, b"newer").unwrap();
        let error = publish_noclobber(&source, &destination).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&destination).unwrap(), b"new");
    }

    #[tokio::test]
    async fn a_copy_to_another_disk_can_be_cancelled() {
        let root = tempfile::tempdir().unwrap();
        let (source, temp) = (root.path().join("source"), root.path().join("copy"));
        std::fs::write(&source, vec![3; 3 << 20]).unwrap();
        copy(&source, &temp, &CancellationToken::new()).await.unwrap();
        assert!(std::fs::read(&temp).unwrap() == std::fs::read(&source).unwrap());
        std::fs::remove_file(&temp).unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(matches!(copy(&source, &temp, &cancel).await, Err(DlmanError::Cancelled)));
    }
}

async fn progress(
    source: impl tokio::io::AsyncRead + Unpin,
    core: &DlmanCore,
    download: &Download,
    parts: &[plan::Component],
    limit: &AppliedLimit,
) -> Result<(), Failure> {
    // Bound each line, not total output: a long download must not exhaust a lifetime quota.
    let mut source = BufReader::new(source);
    let mut line = Vec::new();
    let mut components = std::collections::HashMap::<String, (u64, Option<u64>)>::new();
    let mut finished = std::collections::HashSet::new();
    let job = download
        .youtube
        .clone()
        .and_then(|value| serde_json::from_value::<YoutubeJob>(value).ok());
    let web_job = download
        .web_media
        .clone()
        .and_then(|value| serde_json::from_value::<WebMediaJob>(value).ok());
    let stage = job
        .as_ref()
        .map(|job| job.stage_dir.clone())
        .or_else(|| web_job.as_ref().map(|job| job.stage_dir.clone()));
    let selection = job
        .as_ref()
        .map(|job| &job.selection)
        .or_else(|| web_job.as_ref().map(|job| &job.selection));
    let expected_components = selection
        .as_ref()
        .map_or(1, |selection| selection.format_id.split('+').count());
    let video_output = selection.as_ref().map_or(true, |selection| {
        selection.output_mode == YoutubeOutput::Video
    });
    loop {
        let buffer = source.fill_buf().await?;
        if buffer.is_empty() {
            return Ok(());
        }
        let end = buffer
            .iter()
            .position(|c| *c == b'\n')
            .map(|n| n + 1)
            .unwrap_or(buffer.len());
        if line.len() + end > 65536 {
            return Err(media_error("Media progress line exceeded its limit.").into());
        }
        line.extend_from_slice(&buffer[..end]);
        let complete = buffer[end - 1] == b'\n';
        source.consume(end);
        if !complete {
            continue;
        }
        if let Some(record) = line.strip_prefix(b"DLMAN_PROGRESS:") {
            if let Ok(value) = serde_json::from_slice::<Value>(record) {
                let key = value["filename"].as_str().unwrap_or("current").to_owned();
                let part = parts.iter().find(|part| {
                    Path::new(&key).file_name().is_some_and(|name| name == part.file.as_str())
                });
                let done = value["status"] == "finished";
                let exact = part.and_then(|part| part.size);
                let ahead = part.filter(|_| !done).map(|part| part.ahead).unwrap_or_default();
                let fragment = value["fragment_index"].as_u64();
                let count = value["fragment_count"].as_u64();
                // Parallel fragments make the first estimates many times too large.
                let settled = fragment.is_none_or(|index| {
                    index >= ahead.until && (index >= 16 || count.is_some_and(|all| index * 2 >= all))
                });
                // yt-dlp divides what it received by all fragments, also those it had.
                let unreported = ahead.bytes as f64 * count.unwrap_or(0) as f64 / (fragment.unwrap_or(0) + 1) as f64;
                let reported_total = exact
                    .or_else(|| super::metadata::positive_bytes(&value["total_bytes"]))
                    .or_else(|| {
                        super::metadata::positive_bytes(&value["total_bytes_estimate"])
                            .filter(|_| settled)
                            .map(|estimate| estimate.saturating_add(unreported as u64))
                    });
                let received = value["downloaded_bytes"]
                    .as_u64()
                    .map(|bytes| bytes.saturating_add(ahead.bytes))
                    .or_else(|| done.then_some(reported_total).flatten())
                    .unwrap_or(0);
                if let Some((part, size)) = part.zip(exact) {
                    let ranged = matches!(part.mode, plan::Mode::Ranges(_));
                    // Repeated requests can be counted twice until the file is complete.
                    let wrong = if done { received != size } else { received / 2 > size };
                    if ranged && wrong && value["downloaded_bytes"].is_u64() {
                        return Err(Failure {
                            error: media_error("The server returned other parts of the video than requested."),
                            retry: true,
                            refused: false,
                        });
                    }
                }
                if done {
                    if let Some((stage, part)) = stage.clone().zip(part) {
                        // The merged file needs their space.
                        let file = part.file.clone();
                        let removed = tokio::task::spawn_blocking(move || plan::remove_fragments(&stage, &file)).await;
                        if let Ok(Err(error)) = removed {
                            tracing::debug!(%error, "Could not remove the fragments of a finished file");
                        }
                    }
                    finished.insert(key.clone());
                    if finished.len() >= expected_components {
                        // Only local work is left, which a new limit must not restart.
                        limit.clear();
                    }
                }
                let previous = components.entry(key).or_default();
                previous.0 = previous.0.max(received);
                previous.1 = reported_total.or(previous.1);
                let total_received = components
                    .values()
                    .map(|(downloaded, _)| *downloaded)
                    .fold(0u64, u64::saturating_add)
                    .max(download.downloaded);
                // The selected size includes both streams, but conversion/publish remain outstanding.
                // A component total is not the full video size until every selected stream is known.
                let runtime_total = if video_output && components.len() == expected_components {
                    components
                        .values()
                        .try_fold(0u64, |sum, (_, total)| sum.checked_add((*total)?))
                        .filter(|total| *total > 0 && *total <= i64::MAX as u64)
                } else {
                    None
                };
                let total = runtime_total.or(download.size.filter(|size| *size > 0));
                let total_received = total
                    .map(|size| total_received.min(size.saturating_sub(1)))
                    .unwrap_or(total_received);
                core.download_manager
                    .db()
                    .update_media_progress(download.id, total_received, total)
                    .await?;
                core.emit(CoreEvent::DownloadProgress {
                    id: download.id,
                    downloaded: total_received,
                    total,
                    speed: value["speed"]
                        .as_f64()
                        .filter(|v| v.is_finite() && *v > 0.0)
                        .unwrap_or(0.0) as u64,
                    eta: total
                        .zip(value["speed"].as_f64().filter(|speed| *speed >= 1.0))
                        .map(|(total, speed)| (total.saturating_sub(total_received) as f64 / speed) as u64)
                        .or_else(|| value["eta"].as_u64()),
                });
            }
        }
        line.clear();
    }
}

async fn verify_file(path: &Path) -> Result<(), DlmanError> {
    let info = tokio::fs::symlink_metadata(path).await?;
    if !info.is_file() || info.file_type().is_symlink() || info.len() == 0 {
        return Err(media_error("Completed media is missing, empty or unsafe."));
    }
    Ok(())
}

pub(super) fn verify_streams(value: &Value, mode: YoutubeOutput) -> Result<(), DlmanError> {
    let streams = value["streams"]
        .as_array()
        .filter(|s| s.len() <= 128)
        .ok_or_else(|| media_error("Cannot verify output streams."))?;
    let video = streams.iter().any(|s| s["codec_type"] == "video");
    let audio = streams.iter().any(|s| s["codec_type"] == "audio");
    let valid = match mode {
        YoutubeOutput::Video => video && audio,
        YoutubeOutput::Mp3 => {
            !video
                && audio
                && streams
                    .iter()
                    .filter(|s| s["codec_type"] == "audio")
                    .all(|s| s["codec_name"] == "mp3")
        }
    };
    if valid {
        Ok(())
    } else {
        Err(media_error(
            "Completed media does not contain the selected audio/video streams.",
        ))
    }
}

/// Move the finished file to its folder and complete the row. The stage is removed
/// only after both are durable.
async fn publish(
    core: &DlmanCore,
    download: &mut Download,
    source: &Path,
    stage: &Path,
    cancel: &CancellationToken,
) -> Result<(), DlmanError> {
    let failed = |error: std::io::Error| {
        media_error(&format!("Cannot save the finished video in its folder: {error}. Partial files were retained."))
    };
    tokio::fs::create_dir_all(&download.destination).await.map_err(failed)?;
    // The media tools do not flush what they write.
    let finished = tokio::fs::OpenOptions::new().write(true).open(source).await?;
    finished.sync_all().await?;
    let bytes = finished.metadata().await?.len();
    drop(finished);
    let temp = download
        .destination
        .join(format!(".dlman-{}.publishing", download.id));
    // A prior interrupted copy is owned by the same UUID. Reject links before removing it.
    if let Ok(info) = tokio::fs::symlink_metadata(&temp).await {
        if !info.is_file() || info.file_type().is_symlink() {
            return Err(media_error("Unsafe publication file."));
        }
        tokio::fs::remove_file(&temp).await?;
    }
    let result = async {
        let mut from = source;
        let mut taken = 0;
        let final_path = loop {
            if cancel.is_cancelled() {
                return Err(DlmanError::Cancelled);
            }
            // Another program can have taken the name while the video downloaded.
            let filename = core
                .unique_filename(&download.destination, &download.filename, Some(download.id))
                .await;
            let final_path = download.destination.join(&filename);
            // The native rename operation fails if the destination already exists.
            // This also works on destination filesystems that do not support hard links.
            match publish_noclobber(from, &final_path) {
                Ok(()) => {
                    download.filename = filename;
                    break final_path;
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && taken < 100 => {
                    taken += 1;
                }
                // The stage can be on another disk.
                Err(_) if from == source => {
                    copy(source, &temp, cancel).await.map_err(|error| match error {
                        DlmanError::Io(error) => failed(error),
                        error => error,
                    })?;
                    from = &temp;
                }
                Err(error) => return Err(failed(error)),
            }
        };
        // Copying a large file takes long enough for the row to change, but the
        // file is where this row said.
        let row = core.get_download(download.id).await;
        if let Ok(row) = row {
            *download = Download {
                filename: std::mem::take(&mut download.filename),
                destination: std::mem::take(&mut download.destination),
                ..row
            };
        }
        download.downloaded = bytes;
        download.size = Some(bytes);
        download.status = DownloadStatus::Completed;
        download.error = None;
        download.completed_at = Some(chrono::Utc::now());
        if let Err(error) = core.download_manager.db().upsert_download(download).await {
            // Without its row the file would be downloaded and saved a second time.
            let _ = publish_noclobber(&final_path, source);
            return Err(error);
        }
        core.emit(CoreEvent::DownloadUpdated {
            download: download.clone(),
        });
        core.emit(CoreEvent::DownloadStatusChanged {
            id: download.id,
            status: DownloadStatus::Completed,
            error: None,
        });
        Ok(())
    }
    .await;
    let _ = tokio::fs::remove_file(temp).await;
    if result.is_ok() {
        // Completed data is now durable. Remove only this UUID's owned stage.
        let _ = tokio::fs::remove_dir_all(stage).await;
        if let Some(folder) = stage.parent() {
            crate::engine::scratch::remove_if_unused(folder);
        }
    }
    result
}

async fn copy(source: &Path, temp: &Path, cancel: &CancellationToken) -> Result<(), DlmanError> {
    let mut input = tokio::fs::File::open(source).await?;
    let mut output = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temp)
        .await?;
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        if cancel.is_cancelled() {
            return Err(DlmanError::Cancelled);
        }
        let n = input.read(&mut buffer).await?;
        if n == 0 {
            break;
        }
        output.write_all(&buffer[..n]).await?;
    }
    output.sync_all().await?;
    Ok(())
}

/// Windows accepts paths of 260 characters and more only in the verbatim form,
/// which must be absolute and normalized.
#[cfg(windows)]
fn verbatim(path: &Path) -> std::path::PathBuf {
    path.parent()
        .and_then(|parent| std::fs::canonicalize(parent).ok())
        .zip(path.file_name())
        .map_or_else(|| path.to_path_buf(), |(parent, name)| parent.join(name))
}

/// Atomically rename on one filesystem without replacing a file.
fn publish_noclobber(source: &Path, destination: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let source: Vec<u16> = verbatim(source).as_os_str().encode_wide().chain(Some(0)).collect();
        let destination: Vec<u16> = verbatim(destination)
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        let moved = unsafe {
            windows_sys::Win32::Storage::FileSystem::MoveFileExW(
                source.as_ptr(),
                destination.as_ptr(),
                windows_sys::Win32::Storage::FileSystem::MOVEFILE_WRITE_THROUGH,
            )
        };
        if moved == 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::unix::ffi::OsStrExt;
        let from = std::ffi::CString::new(source.as_os_str().as_bytes())?;
        let to = std::ffi::CString::new(destination.as_os_str().as_bytes())?;
        #[cfg(target_os = "linux")]
        let result = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        #[cfg(target_os = "macos")]
        let result = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
        if result != 0 {
            let error = std::io::Error::last_os_error();
            // Some filesystems, such as network shares, do not support the flag.
            if !matches!(error.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS | libc::ENOTSUP)) {
                return Err(error);
            }
            reserve_and_rename(source, destination)?;
        }
    }
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
    reserve_and_rename(source, destination)?;
    Ok(())
}

/// Creating the name fails if a file has it, so the rename can replace only the
/// empty file created here.
#[cfg(unix)]
fn reserve_and_rename(source: &Path, destination: &Path) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)?;
    let renamed = std::fs::rename(source, destination);
    if renamed.is_err() {
        let _ = std::fs::remove_file(destination);
    }
    renamed
}
