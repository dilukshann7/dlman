use super::verification::{BrowserSession, CookieFile};
use super::{media_error, process::ProcessTree};
use crate::DlmanError;
use dlman_types::ProxySettings;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub(super) struct MediaTools {
    pub root: PathBuf,
    pub yt_dlp: PathBuf,
    pub ffprobe: PathBuf,
    deno: PathBuf,
}

/// The platform key used by the media tool lock for this build.
pub(super) fn platform() -> Option<&'static str> {
    if cfg!(target_os = "windows") && cfg!(target_arch = "x86_64") {
        Some("windows-x64")
    } else if cfg!(target_os = "linux") && cfg!(target_arch = "x86_64") {
        Some("linux-x64")
    } else if cfg!(target_os = "macos") && cfg!(target_arch = "x86_64") {
        Some("macos-x64")
    } else if cfg!(target_os = "macos") && cfg!(target_arch = "aarch64") {
        Some("macos-arm64")
    } else {
        None
    }
}

/// Per-file digests from the release's prepared manifest, if this build has one.
fn baked_files() -> Option<serde_json::Map<String, Value>> {
    let lock: Value = serde_json::from_str(include_str!(concat!(env!("OUT_DIR"), "/youtube-tools.json"))).ok()?;
    if lock["platform"].as_str() != platform() {
        return None;
    }
    lock["files"].as_object().filter(|files| !files.is_empty()).cloned()
}

fn exe(name: &str) -> String {
    if cfg!(windows) { format!("{name}.exe") } else { name.into() }
}

/// Files verified in this process, by path, with the size and modification
/// time they had then. Hashing every executable (hundreds of megabytes) on
/// each media request would add seconds to every inspection.
fn verified() -> &'static std::sync::Mutex<std::collections::HashMap<PathBuf, (u64, std::time::SystemTime, String)>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<PathBuf, (u64, std::time::SystemTime, String)>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Forget cached verifications, for example after removing the tools.
pub(super) fn forget_verified() {
    verified().lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clear();
}

impl MediaTools {
    /// Load tools shipped with the app, verified against the release manifest.
    pub fn load(root: &Path) -> Result<Self, DlmanError> {
        if platform().is_none() {
            return Err(media_error("YouTube is unavailable on this architecture."));
        }
        let files = baked_files().ok_or_else(tool_error)?;
        let expected = files.iter().map(|(name, digest)| (name.clone(), digest.as_str().unwrap_or_default().to_owned()));
        Self::verify(root, expected.collect())
    }

    /// Load tools downloaded on first use. Release builds check them against
    /// the digests baked into the executable; other builds use the receipt
    /// written after the pinned archives verified.
    pub fn load_installed(dir: &Path, catalog: &super::install::Catalog) -> Result<Self, DlmanError> {
        let receipt = super::install::read_receipt(dir).ok_or_else(not_installed)?;
        if receipt.lock_sha256 != catalog.lock_sha256 || platform() != Some(catalog.platform.as_str()) {
            return Err(not_installed());
        }
        let expected = match baked_files() {
            Some(files) => files.into_iter().map(|(name, digest)| (name, digest.as_str().unwrap_or_default().to_owned())).collect(),
            None => receipt.files,
        };
        Self::verify(dir, expected).map_err(|_| not_installed())
    }

    fn verify(root: &Path, files: std::collections::BTreeMap<String, String>) -> Result<Self, DlmanError> {
        let required = ["yt-dlp", "ffmpeg", "ffprobe", "deno"].map(exe);
        if !root.is_absolute() || !required.iter().all(|name| files.contains_key(name)) {
            return Err(tool_error());
        }
        for (name, expected) in &files {
            let path = root.join(name);
            let info = std::fs::symlink_metadata(&path).map_err(|_| tool_error())?;
            if !info.is_file() || info.file_type().is_symlink() {
                return Err(tool_error());
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if info.permissions().mode() & 0o111 == 0 {
                    return Err(tool_error());
                }
            }
            let stamp = (info.len(), info.modified().map_err(|_| tool_error())?);
            let cached = verified()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&path)
                .is_some_and(|(len, modified, digest)| (*len, *modified) == stamp && digest == expected);
            if cached {
                continue;
            }
            let mut input = std::fs::File::open(&path).map_err(|_| tool_error())?;
            let mut digest = Sha256::new();
            let mut buffer = vec![0u8; 1 << 20];
            loop {
                let n = input.read(&mut buffer).map_err(|_| tool_error())?;
                if n == 0 {
                    break;
                }
                digest.update(&buffer[..n]);
            }
            if *expected != format!("{:x}", digest.finalize()) {
                return Err(tool_error());
            }
            verified()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(path, (stamp.0, stamp.1, expected.clone()));
        }
        Ok(Self {
            root: root.to_path_buf(),
            yt_dlp: root.join(exe("yt-dlp")),
            ffprobe: root.join(exe("ffprobe")),
            deno: root.join(exe("deno")),
        })
    }

    pub fn args(&self, proxy: &ProxySettings) -> Result<Vec<String>, DlmanError> {
        let mut args: Vec<String> = [
            "--ignore-config",
            "--no-plugin-dirs",
            "--no-remote-components",
            "--no-js-runtimes",
            "--js-runtimes",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        args.extend([
            format!("deno:{}", self.deno.display()),
            "--no-playlist".into(),
            "--color".into(),
            "never".into(),
            "--socket-timeout".into(),
            "30".into(),
            "--ffmpeg-location".into(),
            self.root.display().to_string(),
        ]);
        match proxy.mode.as_str() {
            "none" => args.extend(["--proxy".into(), String::new()]),
            "manual" => {
                let value = proxy
                    .https_proxy
                    .as_deref()
                    .or(proxy.http_proxy.as_deref())
                    .unwrap_or("");
                if value.is_empty() {
                    args.extend(["--proxy".into(), String::new()]);
                } else {
                    let mut url = url::Url::parse(value)
                        .map_err(|_| media_error("Invalid configured proxy URL."))?;
                    if let Some(user) = proxy.username.as_deref().filter(|v| !v.is_empty()) {
                        url.set_username(user)
                            .map_err(|_| media_error("Invalid proxy credentials."))?;
                        url.set_password(proxy.password.as_deref())
                            .map_err(|_| media_error("Invalid proxy credentials."))?;
                    }
                    args.extend(["--proxy".into(), url.to_string()]);
                }
            }
            // System mode intentionally follows the same environment proxy configuration as reqwest.
            "system" => {}
            _ => return Err(media_error("Unsupported proxy mode.")),
        }
        Ok(args)
    }

    pub async fn metadata(
        &self,
        url: &str,
        proxy: &ProxySettings,
        cancel: CancellationToken,
        session: Option<&BrowserSession>,
    ) -> Result<Value, Failure> {
        let mut args = self.args(proxy)?;
        let cookies = session.map(CookieFile::create).transpose()?;
        if let Some(cookies) = &cookies {
            args.extend(["--cookies".into(), cookies.path().display().to_string()]);
        }
        args.extend([
            "--dump-single-json".into(),
            "--skip-download".into(),
            "--no-warnings".into(),
            "--".into(),
            url.into(),
        ]);
        self.extract(&args, cancel).await
    }

    async fn extract(&self, args: &[String], cancel: CancellationToken) -> Result<Value, Failure> {
        let bytes = capture(
            &self.yt_dlp,
            args,
            cancel,
            Duration::from_secs(150),
            8 * 1024 * 1024,
        )
        .await?;
        serde_json::from_slice(&bytes)
            .map_err(|_| media_error("The media tool returned invalid metadata.").into())
    }

    pub async fn metadata_context(
        &self,
        context: &crate::media::web::WebMediaContext,
        proxy: &ProxySettings,
        cancel: CancellationToken,
    ) -> Result<Value, Failure> {
        let mut args = self.args(proxy)?;
        let (headers, _cookie_file) = context.tool_args()?;
        args.extend(headers);
        args.extend([
            "--dump-single-json".into(),
            "--skip-download".into(),
            "--no-warnings".into(),
            "--".into(),
            context.url.clone(),
        ]);
        self.extract(&args, cancel).await
    }
}

fn tool_error() -> DlmanError {
    media_error("The media tools are missing or failed verification. Download them again in Settings > Media tools.")
}

/// The stable prefix lets the interface offer the one-time download.
const NOT_INSTALLED: &str = "Media tools are not installed.";

pub(super) fn not_installed() -> DlmanError {
    media_error(&format!("{NOT_INSTALLED} Download them once in Settings > Media tools to use video and audio downloads."))
}

/// A failed media step, and whether repeating it later can succeed.
#[derive(Debug)]
pub(super) struct Failure {
    pub error: DlmanError,
    pub retry: bool,
    /// The site answered, but did not allow the request.
    pub refused: bool,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

impl From<DlmanError> for Failure {
    fn from(error: DlmanError) -> Self {
        Self { error, retry: false, refused: false }
    }
}

impl From<std::io::Error> for Failure {
    fn from(error: std::io::Error) -> Self {
        DlmanError::from(error).into()
    }
}

impl From<Failure> for DlmanError {
    fn from(failure: Failure) -> Self {
        failure.error
    }
}

/// Whether an extraction failed because of the connection or an overloaded site.
fn is_transient(diagnostic: &str) -> bool {
    [
        "timed out",
        "timeout",
        "connection",
        "transporterror",
        "getaddrinfo",
        "name resolution",
        "unreachable",
        "incomplete read",
        "incompleteread",
        "eof occurred",
        "http error 429",
        "http error 5",
    ]
    .iter()
    .any(|sign| diagnostic.contains(sign))
}

pub(super) fn process_failure(stderr: &[u8], fallback: &str) -> DlmanError {
    // Classify bounded diagnostics without exposing proxy credentials, URLs or local paths.
    let diagnostic = String::from_utf8_lossy(stderr).to_lowercase();
    if diagnostic
        .lines()
        .any(|line| line.contains("sign in to confirm") && line.contains("not a bot"))
    {
        return media_error("YouTube blocked this request with a bot check. Public videos can also require verification. Use Verify in browser, complete the check, then share the session through the DLMan extension.");
    }
    if is_disk_full(&diagnostic) {
        return media_error("There is not enough free space on the disk that holds the temporary files. Free some space, then use Retry.");
    }
    media_error(fallback)
}

fn is_disk_full(diagnostic: &str) -> bool {
    diagnostic.contains("no space left on device") || diagnostic.contains("not enough space on the disk")
}

/// A transfer uses addresses that were just extracted, so most failures come from
/// the connection or the site. Repeating it does not help with these.
pub(super) fn transfer_failure(stderr: &[u8], fallback: &str) -> Failure {
    let diagnostic = String::from_utf8_lossy(stderr).to_lowercase();
    let lasting = is_disk_full(&diagnostic)
        || diagnostic.contains("not a bot")
        || diagnostic.contains("drm")
        || diagnostic.contains("error: postprocessing")
        || diagnostic.contains("permission denied");
    Failure {
        error: process_failure(stderr, fallback),
        retry: !lasting,
        refused: ["403", "429", "503", "509"]
            .iter()
            .any(|status| diagnostic.contains(&format!("http error {status}"))),
    }
}

/// Read to the end, so that the tool never blocks on a full pipe, and keep the
/// last `max` bytes: the reason for a failure is written last. Also tells which of
/// the `signs` were written at any time.
pub(super) async fn tail<const N: usize>(
    mut source: impl AsyncRead + Unpin,
    max: usize,
    signs: [&str; N],
) -> Result<(Vec<u8>, [bool; N]), DlmanError> {
    let mut found = [false; N];
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = source.read(&mut chunk).await?;
        bytes.extend_from_slice(&chunk[..n]);
        if n > 0 && bytes.len() <= 2 * max {
            continue;
        }
        for (found, sign) in found.iter_mut().zip(signs) {
            *found |= bytes.windows(sign.len()).any(|part| part == sign.as_bytes());
        }
        bytes.drain(..bytes.len().saturating_sub(max));
        if n == 0 {
            return Ok((bytes, found));
        }
    }
}

async fn capped(
    mut source: impl AsyncRead + Unpin,
    max: usize,
) -> Result<Vec<u8>, DlmanError> {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = source.read(&mut chunk).await?;
        if n == 0 {
            return Ok(bytes);
        }
        if bytes.len() + n > max {
            return Err(media_error("Media tool output exceeded its limit."));
        }
        bytes.extend_from_slice(&chunk[..n]);
    }
}

pub(super) async fn capture(
    executable: &Path,
    args: &[String],
    cancel: CancellationToken,
    timeout: Duration,
    limit: usize,
) -> Result<Vec<u8>, Failure> {
    let mut process = ProcessTree::spawn(executable, args)?;
    let stdout = process.child.stdout.take().ok_or_else(tool_error)?;
    let stderr = process.child.stderr.take().ok_or_else(tool_error)?;
    let work = async {
        let (out, diagnostics, status) =
            tokio::try_join!(capped(stdout, limit), capped(stderr, 128 * 1024), async {
                process.child.wait().await.map_err(DlmanError::from)
            })?;
        if !status.success() {
            return Err(Failure {
                error: process_failure(&diagnostics, "This public video could not be processed. It may be unavailable or require an account."),
                retry: is_transient(&String::from_utf8_lossy(&diagnostics).to_lowercase()),
                refused: false,
            });
        }
        Ok(out)
    };
    let result = tokio::select! {
        _ = cancel.cancelled() => Err(DlmanError::Cancelled.into()),
        result = tokio::time::timeout(timeout, work) => result.unwrap_or_else(|_| {
            Err(Failure { error: media_error("Media inspection timed out."), retry: true, refused: false })
        }),
    };
    // Reap descendants even when output bounds, cancellation or timeout ends collection.
    process.stop().await?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_tools() -> MediaTools {
        MediaTools {
            root: PathBuf::from("media-tools"),
            yt_dlp: PathBuf::from("media-tools/yt-dlp"),
            ffprobe: PathBuf::from("media-tools/ffprobe"),
            deno: PathBuf::from("media-tools/deno"),
        }
    }

    #[test]
    fn default_and_legacy_proxy_settings_allow_video_inspection() {
        let tools = test_tools();
        for proxy in [
            ProxySettings::default(),
            serde_json::from_value(serde_json::json!({ "mode": "" })).unwrap(),
        ] {
            let args = tools.args(&proxy).unwrap();
            assert!(!args.iter().any(|arg| arg == "--proxy"));
        }
    }

    #[test]
    fn explicit_proxy_modes_keep_their_video_tool_behavior() {
        let tools = test_tools();
        let direct = ProxySettings {
            mode: "none".into(),
            ..Default::default()
        };
        assert!(tools
            .args(&direct)
            .unwrap()
            .windows(2)
            .any(|args| args == ["--proxy", ""]));

        let manual = ProxySettings {
            mode: "manual".into(),
            https_proxy: Some("http://proxy.example:8080".into()),
            ..Default::default()
        };
        assert!(tools
            .args(&manual)
            .unwrap()
            .windows(2)
            .any(|args| args == ["--proxy", "http://proxy.example:8080/"]));

        let invalid = ProxySettings {
            mode: "unsupported".into(),
            ..Default::default()
        };
        assert!(tools
            .args(&invalid)
            .unwrap_err()
            .to_string()
            .contains("Unsupported proxy mode."));
    }

    #[test]
    fn identifies_bot_checks_without_exposing_raw_diagnostics() {
        for diagnostic in [
            "ERROR: [youtube] HLUamwXQ218: Sign in to confirm you're not a bot.",
            "ERROR: [youtube] HLUamwXQ218: Sign in to confirm you’re not a bot.",
        ] {
            let stderr = format!(
                "{diagnostic} Proxy: https://user:secret@example.com; cookies: C:\\private\\cookies.txt"
            );
            let error = process_failure(stderr.as_bytes(), "Inspection failed.").to_string();
            assert!(error.contains("bot check"), "{error}");
            assert!(error.to_ascii_lowercase().contains("public videos"), "{error}");
            assert!(!error.contains("secret"));
            assert!(!error.contains("cookies.txt"));
            assert!(!error.contains("Inspection failed."));
        }
    }

    #[test]
    fn unrelated_failures_keep_the_callers_fallback() {
        for stderr in [
            b"".as_slice(),
            b"ERROR: Private video. Sign in if you have access.",
            b"ERROR: Sign in to confirm your age.",
            b"ERROR: network failure\xff",
        ] {
            let error = process_failure(stderr, "Transfer failed; partial files retained.");
            assert!(error
                .to_string()
                .contains("Transfer failed; partial files retained."));
            assert!(!error.to_string().contains("bot check"));
        }
    }

    #[test]
    fn only_failures_that_can_pass_are_repeated() {
        for (stderr, retry) in [
            ("ERROR: unable to download video data: HTTP Error 503: Service Unavailable", true),
            ("ERROR: fragment 7 not found, unable to continue", true),
            ("ERROR: Sign in to confirm you're not a bot.", false),
            ("ERROR: unable to write data: [Errno 28] No space left on device", false),
            ("ERROR: Postprocessing: Conversion failed!", false),
        ] {
            let failure = transfer_failure(stderr.as_bytes(), "Transfer failed.");
            assert_eq!(failure.retry, retry, "{stderr}");
            assert_eq!(failure.refused, stderr.contains("503"), "{stderr}");
        }
        assert!(process_failure(b"[Errno 28] No space left on device", "Transfer failed.")
            .to_string()
            .contains("not enough free space"));
        assert!(is_transient("error: unable to download webpage: http error 502: bad gateway"));
        assert!(is_transient("(caused by transporterror('timed out'))"));
        assert!(!is_transient("error: [youtube] abc: private video"));
    }

    #[tokio::test]
    async fn long_diagnostics_keep_their_end() {
        // The first sign is dropped long before the end, the second never comes.
        let mut text = b"frame= 1 fps=0.0\rSegment 7 failed, skipping\r".to_vec();
        text.extend(b"frame= 1 fps=0.0\r".repeat(20_000));
        text.extend_from_slice(b"ERROR: not a bot");
        let (kept, found) = tail(text.as_slice(), 1024, ["failed, skipping", "ends early"]).await.unwrap();
        assert_eq!(kept.len(), 1024);
        assert!(kept.ends_with(b"ERROR: not a bot"));
        assert_eq!(found, [true, false]);
        assert!(capped(text.as_slice(), 1024).await.is_err());
    }

    #[test]
    #[ignore = "subprocess fixture used by the media diagnostics test"]
    fn bot_check_fixture() {
        eprintln!("ERROR: [youtube] HLUamwXQ218: Sign in to confirm you're not a bot.");
        std::process::exit(1);
    }

    #[tokio::test]
    async fn capture_reports_the_bot_check_from_a_failed_child() {
        let executable = std::env::current_exe().unwrap();
        let args = vec![
            "--exact".into(),
            "media::youtube::tools::tests::bot_check_fixture".into(),
            "--ignored".into(),
            "--nocapture".into(),
        ];
        let error = capture(
            &executable,
            &args,
            CancellationToken::new(),
            Duration::from_secs(10),
            8192,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("bot check"), "{error}");
        assert!(!error.to_string().contains("may be unavailable"));
    }
}
