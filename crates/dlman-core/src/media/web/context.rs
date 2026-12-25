use super::{canonical_url, error};
use crate::DlmanError;
use dlman_types::YoutubeSessionCookie;
use std::{
    io::Write,
    time::{SystemTime, UNIX_EPOCH},
};
use url::Url;

/// Credentials deliberately implement neither Debug nor Serialize.
#[derive(Clone)]
pub struct WebMediaContext {
    pub(crate) url: String,
    pub(crate) referrer: Option<String>,
    pub(crate) user_agent: Option<String>,
    pub(crate) cookies: Vec<YoutubeSessionCookie>,
    /// The browser's own header. After `checked` it is kept only if some of its
    /// cookies have no equivalent in `cookies`.
    pub(crate) cookie_header: Option<String>,
}

const MAX_COOKIES: usize = 256;
const MAX_SESSION: usize = 65536;

pub(super) fn header_value(value: &str, limit: usize) -> bool {
    value.len() <= limit
        && !value.chars().any(char::is_control)
        && reqwest::header::HeaderValue::from_str(value).is_ok()
}

fn cookie_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 1024
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

fn valid_cookie(cookie: &YoutubeSessionCookie) -> bool {
    let domain = cookie.domain.strip_prefix('.').unwrap_or(&cookie.domain);
    !domain.is_empty()
        && domain.len() <= 253
        && domain
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-.:[]".contains(&b))
        && cookie.path.starts_with('/')
        && cookie.path.len() <= 4096
        && !cookie
            .path
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
        && cookie_name(&cookie.name)
        && cookie.value.len() <= 8192
        && cookie
            .value
            .bytes()
            .all(|b| b >= 0x21 && b <= 0x7e && !b";\"\\".contains(&b))
}

fn cookie_size(cookie: &YoutubeSessionCookie) -> usize {
    cookie.name.len() + cookie.value.len() + cookie.domain.len() + cookie.path.len()
}

fn path_matches(path: &str, scope: &str) -> bool {
    path == scope
        || (path.starts_with(scope)
            && (scope.ends_with('/') || path.as_bytes().get(scope.len()) == Some(&b'/')))
}

pub(super) fn cookie_matches(cookie: &YoutubeSessionCookie, url: &Url) -> bool {
    let domain = cookie.domain.trim_start_matches('.').to_ascii_lowercase();
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    let domain_match =
        host == domain || (!cookie.host_only && host.ends_with(&format!(".{domain}")));
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    domain_match
        && path_matches(url.path(), &cookie.path)
        && (!cookie.secure || url.scheme() == "https")
        && !cookie
            .expires
            .is_some_and(|expiry| expiry != 0 && expiry <= now)
}

impl WebMediaContext {
    pub(crate) fn anonymous(url: &str) -> Result<Self, DlmanError> {
        Ok(Self {
            url: canonical_url(url)?,
            referrer: None,
            user_agent: None,
            cookies: Vec::new(),
            cookie_header: None,
        })
    }

    /// Normalize once at the trust boundary and discard unrelated browser cookies.
    pub(super) fn checked(mut self) -> Result<Self, DlmanError> {
        self.url = canonical_url(&self.url)?;
        let source = Url::parse(&self.url).map_err(|_| error("Invalid media source URL."))?;
        // Browsers report an empty, internal or YouTube page here. It identifies
        // no usable webpage, but it says nothing against the address itself.
        self.referrer = self
            .referrer
            .take()
            .filter(|value| canonical_url(value).is_ok() && header_value(value, 8192));
        if self
            .user_agent
            .as_ref()
            .is_some_and(|v| !header_value(v, 2048))
        {
            return Err(error("Invalid browser user agent."));
        }
        if self.cookies.iter().any(|cookie| {
            [&cookie.domain, &cookie.path, &cookie.name, &cookie.value]
                .iter()
                .any(|part| part.chars().any(char::is_control))
        }) {
            return Err(error(
                "Invalid browser cookies. Detect this video in the browser again.",
            ));
        }
        self.cookies
            .retain(|cookie| valid_cookie(cookie) && cookie_matches(cookie, &source));
        // A captured request authorizes only this source host. Narrow browser domain
        // cookies to that host before the extractor follows redirects or embeds.
        for cookie in &mut self.cookies {
            cookie.domain = source.host_str().unwrap_or("").to_owned();
            cookie.host_only = true;
        }
        if let Some(raw) = self.cookie_header.take() {
            if raw.chars().any(char::is_control) {
                return Err(error("Invalid browser Cookie header."));
            }
            // Sites also set cookies that a cookie file cannot represent. One of
            // them must not cost the rest of the session.
            let pairs: Vec<&str> = raw
                .split(';')
                .map(str::trim)
                .filter(|pair| !pair.is_empty())
                .collect();
            let mut size: usize = self.cookies.iter().map(cookie_size).sum();
            let mut incomplete = false;
            for pair in &pairs {
                let (name, value) = pair.split_once('=').unwrap_or(("", pair));
                let cookie = YoutubeSessionCookie {
                    domain: source.host_str().unwrap_or("").to_owned(),
                    path: "/".into(),
                    name: name.trim().into(),
                    value: value.trim().into(),
                    secure: source.scheme() == "https",
                    http_only: true,
                    host_only: true,
                    expires: None,
                };
                if self.cookies.iter().any(|existing| {
                    existing.name == cookie.name
                        && existing.path == cookie.path
                        && existing.domain == cookie.domain
                }) {
                    continue;
                }
                if !valid_cookie(&cookie)
                    || self.cookies.len() >= MAX_COOKIES
                    || size + cookie_size(&cookie) > MAX_SESSION
                {
                    incomplete = true;
                    continue;
                }
                size += cookie_size(&cookie);
                self.cookies.push(cookie);
            }
            let header = pairs.join("; ");
            self.cookie_header = (incomplete && header.len() <= MAX_SESSION).then_some(header);
        }
        if self.cookies.len() > MAX_COOKIES
            || self.cookies.iter().map(cookie_size).sum::<usize>() > MAX_SESSION
        {
            return Err(error("Browser session exceeds the supported size."));
        }
        Ok(self)
    }

    /// Present the browser that owns this session: some servers bind one to it.
    pub fn with_user_agent(mut self, value: Option<String>) -> Self {
        self.user_agent = value.filter(|v| !v.trim().is_empty() && header_value(v, 2048));
        self
    }

    pub(super) fn request(
        &self,
        request: reqwest::RequestBuilder,
        target: &Url,
    ) -> Result<reqwest::RequestBuilder, DlmanError> {
        let mut request = request;
        if let Some(value) = &self.referrer {
            request = request.header(reqwest::header::REFERER, value);
        }
        if let Some(value) = &self.user_agent {
            request = request.header(reqwest::header::USER_AGENT, value);
        }
        // The browser's own header belongs to the address it was read for.
        let own = Url::parse(&self.url).is_ok_and(|url| url.origin() == target.origin());
        let header = match &self.cookie_header {
            Some(raw) if own => raw.clone(),
            _ => self
                .cookies
                .iter()
                .filter(|cookie| cookie_matches(cookie, target))
                .map(|cookie| format!("{}={}", cookie.name, cookie.value))
                .collect::<Vec<_>>()
                .join("; "),
        };
        if !header.is_empty() {
            request = request.header(reqwest::header::COOKIE, header);
        }
        Ok(request)
    }

    /// A Netscape cookie file lets yt-dlp scope credentials on redirects and fragment requests.
    pub(crate) fn tool_args(
        &self,
    ) -> Result<(Vec<String>, Option<tempfile::NamedTempFile>), DlmanError> {
        let context = self.clone().checked()?;
        let mut args = Vec::new();
        if let Some(value) = &context.referrer {
            args.extend(["--referer".into(), value.clone()]);
        }
        if let Some(value) = &context.user_agent {
            args.extend(["--user-agent".into(), value.clone()]);
        }
        if context.cookies.is_empty() {
            return Ok((args, None));
        }
        let failure =
            || error("Cannot prepare a protected browser session. Detect this video again.");
        let mut file = tempfile::Builder::new()
            .prefix("dlman-web-session-")
            .tempfile()
            .map_err(|_| failure())?;
        #[cfg(windows)]
        protect_windows_file(file.path()).map_err(|_| failure())?;
        let mut text = String::from("# Netscape HTTP Cookie File\n");
        for cookie in &context.cookies {
            let domain = cookie.domain.trim_start_matches('.');
            let domain = if cookie.host_only {
                domain.to_owned()
            } else {
                format!(".{domain}")
            };
            text.push_str(&format!(
                "{}{domain}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                if cookie.http_only { "#HttpOnly_" } else { "" },
                if cookie.host_only { "FALSE" } else { "TRUE" },
                cookie.path,
                if cookie.secure { "TRUE" } else { "FALSE" },
                cookie.expires.unwrap_or(0),
                cookie.name,
                cookie.value
            ));
        }
        file.write_all(text.as_bytes()).map_err(|_| failure())?;
        file.flush().map_err(|_| failure())?;
        args.extend([
            "--cookies".into(),
            file.path().to_string_lossy().into_owned(),
        ]);
        Ok((args, Some(file)))
    }
}

#[cfg(windows)]
fn protect_windows_file(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            SetFileSecurityW, DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
        },
    };
    let sddl = "D:P(A;;FA;;;OW)(A;;FA;;;SY)\0"
        .encode_utf16()
        .collect::<Vec<_>>();
    let path = path
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    let mut descriptor = std::ptr::null_mut();
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            std::ptr::null_mut(),
        ) == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        let result = SetFileSecurityW(
            path.as_ptr(),
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            descriptor,
        );
        let error = std::io::Error::last_os_error();
        LocalFree(descriptor);
        if result == 0 {
            return Err(error);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::legacy_context;
    use super::*;

    const FILE: &str = "https://files.example.com/get/archive.zip";

    fn context(referrer: Option<&str>, cookies: &str) -> Result<WebMediaContext, DlmanError> {
        legacy_context(FILE, referrer.map(str::to_owned), Some(cookies.to_owned()))
    }

    fn cookies_sent(context: &WebMediaContext, target: &str) -> Option<String> {
        let target = Url::parse(target).unwrap();
        let request = reqwest::Client::new().get(target.clone());
        let request = context.request(request, &target).unwrap().build().unwrap();
        let header = request.headers().get(reqwest::header::COOKIE)?;
        Some(String::from_utf8(header.as_bytes().to_vec()).unwrap())
    }

    #[test]
    fn unusable_referrer_is_absent_and_never_blocks_the_address() {
        for referrer in [
            "",
            "about:blank",
            "chrome-extension://abcdef/popup.html",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://user:secret@example.com/",
        ] {
            let context = context(Some(referrer), "sid=secret").unwrap();
            assert!(context.referrer.is_none(), "{referrer}");
            assert_eq!(cookies_sent(&context, FILE).as_deref(), Some("sid=secret"));
        }
        let page = "https://example.com/downloads";
        let context = context(Some(page), "sid=secret").unwrap();
        assert_eq!(context.referrer.as_deref(), Some(page));
    }

    #[test]
    fn unrepresentable_cookies_stay_in_the_browser_header_for_its_own_origin() {
        let raw = "sid=secret; prefs=\"a b\"; path=C:\\x; nameless; na/me=1; city=Z\u{fc}rich";
        // Checking twice, as the inspection does, must not lose or add anything.
        let context = context(None, raw).unwrap().checked().unwrap();
        assert_eq!(cookies_sent(&context, FILE).as_deref(), Some(raw));
        let elsewhere = "https://cdn.example.net/archive.zip";
        assert_eq!(cookies_sent(&context, elsewhere), None);
        let (_, file) = context.tool_args().unwrap();
        let text = std::fs::read_to_string(file.unwrap().path()).unwrap();
        assert!(text.contains("\tsid\tsecret"));
        assert_eq!(text.lines().count(), 2);
    }

    #[test]
    fn excessive_cookies_do_not_discard_the_session() {
        let many: Vec<String> = (0..300).map(|index| format!("c{index}={index}")).collect();
        let many = format!("sid=secret; {}", many.join("; "));
        let context = context(None, &many).unwrap();
        assert_eq!(context.cookies.len(), MAX_COOKIES);
        assert_eq!(cookies_sent(&context, FILE).as_deref(), Some(many.as_str()));

        let value = "x".repeat(8000);
        let huge: String = (0..12).map(|index| format!("; b{index}={value}")).collect();
        let huge = format!("sid=secret{huge}");
        let context = self::context(None, &huge).unwrap();
        assert!(cookies_sent(&context, FILE).unwrap().starts_with("sid=secret; b0="));
        assert!(context.tool_args().is_ok());
    }

    #[test]
    fn control_characters_are_still_rejected() {
        for cookies in ["sid=secret\r\nInjected: true", "sid=se\0cret", "a=1; b=\t2"] {
            assert!(context(None, cookies).is_err());
        }
    }

    #[test]
    fn browser_user_agent_accompanies_the_session_only_when_valid() {
        let context = context(None, "sid=secret").unwrap();
        let agent = |context: WebMediaContext| context.checked().unwrap().user_agent;
        let browser = "Mozilla/5.0 (Windows NT 10.0) Firefox/140.0";
        assert_eq!(
            agent(context.clone().with_user_agent(Some(browser.into()))).as_deref(),
            Some(browser)
        );
        for invalid in ["", " ", "agent\r\nCookie: stolen"] {
            assert!(agent(context.clone().with_user_agent(Some(invalid.into()))).is_none());
        }
        let long = "x".repeat(2049);
        assert!(agent(context.with_user_agent(Some(long))).is_none());
    }
}
