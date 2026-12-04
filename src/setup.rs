//! `stack setup`: make the machine ready without installing anything by hand. Downloads the mise
//! release stack is tested against into stack's own data directory, verified by its SHA-256.

use crate::error::{io_error, Result, StackError};
use serde::Serialize;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The release CI runs the service scenarios against (see `.github/workflows/validate.yml`).
pub const MISE_VERSION: &str = "2026.9.18";

const DOWNLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
const MAX_ARCHIVE: u64 = 256 * 1024 * 1024;

/// Release asset and its SHA-256 for this platform. Linux uses the static musl build, like stack.
fn asset() -> Option<(&'static str, &'static str)> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some(("macos-arm64", "b3539de1a9823505269481b71d09a9cf86e141c63ebfc6101b3cf561766a83e8")),
        ("macos", "x86_64") => Some(("macos-x64", "e1fd0d0a7c93428cc4eaf61a0bdb26f0a50d4401283458c1182d3dcc6fb9b234")),
        ("linux", "aarch64") => Some(("linux-arm64-musl", "581eff012396884044ba97b9e30c446492d2ee40bbf78388eecc0fc17973856d")),
        ("linux", "x86_64") => Some(("linux-x64-musl", "f7530faed716ec24457609c0278618770a1b4b8f856b61686ac685c148e3ffd1")),
        _ => None,
    }
}

/// Where `stack setup` puts binaries: `$STACK_DATA_DIR/bin`, else the XDG data directory.
pub fn bin_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("STACK_DATA_DIR") {
        return PathBuf::from(dir).join("bin");
    }
    if let Some(dir) = std::env::var_os("XDG_DATA_HOME") {
        return PathBuf::from(dir).join("stack/bin");
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    home.join(".local/share/stack/bin")
}

/// Beside the managed mise once `stack setup` installed it (with `--force`, or because the mise
/// on PATH did not run): that mise goes first on PATH, ahead of the one it replaced.
const PREFER_MANAGED: &str = "mise.first";

/// Puts the managed mise on PATH, so every provider call, nested `mise` command and `stack exec`
/// child finds it: last, so a mise the user installed still wins, unless `stack setup` installed
/// it (see [`PREFER_MANAGED`]), when it goes first. Call before any thread starts.
pub fn use_managed_tools() {
    let dir = bin_dir();
    if !dir.join("mise").is_file() {
        return;
    }
    let paths: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    if let Some(joined) = managed_path(paths, &dir, dir.join(PREFER_MANAGED).is_file()).and_then(|p| std::env::join_paths(p).ok()) {
        std::env::set_var("PATH", joined);
    }
}

/// PATH entries with `dir` added: first when `first`, else last unless already there. `None`
/// when nothing changes.
fn managed_path(mut paths: Vec<PathBuf>, dir: &Path, first: bool) -> Option<Vec<PathBuf>> {
    if first {
        if paths.first().is_some_and(|p| p == dir) {
            return None;
        }
        paths.retain(|p| p != dir);
        paths.insert(0, dir.to_path_buf());
        return Some(paths);
    }
    if paths.iter().any(|p| p == dir) {
        return None;
    }
    paths.push(dir.to_path_buf());
    Some(paths)
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub mise: PathBuf,
    pub version: String,
    /// False when a usable mise was already on PATH.
    pub installed: bool,
    /// The installed mise goes first on PATH for Stack and the commands it runs, ahead of any
    /// other (true whenever `installed` is).
    pub first_on_path: bool,
}

/// Leaves a working mise alone unless `force`; otherwise installs the pinned release.
pub fn run(force: bool) -> Result<Report> {
    if !force {
        if let Some((path, version)) = find_on_path().and_then(|p| version(&p).map(|v| (p, v))) {
            let first_on_path = path.parent().is_some_and(|d| d == bin_dir()) && bin_dir().join(PREFER_MANAGED).is_file();
            return Ok(Report { mise: path, version, installed: false, first_on_path });
        }
    }
    let (platform, sha256) = asset().ok_or_else(|| {
        StackError::new("setup_unsupported", format!("no mise build for {}-{}", std::env::consts::OS, std::env::consts::ARCH))
            .hint(MISE_INSTALL_HINT)
    })?;
    let url = format!("https://github.com/jdx/mise/releases/download/v{MISE_VERSION}/mise-v{MISE_VERSION}-{platform}.tar.gz");
    let archive = download(&url)?;
    let path = install(&archive, sha256, &bin_dir())?;
    let version = version(&path).ok_or_else(|| {
        StackError::new("setup_failed", format!("{} was installed but does not run", path.display())).hint(MISE_INSTALL_HINT)
    })?;
    Ok(Report { mise: path, version, installed: true, first_on_path: true })
}

pub const MISE_INSTALL_HINT: &str = "run `stack setup` to download mise, or install it yourself: https://mise.jdx.dev";

/// The mise a bare `mise` command runs: the first executable on PATH.
fn find_on_path() -> Option<PathBuf> {
    find_on_path_from(Path::new(""))
}

/// The mise a bare `mise` command run in `dir` runs. A relative PATH entry, including the
/// empty one that means the working directory, is found under `dir`, as that command finds it.
pub fn find_on_path_from(dir: &Path) -> Option<PathBuf> {
    find_in(&std::env::var_os("PATH")?, dir)
}

/// The first file named `mise` in `paths` this process may run, as the OS searches them. A
/// directory named `mise` is skipped even with its search bits set, and so is a file whose
/// execute bits are all for someone else, as the OS skips both.
fn find_in(paths: &std::ffi::OsStr, dir: &Path) -> Option<PathBuf> {
    std::env::split_paths(paths)
        .map(|d| dir.join(d).join("mise"))
        .find(|p| p.is_file() && may_execute(p))
}

/// Whether `execve` would let this process run `path`: the kernel's own check, for this
/// process's user and groups and any ACL, not the mode bits alone.
#[cfg(unix)]
fn may_execute(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return false };
    // SAFETY: the path is NUL-terminated and only read; the id calls cannot fail.
    unsafe {
        // `access` checks the real ids, `execve` the effective ones. They are the same unless
        // stack runs set-id, and plain `access` works where a container's seccomp profile
        // refuses the `faccessat2` that `AT_EACCESS` needs on Linux.
        if libc::getuid() == libc::geteuid() && libc::getgid() == libc::getegid() {
            libc::access(path.as_ptr(), libc::X_OK) == 0
        } else {
            libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::X_OK, libc::AT_EACCESS) == 0
        }
    }
}

#[cfg(not(unix))]
fn may_execute(path: &Path) -> bool {
    crate::hash::is_executable(path)
}

fn version(mise: &Path) -> Option<String> {
    let out = Command::new(mise).arg("--version").stdin(Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).lines().next().unwrap_or_default().trim().to_string())
}

fn download(url: &str) -> Result<Vec<u8>> {
    download_with(url, download_config().build())
}

/// HTTPS only, for every hop: a redirect to plain HTTP is refused before it is requested, so a
/// signed download location never crosses the network in the clear.
fn download_config() -> ureq::config::ConfigBuilder<ureq::typestate::AgentScope> {
    // As for registry requests (see `oci::Client`): `ureq` and `ureq_proto` must stay below
    // trace under any logger, or signed redirect locations reach the log.
    ureq::Agent::config_builder()
        .timeout_global(Some(DOWNLOAD_TIMEOUT))
        .timeout_connect(Some(std::time::Duration::from_secs(30)))
        .https_only(true)
}

/// Most redirects one download follows.
const MAX_REDIRECTS: u32 = 5;
/// The static reason for any redirect location Stack will not follow; the location itself is
/// untrusted and never shown.
const BAD_REDIRECT: &str = "invalid download redirect location";

/// Format a download error without echoing untrusted redirect `Location` headers.
fn download_err(e: ureq::Error) -> String {
    match e {
        ureq::Error::Protocol(err)
            if err.to_string().starts_with("location header is malformed:") =>
        {
            BAD_REDIRECT.into()
        }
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
fn redirect_target(from: &url::Url, location: &[u8]) -> Option<url::Url> {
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
    (matches!(to.scheme(), "http" | "https")
        && to.host_str().is_some()
        && to.username().is_empty()
        && to.password().is_none())
    .then_some(to)
}

/// Follows up to [`MAX_REDIRECTS`] redirects itself, all within `config`'s one overall timeout,
/// dropping each redirect response unread rather than draining its body. Every hop still goes
/// through `config`, so its HTTPS-only setting applies to each target.
fn download_with(url: &str, config: ureq::config::Config) -> Result<Vec<u8>> {
    download_via(url, config, crate::oci::bounded_connector())
}

fn download_via(
    url: &str,
    config: ureq::config::Config,
    connector: impl ureq::unversioned::transport::Connector<()>,
) -> Result<Vec<u8>> {
    let fail = |why: String| {
        StackError::new("setup_failed", format!("cannot download {url}: {why}")).hint(MISE_INSTALL_HINT)
    };
    let deadline = config.timeouts().global.map(|t| std::time::Instant::now() + t);
    let agent = ureq::Agent::with_parts(
        config,
        connector,
        ureq::unversioned::resolver::DefaultResolver::default(),
    );
    let mut target = url::Url::parse(url).map_err(|_| fail(BAD_REDIRECT.into()))?;
    let mut redirects = 0;
    let resp = loop {
        let remaining = deadline.map(|d| d.saturating_duration_since(std::time::Instant::now()));
        if remaining == Some(std::time::Duration::ZERO) {
            return Err(fail(ureq::Error::Timeout(ureq::Timeout::Global).to_string()));
        }
        let resp = agent
            .get(target.as_str())
            .config()
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(remaining)
            .build()
            .call()
            .map_err(|e| fail(download_err(e)))?;
        let status = resp.status();
        if !status.is_redirection() || status == 304 {
            break resp;
        }
        if redirects == MAX_REDIRECTS {
            return Err(fail(ureq::Error::TooManyRedirects.to_string()));
        }
        let Some(location) = resp.headers().get("Location") else {
            return Err(fail("download redirect has no location".into()));
        };
        target = redirect_target(&target, location.as_bytes()).ok_or_else(|| fail(BAD_REDIRECT.into()))?;
        redirects += 1;
        // Dropped unread: the connection closes instead of downloading a body nobody uses.
        drop(resp);
    };
    // Only 200 is the whole archive: no `Range` was sent, so a 206 is part of one and a 204 none.
    if resp.status() != 200 {
        return Err(fail(ureq::Error::StatusCode(resp.status().as_u16()).to_string()));
    }
    let mut buf = Vec::new();
    resp.into_body().into_reader().take(MAX_ARCHIVE + 1).read_to_end(&mut buf).map_err(|e| fail(e.to_string()))?;
    if buf.len() as u64 > MAX_ARCHIVE {
        return Err(fail("archive exceeds 256 MiB".into()));
    }
    Ok(buf)
}

/// Checks the archive against `sha256`, then atomically places its `mise/bin/mise` in `dir`.
pub fn install(archive: &[u8], sha256: &str, dir: &Path) -> Result<PathBuf> {
    let actual = crate::hash::sha256_hex(archive);
    if actual != sha256 {
        return Err(StackError::new("setup_failed", format!("mise archive has SHA-256 {actual}, expected {sha256}")));
    }
    std::fs::create_dir_all(dir).map_err(|e| io_error(dir.display(), e))?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    let entries = tar.entries().map_err(|e| io_error("mise archive", e))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| io_error("mise archive", e))?;
        let is_binary = entry.path().map(|p| p == Path::new("mise/bin/mise")).unwrap_or(false);
        if !is_binary || !entry.header().entry_type().is_file() {
            continue;
        }
        let mut staged = tempfile::NamedTempFile::new_in(dir).map_err(|e| io_error(dir.display(), e))?;
        std::io::copy(&mut entry, &mut staged).map_err(|e| io_error("mise archive", e))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(staged.path(), std::fs::Permissions::from_mode(0o755))
                .map_err(|e| io_error(staged.path().display(), e))?;
        }
        let target = dir.join("mise");
        staged.persist(&target).map_err(|e| io_error(target.display(), e.error))?;
        // Installed because it was asked for, or because the mise on PATH did not run: either
        // way it must win over that one from now on.
        let prefer = dir.join(PREFER_MANAGED);
        std::fs::write(&prefer, "stack setup installed this mise; it goes first on PATH for Stack\n").map_err(|e| io_error(prefer.display(), e))?;
        return Ok(target);
    }
    Err(StackError::new("setup_failed", "mise archive does not contain mise/bin/mise"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn archive(path: &str, body: &[u8]) -> Vec<u8> {
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, path, body).unwrap();
        builder.into_inner().unwrap().finish().unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn finds_the_first_executable_file_as_the_os_does() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let dir = |name: &str| {
            let path = root.path().join(name);
            std::fs::create_dir_all(&path).unwrap();
            path
        };
        let executable = |path: PathBuf, mode: u32| {
            std::fs::write(&path, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            path
        };
        let searchable = std::fs::Permissions::from_mode(0o755);
        std::fs::create_dir(dir("folder").join("mise")).unwrap();
        std::fs::set_permissions(root.path().join("folder/mise"), searchable).unwrap();
        executable(dir("plain").join("mise"), 0o644);
        // Executable by others but not by its owner, this process: the OS passes it by.
        let theirs = executable(dir("theirs").join("mise"), 0o645);
        std::os::unix::fs::symlink(root.path().join("folder/mise"), dir("to-folder").join("mise")).unwrap();
        let real = executable(dir("real").join("mise"), 0o755);
        std::os::unix::fs::symlink(&real, dir("link").join("mise")).unwrap();
        let path = |entries: &[&str]| std::env::join_paths(entries.iter().map(|e| root.path().join(e))).unwrap();

        let skipped = path(&["folder", "plain", "to-folder", "real"]);
        assert_eq!(find_in(&skipped, Path::new("")), Some(real.clone()));
        let linked = path(&["folder", "link", "real"]);
        assert_eq!(find_in(&linked, Path::new("")), Some(root.path().join("link/mise")));
        assert_eq!(find_in(&path(&["folder", "plain"]), Path::new("")), None);
        // Root may run any file with an execute bit, so for root the OS runs `theirs`.
        // SAFETY: geteuid cannot fail.
        let runs_theirs = unsafe { libc::geteuid() } == 0;
        let first = if runs_theirs { theirs } else { real.clone() };
        assert_eq!(find_in(&path(&["theirs", "real"]), Path::new("")), Some(first.clone()));
        // Relative entries, the empty one included, are found under `dir`.
        let relative = std::env::join_paths(["folder", "", "theirs", "real"]).unwrap();
        assert_eq!(find_in(&relative, root.path()), Some(first));
    }

    #[test]
    fn installs_the_binary_from_a_verified_archive() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = archive("mise/bin/mise", b"#!/bin/sh\n");
        let path = install(&bytes, &crate::hash::sha256_hex(&bytes), dir.path()).unwrap();
        assert_eq!(path, dir.path().join("mise"));
        assert_eq!(std::fs::read(&path).unwrap(), b"#!/bin/sh\n");
        assert!(crate::hash::is_executable(&path));
        assert!(dir.path().join(PREFER_MANAGED).is_file(), "an installed mise goes first on PATH");
    }

    #[test]
    fn the_managed_mise_goes_last_unless_setup_installed_it() {
        let p = |entries: &[&str]| entries.iter().map(PathBuf::from).collect::<Vec<_>>();
        let dir = Path::new("/data/stack/bin");
        // Found but not installed by setup: last, so a mise the user installed wins.
        assert_eq!(managed_path(p(&["/usr/bin", "/bin"]), dir, false), Some(p(&["/usr/bin", "/bin", "/data/stack/bin"])));
        assert_eq!(managed_path(p(&["/data/stack/bin", "/usr/bin"]), dir, false), None);
        // Installed by setup: first, ahead of a broken mise elsewhere on PATH, and only once.
        assert_eq!(managed_path(p(&["/usr/bin", "/bin"]), dir, true), Some(p(&["/data/stack/bin", "/usr/bin", "/bin"])));
        assert_eq!(managed_path(p(&["/usr/bin", "/data/stack/bin"]), dir, true), Some(p(&["/data/stack/bin", "/usr/bin"])));
        assert_eq!(managed_path(p(&["/data/stack/bin", "/usr/bin"]), dir, true), None);
        assert_eq!(managed_path(Vec::new(), dir, true), Some(p(&["/data/stack/bin"])));
    }

    #[test]
    fn rejects_a_mismatched_hash_or_a_missing_binary() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = archive("mise/bin/mise", b"x");
        let err = install(&bytes, &"0".repeat(64), dir.path()).unwrap_err();
        assert!(err.to_string().contains("expected"), "{err}");
        assert!(!dir.path().join("mise").exists());

        let bytes = archive("mise/README.md", b"x");
        let err = install(&bytes, &crate::hash::sha256_hex(&bytes), dir.path()).unwrap_err();
        assert!(err.to_string().contains("does not contain"), "{err}");
    }

    #[test]
    fn every_shipped_platform_has_a_pinned_build() {
        assert!(asset().is_some(), "stack ships for this platform, so setup must too");
    }

    struct OneShotFixture {
        addr: std::net::SocketAddr,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl OneShotFixture {
        fn spawn(response: Vec<u8>) -> Self {
            use std::io::{BufRead, BufReader, Write};
            use std::sync::atomic::{AtomicBool, Ordering};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let stop = std::sync::Arc::new(AtomicBool::new(false));
            let stop_flag = stop.clone();
            let handle = std::thread::spawn(move || {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                if stop_flag.load(Ordering::SeqCst) {
                    return;
                }
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
                let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(10)));
                if let Ok(clone) = stream.try_clone() {
                    let mut reader = BufReader::new(clone);
                    let mut line = String::new();
                    while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                        line.clear();
                    }
                }
                let _ = stream.write_all(&response);
            });
            Self { addr, stop, handle: Some(handle) }
        }
    }

    impl Drop for OneShotFixture {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = std::net::TcpStream::connect_timeout(&self.addr, std::time::Duration::from_secs(1));
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn direct_download_config() -> ureq::config::Config {
        ureq::Agent::config_builder()
            .timeout_global(Some(DOWNLOAD_TIMEOUT))
            .timeout_connect(Some(std::time::Duration::from_secs(30)))
            .max_redirects(5)
            .proxy(None)
            .build()
    }

    #[test]
    fn download_rejects_unsuccessful_status_codes_before_reading_the_body() {
        // Return HTTP 600 with a positive Content-Length and immediately close with an empty body:
        // attempting to read the body before checking the status produces premature EOF instead of
        // `http status: 600`.
        let fixture = OneShotFixture::spawn(
            b"HTTP/1.1 600 Fixture\r\nContent-Length: 1024\r\nConnection: close\r\n\r\n".to_vec(),
        );
        let err = download_with(&format!("http://{}/mise.tar.gz", fixture.addr), direct_download_config()).unwrap_err();
        drop(fixture);
        assert_eq!(err.code, "setup_failed", "{err:?}");
        assert!(err.message.contains("http status: 600"), "{}", err.message);

        // Unsuccessful 3xx (304) and 4xx (404) fail with setup_failed, and so do the successes
        // that are not the whole archive: 204 (none of it) and 206 (part of it; Stack sends no
        // `Range`). Only 200 returns the body.
        for (status, body, expected_ok) in [
            (304u16, b"".as_slice(), false),
            (404, b"missing".as_slice(), false),
            (204, b"".as_slice(), false),
            (206, b"partial-archive".as_slice(), false),
            (200, b"archive-bytes".as_slice(), true),
        ] {
            // 204 and 304 have no body (ureq reads none, whatever the headers say, and RFC 9110
            // forbids Content-Length on a 204), so they are sent without a length and prove only
            // that the status is rejected. The 404 and 206 replies advertise 1 KiB more than they
            // send before closing: reading their body would fail on EOF, so passing proves the
            // status is checked before the body is read. 200 sends exactly its length.
            let length = match status {
                204 | 304 => String::new(),
                _ => format!("Content-Length: {}\r\n", body.len() + if expected_ok { 0 } else { 1024 }),
            };
            let mut response =
                format!("HTTP/1.1 {status} Fixture\r\n{length}Connection: close\r\n\r\n").into_bytes();
            response.extend_from_slice(body);
            let fixture = OneShotFixture::spawn(response);
            let result = download_with(&format!("http://{}/mise.tar.gz", fixture.addr), direct_download_config());
            drop(fixture);
            if expected_ok {
                assert_eq!(result.unwrap(), body);
            } else {
                let err = result.unwrap_err();
                assert_eq!(err.code, "setup_failed", "status {status}: {err:?}");
                assert!(err.message.contains(&format!("http status: {status}")), "{}", err.message);
            }
        }

        // The status that counts is the final one, after any redirect.
        let target = OneShotFixture::spawn(
            // Advertises a body and closes after the headers: reading it would fail on EOF.
            b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-1023/4096\r\nContent-Length: 1024\r\nConnection: close\r\n\r\n".to_vec(),
        );
        let redirect = OneShotFixture::spawn(
            format!("HTTP/1.1 302 Found\r\nLocation: http://{}/mise.tar.gz\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", target.addr)
                .into_bytes(),
        );
        let result = download_with(&format!("http://{}/mise.tar.gz", redirect.addr), direct_download_config());
        drop(redirect);
        drop(target);
        let err = result.unwrap_err();
        assert_eq!(err.code, "setup_failed", "{err:?}");
        assert!(err.message.contains("http status: 206"), "{}", err.message);
    }

    #[test]
    fn download_omits_malformed_redirect_location() {
        let cases: &[(&str, &[u8], &[&str])] = &[
            (
                "opaque-c1-control",
                b"HTTP/1.1 302 Found\r\nLocation: https://example.invalid/\xc2\x9b31m/file?token=secret-query\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                &["example.invalid", "31m", "secret-query"],
            ),
            (
                "ascii-tab",
                b"HTTP/1.1 307 Temporary Redirect\r\nLocation: http://example.invalid/bad\tpath?token=secret-tab\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                &["example.invalid", "bad", "secret-tab"],
            ),
            (
                "relative-escape",
                b"HTTP/1.1 302 Found\r\nLocation: ../../escape?token=secret-escape\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                &["escape", "secret-escape"],
            ),
            (
                "unknown-scheme",
                b"HTTP/1.1 302 Found\r\nLocation: evilscheme://example.invalid/file?token=secret-scheme\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                &["evilscheme", "example.invalid", "secret-scheme"],
            ),
        ];

        for &(label, response, hidden) in cases {
            let fixture = OneShotFixture::spawn(response.to_vec());
            let err = download_with(
                &format!("http://{}/mise.tar.gz", fixture.addr),
                direct_download_config(),
            )
            .unwrap_err();
            drop(fixture);
            assert_eq!(err.code, "setup_failed", "{label}: {err:?}");
            assert_eq!(err.hint.as_deref(), Some(MISE_INSTALL_HINT), "{label}: {err:?}");
            assert!(
                err.message.contains("invalid download redirect location"),
                "{label}: {}",
                err.message
            );
            assert!(
                !err.message.contains(['\t', '\n', '\r', '\x1b', '\u{9b}']),
                "{label}: {}",
                err.message
            );
            for fragment in hidden {
                assert!(
                    !err.message.contains(fragment),
                    "{label}: leaked {fragment:?} in {}",
                    err.message
                );
            }
        }
    }

    #[test]
    fn require_https_only_maps_to_the_static_redirect_error() {
        let reason = download_err(ureq::Error::RequireHttpsOnly(
            "http://example.invalid/\u{1b}[31m?token=secret".into(),
        ));
        assert_eq!(reason, BAD_REDIRECT);
    }

    /// Serves every connection it accepts with `respond(n)` (`n` counting from 0) until dropped.
    struct RedirectFixture {
        addr: std::net::SocketAddr,
        served: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        stop_tx: std::sync::mpsc::Sender<()>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl RedirectFixture {
        fn spawn(respond: impl Fn(usize, std::net::TcpStream, &std::sync::mpsc::Receiver<()>) + Send + 'static) -> Self {
            use std::io::{BufRead, BufReader};
            use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let served = std::sync::Arc::new(AtomicUsize::new(0));
            let count = served.clone();
            let stop = std::sync::Arc::new(AtomicBool::new(false));
            let stopped = stop.clone();
            // `stop_rx` releases a response that stalls; `stop` ends the accept loop.
            let (stop_tx, stop_rx) = std::sync::mpsc::channel();
            let handle = std::thread::spawn(move || {
                for stream in listener.incoming() {
                    if stopped.load(Ordering::SeqCst) {
                        return;
                    }
                    let Ok(stream) = stream else { return };
                    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
                    let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(10)));
                    if let Ok(clone) = stream.try_clone() {
                        let mut reader = BufReader::new(clone);
                        let mut line = String::new();
                        while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                            line.clear();
                        }
                    }
                    respond(count.fetch_add(1, Ordering::SeqCst), stream, &stop_rx);
                }
            });
            Self { addr, served, stop, stop_tx, handle: Some(handle) }
        }

        fn served(&self) -> usize {
            self.served.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl Drop for RedirectFixture {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = self.stop_tx.send(());
            let _ = std::net::TcpStream::connect_timeout(&self.addr, std::time::Duration::from_secs(1));
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    #[test]
    fn download_follows_a_redirect_without_reading_its_body() {
        use std::io::Write;
        let target = OneShotFixture::spawn(
            b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\npayload".to_vec(),
        );
        let location = format!("http://{}/archive?X-Signature=secret", target.addr);
        // The redirect promises a 1 MiB body, sends a little of it and then stalls until the
        // fixture is dropped: draining it would end at the overall timeout instead.
        let redirect = RedirectFixture::spawn(move |_, mut stream, stop_rx| {
            let head = format!(
                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 1048576\r\n\r\n"
            );
            if stream.write_all(head.as_bytes()).is_ok() && stream.write_all(&[b'x'; 512]).is_ok() {
                let _ = stream.flush();
                let _ = stop_rx.recv_timeout(std::time::Duration::from_secs(30));
            }
        });
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(std::time::Duration::from_secs(20)))
            .proxy(None)
            .build();
        let result = download_with(&format!("http://{}/mise.tar.gz", redirect.addr), config);
        assert_eq!(redirect.served(), 1);
        drop(redirect);
        drop(target);
        assert_eq!(result.unwrap(), b"payload");
    }

    #[test]
    fn download_stops_after_five_redirects() {
        use std::io::Write;
        let fixture = RedirectFixture::spawn(|n, mut stream, _| {
            let head = format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: /hop{n}?token=secret-hop\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(head.as_bytes());
        });
        let err = download_with(&format!("http://{}/mise.tar.gz", fixture.addr), direct_download_config()).unwrap_err();
        let served = fixture.served();
        drop(fixture);
        assert_eq!(served, 1 + MAX_REDIRECTS as usize, "{err:?}");
        assert_eq!(err.code, "setup_failed", "{err:?}");
        assert!(err.message.contains("too many redirects"), "{}", err.message);
        assert!(!err.message.contains("secret-hop"), "{}", err.message);
    }

    #[test]
    fn one_deadline_covers_every_redirect_hop() {
        use std::io::Write;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;
        // Each hop answers after at least `HOP`, so the five redirects and the final reply need
        // at least 1.2 s, more than `TIMEOUT` on any machine: only a deadline shared by every hop
        // stops the chain. The second request arrives once the first reply (200 ms) and two
        // loopback connections are done, leaving 800 ms of slack for a loaded machine: a stall
        // of more than about 800 ms before the second request fails even a correct build.
        const HOP: Duration = Duration::from_millis(200);
        const TIMEOUT: Duration = Duration::from_secs(1);
        let final_served = std::sync::Arc::new(AtomicBool::new(false));
        let served_200 = final_served.clone();
        let fixture = RedirectFixture::spawn(move |n, mut stream, stop_rx| {
            // Released early when the fixture is dropped.
            let _ = stop_rx.recv_timeout(HOP);
            let response = if n < MAX_REDIRECTS as usize {
                format!("HTTP/1.1 302 Found\r\nLocation: /hop{n}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            } else {
                served_200.store(true, Ordering::SeqCst);
                "HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\npayload".into()
            };
            let _ = stream.write_all(response.as_bytes());
        });
        let config = ureq::Agent::config_builder().timeout_global(Some(TIMEOUT)).proxy(None).build();
        let result = download_with(&format!("http://{}/mise.tar.gz", fixture.addr), config);
        let served = fixture.served();
        drop(fixture);
        let err = result.unwrap_err();
        assert_eq!(err.code, "setup_failed", "{err:?}");
        assert!(err.message.contains("timeout: global"), "{}", err.message);
        assert!(!final_served.load(Ordering::SeqCst), "the final target was never answered");
        // At least one redirect was followed before the deadline passed, and the chain was cut.
        assert!(served >= 2, "{served} requests: no redirect was followed");
        assert!(served < 1 + MAX_REDIRECTS as usize, "{served} requests: the chain did not run out");
    }

    /// Reports every connection as TLS, so loopback fixtures can stand in for HTTPS servers.
    #[derive(Debug)]
    struct PretendTls;

    impl<In: ureq::unversioned::transport::Transport> ureq::unversioned::transport::Connector<In> for PretendTls {
        type Out = PretendTlsTransport<In>;

        fn connect(
            &self,
            _: &ureq::unversioned::transport::ConnectionDetails,
            chained: Option<In>,
        ) -> std::result::Result<Option<Self::Out>, ureq::Error> {
            Ok(chained.map(PretendTlsTransport))
        }
    }

    #[derive(Debug)]
    struct PretendTlsTransport<T>(T);

    impl<T: ureq::unversioned::transport::Transport> ureq::unversioned::transport::Transport for PretendTlsTransport<T> {
        fn buffers(&mut self) -> &mut dyn ureq::unversioned::transport::Buffers {
            self.0.buffers()
        }

        fn transmit_output(
            &mut self,
            amount: usize,
            timeout: ureq::unversioned::transport::NextTimeout,
        ) -> std::result::Result<(), ureq::Error> {
            self.0.transmit_output(amount, timeout)
        }

        fn await_input(&mut self, timeout: ureq::unversioned::transport::NextTimeout) -> std::result::Result<bool, ureq::Error> {
            self.0.await_input(timeout)
        }

        fn is_open(&mut self) -> bool {
            self.0.is_open()
        }

        fn is_tls(&self) -> bool {
            true
        }
    }

    fn pretend_https() -> impl ureq::unversioned::transport::Connector<()> {
        use ureq::unversioned::transport::Connector;
        ().chain(ureq::unversioned::transport::TcpConnector::default()).chain(PretendTls)
    }

    #[test]
    fn production_downloads_refuse_a_redirect_to_plain_http_before_requesting_it() {
        use std::io::Write;
        let plain = RedirectFixture::spawn(|_, mut stream, _| {
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\npayload");
        });
        let location = format!("http://{}/mise.tar.gz?X-Amz-Signature=secret-signature", plain.addr);
        let https = RedirectFixture::spawn(move |_, mut stream, _| {
            let head = format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = stream.write_all(head.as_bytes());
        });
        let config = download_config().proxy(None).build();
        assert!(config.https_only());
        let result = download_via(&format!("https://{}/mise.tar.gz", https.addr), config, pretend_https());
        let (redirected, requested) = (https.served(), plain.served());
        drop(https);
        drop(plain);
        let err = result.unwrap_err();
        assert_eq!(err.code, "setup_failed", "{err:?}");
        assert!(err.message.ends_with(BAD_REDIRECT), "{}", err.message);
        assert!(!err.message.contains("secret-signature"), "{}", err.message);
        assert_eq!(redirected, 1, "the HTTPS fixture answers once");
        assert_eq!(requested, 0, "the plain HTTP target is never asked");
    }

    #[test]
    fn download_succeeds_at_exactly_five_redirects() {
        use std::io::Write;
        let fixture = RedirectFixture::spawn(|n, mut stream, _| {
            let response = if n < MAX_REDIRECTS as usize {
                format!("HTTP/1.1 302 Found\r\nLocation: /hop{n}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            } else {
                "HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\npayload".into()
            };
            let _ = stream.write_all(response.as_bytes());
        });
        let result = download_with(&format!("http://{}/mise.tar.gz", fixture.addr), direct_download_config());
        let served = fixture.served();
        drop(fixture);
        assert_eq!(result.unwrap(), b"payload");
        assert_eq!(served, 1 + MAX_REDIRECTS as usize);
    }

    #[test]
    fn redirect_targets_refuse_dot_segments_however_they_are_spelled() {
        let from = url::Url::parse("https://example.invalid/releases/mise.tar.gz").unwrap();
        for location in [
            "./asset",
            "../asset",
            "/a/../asset",
            "/a/%2e%2e/asset",
            "/a/%2E%2e/asset",
            "/a/.%2e/asset",
            "/a/%2e./asset",
            "/a/%2e/asset",
            "/a\\..\\asset",
            "/a\\asset",
            "\\\\evil.invalid/asset",
            "https://example.invalid/a/../asset",
            // A scheme without `//` resolves as a relative path when it matches.
            "https:..",
            "https:../asset",
            "https:./asset",
            "https:%2e%2e/asset",
            "https:.%2E/asset",
            "HTTPS:../asset",
            "https:/../asset",
            "https:asset",
            "http:../asset",
        ] {
            assert_eq!(redirect_target(&from, location.as_bytes()), None, "{location}");
        }
        for (location, expected) in [
            ("/a/asset?x=..", "https://example.invalid/a/asset?x=.."),
            ("asset.tar.gz", "https://example.invalid/releases/asset.tar.gz"),
            ("//cdn.invalid/a/..b", "https://cdn.invalid/a/..b"),
            ("/a/b:c", "https://example.invalid/a/b:c"),
            ("asset?at=12:00", "https://example.invalid/releases/asset?at=12:00"),
        ] {
            assert_eq!(redirect_target(&from, location.as_bytes()).map(String::from).as_deref(), Some(expected), "{location}");
        }
    }

    struct ProxyFixture {
        addr: std::net::SocketAddr,
        stop_tx: std::sync::mpsc::Sender<()>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl ProxyFixture {
        fn spawn(
            serve: impl FnOnce(std::net::TcpStream, std::sync::mpsc::Receiver<()>) + Send + 'static,
        ) -> Self {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let (stop_tx, stop_rx) = std::sync::mpsc::channel();
            let handle = std::thread::spawn(move || {
                let Ok((stream, _)) = listener.accept() else {
                    return;
                };
                if stop_rx.try_recv().is_ok() {
                    return;
                }
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
                let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(10)));
                serve(stream, stop_rx);
            });
            Self {
                addr,
                stop_tx,
                handle: Some(handle),
            }
        }
    }

    impl Drop for ProxyFixture {
        fn drop(&mut self) {
            let _ = self.stop_tx.send(());
            let _ = std::net::TcpStream::connect_timeout(
                &self.addr,
                std::time::Duration::from_secs(1),
            );
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    #[test]
    fn download_through_connect_proxy_bounds_stalled_reply_and_succeeds_with_tunnel() {
        use std::io::{BufRead, BufReader, Write};
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        // Timeout-wiring coverage, through a real loopback CONNECT proxy and without
        // machine-speed assumptions: `download_with` hands `timeout_connect` to the connector
        // chain it builds (`oci::bounded_connector`), a proxy that stalls mid-reply ends in a
        // connect timeout, and that failure is reported as `setup_failed`; a proxy that completes
        // the tunnel then serves the download. A single stall would also time out under ureq's
        // own proxy connector, so this does not prove the cumulative bound on fragmented replies
        // or the release of that bound once the tunnel opens: those are proven with a controlled
        // clock in
        // `oci::tests::bounded_connector_bounds_connect_proxy_writes_and_fragmented_replies_then_releases_limit`.

        // 1. A proxy that accepts CONNECT and stalls before completing the CONNECT reply must
        // fail on the connect deadline for both HTTP and HTTPS targets.
        for url in [
            "http://example.invalid/mise.tar.gz",
            "https://example.invalid/mise.tar.gz",
        ] {
            let fixture = ProxyFixture::spawn(move |mut stream, stop_rx| {
                if let Ok(clone) = stream.try_clone() {
                    let mut reader = BufReader::new(clone);
                    let mut line = String::new();
                    while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                        line.clear();
                    }
                }
                // Send an incomplete CONNECT header block and stall until stopped so the client
                // is bounded inside CONNECT response reading.
                if stream
                    .write_all(b"HTTP/1.1 200 Connection established\r\n")
                    .is_ok()
                {
                    let _ = stream.flush();
                    let _ = stop_rx.recv_timeout(Duration::from_secs(30));
                }
            });

            let config = ureq::Agent::config_builder()
                .timeout_global(Some(Duration::from_secs(10)))
                .timeout_connect(Some(Duration::from_millis(200)))
                .max_redirects(5)
                .proxy(Some(ureq::Proxy::new(&format!("http://{}", fixture.addr)).unwrap()))
                .build();
            let result = download_with(url, config);
            drop(fixture);

            let err = result.unwrap_err();
            assert_eq!(err.code, "setup_failed", "{url}: {err:?}");
            assert!(
                err.message.contains("timeout: connect"),
                "{url}: expected connect timeout, got: {}",
                err.message
            );
        }

        // 2. With a generous connect budget, a complete CONNECT tunnel serves response headers
        // followed by the body and succeeds regardless of runner speed.
        let connect_line = Arc::new(Mutex::new(String::new()));
        let seen_connect = connect_line.clone();
        let fixture = ProxyFixture::spawn(move |mut stream, _stop_rx| {
            let Ok(clone) = stream.try_clone() else {
                return;
            };
            let mut reader = BufReader::new(clone);
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            *seen_connect.lock().unwrap() = line.trim().to_string();
            line.clear();
            while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                line.clear();
            }
            if stream
                .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                .is_err()
            {
                return;
            }
            let _ = stream.flush();
            line.clear();
            while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                line.clear();
            }
            if stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\n")
                .is_err()
            {
                return;
            }
            let _ = stream.flush();
            let _ = stream.write_all(b"payload");
            let _ = stream.flush();
        });

        let config = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(30)))
            .timeout_connect(Some(Duration::from_secs(10)))
            .max_redirects(5)
            .proxy(Some(ureq::Proxy::new(&format!("http://{}", fixture.addr)).unwrap()))
            .build();
        let result = download_with("http://example.invalid/mise.tar.gz", config);
        drop(fixture);

        assert_eq!(result.unwrap(), b"payload");
        assert!(
            connect_line.lock().unwrap().starts_with("CONNECT example.invalid:80 "),
            "proxy should have received CONNECT: {:?}",
            connect_line.lock().unwrap()
        );
    }
}
