//! Conservative address replacement for an existing ordinary HTTP download.
//! Sampling checks compatibility; it is not a complete file identity proof.

use crate::error::DlmanError;
use dlman_types::{Download, DownloadStatus, Segment, SiteCredential};
use futures::StreamExt;
use reqwest::{header, Client, Method, Response};
use serde::Serialize;
use std::{
    path::Path,
    time::{Duration, Instant},
};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use uuid::Uuid;

pub const SESSION_TTL: Duration = Duration::from_secs(600);

pub(crate) fn invalid(message: &str) -> DlmanError {
    DlmanError::InvalidOperation(message.into())
}

pub fn http_url(value: &str) -> Result<url::Url, DlmanError> {
    let url = url::Url::parse(value).map_err(|_| invalid("Enter a valid HTTP(S) download URL."))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(invalid("Use an HTTP(S) URL without embedded credentials."));
    }
    Ok(url)
}

pub fn eligible(download: &Download) -> bool {
    matches!(
        download.status,
        DownloadStatus::Paused | DownloadStatus::Failed
    ) && download.youtube.is_none() && download.web_media.is_none()
        && ordinary_url(&download.url)
}

pub fn ordinary_url(value: &str) -> bool {
    http_url(value)
        .map(|url| {
            !crate::media::youtube::is_youtube_host(value)
                && !["googlevideo.com", "youtube-nocookie.com"]
                    .iter()
                    .any(|domain| {
                        let host = url.host_str().unwrap_or("");
                        host == *domain || host.ends_with(&format!(".{domain}"))
                    })
                && !crate::is_streaming_url(value)
        })
        .unwrap_or(false)
}

pub fn display_url(value: &str) -> String {
    http_url(value)
        .map(|mut url| {
            url.set_query(None);
            url.set_fragment(None);
            url.to_string()
        })
        .unwrap_or_default()
}

#[derive(Clone, Serialize)]
pub struct RefreshCandidateInfo {
    pub candidate_id: Uuid,
    pub display_url: String,
    pub filename: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct RefreshSessionInfo {
    pub session_id: Uuid,
    pub download_id: Uuid,
    /// Unix milliseconds, for the desktop countdown only. Core uses Instant.
    pub expires_at: i64,
    pub candidate: Option<RefreshCandidateInfo>,
}

#[derive(Clone)]
pub(crate) struct RefreshCandidate {
    pub info: RefreshCandidateInfo,
    pub url: String,
    pub cookies: Option<String>,
    /// The browser the cookies belong to; some sites accept them from it only.
    pub user_agent: Option<String>,
    pub source_page_url: Option<String>,
}

pub(crate) struct RefreshSession {
    pub info: RefreshSessionInfo,
    pub started: Instant,
    pub verifying: bool,
    pub candidate: Option<RefreshCandidate>,
}

impl RefreshSession {
    pub fn new(id: Uuid) -> Self {
        Self {
            info: RefreshSessionInfo {
                session_id: Uuid::new_v4(),
                download_id: id,
                expires_at: chrono::Utc::now().timestamp_millis() + SESSION_TTL.as_millis() as i64,
                candidate: None,
            },
            started: Instant::now(),
            verifying: false,
            candidate: None,
        }
    }
    pub fn live(&self) -> bool {
        self.started.elapsed() < SESSION_TTL
    }
    pub fn can_capture(&self) -> bool {
        self.live() && !self.verifying && self.candidate.is_none()
    }
}

pub fn strong_etag(value: Option<&str>) -> Option<&str> {
    value.filter(|v| v.starts_with('"') && v.ends_with('"') && v.len() >= 2)
}

pub fn parse_content_range(value: &str) -> Result<(u64, u64, u64), DlmanError> {
    let parsed = (|| {
        let (range, total) = value.strip_prefix("bytes ")?.split_once('/')?;
        let (start, end) = range.split_once('-')?;
        if ![start, end, total]
            .iter()
            .all(|value| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
        {
            return None;
        }
        let (start, end, total) = (
            start.parse::<u64>().ok()?,
            end.parse::<u64>().ok()?,
            total.parse::<u64>().ok()?,
        );
        (start <= end && end < total).then_some((start, end, total))
    })();
    parsed.ok_or_else(|| {
        invalid("Server returned an invalid Content-Range; partial data was preserved.")
    })
}

/// The secrets and context sent with a download's requests.
#[derive(Clone, Copy, Default)]
pub(crate) struct RequestContext<'a> {
    pub cookies: Option<&'a str>,
    pub credentials: Option<&'a (String, String)>,
    pub referrer: Option<&'a str>,
    /// Replaces the client's own User-Agent, on every request of the download.
    pub user_agent: Option<&'a str>,
    /// For other sites that redirects lead to.
    pub logins: Option<&'a Logins>,
}

/// The logins a download may use where its redirects lead. Each is sent only to
/// the site it was entered for, and only if that site asks: a signed address
/// may be refused when a login comes with it.
#[derive(Clone, Default)]
pub(crate) struct Logins {
    /// Entered for this download, for one origin.
    pub entered: Option<(url::Origin, String, String)>,
    pub saved: Vec<SiteCredential>,
}

impl Logins {
    fn for_url(&self, url: &url::Url) -> Option<(&str, &str)> {
        if let Some((origin, username, password)) = &self.entered {
            if *origin == url.origin() {
                return Some((username, password));
            }
        }
        // A redirect may be forged on the way: without encryption, send only a
        // login that was saved for that.
        self.saved
            .iter()
            .filter(|login| url.scheme() == "https" || login.protocol.eq_ignore_ascii_case("http"))
            .filter(|login| login.matches_url(url.as_str()))
            .min_by_key(|login| credential_rank(login))
            .map(|login| (login.username.as_str(), login.password.as_str()))
    }
}

/// Orders the logins that match an address: one saved for a subdomain goes
/// before its parent domain's, and an exact name before a wildcard.
/// One saved for the protocol goes before one for any.
pub(crate) fn credential_rank(credential: &SiteCredential) -> (std::cmp::Reverse<usize>, bool, bool) {
    let host = credential.domain.trim_start_matches("*.");
    (std::cmp::Reverse(host.len()), host.len() != credential.domain.len(), credential.protocol == "any")
}

/// The error for a 401 or 403 answer. After a redirect it may be another site
/// than the download's own that asks for a login.
pub(crate) fn login_required(response: &Response, original: &str) -> DlmanError {
    let status = response.status().as_u16();
    let mut url = response.url().clone();
    // The rest of a signed address is a secret.
    url.set_query(None);
    url.set_fragment(None);
    let elsewhere = status == 401 && http_url(original).is_ok_and(|original| original.origin() != url.origin());
    let address = if elsewhere { url.to_string() } else { original.to_owned() };
    let domain = url::Url::parse(&address)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_string());
    DlmanError::AuthenticationRequired { domain, url: address, status }
}

/// A cookie set by a redirect. Some sites check that it comes back.
#[derive(Clone)]
struct RedirectCookie {
    name: String,
    value: String,
    domain: String,
    subdomains: bool,
    secure: bool,
    /// Sent to delete an earlier cookie.
    expired: bool,
}

impl RedirectCookie {
    fn parse(value: &header::HeaderValue, url: &url::Url) -> Option<Self> {
        let host = url.host_str()?.to_ascii_lowercase();
        let mut parts = value.to_str().ok()?.split(';');
        let (name, value) = parts.next()?.split_once('=')?;
        let mut cookie = Self {
            name: name.trim().to_owned(),
            value: value.trim().to_owned(),
            domain: host.clone(),
            subdomains: false,
            secure: false,
            expired: false,
        };
        let mut max_age = None;
        for attribute in parts {
            let (key, value) = attribute.split_once('=').unwrap_or((attribute, ""));
            match key.trim().to_ascii_lowercase().as_str() {
                "secure" => cookie.secure = true,
                "max-age" => max_age = value.trim().parse::<i64>().ok().or(max_age),
                // Older servers write "01-Jan-1970".
                "expires" => {
                    // The day of the week is often wrong.
                    let date = value.rsplit(',').next().unwrap_or("").trim().replace('-', " ");
                    cookie.expired = chrono::DateTime::parse_from_rfc2822(&date)
                        .is_ok_and(|date| date < chrono::Utc::now());
                }
                "domain" => {
                    let domain = value.trim().trim_start_matches('.').to_ascii_lowercase();
                    if domain != host {
                        let parent = domain.contains('.') && host.ends_with(&format!(".{domain}"));
                        if !parent || url.domain().is_none() {
                            return None;
                        }
                    }
                    cookie.subdomains = url.domain().is_some();
                    cookie.domain = domain;
                }
                _ => {}
            }
        }
        cookie.expired = max_age.map_or(cookie.expired, |seconds| seconds <= 0);
        (!cookie.name.is_empty()).then_some(cookie)
    }

    fn applies(&self, url: &url::Url) -> bool {
        let Some(host) = url.host_str().map(str::to_ascii_lowercase) else { return false };
        (!self.secure || url.scheme() == "https")
            && (host == self.domain || self.subdomains && host.ends_with(&format!(".{}", self.domain)))
    }
}

/// The Cookie header for `url`: the download's `own` cookies, where they may be
/// sent, and those that redirects have set or changed.
fn cookie_header(set: &[RedirectCookie], url: &url::Url, own: Option<&str>) -> Option<String> {
    let set: Vec<_> = set.iter().filter(|cookie| cookie.applies(url)).collect();
    if set.is_empty() {
        return own.map(str::to_owned);
    }
    let kept = own.into_iter().flat_map(|own| own.split(';')).map(str::trim).filter(|pair| {
        let name = pair.split('=').next().unwrap_or("").trim();
        !pair.is_empty() && set.iter().all(|cookie| cookie.name != name)
    });
    let pairs: Vec<String> = kept
        .map(str::to_owned)
        .chain(set.iter().map(|cookie| format!("{}={}", cookie.name, cookie.value)))
        .collect();
    Some(pairs.join("; "))
}

pub fn valid_user_agent(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= 2048 && header::HeaderValue::from_str(value).is_ok()
}

/// The client must have automatic redirects disabled. Secrets are applied only
/// to the original origin, and never restored after crossing an origin boundary.
pub async fn send_scoped(
    client: &Client,
    method: Method,
    value: &str,
    cookies: Option<&str>,
    credentials: Option<&(String, String)>,
    referrer: Option<&str>,
    range: Option<&str>,
    if_range: Option<&str>,
) -> Result<Response, DlmanError> {
    let context = RequestContext { cookies, credentials, referrer, ..Default::default() };
    let start = Address::new(http_url(value)?, true);
    follow(client, method, start, context, range, if_range).await.map(|(response, _)| response)
}

/// An address and whether the original origin's secrets may be sent there.
#[derive(Clone)]
struct Address {
    url: url::Url,
    secrets_allowed: bool,
    /// Set by the redirects that led here.
    cookies: Vec<RedirectCookie>,
    /// Whether this site has asked for a login.
    login: bool,
}

impl Address {
    fn new(url: url::Url, secrets_allowed: bool) -> Self {
        Self { url, secrets_allowed, cookies: Vec::new(), login: false }
    }
}

/// Send a request from `start`, returning the answer and where it came from.
async fn follow(
    client: &Client,
    method: Method,
    start: Address,
    context: RequestContext<'_>,
    range: Option<&str>,
    if_range: Option<&str>,
) -> Result<(Response, Address), DlmanError> {
    /// More would be an attack or a mistake.
    const MOST_COOKIES: usize = 30;
    let Address { mut url, mut secrets_allowed, mut cookies, mut login } = start;
    let origin = url.origin();
    for hop in 0..=10 {
        let mut request = client
            .request(method.clone(), url.clone())
            .header(header::ACCEPT_ENCODING, "identity");
        if let Some(user_agent) = context.user_agent.filter(|value| valid_user_agent(value)) {
            request = request.header(header::USER_AGENT, user_agent);
        }
        let own_cookies = context.cookies.filter(|_| secrets_allowed);
        if let Some(cookies) = cookie_header(&cookies, &url, own_cookies) {
            request = request.header(header::COOKIE, cookies);
        }
        let known_login = context.logins.and_then(|logins| logins.for_url(&url)).filter(|_| !secrets_allowed);
        let credentials = if secrets_allowed {
            context.credentials.map(|(username, password)| (username.as_str(), password.as_str()))
        } else {
            known_login.filter(|_| login)
        };
        if let Some((username, password)) = credentials {
            request = request.basic_auth(username, Some(password));
        }
        if let Some(source) = context.referrer.and_then(|source| http_url(source).ok()) {
            if !(source.scheme() == "https" && url.scheme() == "http") {
                let referer = if source.origin() == url.origin() {
                    source.to_string()
                } else {
                    format!("{}/", source.origin().ascii_serialization())
                };
                request = request.header(header::REFERER, referer);
            }
        }
        if let Some(range) = range {
            request = request.header(header::RANGE, range);
        }
        if let Some(validator) = if_range {
            request = request.header(header::IF_RANGE, validator);
        }
        let response = request
            .send()
            .await
            .map_err(|error| DlmanError::Network(error.without_url()))?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED && known_login.is_some() && !login {
            login = true;
            continue;
        }
        if !response.status().is_redirection() {
            return Ok((response, Address { url, secrets_allowed, cookies, login }));
        }
        if hop == 10 {
            return Err(invalid("Too many download redirects."));
        }
        for value in response.headers().get_all(header::SET_COOKIE) {
            let Some(cookie) = RedirectCookie::parse(value, &url) else { continue };
            cookies.retain(|other| other.name != cookie.name || other.domain != cookie.domain);
            if !cookie.expired && cookies.len() < MOST_COOKIES {
                cookies.push(cookie);
            }
        }
        // Many servers send the bytes of a name as they are.
        let location: String = response
            .headers()
            .get(header::LOCATION)
            .ok_or_else(|| invalid("Download redirect has no valid Location."))?
            .as_bytes()
            .iter()
            .map(|byte| if byte.is_ascii() { char::from(*byte).to_string() } else { format!("%{byte:02X}") })
            .collect();
        let next = url
            .join(&location)
            .map_err(|_| invalid("Download redirect has an invalid URL."))?;
        http_url(next.as_str())?;
        if url.scheme() == "https" && next.scheme() == "http" {
            return Err(invalid("Download redirected from HTTPS to HTTP."));
        }
        secrets_allowed &= next.origin() == origin;
        login &= next.origin() == url.origin();
        url = next;
    }
    Err(invalid("Too many download redirects."))
}

/// Where one download's requests go, remembering where its redirects lead.
///
/// Following the redirects again for every range costs a round trip each, and a
/// redirector that balances mirrors would answer each range from another copy
/// whose validators differ. Once an address has served the file, all ranges use
/// it, until it stops working (signed links expire) and is resolved again.
pub(crate) struct Route {
    original: String,
    resolved: std::sync::RwLock<Option<Address>>,
    /// Consecutive answers of the resolved address that it is busy or broken.
    busy: std::sync::atomic::AtomicU32,
}

impl Route {
    pub fn new(original: &str) -> Self {
        Self { original: original.to_owned(), resolved: Default::default(), busy: Default::default() }
    }

    /// Continue a saved download at the address that served its data, or start
    /// a new one where its details were found. Only an address on another origin
    /// is reused; it never receives secrets.
    pub fn resuming(original: &str, served_by: Option<&str>) -> Self {
        let resolved = served_by
            .and_then(|value| http_url(value).ok())
            .filter(|url| http_url(original).is_ok_and(|original| {
                original.origin() != url.origin()
                    && !(original.scheme() == "https" && url.scheme() == "http")
            }))
            .map(|url| Address::new(url, false));
        Self { original: original.to_owned(), resolved: std::sync::RwLock::new(resolved), busy: Default::default() }
    }

    fn resolved(&self) -> Option<Address> {
        self.resolved.read().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    fn remember(&self, address: Address) {
        if self.resolved().is_none() && http_url(&self.original).is_ok_and(|url| url == address.url) {
            return; // Not redirected.
        }
        *self.resolved.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(address);
    }

    pub async fn send(
        &self,
        client: &Client,
        method: Method,
        context: RequestContext<'_>,
        range: Option<&str>,
        if_range: Option<&str>,
    ) -> Result<Response, DlmanError> {
        /// Busy answers in a row after which the link may know a better address.
        const PATIENCE: u32 = 3;
        use std::sync::atomic::Ordering::Relaxed;
        // The first request of a download continues nothing yet. An address that
        // was resolved before it may be used, but the link itself decides.
        let opening = if_range.is_none() && matches!(range, None | Some("bytes=0-"));
        let failed = match self.resolved() {
            None => None,
            Some(address) => {
                match follow(client, method.clone(), address, context, range, if_range).await {
                    Ok((response, address)) if continues(&response, range, if_range) => {
                        self.busy.store(0, Relaxed);
                        self.remember(address);
                        return Ok(response);
                    }
                    // A busy server is not a reason to look for another one,
                    // unless it stays that way.
                    Ok((response, _)) if !opening && may_clear(response.status())
                        && self.busy.fetch_add(1, Relaxed) < PATIENCE =>
                    {
                        return Ok(response);
                    }
                    failed => Some(failed.map(|(response, _)| response)),
                }
            }
        };
        let start = Address::new(http_url(&self.original)?, true);
        let fresh = follow(client, method, start, context, range, if_range).await;
        let Some(failed) = failed else {
            let (response, address) = fresh?;
            if response.status().is_success() { self.remember(address); }
            return Ok(response);
        };
        // It ignores ranges, but it has the file.
        let usable = failed.as_ref().is_ok_and(|response| {
            let etag = response.headers().get(header::ETAG).and_then(|value| value.to_str().ok());
            validate_response(response).is_ok() && (if_range.is_none() || strong_etag(etag) == if_range)
        });
        // Accept a newly resolved address only if it can continue this file.
        match fresh {
            Ok((response, address)) if continues(&response, range, if_range) => {
                self.remember(address);
                Ok(response)
            }
            Ok((response, address)) if opening && response.status().is_success() => {
                self.remember(address);
                Ok(response)
            }
            fresh if opening && !failed.as_ref().is_ok_and(|response| response.status().is_success()) => {
                fresh.map(|(response, _)| response)
            }
            // The link could not tell where to go now, so it is asked again.
            Ok((response, _)) if !usable && may_clear(response.status()) => Ok(response),
            Err(error @ DlmanError::Network(_)) if !usable => Err(error),
            _ => failed,
        }
    }
}

/// Whether a server that answers this way may answer differently soon.
fn may_clear(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 425 | 429) || status.is_server_error()
}

/// Whether a response from another address is the requested part of the same file.
fn continues(response: &Response, range: Option<&str>, if_range: Option<&str>) -> bool {
    let expected = if range.is_some() { reqwest::StatusCode::PARTIAL_CONTENT } else { reqwest::StatusCode::OK };
    let etag = response.headers().get(header::ETAG).and_then(|v| v.to_str().ok());
    response.status() == expected && (if_range.is_none() || strong_etag(etag) == if_range)
}

pub fn validate_response(response: &Response) -> Result<(), DlmanError> {
    validate_response_for_file(response, false)
}

pub fn expects_html(filename: &str) -> bool {
    let filename = filename.to_ascii_lowercase();
    filename.ends_with(".html") || filename.ends_with(".htm") || filename.ends_with(".xhtml")
}

pub fn validate_response_for_file(response: &Response, allow_html: bool) -> Result<(), DlmanError> {
    let status = response.status();
    if !status.is_success() {
        return Err(DlmanError::ServerError {
            status: status.as_u16(),
            message: "Download address returned an error; partial data was preserved.".into(),
        });
    }
    if response
        .headers()
        .get(header::CONTENT_ENCODING)
        .is_some_and(|v| !v.as_bytes().eq_ignore_ascii_case(b"identity") && !stored_encoding(v, response))
    {
        return Err(invalid(
            "Encoded download responses cannot safely resume partial data.",
        ));
    }
    if !allow_html
        && !is_attachment(response)
        && response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                let mime = v.split(';').next().unwrap_or("").trim();
                mime.eq_ignore_ascii_case("text/html")
                    || mime.eq_ignore_ascii_case("application/xhtml+xml")
            })
    {
        return Err(invalid(
            "The address returned an HTML page. Obtain a fresh file download link.",
        ));
    }
    Ok(())
}

/// Whether the server says that this is a file to save. Scripts often do so
/// without changing the content type, which is then that of a web page.
fn is_attachment(response: &Response) -> bool {
    header_string(response.headers(), header::CONTENT_DISPOSITION).is_some_and(|value| {
        value.trim_start().get(..10).is_some_and(|kind| kind.eq_ignore_ascii_case("attachment"))
            || crate::filename::filename_from_content_disposition(&value).is_some_and(|name| !expects_html(&name))
    })
}

/// Whether an encoding describes the stored file, not a transformation made for
/// this response: many servers label `.tar.gz` files `Content-Encoding: gzip`.
/// Their bytes are the file, so they can be saved, split and resumed as usual.
fn stored_encoding(encoding: &header::HeaderValue, response: &Response) -> bool {
    let extensions: &[&str] = match encoding.to_str().unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "gzip" | "x-gzip" => &["gz", "tgz", "svgz", "gzip"],
        "br" => &["br"],
        "zstd" => &["zst", "tzst"],
        "compress" | "x-compress" => &["z", "taz"],
        _ => return false,
    };
    let compressed = |name: &str| {
        name.rsplit_once('.').is_some_and(|(_, extension)| {
            extensions.iter().any(|known| extension.eq_ignore_ascii_case(known))
        })
    };
    let headers = response.headers();
    compressed(response.url().path())
        || header_string(headers, header::CONTENT_DISPOSITION)
            .is_some_and(|value| compressed(value.trim_end_matches(['"', ' ', ';'])))
        || headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).is_some_and(|value| {
            let mime = value.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
            extensions.contains(&"gz") && matches!(mime.as_str(), "application/gzip" | "application/x-gzip")
        })
}

/// A header's text. Servers send names as raw UTF-8 or Latin-1, which
/// `HeaderValue::to_str` refuses.
pub(crate) fn header_string(headers: &header::HeaderMap, name: header::HeaderName) -> Option<String> {
    let bytes = headers.get(name)?.as_bytes();
    Some(match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => bytes.iter().map(|byte| *byte as char).collect(),
    })
}

fn header_text(response: &Response, name: header::HeaderName) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

async fn bounded_body(response: Response, expected: usize) -> Result<Vec<u8>, DlmanError> {
    let mut body = Vec::with_capacity(expected);
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| DlmanError::Network(error.without_url()))?;
        if chunk.len() > expected - body.len() {
            return Err(invalid(
                "Server sent more bytes than the requested verification range.",
            ));
        }
        body.extend_from_slice(&chunk);
    }
    if body.len() != expected {
        return Err(invalid("Server truncated the verification range."));
    }
    Ok(body)
}

/// Select bounded samples across the retained data, without sampling gaps.
pub(crate) fn partial_samples(
    segments: &[Segment],
) -> Result<Vec<(u32, u64, u64, u64)>, DlmanError> {
    let retained = segments.iter().try_fold(0u64, |total, segment| {
        total
            .checked_add(segment.downloaded)
            .ok_or_else(|| invalid("Invalid partial segment size."))
    })?;
    let mut samples = Vec::new();
    if retained == 0 {
        return Ok(samples);
    }
    for position in [0, retained / 2, retained - 1] {
        let mut offset = position;
        for segment in segments {
            if offset < segment.downloaded {
                let length = segment.downloaded.min(4096);
                let local = offset.min(segment.downloaded - length);
                let sample = (segment.index, segment.start, local, length);
                if !samples.contains(&sample) {
                    samples.push(sample);
                }
                break;
            }
            offset -= segment.downloaded;
        }
    }
    Ok(samples)
}

async fn compare_sample(
    response: Response,
    path: &Path,
    local: u64,
    length: u64,
) -> Result<(), DlmanError> {
    let remote = bounded_body(response, length as usize).await?;
    let mut file = tokio::fs::File::open(path).await?;
    file.seek(std::io::SeekFrom::Start(local)).await?;
    let mut local_bytes = vec![0; length as usize];
    file.read_exact(&mut local_bytes).await?;
    if local_bytes != remote {
        return Err(invalid(
            "Replacement bytes do not match the saved file. Partial data was preserved.",
        ));
    }
    Ok(())
}

/// Read-only verification shared with address refresh. Sampling establishes
/// compatibility with saved bytes, not a complete proof of file identity.
pub(crate) struct PartialVerification<'a> {
    pub client: &'a Client,
    pub route: &'a Route,
    pub context: RequestContext<'a>,
    pub allow_html: bool,
}

impl PartialVerification<'_> {
    /// `base` is the file offset of the segment's first byte: zero for a part
    /// file, the segment start for an in-place file.
    pub async fn verify(
        &self,
        path: &Path,
        base: u64,
        segment: &Segment,
        total: u64,
        mut etag: Option<String>,
    ) -> Result<Option<String>, DlmanError> {
        for (_, start, local, length) in partial_samples(std::slice::from_ref(segment))? {
            let absolute = start
                .checked_add(local)
                .ok_or_else(|| invalid("Invalid segment offset."))?;
            let end = absolute
                .checked_add(length - 1)
                .ok_or_else(|| invalid("Invalid segment offset."))?;
            let response = self.route.send(
                self.client,
                Method::GET,
                self.context,
                Some(&format!("bytes={absolute}-{end}")),
                strong_etag(etag.as_deref()),
            )
            .await?;
            validate_response_for_file(&response, self.allow_html)?;
            if response.status() != reqwest::StatusCode::PARTIAL_CONTENT {
                return Err(invalid(
                    "Server ignored the byte range; partial data was preserved.",
                ));
            }
            let range = header_text(&response, header::CONTENT_RANGE)
                .ok_or_else(|| invalid("Missing Content-Range in verification response."))?;
            if parse_content_range(&range)? != (absolute, end, total) {
                return Err(invalid(
                    "Server returned a different verification range or file size.",
                ));
            }
            let actual = header_text(&response, header::ETAG);
            if let (Some(expected), Some(actual)) =
                (strong_etag(etag.as_deref()), strong_etag(actual.as_deref()))
            {
                if expected != actual {
                    return Err(invalid(
                        "Download resource changed; partial data was preserved.",
                    ));
                }
            }
            if strong_etag(actual.as_deref()).is_some() {
                etag = actual;
            }
            let offset = base
                .checked_add(local)
                .ok_or_else(|| invalid("Invalid segment offset."))?;
            compare_sample(response, path, offset, length).await?;
        }
        Ok(etag)
    }
}

pub(crate) async fn verify_candidate(
    client: &Client,
    mut download: Download,
    candidate: RefreshCandidate,
    cache_dir: &Path,
    credentials: Option<&(String, String)>,
    logins: Option<&Logins>,
) -> Result<Download, DlmanError> {
    if !ordinary_url(&candidate.url) {
        return Err(invalid("Refresh supports ordinary HTTP(S) file URLs only."));
    }
    // Reconcile files without writing to disk or changing persistent progress.
    let mut retained = 0u64;
    let in_place = super::scratch::existing_layout(cache_dir, download.id, &download.segments)
        .await?
        == Some(super::scratch::Layout::InPlace);
    if in_place {
        // Ranges share one file, so only checkpointed progress is retained.
        let path = super::scratch::in_place_path(cache_dir, download.id);
        let length = tokio::fs::symlink_metadata(&path).await?.len();
        for segment in &download.segments {
            if segment.end < segment.start || segment.is_unknown_size() || segment.end >= length {
                return Err(invalid("Saved segment boundaries are inconsistent."));
            }
            retained = retained
                .checked_add(segment.downloaded)
                .ok_or_else(|| invalid("Invalid partial segment size."))?;
        }
    }
    for segment in download.segments.iter_mut().filter(|_| !in_place) {
        if segment.end < segment.start {
            return Err(invalid("Saved segment boundaries are inconsistent."));
        }
        let path = super::scratch::part_path(cache_dir, download.id, segment.index);
        let length = match tokio::fs::metadata(&path).await {
            Ok(meta) if meta.is_file() => meta.len(),
            Ok(_) => return Err(invalid("A partial segment is not a regular file.")),
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && segment.downloaded == 0
                    && !segment.complete =>
            {
                0
            }
            Err(_) => {
                return Err(invalid(
                    "Required partial segment files are missing or unreadable.",
                ))
            }
        };
        if length < segment.downloaded || (!segment.is_unknown_size() && length > segment.size()) {
            return Err(invalid(
                "Partial segment lengths are inconsistent; files were preserved.",
            ));
        }
        // Compatibility samples cannot establish that the original response reached EOF.
        segment.complete &= length == segment.downloaded
            && (segment.is_unknown_size() || length == segment.size());
        // Bytes past the saved progress were never synced; resuming drops them.
        retained = retained
            .checked_add(segment.downloaded)
            .ok_or_else(|| invalid("Invalid partial segment size."))?;
    }
    if retained == 0 && download.downloaded > 0 {
        return Err(invalid(
            "Required partial data is missing; the download was not restarted.",
        ));
    }
    let mut samples = partial_samples(&download.segments)?;
    if retained == 0 {
        samples.push((0, 0, 0, 1));
    }
    let mut total = None;
    let mut etag: Option<String> = None;
    let mut last_modified = None;
    let user_agent = candidate.user_agent.clone().or(download.user_agent.take());
    let mut final_url = None;
    let mut supports_range = false;
    for (index, start, local, length) in samples {
        let absolute = start
            .checked_add(local)
            .ok_or_else(|| invalid("Invalid segment offset."))?;
        let end = absolute
            .checked_add(length - 1)
            .ok_or_else(|| invalid("Invalid segment offset."))?;
        let range = format!("bytes={absolute}-{end}");
        let context = RequestContext {
            cookies: candidate.cookies.as_deref(),
            credentials,
            referrer: candidate.source_page_url.as_deref(),
            user_agent: user_agent.as_deref(),
            logins,
        };
        let start = Address::new(http_url(&candidate.url)?, true);
        let (response, _) = follow(client, Method::GET, start, context, Some(&range), None).await?;
        validate_response_for_file(&response, expects_html(&download.filename))?;
        let response_etag = header_text(&response, header::ETAG);
        for previous in [
            if retained > 0 {
                download.etag.as_deref()
            } else {
                None
            },
            etag.as_deref(),
        ] {
            if let (Some(old), Some(new)) =
                (strong_etag(previous), strong_etag(response_etag.as_deref()))
            {
                if old != new {
                    return Err(invalid(
                        "The replacement file has a different ETag; partial data was preserved.",
                    ));
                }
            }
        }
        let found_total;
        if response.status() == reqwest::StatusCode::PARTIAL_CONTENT {
            let value = header_text(&response, header::CONTENT_RANGE)
                .ok_or_else(|| invalid("Missing Content-Range in verification response."))?;
            let (actual_start, actual_end, actual_total) = parse_content_range(&value)?;
            if (actual_start, actual_end) != (absolute, end) {
                return Err(invalid("Server returned a different verification range."));
            }
            found_total = Some(actual_total);
            supports_range = true;
        } else if retained == 0 && response.status() == reqwest::StatusCode::OK {
            found_total = response.content_length();
        } else {
            return Err(invalid(
                "Server ignored the byte range; partial data was preserved.",
            ));
        }
        if retained > 0
            && (found_total.is_none()
                || download.size.is_some_and(|size| Some(size) != found_total)
                || total.is_some_and(|size| Some(size) != found_total))
        {
            return Err(invalid(
                "Replacement file size differs from the saved download.",
            ));
        }
        total = found_total;
        final_url = Some(response.url().to_string());
        // A weak/missing validator must never erase a previously observed
        // strong validator: later samples must remain consistent with it.
        if strong_etag(etag.as_deref()).is_none() || strong_etag(response_etag.as_deref()).is_some()
        {
            etag = response_etag.or(etag);
        }
        last_modified = header_text(&response, header::LAST_MODIFIED).or(last_modified);
        if retained == 0 && supports_range {
            bounded_body(response, 1).await?;
        } else if retained > 0 {
            let (path, offset) = if in_place {
                (super::scratch::in_place_path(cache_dir, download.id), absolute)
            } else {
                (super::scratch::part_path(cache_dir, download.id, index), local)
            };
            compare_sample(response, &path, offset, length).await?;
        }
    }
    if let Some(total) = total {
        // Ranges are numbered in the order they were split off, not by position.
        download.segments.sort_by_key(|segment| segment.start);
        let mut expected_start = 0;
        for segment in &mut download.segments {
            if segment.start != expected_start {
                return Err(invalid("Saved segment layout is inconsistent."));
            }
            if segment.is_unknown_size() {
                if segment.start != 0 || retained > total {
                    return Err(invalid(
                        "Saved segment layout does not match the replacement.",
                    ));
                }
                segment.end = total.saturating_sub(1);
                segment.complete &= segment.downloaded == total;
            }
            expected_start = segment
                .end
                .checked_add(1)
                .ok_or_else(|| invalid("Invalid segment boundary."))?;
        }
        if !download.segments.is_empty() && expected_start != total {
            return Err(invalid(
                "Saved segment layout does not match the replacement size.",
            ));
        }
    }
    download.url = candidate.url;
    download.final_url = final_url;
    download.source_page_url = candidate.source_page_url.or(download.source_page_url);
    download.cookies = candidate.cookies;
    download.user_agent = user_agent;
    download.etag = etag;
    download.last_modified = last_modified;
    download.supports_range = supports_range;
    download.size = total;
    download.downloaded = retained;
    download.segment_cache_dir = Some(cache_dir.to_path_buf());
    download.status = DownloadStatus::Paused;
    download.error = None;
    download.retry_count = 0;
    Ok(download)
}

#[cfg(test)]
#[path = "refresh_tests.rs"]
mod tests;
