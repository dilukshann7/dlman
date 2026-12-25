//! What yt-dlp is asked to fetch, and what an earlier attempt left it to continue.
use super::metadata;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs,
    io::{self, Read, Seek},
    path::Path,
};

/// YouTube slows down requests for longer ranges.
const YOUTUBE_CHUNK: u64 = 10 * 1024 * 1024;
const WEB_CHUNK: u64 = 4 * 1024 * 1024;
/// More ranges than this only make the list of them longer.
const MAX_CHUNKS: u64 = 2048;
/// Smallest useful share of a speed limit for one connection.
const MIN_SHARE: u64 = 256 * 1024;
const RECORD: &str = ".dlman-stage.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Mode {
    /// One file in one request.
    Plain,
    /// One file in parallel requests of this many bytes.
    Ranges(u64),
    /// The parts that a manifest lists.
    Fragments,
}

/// One format of the selection, and the file yt-dlp writes it to.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Component {
    pub id: String,
    pub file: String,
    pub mode: Mode,
    /// Exact size in bytes, if known.
    pub size: Option<u64>,
    /// Received fragments that are not in the partial file yet, which yt-dlp does
    /// not report as received when it continues.
    #[serde(skip)]
    pub ahead: Ahead,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Ahead {
    pub bytes: u64,
    /// How many fragments yt-dlp has gone through once it has added them.
    pub until: u64,
}

/// Describes the files in a stage. A stage without a record was written by a
/// version that skipped fragments it could not get.
#[derive(Default, Serialize, Deserialize)]
struct Record {
    components: Vec<Component>,
    /// Length of the finished and verified output.
    ready: Option<u64>,
}

pub(super) fn components(formats: &[Value], exact_sizes: bool) -> Vec<Component> {
    formats
        .iter()
        .map(|format| {
            let id = format["format_id"].as_str().unwrap_or("").to_owned();
            let extension = format["ext"].as_str().unwrap_or("unknown_video");
            let single = metadata::single_file(format);
            Component {
                file: if formats.len() == 1 {
                    format!("media.{extension}")
                } else {
                    format!("media.f{id}.{extension}")
                },
                mode: if single { Mode::Plain } else { Mode::Fragments },
                size: metadata::positive_bytes(&format["filesize"])
                    .filter(|_| single && exact_sizes),
                ahead: Ahead::default(),
                id,
            }
        })
        .collect()
}

/// Have yt-dlp fetch one file in ranges, which it does in parallel and continues
/// like the fragments of a playlist.
pub(super) fn split(format: &mut Value, component: &mut Component, youtube: bool) -> bool {
    let (Some(url), Some(size), Mode::Plain) =
        (format["url"].as_str(), component.size, component.mode)
    else {
        return false;
    };
    let chunk = if youtube {
        YOUTUBE_CHUNK
    } else {
        WEB_CHUNK.max(size.div_ceil(MAX_CHUNKS).next_multiple_of(1024 * 1024))
    };
    if size <= 2 * chunk || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let mut playlist = String::from("#EXTM3U\n#EXT-X-VERSION:4\n#EXT-X-TARGETDURATION:1\n");
    let mut offset = 0;
    while offset < size {
        let length = chunk.min(size - offset);
        playlist.push_str(&format!(
            "#EXTINF:1,\n#EXT-X-BYTERANGE:{length}@{offset}\n{url}\n"
        ));
        offset += length;
    }
    playlist.push_str("#EXT-X-ENDLIST\n");
    format["protocol"] = json!("m3u8_native");
    format["hls_media_playlist_data"] = json!(playlist);
    component.mode = Mode::Ranges(chunk);
    true
}

/// The extraction reduced to the selected formats. Without a webpage address
/// yt-dlp cannot repeat the extraction on its own when a transfer fails.
pub(super) fn info(value: &Value, formats: Vec<Value>) -> Value {
    let mut info = json!({ "formats": formats });
    for key in ["id", "title", "extractor", "extractor_key", "duration", "live_status"] {
        if !value[key].is_null() {
            info[key] = value[key].clone();
        }
    }
    info
}

/// How many connections to use, and the limit for each of them: yt-dlp applies
/// the limit to every connection separately.
pub(super) fn share(components: &[Component], connections: u64, limit: u64) -> (u64, u64) {
    if limit == 0 {
        return (connections, 0);
    }
    if components.iter().any(|part| part.mode == Mode::Plain) {
        return (1, limit);
    }
    let connections = affordable(connections, limit);
    (connections, limit / connections)
}

pub(super) fn affordable(connections: u64, limit: u64) -> u64 {
    if limit == 0 {
        connections
    } else {
        (limit / MIN_SHARE).clamp(1, connections.max(1))
    }
}

fn read(stage: &Path) -> Option<Record> {
    serde_json::from_slice(&fs::read(stage.join(RECORD)).ok()?).ok()
}

fn write(stage: &Path, record: &Record) -> io::Result<()> {
    fs::write(stage.join(RECORD), serde_json::to_vec(record)?)
}

/// Whether the output was finished and verified by an earlier attempt.
pub(super) fn is_ready(stage: &Path, output: &Path) -> bool {
    let length = fs::symlink_metadata(output)
        .ok()
        .filter(|info| info.is_file())
        .map(|info| info.len());
    length.is_some() && read(stage).is_some_and(|record| record.ready == length)
}

pub(super) fn mark_ready(stage: &Path, output: &Path) -> io::Result<()> {
    let mut record = read(stage).unwrap_or_default();
    record.ready = Some(fs::metadata(output)?.len());
    write(stage, &record)
}

/// Remove everything in the stage.
pub(super) fn clear(stage: &Path) -> io::Result<()> {
    remove(stage, |_| true).map(|_| ())
}

fn remove(stage: &Path, unwanted: impl Fn(&str) -> bool) -> io::Result<bool> {
    let mut removed = false;
    for entry in fs::read_dir(stage)? {
        let entry = entry?;
        if entry.file_name().to_str().is_none_or(&unwanted) && !entry.file_type()?.is_dir() {
            fs::remove_file(entry.path())?;
            removed = true;
        }
    }
    Ok(removed)
}

fn is_fragment(name: &str, file: &str) -> bool {
    name.strip_prefix(file)
        .is_some_and(|rest| rest.starts_with(".part-Frag"))
}

/// The fragments of a finished file are only needed to continue an unfinished one.
pub(super) fn remove_fragments(stage: &Path, file: &str) -> io::Result<()> {
    remove(stage, |name| is_fragment(name, file)).map(|_| ())
}

/// How many fragments a partial file holds, and their length. yt-dlp's own record
/// of this is wrong when it is stopped at a bad moment: with parallel connections
/// it can name a much later fragment, and those between would be left out, or an
/// earlier one, which would be added twice. The fragments are kept until the file
/// is finished, so the file itself can answer. `None` if it does not consist of
/// them as they were received, for example because they are encrypted.
fn assembled(stage: &Path, file: &str, received: u64) -> io::Result<Option<(u64, u64)>> {
    let mut part = fs::File::open(stage.join(format!("{file}.part")))?;
    let (mut index, mut offset) = (0, 0);
    while let Ok(mut fragment) = fs::File::open(stage.join(format!("{file}.part-Frag{}", index + 1))) {
        let length = fragment.metadata()?.len();
        if length == 0 || offset + length > received {
            break;
        }
        let (mut expected, mut actual) = ([0; 64], [0; 64]);
        let compared = length.min(64) as usize;
        fragment.read_exact(&mut expected[..compared])?;
        part.seek(io::SeekFrom::Start(offset))?;
        part.read_exact(&mut actual[..compared])?;
        if expected != actual {
            return Ok(None);
        }
        offset += length;
        index += 1;
    }
    Ok(Some((index, offset)).filter(|_| index > 0))
}

/// Have yt-dlp continue after this many fragments.
fn write_position(state: &Path, index: u64, count: Option<u64>) -> io::Result<()> {
    let mut position = json!({ "current_fragment": { "index": index }, "extra_state": {} });
    if let Some(count) = count {
        position["fragment_count"] = json!(count);
    }
    fs::write(state, json!({ "downloader": position }).to_string())
}

/// The fragments after the position in a reconciled stage.
pub(super) fn ahead(stage: &Path, component: &Component) -> Ahead {
    let position = fs::read(stage.join(format!("{}.ytdl", component.file)))
        .ok()
        .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
        .and_then(|state| state["downloader"]["current_fragment"]["index"].as_u64())
        .unwrap_or(0);
    let prefix = format!("{}.part-Frag", component.file);
    let mut found = Ahead { bytes: 0, until: position };
    for entry in fs::read_dir(stage).into_iter().flatten().flatten() {
        // The name of an unfinished fragment has another extension.
        let index = entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_prefix(&prefix)?.parse::<u64>().ok());
        if index.is_some_and(|index| index > position) {
            found.bytes += entry.metadata().map(|info| info.len()).unwrap_or(0);
            found.until += 1;
        }
    }
    found
}

/// Leave only files that yt-dlp can continue correctly for these components. It
/// trusts whatever it finds: it appends to any partial file, and takes any
/// finished one. Returns whether received data was dropped.
pub(super) fn reconcile(
    stage: &Path,
    container: &str,
    components: &[Component],
    selection_changed: bool,
) -> io::Result<bool> {
    let record = read(stage);
    let output = format!("media.{container}");
    let mut intact = true;
    let mut dropped = false;
    for component in components {
        let prior = record
            .as_ref()
            .map(|record| record.components.iter().find(|part| part.id == component.id));
        let fragments = component.mode == Mode::Fragments;
        let mut usable = match prior {
            None => !selection_changed && !fragments,
            Some(None) => false,
            Some(Some(part)) => {
                part.file == component.file
                    && (part.mode == Mode::Fragments) == fragments
                    && (part.size.is_none() || component.size.is_none() || part.size == component.size)
            }
        };
        let part = stage.join(format!("{}.part", component.file));
        let state = stage.join(format!("{}.ytdl", component.file));
        let received = fs::metadata(&part).map(|info| info.len()).unwrap_or(0);
        usable &= component.size.is_none_or(|size| received <= size);
        if !usable {
            intact = false;
            dropped |= remove(stage, |name| {
                name.strip_prefix(&component.file)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
            })?;
            continue;
        }
        if fragments {
            if received == 0 {
                continue;
            }
            if let Some((index, length)) = assembled(stage, &component.file, received)? {
                fs::OpenOptions::new().write(true).open(&part)?.set_len(length)?;
                write_position(&state, index, None)?;
            } else {
                // yt-dlp puts the file together again from the fragments.
                remove(stage, |name| {
                    name == format!("{}.part", component.file) || name == format!("{}.ytdl", component.file)
                })?;
                dropped |= ahead(stage, component).bytes == 0;
            }
            continue;
        }
        let same_grid = prior
            .flatten()
            .is_some_and(|part| part.mode == component.mode);
        if !same_grid {
            remove(stage, |name| is_fragment(name, &component.file))?;
        }
        match component.mode {
            Mode::Ranges(chunk) if received > 0 => {
                // The partial file is contiguous however it was fetched, but its
                // end can be a range that was only partly appended.
                let size = component.size.unwrap_or(0);
                let whole = received == size;
                let index = if whole { size.div_ceil(chunk) } else { received / chunk };
                let file = fs::OpenOptions::new().write(true).open(&part)?;
                file.set_len(if whole { size } else { index * chunk })?;
                write_position(&state, index, Some(size.div_ceil(chunk)))?;
            }
            _ => match fs::remove_file(&state) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            },
        }
    }
    // A conversion writes straight to the final name and deletes its source when
    // it is done. A source next to the output means that it was interrupted.
    let converted = |name: &str| {
        let mut parts = name.strip_prefix("media.").unwrap_or("").split('.');
        name != output
            && parts.next().is_some_and(|extension| !extension.is_empty())
            && parts.next().is_none()
    };
    let interrupted = fs::read_dir(stage)?
        .filter_map(Result::ok)
        .any(|entry| entry.file_name().to_str().is_some_and(converted));
    if !intact || interrupted {
        remove(stage, |name| name == output)?;
    }
    remove(stage, |name| {
        name != output
            && !components.iter().any(|component| {
                name.strip_prefix(&component.file)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
            })
    })?;
    write(stage, &Record { components: components.to_vec(), ready: None })?;
    Ok(dropped)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn component(file: &str, mode: Mode, size: Option<u64>) -> Component {
        Component { id: "1".into(), file: file.into(), mode, size, ahead: Ahead::default() }
    }

    fn stage(files: &[(&str, &[u8])]) -> tempfile::TempDir {
        let stage = tempfile::tempdir().unwrap();
        for (name, content) in files {
            fs::write(stage.path().join(name), content).unwrap();
        }
        stage
    }

    fn names(stage: &tempfile::TempDir) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(stage.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name != RECORD)
            .collect();
        names.sort();
        names
    }

    const STATE: &[u8] = br#"{"downloader":{"current_fragment":{"index":2},"fragment_count":9}}"#;

    #[test]
    fn a_file_is_split_into_ranges_that_cover_it_exactly_once() {
        for (size, youtube, chunk) in [
            (25 * 1024 * 1024 + 7, true, YOUTUBE_CHUNK),
            (25 * 1024 * 1024 + 7, false, WEB_CHUNK),
            (100 << 30, false, 50 << 20),
        ] {
            let mut format = json!({ "format_id": "1", "ext": "mp4", "protocol": "https",
                "url": "https://cdn.example.com/video.mp4?token=1", "filesize": size });
            let mut parts = components(std::slice::from_ref(&format), true);
            assert_eq!((parts[0].mode, parts[0].size), (Mode::Plain, Some(size)));
            assert!(split(&mut format, &mut parts[0], youtube));
            assert_eq!(parts[0].mode, Mode::Ranges(chunk));
            let mut next = 0;
            for range in format["hls_media_playlist_data"]
                .as_str()
                .unwrap()
                .lines()
                .filter_map(|line| line.strip_prefix("#EXT-X-BYTERANGE:"))
            {
                let (length, offset) = range.split_once('@').unwrap();
                assert_eq!(offset.parse::<u64>().unwrap(), next);
                next += length.parse::<u64>().unwrap();
            }
            assert_eq!(next, size);
        }
    }

    #[test]
    fn small_unsized_and_fragmented_formats_are_not_split() {
        let url = "https://cdn.example.com/video.mp4";
        for format in [
            json!({ "format_id": "1", "ext": "mp4", "url": url, "filesize": 8 << 20 }),
            json!({ "format_id": "1", "ext": "mp4", "url": url }),
            json!({ "format_id": "1", "ext": "mp4", "url": url, "filesize": 1u64 << 30,
                "protocol": "http_dash_segments" }),
        ] {
            let mut changed = format.clone();
            let mut parts = components(std::slice::from_ref(&format), true);
            assert!(!split(&mut changed, &mut parts[0], false));
            assert_eq!(changed, format);
        }
    }

    #[test]
    fn a_speed_limit_is_divided_between_the_connections_that_share_it() {
        let hls = [component("media.mp4", Mode::Fragments, None)];
        assert_eq!(share(&hls, 8, 0), (8, 0));
        assert_eq!(share(&hls, 8, 8 << 20), (8, 1 << 20));
        assert_eq!(share(&hls, 8, 1 << 20), (4, 256 << 10));
        assert_eq!(share(&hls, 8, 1000), (1, 1000));
        let mixed = [hls[0].clone(), component("media.m4a", Mode::Plain, None)];
        assert_eq!(share(&mixed, 8, 8 << 20), (1, 8 << 20));
    }

    #[test]
    fn a_partial_file_continues_in_ranges_at_the_last_whole_one() {
        // Left by one plain request, or by a range that was only partly appended.
        let stage = stage(&[("media.mp4.part", &[7; 25]), ("media.mp4.part-Frag9", b"other grid")]);
        let ranges = [component("media.mp4", Mode::Ranges(10), Some(95))];
        assert!(!reconcile(stage.path(), "mp4", &ranges, false).unwrap());
        assert_eq!(names(&stage), ["media.mp4.part", "media.mp4.ytdl"]);
        assert_eq!(fs::metadata(stage.path().join("media.mp4.part")).unwrap().len(), 20);
        let state: Value =
            serde_json::from_slice(&fs::read(stage.path().join("media.mp4.ytdl")).unwrap()).unwrap();
        assert_eq!(state["downloader"]["current_fragment"]["index"], 2);
        assert_eq!(state["downloader"]["fragment_count"], 10);

        // Finished ranges ahead of the partial file stay valid for the same grid only.
        fs::write(stage.path().join("media.mp4.part-Frag5"), b"0123456789").unwrap();
        reconcile(stage.path(), "mp4", &ranges, false).unwrap();
        assert!(names(&stage).contains(&"media.mp4.part-Frag5".into()));

        // Back to one request, which must not see a fragment position.
        let plain = [component("media.mp4", Mode::Plain, Some(95))];
        assert!(!reconcile(stage.path(), "mp4", &plain, false).unwrap());
        assert_eq!(names(&stage), ["media.mp4.part"]);
        assert_eq!(fs::metadata(stage.path().join("media.mp4.part")).unwrap().len(), 20);
    }

    #[test]
    fn data_of_another_file_or_selection_is_not_continued() {
        let stage = stage(&[("media.mp4.part", &[7; 25])]);
        let size = |size| [component("media.mp4", Mode::Plain, Some(size))];
        reconcile(stage.path(), "mp4", &size(95), false).unwrap();
        assert!(reconcile(stage.path(), "mp4", &size(96), false).unwrap());
        assert!(names(&stage).is_empty());

        fs::write(stage.path().join("media.mp4.part"), b"data").unwrap();
        let mut other = component("media.mp4", Mode::Plain, None);
        other.id = "2".into();
        assert!(reconcile(stage.path(), "mp4", &[other], true).unwrap());
        assert!(names(&stage).is_empty());
    }

    /// A stage of the current version with these files.
    fn hls_stage(files: &[(&str, &[u8])]) -> (tempfile::TempDir, [Component; 1]) {
        let hls = [component("media.mp4", Mode::Fragments, None)];
        let stage = stage(files);
        write(stage.path(), &Record { components: hls.to_vec(), ready: None }).unwrap();
        (stage, hls)
    }

    #[test]
    fn fragments_of_an_earlier_version_or_of_ffmpeg_are_not_continued() {
        // No record: an earlier version, which left out fragments that failed.
        let hls = [component("media.mp4", Mode::Fragments, None)];
        let old = stage(&[("media.mp4.part", b"data"), ("media.mp4.ytdl", STATE), ("media.mp4", b"gaps")]);
        assert!(reconcile(old.path(), "mp4", &hls, false).unwrap());
        assert!(names(&old).is_empty());

        // Written by ffmpeg, which cannot continue it.
        let (stage, hls) = hls_stage(&[("media.mp4.part", b"data")]);
        assert!(reconcile(stage.path(), "mp4", &hls, false).unwrap());
        assert!(names(&stage).is_empty());
    }

    #[test]
    fn a_stream_continues_after_the_fragments_that_its_partial_file_holds() {
        // The recorded position is too low, too high, or lost; the last fragment can
        // have been added only in part.
        for state in [
            br#"{"downloader":{"current_fragment":{"index":1}}}"#.as_slice(),
            br#"{"downloader":{"current_fragment":{"index":4}}}"#,
            b"",
        ] {
            for (content, index) in [(b"aaaabbbbbbcccc".as_slice(), 3), (b"aaaabbbbbbcc", 2)] {
                let (stage, hls) = hls_stage(&[
                    ("media.mp4.part", content), ("media.mp4.ytdl", state),
                    ("media.mp4.part-Frag1", b"aaaa"), ("media.mp4.part-Frag2", b"bbbbbb"), ("media.mp4.part-Frag3", b"cccc"),
                    ("media.mp4.part-Frag5", b"eeeee"), ("media.mp4.part-Frag6.part", b"f"),
                ]);
                assert!(!reconcile(stage.path(), "mp4", &hls, false).unwrap());
                let part = fs::read(stage.path().join("media.mp4.part")).unwrap();
                assert_eq!(part, if index == 3 { b"aaaabbbbbbcccc".as_slice() } else { b"aaaabbbbbb" });
                let state: Value =
                    serde_json::from_slice(&fs::read(stage.path().join("media.mp4.ytdl")).unwrap()).unwrap();
                assert_eq!(state["downloader"]["current_fragment"]["index"], index);
                assert!(names(&stage).contains(&"media.mp4.part-Frag5".into()));
                let waiting = if index == 3 { Ahead { bytes: 5, until: 4 } } else { Ahead { bytes: 9, until: 4 } };
                assert_eq!(ahead(stage.path(), &hls[0]), waiting);
            }
        }
    }

    #[test]
    fn an_encrypted_stream_is_put_together_again_from_its_fragments() {
        // The partial file holds the decrypted fragments.
        let (stage, hls) = hls_stage(&[
            ("media.mp4.part", b"clear"), ("media.mp4.ytdl", STATE),
            ("media.mp4.part-Frag1", b"XXXXXX"), ("media.mp4.part-Frag2", b"YYYYYY"),
        ]);
        fs::write(stage.path().join("media.mp4.part"), b"clear and more").unwrap();
        assert!(!reconcile(stage.path(), "mp4", &hls, false).unwrap());
        assert_eq!(names(&stage), ["media.mp4.part-Frag1", "media.mp4.part-Frag2"]);
        assert_eq!(ahead(stage.path(), &hls[0]), Ahead { bytes: 12, until: 2 });

        remove_fragments(stage.path(), "media.mp4").unwrap();
        assert!(names(&stage).is_empty());
    }

    #[test]
    fn an_interrupted_conversion_is_repeated() {
        let audio = [component("media.webm", Mode::Plain, None)];
        let stage = stage(&[("media.webm", b"source"), ("media.mp3", b"half of it")]);
        assert!(!reconcile(stage.path(), "mp3", &audio, false).unwrap());
        assert_eq!(names(&stage), ["media.webm"]);

        // The source is deleted only after a complete conversion.
        fs::remove_file(stage.path().join("media.webm")).unwrap();
        fs::write(stage.path().join("media.mp3"), b"all of it").unwrap();
        reconcile(stage.path(), "mp3", &audio, false).unwrap();
        assert_eq!(names(&stage), ["media.mp3"]);
    }

    #[test]
    fn a_verified_output_is_recognized_until_the_stage_changes() {
        let stage = stage(&[("media.mp4", b"complete")]);
        let output = stage.path().join("media.mp4");
        assert!(!is_ready(stage.path(), &output));
        mark_ready(stage.path(), &output).unwrap();
        assert!(is_ready(stage.path(), &output));
        fs::write(&output, b"changed!!").unwrap();
        assert!(!is_ready(stage.path(), &output));
    }
}
