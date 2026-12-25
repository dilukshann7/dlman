# Changelog

## [1.17.0] - 2026-12-25

### Changed

- Servers that limit connections no longer slow down or break a download. When a host refuses extra connections (HTTP 403, 429, 503, an error page or a closed connection) while it serves others, DLMan keeps the accepted ones busy, remembers the limit for all downloads from that host and carefully tries more later. Such downloads used to fail, or to wait about half a minute for every retry.
- A connection that stalls or is far slower than the others is replaced, continuing after the bytes it already has. One bad connection used to hold up the end of a download for up to a minute, or make it fail.
- An open connection continues into the next part of the file when no other connection delivers it or the other one crawls. A server that allows or favours one connection serves the file in one stream, as it does for a browser.
- Long downloads check once whether the server delivers more over one connection than over several, as servers with hard disks may do, and then use the faster way.
- Parts are divided further only when a new connection pays off, which avoids needless requests at the start and the end of a download.
- Progress is saved without interrupting the transfer.
- With temporary storage on "auto", partial files are kept on the destination's own drive when that is another local SSD, which avoids copying the finished file between drives.
- Secure connections use TLS 1.3 on Windows where the server supports it, which saves a round trip per connection.
- Starting a download reuses the connection that was opened to read its details.
- Videos download over several connections, following the connections setting (up to 16 for websites and 8 for YouTube).
- Downloads and queues that were running when DLMan closed or crashed continue at the next start, within the concurrency limits. Paused downloads stay paused.
- Interrupted videos retry by themselves with the retry settings and keep what they received.
- The browser keeps its own copy of a download (paused in Chromium-based browsers) until DLMan has really started or queued it, and continues with it if the dialog is dismissed, the start fails or DLMan closes.
- The window stays responsive during fast downloads; progress is shown four times a second.
- Finished videos are moved instead of copied when they stay on the same disk.
- The default queue can no longer be deleted.

### Security

- Web pages can no longer use DLMan's local interface, and the download list it returns contains no full addresses, cookies or local paths.
- Exports leave out browser cookies and the proxy login. The CLI includes them with `--include-secrets`.
- Names sent by a server are cleaned before they are used, and cookies and logins are sent only to the site they belong to.

### Fixed

#### Downloads

- Parts of two versions of a file are no longer joined when the file changes on the server during the download.
- After a power failure, data that never reached the disk no longer counts as downloaded.
- Downloads whose parts were divided while running can get a new address, and keep the browser identity that belongs to the new cookies.
- Changing the folder or the temporary storage of a stopped download no longer loses its progress later.
- Files with a full path of 260 characters or more are saved on Windows.
- Links added without a name take the name the server sends when the download starts.
- A login can be used for one download without being saved.
- Links that redirect every request to a different mirror, and hosts whose servers label the same file differently, no longer fail because of that.
- A download leaves a mirror that stays unavailable, and keeps working connections when its link has expired.
- Redirects with unescaped names or with a cookie check are followed.
- If a redirect leads to a site that needs a login, DLMan asks for that site's login and uses it. It used to ask again and again.
- Files that a server labels as a web page although it sends them as attachments are downloaded.
- Servers with invalid answers to partial requests are asked for the whole file.
- An invalid waiting time sent by a server can no longer crash DLMan, and none delays a download by more than ten minutes.
- A second download from a host that limits connections waits for its turn instead of asking for a login.
- Pausing a download before the server has answered no longer cancels it, and a pause is never undone by a start that was still waiting.
- Cancelling or deleting a download that has just finished no longer leaves it in the wrong state.
- The end of a small file is no longer held up by one slow connection.
- On servers that limit connections, DLMan no longer closes the one connection that was accepted when the others are refused.
- A download whose server has vanished, or answers without sending data, fails after its retries instead of trying forever.
- The login prompt saves logins for sites without encryption so that they are found again.
- Full download addresses, which can contain access keys, are no longer written to the log.
- Bad connections are also replaced while a speed limit is set, and a changed limit applies at once.
- Links whose server refuses or wrongly answers a request for details (HEAD) show the right name and size.
- Pausing waits until the progress is saved, and never marks a download as paused that has just finished.
- Files that are stored compressed (such as `.gz`) are accepted when the server labels them as compressed content.
- Names with non-ASCII characters sent directly in the server's headers are read correctly.
- Moving a completed file never overwrites another one; it gets a free name instead.

#### Queues and schedules

- Batch import, "Resume selected" and queues respect the queue and global limits; the rest wait their turn. Raising a limit or pausing a download starts the next one at once.
- Pausing the downloads of a running queue one after another pauses all of them.
- A download that cannot start is marked as failed instead of holding up its queue.
- Schedules missed while the computer slept or DLMan was closed are made up for, overnight schedules stop the next morning, and only the desktop app follows them.
- A queue's action at the end also runs when its last download failed.
- "Move to queue" and deleting a queue take effect.
- `dlman queue start` stays open until the queue has finished.

#### Videos

- A video with parts that cannot be downloaded fails and can be retried, instead of being saved with gaps.
- Videos whose playlists do not list codecs can be downloaded, and the original audio language is preferred over dubbed tracks.
- Changed speed limits apply to running videos; other queue changes no longer restart them.
- Deleting an unfinished video deletes its partial files.
- The download of the media tools continues after a network error.
- The media tools can be installed again on Windows and Linux. The FFmpeg build that 1.16.0 downloads was removed by its publisher.

#### Browser extension

- Downloads from the browser wait for an open dialog instead of replacing its link, and use the browser's cookies, identity and Firefox container, also in batches.
- Files that answer a submitted form and downloads in private windows stay in the browser.
- A changed integration port takes effect at once, and the settings show why the extension cannot connect.

#### Desktop app

- Links that start DLMan open the download dialog.
- Export, Import and "Start queue" in the menu, the message and sound switches, and "Remember last used path" work.
- The close button quits DLMan when "Minimize to tray" is off.
- "Clear completed" and "Clear failed" remove only the downloads shown. Delete dialogs focus Cancel first.
- Batch import says how many links could not be added.

## [1.16.0] - 2026-12-12

### Added

- Media tools (yt-dlp, FFmpeg, Deno) are downloaded once, when first needed, instead of shipping in every installer and update. Settings > Media tools shows their status and offers download and removal, and a media link that needs them offers the download in place. Archives are checked against pinned sizes and SHA-256 digests compiled into DLMan, go through the configured proxy, and updates download only tools whose pins changed.
- SOCKS5 proxies (`socks5://` and `socks5h://`).
- Batch import expands numbered link patterns: `img[001-100].jpg`, `part[0-90:10]`, `disk[a-e].iso`.
- Checksum verification for completed downloads in the download details: paste the MD5, SHA-1, SHA-256 or SHA-512 from the source page.
- The CLI honors `dlman add --now` and `--segments` (1-32): it starts the download, shows progress and stays until it finishes; Ctrl+C pauses it for a later `dlman resume`.

### Changed

- Faster starts: the first request now opens the transfer itself (`GET` with `Range: bytes=0-`) and its response becomes the first connection, removing a separate probe round trip.
- Multi-connection downloads write into one preallocated file and finish without an assembly copy, doubling local throughput at 8 connections and keeping 16 connections fast.
- Connections per download can be set from 1 to 32; new profiles use 8.
- Media tool verification is cached per file, so inspecting media no longer re-hashes the tools on every request.
- Adding a download no longer loads the whole history to choose a unique filename.

### Fixed

- Proxy settings now apply to downloads, probes and streaming downloads at startup and when changed, and bypass rules no longer change the process environment. An unusable proxy is rejected when saving.
- The global speed limit is enforced, and a queue's speed limit caps the queue's total rather than each download separately. Downloads with their own limit keep it, as the download dialog describes.
- The global maximum of concurrent downloads is enforced across queues, and a finishing download lets other running queues start their next item.
- Starting a queue runs its oldest downloads first, as automatic advancing does, counts downloads already running, and brings paused and failed downloads back so they run as slots free up instead of being left behind.
- A queue's speed limit, schedule and icon can be cleared once set.
- Notification, toast and update-check preferences persist across restarts.
- Queue edits report save failures instead of silently keeping unsaved changes.
- A queue's "run command" and power actions run only from the queue's saved settings and only once the queue has finished; the window can no longer request arbitrary commands.
- Importing an export adds unfinished downloads as queued in their original queue (or the default queue) and skips finished ones, instead of starting everything at once.
- `dlman add` no longer starts a transfer that the CLI's exit immediately interrupts; `dlman resume` follows the download to completion.
- The Retry button in the download details works.

## [1.15.0] - 2026-12-09

### Added

- Offline SHA-256 verification for the source CLI with dlman verify. Supply an expected digest to check a downloaded file without connecting to a server.

### Changed

- Validated single-part downloads can finish without a second full-file copy on supported filesystems. Downloads on different drives still use a durable copy.

### Fixed

- Speed limits account for every received byte and continue to make progress at low limits.
- Crash recovery revalidates an unconfirmed segment without re-downloading verified neighboring segments.
- Concurrent downloads do not overwrite an existing file with the same name.
- DASH playback manifests retain self-closing quality variants and keep each variant's segment template separate.
- The browser extension keeps the original browser download active until DLMan acknowledges the handoff, and leaves it alone if DLMan rejects the request or times out.

## [1.14.0] - 2026-11-28

### Added

- Progress-aware download retries: a connection that drops after delivering real data reconnects within about a second and does not consume the retry budget, so long downloads survive repeated resets.
- Honor server `Retry-After` hints for rate-limited (HTTP 429) and temporarily unavailable (HTTP 503) responses, and retry HTTP 408 and 425.

### Changed

- Retry limits now apply only to attempts that make no progress; parallel segments add a small random delay so they do not reconnect in lockstep.
- Authentication failures (HTTP 401/403) are reported immediately so the credential prompt appears without waiting through retries.
- Batch segment writes through a 512 KiB buffer with durable checkpoints, improving disk throughput.
- Replace fixed transfer deadlines with a 120-second read inactivity timeout, so slow but active transfers are never cut off.
- The download database now uses SQLite WAL journaling with full synchronous writes for stronger crash safety.

### Fixed

- Completed downloads never overwrite an existing file with the same name; they are saved as `name (n).ext` instead.
- Preserve and validate partial data after network interruptions and premature end-of-file, verifying resumed ranges, sizes and ETags before continuing.
- Single-stream downloads now retry from saved progress using the configured retry count and delay.
- Prevent a database crash ("the len is N but the index is N") that could occur after schema migrations.

## [1.13.3] - 2026-10-26

### Added

- Signed in-app desktop updates with download progress, signature verification, and an explicit Install and Restart action.
- Automatic stable-release checks after settings load and every six hours, honoring the existing update-check preference.
- Verified updater manifests for Windows MSI and NSIS, macOS Intel and Apple Silicon, and Linux AppImage releases.

### Changed

- Wait for download workers, media inspection, and merging to finish before permitting update installation.
- Preserve verified update packages for installation retries and restore scheduling and media services after installer failures.
- Verify every updater package and signature before publishing a release, including re-signing the final patched AppImage.

### Fixed

- Bundle the Inter font with browser extensions so webpage video overlays use consistent typography.

### Upgrade notes

- Install v1.13.3 manually to enable in-app installation of future updates. Older versions continue to open the releases page.
- Linux DEB and RPM installations continue to use their package manager or downloaded release packages.

## [1.13.2] - 2026-10-25

### Added

- Inspect public video webpages and HLS/DASH manifests in the Add Download dialog, choose a quality, and download through the managed media tools.
- Explicit browser capture for supported webpage videos, with temporary playback context and source selection in the desktop dialog.
- Earlier extension detection for HTML5, Video.js, JW Player, KVS, and structured video sources, including videos that have not started playing.
- Anonymous inspection for visible unresolved players, with queued requests and quality handoff to the desktop app.

### Changed

- Share the managed media transfer lifecycle across webpage videos and manifests, retaining destination, category, queue, and selected format.
- Filter known advertisement sources and transport segments from extension video discovery while retaining legitimate short clips.

### Fixed

- Preserve HLS master playlists and companion audio when handing a selected resolution and frame rate to the desktop app.
- Keep signed source URLs, alternate qualities, player identity, and overlay visibility consistent during detection and browser capture.
- Restore the saved window size before showing the startup window, recover legacy empty proxy settings, and register launch at login while preserving saved opt-outs.

## [1.13.1] - 2026-10-24

### Fixed

- Prevented duplicate app processes. Reopening DLMan now restores and focuses the existing window, including browser deep-link activations.
- Moved tray creation to the native process so React startup, reloads, and concurrent initialization cannot create duplicate tray icons.
- Sized Windows tray artwork using the taskbar's DPI, independently of the monitor containing the main window, and refresh it when DPI changes are observed.
- Kept native tray clicks working after webview reloads and correctly parsed forwarded deep-link URL arrays.

## [1.13.0] - 2026-10-24

### Added

- Managed YouTube video and MP3 downloads with bundled extraction tools.
- Explicit browser-extension verification for YouTube sessions that require sign-in.
- Expired-address refresh that preserves compatible partial downloads.
- Dynamic download segmentation and stable segment tracking in the desktop interface.

### Changed

- Replaced the purple logo gradient with a solid-white mark across the app, browser extension, and website.
- Added DPI-matched native Windows title-bar and taskbar icons, refreshed when moving between monitors.
- Pointed project, support, download, update, and release links to this fork. Sponsor links currently open the repository.
- Synchronized desktop, CLI, and extension versions at 1.13.0.

### Fixed

- Combined and estimated video-size reporting for adaptive YouTube downloads.
- Main-window size restoration and focus when opening browser-captured downloads.
- Browser-mode version reporting now follows the desktop package version.

## [1.11.1] - 2026-06-30

### 🐛 Bug Fixes

**Choose Where Temporary Download Files Are Stored** (#10)
- Downloads write their in-progress parts to a scratch folder before merging them into the final file. As of 1.11.0 that scratch always lived **next to the destination**, which made downloads to slow external drives (e.g. an HDD) much slower
- Added a **Temporary / Cache Storage** setting (Settings ▸ Downloads) so you can choose where scratch lives — on all platforms:
  - **Automatic** (new default): uses the fast system disk, automatically falling back to the destination drive only when the system disk can't hold the download. This fixes the slow-HDD regression (#10) without bringing back the system-disk-full failure that the destination scratch originally solved (#7)
  - **System disk**: always scratch on the app's data folder (the fast, pre-1.11 behavior)
  - **Next to the file**: keep scratch beside the final file (best for very large downloads to external drives)
  - **Custom folder**: point scratch at any folder you like, such as a fast SSD
- The temp location is now a single, well-defined policy resolved in one place, and the delete/cleanup path removes leftover parts from every candidate location

## [1.11.0] - 2026-06-28

### ✨ New Features

**Drag-to-Select in the Downloads List**
- Draw a selection box by dragging across empty space in the list to select multiple downloads at once — works in every view (All Downloads, a queue, or a category)
- Hold **Shift** while dragging to add the boxed items to your existing selection instead of replacing it
- The list auto-scrolls when you drag near the top or bottom edge, so you can select more than fits on screen
- New keyboard shortcuts in the list: **Ctrl/Cmd + A** selects everything in the current view, **Esc** clears the selection

**Smarter Link Importing**
- Drag-and-drop, paste, and the browser extension now share one consistent import path
- Pasting a multi-link selection (for example, a GitHub release asset list) now picks up every link, even when the links are hidden behind file names
- Dropping or pasting a link while the New Download or Batch Import dialog is already open now fills it in, instead of being silently ignored
- A drop that contains no links now shows a clear "No URLs found" message instead of doing nothing

**Refreshed New Download Dialog**
- Cleaner layout with a clearer header, a larger URL field, and a tidy detected-file card
- You can start a download right away without waiting for the file details to load — the size is detected in the background

### 🐛 Bug Fixes
- Fixed links being ignored when dropped onto the app while a download dialog was already open (the field stayed empty)
- Fixed inconsistent behavior where dragging selected links sometimes failed to open the import dialog

## [1.10.0] - 2026-06-28

### ✨ New Features

**Multi-Language Support (Internationalization)**
- The entire UI can now be shown in different languages — every screen, dialog, menu, toast, and even the native OS menu and system-tray labels are translatable
- Ships with English and a complete Persian (فارسی) translation
- Full right-to-left (RTL) layout support, applied automatically for RTL languages
- Language picker in Settings ▸ Appearance (defaults to English); switches instantly, no restart needed
- Native app menu and tray labels rebuild on the fly when the language changes
- Built on i18next — contributors can add a new language by dropping in a single translation file (see `docs/TRANSLATING.md`)

**Typography & Fonts**
- Bundled, fully-offline fonts (no external CDN): Inter for Latin, Vazirmatn for Persian/Arabic
- Each language maps to a recommended font automatically; CJK falls back to a system stack
- Optional font override in Settings ▸ Appearance (defaults to the language's recommended font)

**Linux AppImage Delta Updates**
- AppImages now embed update information (`.upd_info` section + companion `.zsync` file)
- AppImageUpdate / AppImageLauncher / AM can perform delta updates, downloading only the changed chunks instead of the whole image

### 🐛 Bug Fixes

**Temp Files Now Live on the Target Filesystem** (#7)
- Partial/segment files are written to a hidden `.dlman-cache` folder **inside the chosen destination**, instead of the system data directory (`~/.local/share/com.dlman.app/temp`)
- Large downloads (e.g. to an external drive) no longer fill up the system disk, and the final assembly is a same-filesystem copy rather than a cross-device transfer
- The scratch folder is cleaned up automatically when a download completes or is removed

### 🔧 Internal

- Language and font preferences persist in the SQLite settings store (single source of truth, same as theme), with a localStorage mirror to prevent a flash of the wrong language/direction on startup
- Unified all download entry points behind a single `auto_start` flag
- Added `i18next-parser` tooling (`pnpm i18n:extract`) to keep translation catalogs in sync
- Release workflow now supports prerelease builds: tags like `vX.Y.Z-beta.N` publish as GitHub prereleases and are kept out of the stable "latest" channel

## [1.9.2] - 2026-02-10

### ✨ New Features

**Cookie-Based Session Authentication**
- Browser extension now automatically reads session cookies for download URLs
- Enables authenticated downloads from sites that use cookie-based sessions (e.g. Rapidgator, file hosting services)
- Cookies are transparently passed from the browser to the download engine — no user interaction needed
- Works alongside existing HTTP Basic Auth credentials — both can be used simultaneously
- Cookies are persisted in the database and survive app restarts, pause/resume, and crash recovery
- Applied on all HTTP requests: URL probing (HEAD/GET), and every download segment

### � Bug Fixes

**Download Info Immediately Visible**
- "Download Later" now correctly shows the probed filename and file size in the download list
- Previously, downloads showed a URL-extracted name (or UUID-like string) until actually started
- Fixed by emitting `DownloadUpdated` event after applying probed metadata (filename, size, final URL)
- Applies to both single downloads and batch imports

**Firefox Addon Validation**
- Replaced `innerHTML` with safe DOM APIs in toast notification
- Eliminates "Unsafe assignment to innerHTML" validation warning

### �🔧 Internal

- Added `cookies` permission and `<all_urls>` host permission to browser extension manifest
- Extension reads cookies via `browser.cookies.getAll()` and formats as standard `Cookie` header
- Full pipeline: Extension → HTTP server → Tauri event → Frontend → Tauri command → Core → Database → Engine → HTTP request
- Added `cookies: Option<String>` field to `Download` struct with database migration
- `SegmentWorker` and `DownloadTask` inject `Cookie:` header on all outgoing requests
- Frontend `events.ts` parses structured event payloads (url, referrer, filename, cookies)
- `NewDownloadDialog` reads and forwards pending cookies to `add_download` command

## [1.9.1] - 2026-02-10

### ✨ New Features

**Download Selected Links**
- Right-click any text selection containing links → "Download selected links with DLMan"
- Automatically detects all `<a href>` elements and text URLs within the selection
- Single link → opens single download dialog; multiple links → opens batch import dialog

**In-Page Toast Notifications**
- Beautiful DLMan-branded toast notification slides in from the top-right corner
- Shown whenever downloads are intercepted or sent to DLMan from the browser
- Displays "Sent to DLMan — N links sent to download manager" with download icon
- Dark, modern design matching DLMan's navy/blue brand — auto-dismisses after 3.5s

### 🐛 Bug Fixes

**Extension Never Auto-Starts Downloads**
- Extension now opens the download dialog in the desktop app instead of auto-starting
- Single download → New Download dialog for user confirmation
- Bulk download ("Download all links") → Batch Import dialog
- macOS dock bounce + window focus when download arrives from browser extension

### 🔧 Internal

- Added `POST /api/show-dialog` and `POST /api/show-dialog/batch` endpoints
- Removed direct download creation from browser server — all downloads require user confirmation
- Browser server now holds `AppHandle` for Tauri event emission and window attention requests

## [1.9.0] - 2026-02-10

### ✨ New Features

**Site Logins & Saved Credentials**
- Save site login credentials per domain (IDM-inspired)
- Auto-apply saved credentials for authenticated downloads (HTTP Basic Auth)
- Auth detection during URL probe — amber warning shown in New Download dialog before starting
- Credential prompt dialog on 401/403 failures with "Sign In & Retry"
- Pre-fills existing credentials when they fail, with warning to update
- "Saved Logins" tab in Settings with full CRUD management
- Enable/disable individual credentials without deleting

**Queue Auto-Advance**
- Queue manager now automatically starts the next pending downloads when active ones complete
- Fills all available queue slots (respects max concurrent limit)
- Background listener watches for status changes in real-time

**Clear Filters Button**
- "Clear" button appears in the filter bar when any filter is active
- Resets status, queue, category, and search filters in one click
- Only shown when needed — hidden when all filters are at defaults

### 🐛 Bug Fixes
- Fixed critical overflow panic when downloading from auth-required URLs (size=0 causing u64 underflow)
- Fixed auth-required URLs not being detected during probe — now properly returns 401/403 status
- Fixed extension manifest version out of sync with app version

### 🎨 UI/UX Improvements
- Replaced native HTML `<select>` with shadcn `<Select>` component in Settings credential form
- Auth warning banner with shield icon in New Download dialog for protected URLs
- "Saved Logins" button in auth warning opens Settings directly

## [1.8.2] - 2026-01-07

### 🐛 Bug Fixes
- **Fixed critical overflow panic for unknown-size downloads**: Downloads from sources without Content-Length headers (like GitHub archives) now complete successfully instead of crashing
- **Fixed UI display issues for streaming downloads**: Segment progress bars and sizes now properly handle unknown-size downloads with "streaming" indicators
- **Added indeterminate progress animation**: Unknown-size downloads now show animated progress bars instead of stuck at 0%

### 🔧 Technical
- Improved merge logic to use actual file sizes for unknown-size downloads
- Enhanced segment worker to properly track and update download sizes when discovered during streaming
- Added safe arithmetic operations to prevent overflow in segment calculations

## [1.8.1] - 2026-01-07

### 🐛 Bug Fixes
- Fixed "delete file from disk" not actually deleting files - status was being changed to cancelled before checking if completed
- Fixed bulk delete not offering file deletion option - now properly checks for files on disk
- Fixed Linux build failing due to `open_devtools` not available in release builds

### 🔧 Technical
- File deletion now logs success/failure and continues with download removal even if file deletion fails
- Added proper `devtools` feature flag for Tauri builds

## [1.8.0] - 2026-01-07

### ✨ New Features
- Toast notification filtering: Users can now disable success, error, or info notifications in Settings
- Toast auto-dismiss: All notifications automatically dismiss after 3 seconds

### 🐛 Bug Fixes
- Fixed browser extension connection detection on macOS - now uses real-time pings instead of cached status
- Fixed UUID parsing error when adding single downloads - resolved issue with legacy category data stored as names instead of UUIDs

### 🎨 UI/UX Improvements
- Simplified dev menu - removed duplicate reset options
- Added "In-App Toasts" section in Settings dialog with granular notification controls

## [1.7.5] - 2026-01-06

### 🐛 Bug Fixes
- Fixed "delete download with file" not working - parameter name mismatch (deleteFile → delete_file)
- Speed limit slider in Download Info dialog now shows MB/s and GB/s instead of just KB/s
- Fixed Firefox extension not detecting desktop app connection
- Extension popup now auto-retries connection when opened
- Retry button in extension now properly updates UI state after reconnecting

## [1.7.4] - 2026-01-06

### 🐛 Bug Fixes
- Fixed DownloadInfoDialog scroll overflow on Windows
- Fixed batch import auto-starting downloads regardless of "Start immediately" setting
- Downloads now properly respect the start immediately toggle - when disabled, downloads stay in queued state
- Fixed emoji display on Windows - replaced with cross-platform Lucide icons for support reminder
- Improved release workflow to properly extract and display changelog in GitHub releases

## [1.7.3] - 2026-01-06

### 🐛 Bug Fixes
- **Fixed duplicate tray icons on macOS**: Tray icons no longer multiply when reloading the app. The system now properly reuses existing tray icons instead of creating duplicates.
- Fixed SupportReminder links not opening in Tauri context (now uses shell.open API)

### 🎨 UI Enhancements
- Added icons to FilterBar "All" states (Activity for status, ListTodo for queues, Folder for categories)
- Enhanced SupportReminder component with larger text and better positioning
- Category icons now display correctly in sidebar (Music, Videos, Documents, etc.)

## [1.7.2] - 2026-01-05

### 🐛 Bug Fixes
- Fixed race condition in download manager preventing multiple concurrent starts
- Fixed move_download_file parameter naming (snake_case for backend)
- Added DevTools toggle shortcut (Cmd+Alt+D) when dev mode enabled
- Fixed add_download dependency array in NewDownloadDialog
- Emit DownloadUpdated event after moving file to keep UI in sync

## [1.7.0] - 2025-01-26

### ✨ New Features

**App Badge for Active Downloads**
- macOS dock badge shows count of active downloads
- Clear indicator when downloads are in progress

**Console Log Management**
- Per-type log limits (info, warn, error, debug)
- Configurable limits in Settings > Advanced (dev mode)
- Prevents memory bloat from excessive logging

**Selection Mode Improvements**
- Checkboxes only appear when in selection mode
- Right-click "Select" option to enter selection mode
- Cleaner list appearance by default

### 🎨 UI Enhancements
- Improved download loading animation (lightweight CSS spinner)
- Wider sidebar with better overflow handling
- Dialogs now properly block interaction behind them
- Play/pause buttons feel instant with optimistic updates

### ⚡ Performance
- Segments now use cached CDN URL to avoid redirect overhead on resume
- Reduced HTTP requests when resuming downloads from GitHub/CDN sources

### 🐛 Bug Fixes
- Fixed download status not updating when starting immediately
- Fixed keyboard shortcuts firing through open dialogs
- Fixed sidebar horizontal overflow issues

## [1.5.0] - 2026-01-04

### ✨ New Features

**Queue Scheduling**
- Schedule queues to start/stop at specific times
- Select active days of the week
- Countdown timer shows time until next scheduled start
- Background scheduler automatically starts/stops queues

**Auto-Updates**
- In-app update notifications with badge indicator
- One-click update download and install
- Version check on startup and manual refresh

**Post-Download Actions**
- Execute actions when queue completes: Sleep, Shutdown, Hibernate
- Run custom commands after downloads finish
- Native OS notifications for download events

**Batch Import Improvements**
- Drag & drop multiple URLs at once
- Parse URLs from clipboard (supports various formats)
- HTML page detection and filtering
- Remember preferences (hide HTML, start immediately)

**Network Monitoring**
- Real-time network usage graph in sidebar
- Upload/download speed visualization
- Current connection speed display

### 🎨 UI Enhancements
- Redesigned MenuBar with smart context menus
- Keyboard shortcuts for time picker (arrows, number input)
- Auto-select current queue when adding downloads
- Improved About dialog placement
- Better queue list with schedule indicators

### 🐛 Bug Fixes
- Queue schedule weekdays now save correctly
- System tray icon permissions fixed
- Notification permissions improved
- Fixed various serialization issues

### 📚 Documentation
- Expanded macOS installation guide
- Added troubleshooting section
- Updated architecture documentation

## [1.3.1] - 2026-01-02

### Fixed
- Toast notifications now respect dark/light theme system preference
- Windows "Open Folder" opening wrong directory
- Speed limiter preventing multi-segment bursting
- Duplicate toast notifications appearing
- Sidebar download title overflow truncation
- NewDownloadDialog not re-probing URL on reopen
- Cmd+Shift+Q shortcut conflicting with macOS

### Added
- Confirmation dialog for "Clear Completed" action with blue button
- System theme detection and reactive updates for notifications

## [1.3.0] - 2026-01-02

### Changed
- Settings now stored in SQLite (single source of truth)
- Segment count uses app settings properly

### Added
- Per-download speed limits
- Auto-retry for failed downloads
- Real-time segment visualization

### Fixed
- UI freezing during downloads
- Queue speed limits not applying
- Pause/resume issues
- Segment count ignoring settings

## [1.1.0] - 2025-12-15

- Multi-segment parallel downloads
- Queue management with speed limits
- Pause/resume support
- Dark/light themes
- Drag and drop

## [1.0.0] - 2025-12-01

- Initial release

