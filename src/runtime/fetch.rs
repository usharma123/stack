//! Downloads: HTTPS only for every hop, streamed to a file and never held in memory, with the
//! SHA-256 and byte count taken as the bytes are written.
//!
//! A download is checked against what the caller expects before it is handed back: a size
//! limit enforced while reading (and against `Content-Length` before reading), then the exact
//! size and digest when the caller knows them. The file is unnamed (see [`download`]), so a
//! download that fails, or is dropped after a check refuses it, leaves nothing on disk.

use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::UdpSocket;
use std::path::Path;
use std::time::{Duration, Instant};

/// Most redirects one download follows.
pub const MAX_REDIRECTS: u32 = 5;
/// The static reason for any redirect location Stack will not follow; the location itself is
/// untrusted and never shown.
pub const BAD_REDIRECT: &str = "invalid download redirect location";

/// What a download must be. `limit` bounds the bytes read whatever else is known; `size` and
/// `sha256` are checked exactly once the body has been read.
#[derive(Debug, Clone, Copy)]
pub struct Expect<'a> {
    pub limit: u64,
    pub size: Option<u64>,
    /// Lowercase hex.
    pub sha256: Option<&'a str>,
}

impl Expect<'_> {
    /// Nothing but a byte limit.
    pub fn limit(limit: u64) -> Self {
        Expect { limit, size: None, sha256: None }
    }
}

/// What was downloaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetched {
    /// Lowercase hex.
    pub sha256: String,
    pub size: u64,
}

/// Why a download failed. None of these echoes a redirect location.
#[derive(Debug)]
pub enum Error {
    /// The request, a redirect or the connection failed.
    Download(String),
    /// The server answered with this HTTP status instead of 200 (after any redirects).
    Status(u16),
    /// More than [`Expect::limit`] bytes were offered or sent.
    TooLarge { limit: u64 },
    /// The body was not the size expected (sent or announced).
    Size { expected: u64, actual: u64 },
    /// The body's SHA-256 is not the one expected.
    Digest { expected: String, actual: String },
    /// The download could not be written or read back.
    Io(std::io::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Download(why) => f.write_str(why),
            Error::Status(code) => write!(f, "http status: {code}"),
            Error::TooLarge { limit } => write!(f, "archive exceeds {}", bytes(*limit)),
            Error::Size { expected, actual } => write!(f, "download is {actual} bytes, expected {expected}"),
            Error::Digest { expected, actual } => write!(f, "download has SHA-256 {actual}, expected {expected}"),
            Error::Io(e) => write!(f, "{e}"),
        }
    }
}

/// `256 MiB` for a whole number of MiB, else the byte count.
fn bytes(n: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    if n >= MIB && n.is_multiple_of(MIB) {
        format!("{} MiB", n / MIB)
    } else {
        format!("{n} bytes")
    }
}

/// HTTPS only, for every hop: a redirect to plain HTTP is refused before it is requested. `timeout`
/// covers the whole download, every redirect included.
pub fn config(timeout: Duration) -> ureq::config::ConfigBuilder<ureq::typestate::AgentScope> {
    ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .timeout_connect(Some(Duration::from_secs(30)))
        .https_only(true)
}

/// Downloads `url` into a new unnamed file in `dir` (which must exist), checked against
/// `expect`, and returns it positioned at its start. Nothing is left in `dir` if it fails, or
/// once the file is dropped.
pub fn download(url: &str, config: ureq::config::Config, dir: &Path, expect: &Expect) -> Result<(File, Fetched), Error> {
    download_via(url, config, crate::oci::bounded_connector(), dir, expect)
}

/// [`download`] through `connector` (tests stand in for TLS with it).
pub fn download_via(
    url: &str,
    config: ureq::config::Config,
    connector: impl ureq::unversioned::transport::Connector<()>,
    dir: &Path,
    expect: &Expect,
) -> Result<(File, Fetched), Error> {
    let mut file = tempfile::tempfile_in(dir).map_err(Error::Io)?;
    let fetched = stream_via(url, config, connector, &mut file, expect)?;
    file.seek(SeekFrom::Start(0)).map_err(Error::Io)?;
    Ok((file, fetched))
}

/// Format a download error without echoing untrusted redirect `Location` headers.
pub(crate) fn download_err(e: ureq::Error) -> String {
    match e {
        ureq::Error::Protocol(err) if err.to_string().starts_with("location header is malformed:") => BAD_REDIRECT.into(),
        ureq::Error::BadUri(_) | ureq::Error::RequireHttpsOnly(_) => BAD_REDIRECT.into(),
        other => other.to_string(),
    }
}

/// Where the redirect `location` from `from` leads: printable ASCII only (no controls, spaces or
/// other bytes a terminal could act on), HTTP(S) with a host and no userinfo, and without dot
/// segments, literal or percent-encoded. Backslashes are refused outright. So is a scheme without
/// `//` (`https:../x`): the parser resolves it as a relative path when the scheme matches, with the
/// scheme hiding its first segment from the check.
pub(crate) fn redirect_target(from: &url::Url, location: &[u8]) -> Option<url::Url> {
    if location.is_empty() || !location.iter().all(|b| b.is_ascii_graphic() && *b != b'\\') {
        return None;
    }
    let location = std::str::from_utf8(location).ok()?;
    if let Some((scheme, rest)) = location.split_once(':') {
        let is_scheme = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
        if is_scheme && !rest.starts_with("//") {
            return None;
        }
    }
    let path = location.split(['?', '#']).next().unwrap_or_default();
    if path.split('/').any(|s| matches!(s.to_ascii_lowercase().as_str(), "." | ".." | "%2e" | "%2e%2e" | ".%2e" | "%2e.")) {
        return None;
    }
    let to = from.join(location).ok()?;
    (matches!(to.scheme(), "http" | "https") && to.host_str().is_some() && to.username().is_empty() && to.password().is_none())
        .then_some(to)
}

/// How long a server that cannot answer, or be looked up, for now is left alone before each time it
/// is asked again.
const RETRY_PAUSES: [Duration; 4] = [Duration::from_millis(500), Duration::from_secs(1), Duration::from_secs(2), Duration::from_secs(4)];

/// What the system's resolver says when a lookup fails with `code` (an `EAI_` constant).
fn lookup_failure(code: libc::c_int) -> String {
    unsafe { std::ffi::CStr::from_ptr(libc::gai_strerror(code)) }.to_string_lossy().into_owned()
}

/// Whether this machine has a route to other networks. Nothing is sent: connecting a UDP socket
/// only looks the route up.
pub(super) fn routed() -> bool {
    let reaches = |from: &str, to: &str| UdpSocket::bind(from).and_then(|socket| socket.connect(to)).is_ok();
    reaches("0.0.0.0:0", "192.0.2.1:9") || reaches("[::]:0", "[2001:db8::1]:9")
}

/// Within what time of the first request a failed lookup is tried again.
const LOOKUP_RETRY: Duration = Duration::from_secs(10);

/// Whether `e` is a host lookup that failed for now, on a machine that is not simply offline, and a
/// `pause` from now ends less than [`LOOKUP_RETRY`] after the first request at `began`.
fn unresolved(e: &ureq::Error, began: Instant, pause: Duration, routed: impl Fn() -> bool) -> bool {
    matches!(e, ureq::Error::Io(e) if e.to_string().ends_with(&lookup_failure(libc::EAI_AGAIN))) && began.elapsed() + pause < LOOKUP_RETRY && routed()
}

/// Each GET or HEAD has one deadline across all its redirects. Check the caller's deadline at each
/// hop.
pub(super) fn hop_timeout(deadline: Option<Instant>) -> Result<Option<Duration>, String> {
    let deadline = deadline.into_iter().chain(crate::process::deadline()).min();
    let remaining = deadline.map(|at| at.saturating_duration_since(Instant::now()));
    if remaining == Some(Duration::ZERO) {
        return Err(ureq::Error::Timeout(ureq::Timeout::Global).to_string());
    }
    Ok(remaining)
}

/// The response to `request` at `url` and the URL that gave it, after up to `max` checked
/// redirects, all by `deadline`; a redirect past those is returned as it is. A request that found
/// no connection in time is made once more, and one to a server that cannot answer for now (502,
/// 503 or 504, or its lookup is [`unresolved`]) after each of [`RETRY_PAUSES`] that leaves time for
/// it; its last answer stands if none follows, and without one the last error does. Each redirect
/// response is dropped unread. `no_location` is the error for a redirect that names no target, and
/// `routed` tells whether this machine has a route to other networks.
pub(super) fn follow(
    request: impl Fn(&str) -> ureq::RequestBuilder<ureq::typestate::WithoutBody>,
    url: &str,
    deadline: Option<Instant>,
    max: u32,
    no_location: &str,
    routed: impl Fn() -> bool,
) -> Result<(ureq::http::Response<ureq::Body>, url::Url), String> {
    let mut target = url::Url::parse(url).map_err(|_| BAD_REDIRECT)?;
    let mut redirects = 0;
    loop {
        let send = || {
            let remaining = hop_timeout(deadline)?;
            Ok::<_, String>(request(target.as_str()).config().max_redirects(0).http_status_as_error(false).timeout_global(remaining).build().call())
        };
        let connected = || match send()? {
            Err(ureq::Error::Timeout(ureq::Timeout::Connect)) => send(),
            result => Ok(result),
        };
        let began = Instant::now();
        let mut answer = connected()?;
        for pause in RETRY_PAUSES {
            let time = hop_timeout(deadline).is_ok_and(|left| left.is_none_or(|left| left > pause));
            let busy = answer.as_ref().map_or_else(|e| unresolved(e, began, pause, &routed), |resp| matches!(resp.status().as_u16(), 502..=504));
            if !time || !busy {
                break;
            }
            let asked = Instant::now();
            while asked.elapsed() < pause && !crate::process::cancelled() {
                std::thread::sleep(Duration::from_millis(50).min(pause.saturating_sub(asked.elapsed())));
            }
            let next = connected();
            if answer.is_ok() && !matches!(next, Ok(Ok(_))) {
                break;
            }
            answer = next?;
        }
        let resp = answer.map_err(download_err)?;
        let status = resp.status();
        if !status.is_redirection() || status == 304 || redirects == max {
            return Ok((resp, target));
        }
        let location = resp.headers().get("Location").ok_or(no_location)?;
        target = redirect_target(&target, location.as_bytes()).ok_or(BAD_REDIRECT)?;
        redirects += 1;
    }
}

/// Streams `url` into `out`, hashing and counting on the way. Follows up to [`MAX_REDIRECTS`]
/// redirects itself (fewer when `config`'s `max_redirects` is lower, none at 0), all within
/// `config`'s one overall timeout (cut short by this thread's deadline), dropping each redirect response unread rather than draining
/// its body. Every hop still goes through `config`, so its
/// HTTPS-only setting applies to each target. Checks the limit before the body is read (from
/// `Content-Length`) and while it is, then the exact size and digest.
pub fn stream_via(
    url: &str,
    config: ureq::config::Config,
    connector: impl ureq::unversioned::transport::Connector<()>,
    out: &mut impl Write,
    expect: &Expect,
) -> Result<Fetched, Error> {
    let limit = expect.size.map_or(expect.limit, |size| size.min(expect.limit));
    if expect.size.is_some_and(|size| size > expect.limit) {
        return Err(Error::TooLarge { limit: expect.limit });
    }
    let deadline = config.timeouts().global.map(|t| Instant::now() + t);
    let max_redirects = MAX_REDIRECTS.min(config.max_redirects());
    let agent = ureq::Agent::with_parts(config, connector, ureq::unversioned::resolver::DefaultResolver::default());
    let (resp, _) = follow(|url| agent.get(url), url, deadline, max_redirects, "download redirect has no location", routed).map_err(Error::Download)?;
    if resp.status().is_redirection() && resp.status() != 304 {
        return Err(Error::Download(ureq::Error::TooManyRedirects.to_string()));
    }
    if resp.status() != 200 {
        return Err(Error::Status(resp.status().as_u16()));
    }
    if let Some(announced) = resp.body().content_length() {
        if announced > expect.limit {
            return Err(Error::TooLarge { limit: expect.limit });
        }
        if let Some(size) = expect.size.filter(|size| *size != announced) {
            return Err(Error::Size { expected: size, actual: announced });
        }
    }
    let mut body = resp.into_body().into_reader().take(limit.saturating_add(1));
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match body.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(Error::Download(e.to_string())),
        };
        size += n as u64;
        if size > limit {
            return Err(match expect.size {
                Some(expected) if expected <= expect.limit => Error::Size { expected, actual: size },
                _ => Error::TooLarge { limit: expect.limit },
            });
        }
        hasher.update(&buf[..n]);
        out.write_all(&buf[..n]).map_err(Error::Io)?;
    }
    out.flush().map_err(Error::Io)?;
    if let Some(expected) = expect.size.filter(|expected| *expected != size) {
        return Err(Error::Size { expected, actual: size });
    }
    let sha256 = crate::hash::hex(&hasher.finalize());
    if let Some(expected) = expect.sha256.filter(|expected| !expected.eq_ignore_ascii_case(&sha256)) {
        return Err(Error::Digest { expected: expected.to_string(), actual: sha256 });
    }
    Ok(Fetched { sha256, size })
}

#[cfg(test)]
mod tests;
