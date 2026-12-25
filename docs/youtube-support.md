# YouTube downloads

DLMan supports individual public YouTube videos and Shorts through the existing
browser video button, context menu, and desktop Add Download dialog. Select a
video quality or **Audio only · MP3**, choose the normal destination and queue,
then download now or choose Start Later. A watch link with playlist parameters
downloads only the current video. Playlist-only links, live streams, DRM, and
videos requiring an account are unsupported. Anonymous extraction is the default.

YouTube can also block a public video request with a bot verification challenge.
DLMan reports that challenge separately from an unavailable or restricted video.
Use **Verify in browser** beside Retry in the desktop Add Download dialog:

1. Install or enable the matching DLMan extension in the browser that opens.
2. Complete any YouTube bot check or sign-in in the opened video tab. Keep that
   tab open and on the same video.
3. Click **Share session** in the separate DLMan extension approval window.
4. Return to DLMan. The quality list reloads automatically; select a quality
   and download normally.

Only cookies applicable to that YouTube video URL are shared, after approval.
The desktop uses them for the same video for up to 30 minutes, until the app
closes, or until they expire. They are held in memory and passed to the bundled
tool through a temporary cookie file, restricted to the file owner (and SYSTEM
on Windows) and deleted after the child process stops. Cookies are never stored
in download history, exports, extension storage, command-line arguments, or logs.
The one-use verification request expires after 10 minutes. Cancel closes the
request; changing the video or closing the desktop dialog cancels a pending
request too. Private browsing is unsupported; Firefox container cookies are
read from the initiating tab's cookie store.

If sign-in navigation removes the verification fragment from the video URL,
return to DLMan and start **Verify in browser** again with the now-verified
browser session. If a queued or paused job loses its session, verify the same
video again in Add Download and use Retry on the existing job. Existing anonymous
jobs can also use a newly shared session when retried.

Use the same network/proxy as the browser. Sharing cookies does not guarantee
extraction: YouTube may impose additional restrictions or require proof-of-origin
tokens. See the [yt-dlp YouTube documentation](https://github.com/yt-dlp/yt-dlp/wiki/Extractors#youtube).
Account-only media, DRM, and live streams remain outside this feature's scope.

Video choices include audio and are merged without video transcoding. MP4 is
preferred; WebM/MKV qualities remain available. MP3 converts the best available
audio using FFmpeg VBR quality 0. MP3 file size is unknown until conversion ends.
Download All includes video qualities, not the separate MP3 conversion choice.

YouTube jobs share DLMan's download list, queues, destination and category
controls, speed limits, pause/resume, Retry, and cancel. Pause stops the process
tree and retains partial data. Resume re-extracts fresh URLs for the same format.
If that format disappears, another format of the same quality and container is
used; if there is none, the job fails explicitly.
A download's own speed limit applies to its video. The limit of a queue and the
global limit apply to each running video separately, because the media tool
cannot share a budget with other downloads: several videos at once may exceed
them together.
Transfer, conversion, verification and publication all occupy the queue slot.
The completed file is published only after ffprobe verifies its streams.

Partial files use the configured temp-storage policy. Their chosen UUID-specific
directory is persisted in the job's `youtube.stage_dir` metadata, including in
data exports. Changing the destination requires pausing first; the retained
stage stays in place and the completed file is moved to the new destination, or
copied when that is on another disk. Removing an incomplete entry deletes its
stage.
Completed output files are deleted only when explicitly requested.

## Media tools: downloaded on first use

Installers do not carry yt-dlp, FFmpeg or Deno; together they were most of the
package size (about 145 MiB of a Windows installer, more on Linux). Video and
audio features ask for a one-time download instead, from Settings > Media tools
or from the prompt shown when a media link needs them.

What is downloaded, and how it is checked:

- The build script bakes this target's entry of `tools/media-tools.lock.json`
  into the executable: versioned URLs, exact archive sizes and SHA-256 digests.
  The webview can only ask for the install; it never supplies a URL.
- Downloads use the configured proxy. Each archive must match its pinned size
  (checked from `Content-Length` before the body is read) and digest before
  anything is extracted.
- Extraction writes only the named executables, at most 600 MiB each, into a
  staging directory inside `<app data>/media-tools/`, which is renamed into
  place once every tool is ready. If the connection fails, downloaded
  archives are kept there so that the next attempt continues them; after a cancel
  or any other failure nothing is left behind.
- Release builds also bake the digest of every extracted executable (recorded
  by `tools/fetch-media-tools.py` in CI), and every load verifies the installed
  files against them. Verification is cached per file by size and modification
  time, so media requests do not re-hash hundreds of megabytes each time.
- Installs are keyed by the lock digest. When a release changes only some pins
  (typically yt-dlp), the unchanged tools are copied from the previous install
  after re-verification and only the changed archives are downloaded; older
  installs are then removed.

A package that does bundle the tools under `media-tools/` in its resource
directory still works: bundled tools are preferred when they verify.

## Preparing release checksums

The release workflow runs, for each target:

```powershell
python tools/fetch-media-tools.py --platform windows-x64
```

Other supported values are `linux-x64`, `macos-x64`, and `macos-arm64`. The script
does not build or execute tools. It downloads only versioned archives recorded
in `tools/media-tools.lock.json`, checks their sizes and SHA-256, extracts the
executables, checks their architectures and writes a manifest of per-file
digests. The core build checks that manifest against the lock and target triple
(`DLMAN_MEDIA_TOOLS_REQUIRED=1` makes a mismatch fatal) and embeds the digests.
Source builds without a manifest verify downloaded tools against the receipt
written after the pinned archives verified.

Tool updates are a reviewed source change: update the versioned URLs, archive
sizes and hashes, refresh license notices, and package only when asked.

Pin FFmpeg for Windows and Linux to the last build of a month. Its publisher
removes daily builds after about two weeks, which breaks both the release build
and the installation in released versions; month-end builds stay for about two years.

## Verification boundary

Offline JavaScript and package fixtures can be run without building the app:

```powershell
node --test shared/tests/*.test.mjs
python -m unittest discover -s tools/tests -v
```

Rust tests cover provider metadata, selected output verification, process
containment, browser-session scope and expiry, cookie validation and cleanup,
and persistence. Running them compiles Rust and requires a separate
request under this workspace's instructions. Live YouTube extraction, actual
merging/conversion, installed browser handoff, and acceptance on each desktop
platform remain separate runtime checks.
