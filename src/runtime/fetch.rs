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

/// HTTPS only, for every hop: a redirect to plain HTTP is refused before it is requested, so a
/// signed download location never crosses the network in the clear. `timeout` covers the whole
/// download, every redirect included.
pub fn config(timeout: Duration) -> ureq::config::ConfigBuilder<ureq::typestate::AgentScope> {
    // As for registry requests (see `oci::Client`): `ureq` and `ureq_proto` must stay below
    // trace under any logger, or signed redirect locations reach the log.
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

/// Where the redirect `location` from `from` leads: printable ASCII only (no controls, spaces
/// or other bytes a terminal could act on), HTTP(S) with a host and no userinfo, and without
/// dot segments, literal or percent-encoded. Backslashes are refused outright: the URL parser
/// reads them as `/` in HTTP(S) URLs, so they could hide a dot segment from the check. So is a
/// scheme without `//` (`https:../x`): the parser resolves it as a relative path when the scheme
/// matches, with the scheme hiding its first segment from the check.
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

/// Each GET or HEAD has one deadline across all its redirects. Check the caller's
/// deadline at each hop because cancellation can bring it forward during a request.
pub(super) fn hop_timeout(deadline: Option<Instant>) -> Result<Option<Duration>, String> {
    let deadline = deadline.into_iter().chain(crate::process::deadline()).min();
    let remaining = deadline.map(|at| at.saturating_duration_since(Instant::now()));
    if remaining == Some(Duration::ZERO) {
        return Err(ureq::Error::Timeout(ureq::Timeout::Global).to_string());
    }
    Ok(remaining)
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
    // Refused before anything is asked for.
    if expect.size.is_some_and(|size| size > expect.limit) {
        return Err(Error::TooLarge { limit: expect.limit });
    }
    let deadline = config.timeouts().global.map(|t| Instant::now() + t);
    let max_redirects = MAX_REDIRECTS.min(config.max_redirects());
    let agent = ureq::Agent::with_parts(config, connector, ureq::unversioned::resolver::DefaultResolver::default());
    let mut target = url::Url::parse(url).map_err(|_| Error::Download(BAD_REDIRECT.into()))?;
    let mut redirects = 0;
    let resp = loop {
        let remaining = hop_timeout(deadline).map_err(Error::Download)?;
        let resp = agent
            .get(target.as_str())
            .config()
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(remaining)
            .build()
            .call()
            .map_err(|e| Error::Download(download_err(e)))?;
        let status = resp.status();
        if !status.is_redirection() || status == 304 {
            break resp;
        }
        if redirects == max_redirects {
            return Err(Error::Download(ureq::Error::TooManyRedirects.to_string()));
        }
        let Some(location) = resp.headers().get("Location") else {
            return Err(Error::Download("download redirect has no location".into()));
        };
        target = redirect_target(&target, location.as_bytes()).ok_or_else(|| Error::Download(BAD_REDIRECT.into()))?;
        redirects += 1;
        // Dropped unread: the connection closes instead of downloading a body nobody uses.
        drop(resp);
    };
    // Only 200 is the whole archive: no `Range` was sent, so a 206 is part of one and a 204 none.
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
