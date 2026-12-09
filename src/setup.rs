//! `stack setup`: make the machine ready without installing anything by hand. Downloads the mise
//! release stack is tested against into stack's own data directory, verified by its SHA-256.

use crate::error::{io_error, Result, StackError};
use crate::runtime::archive::{self, Extractor, Format, Limits, Unpack};
use crate::runtime::fetch;
use serde::Serialize;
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
    crate::runtime::data_dir().join("bin")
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

/// What bare `stack setup` did, on either runtime.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum Outcome {
    Default(Report),
    Native(NativeReport),
}

/// Bare `stack setup` on the native runtime: nothing to download or put on `PATH`.
#[derive(Debug, Serialize)]
pub struct NativeReport {
    pub runtime: &'static str,
    pub installed: bool,
    pub detail: &'static str,
}

/// Bare `stack setup` (without `--gc-agent`) on the runtime `mode` names. The native runtime
/// installs tools into its store as commands need them, so there it is an informational no-op,
/// `force` or not: nothing is downloaded and nothing is written.
pub fn run_in(mode: crate::runtime::Mode, force: bool) -> Result<Outcome> {
    match mode {
        crate::runtime::Mode::Default => run(force).map(Outcome::Default),
        crate::runtime::Mode::Native => Ok(Outcome::Native(NativeReport {
            runtime: "native",
            installed: false,
            detail: "Stack installs tools into its own store when a command needs them; there is nothing to set up",
        })),
    }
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
    let archive = download(&url, sha256)?;
    let path = install(archive, &bin_dir())?;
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
    find_executable(paths, dir, "mise")
}

/// The first file named `name` in `paths` this process may run, searched as from `dir` (as
/// [`find_in`] searches for `mise`): what a command named `name` run in `dir` runs.
pub fn find_executable(paths: &std::ffi::OsStr, dir: &Path, name: &str) -> Option<PathBuf> {
    std::env::split_paths(paths)
        .map(|d| dir.join(d).join(name))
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

/// A release archive that matched its pinned SHA-256: the only thing [`install`] unpacks.
#[derive(Debug)]
struct Verified(std::fs::File);

/// Streams the release archive into an unnamed file under Stack's data directory (`tmp`),
/// checked against `sha256` before anything is unpacked.
fn download(url: &str, sha256: &str) -> Result<Verified> {
    download_with(url, sha256, fetch::config(DOWNLOAD_TIMEOUT).build(), &crate::runtime::data_dir().join("tmp"))
}

/// HTTPS only for every hop under `fetch::config`, through `oci::bounded_connector`, at most
/// [`MAX_ARCHIVE`] bytes, into an unnamed file in `tmp` (created if missing); see
/// [`fetch::download`].
fn download_with(url: &str, sha256: &str, config: ureq::config::Config, tmp: &Path) -> Result<Verified> {
    std::fs::create_dir_all(tmp).map_err(|e| io_error(tmp.display(), e))?;
    let expect = fetch::Expect { limit: MAX_ARCHIVE, size: None, sha256: Some(sha256) };
    match fetch::download(url, config, tmp, &expect) {
        Ok((file, _)) => Ok(Verified(file)),
        Err(fetch::Error::Digest { expected, actual }) => {
            Err(StackError::new("setup_failed", format!("mise archive has SHA-256 {actual}, expected {expected}")))
        }
        Err(e) => Err(StackError::new("setup_failed", format!("cannot download {url}: {e}")).hint(MISE_INSTALL_HINT)),
    }
}

/// Atomically places the verified archive's `mise/bin/mise` in `dir`, unpacked by the
/// tool-profile extractor into a staging directory beside it.
fn install(archive: Verified, dir: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(dir).map_err(|e| io_error(dir.display(), e))?;
    let staging = tempfile::Builder::new().prefix(".mise-").tempdir_in(dir).map_err(|e| io_error(dir.display(), e))?;
    let include = ["mise/bin/mise".to_string()];
    let unpack = Unpack { format: Format::TarGz, strip: 0, include: &include, name: None };
    let unpacked = {
        let mut extractor = Extractor::new(staging.path(), Limits::default());
        extractor.add(std::io::BufReader::new(archive.0), &unpack).and_then(|()| extractor.finish())
    };
    match unpacked {
        Ok(_) => {}
        Err(archive::Error::Io(e)) => return Err(io_error("mise archive", e)),
        Err(archive::Error::Refused(why)) => return Err(StackError::new("setup_failed", format!("mise archive: {why}"))),
    }
    let binary = staging.path().join("mise/bin/mise");
    if !std::fs::symlink_metadata(&binary).is_ok_and(|m| m.is_file()) {
        return Err(StackError::new("setup_failed", "mise archive does not contain mise/bin/mise"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).map_err(|e| io_error(binary.display(), e))?;
    }
    let target = dir.join("mise");
    std::fs::rename(&binary, &target).map_err(|e| io_error(target.display(), e))?;
    // Installed because it was asked for, or because the mise on PATH did not run: either
    // way it must win over that one from now on.
    let prefer = dir.join(PREFER_MANAGED);
    std::fs::write(&prefer, "stack setup installed this mise; it goes first on PATH for Stack\n").map_err(|e| io_error(prefer.display(), e))?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::testutil::{ok, plain_http, OneShotFixture};

    #[test]
    fn native_setup_is_an_informational_no_op_even_when_forced() {
        // No data directory is consulted: a native run neither downloads nor writes anything.
        for force in [false, true] {
            let Outcome::Native(r) = run_in(crate::runtime::Mode::Native, force).unwrap() else { panic!("native outcome") };
            assert_eq!((r.runtime, r.installed), ("native", false));
            assert_eq!(serde_json::to_value(&r).unwrap()["runtime"], "native");
        }
    }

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
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
        for (path, body) in [("mise/README.md", b"readme".as_slice()), ("mise/bin/mise", b"#!/bin/sh\n".as_slice())] {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, path, body).unwrap();
        }
        let bytes = builder.into_inner().unwrap().finish().unwrap();
        // Downloaded (streamed, checked against the digest) and unpacked, as `run` does.
        let fixture = OneShotFixture::spawn(ok(&bytes));
        let tmp = tempfile::tempdir().unwrap();
        let archive = download_with(&format!("http://{}/mise.tar.gz", fixture.addr), &crate::hash::sha256_hex(&bytes), plain_http(), tmp.path()).unwrap();
        drop(fixture);
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0, "the download has no name");
        let path = install(archive, dir.path()).unwrap();
        assert_eq!(path, dir.path().join("mise"));
        assert_eq!(std::fs::read(&path).unwrap(), b"#!/bin/sh\n");
        assert!(crate::hash::is_executable(&path));
        assert!(dir.path().join(PREFER_MANAGED).is_file(), "an installed mise goes first on PATH");
        let mut left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        left.sort();
        assert_eq!(left, ["mise", PREFER_MANAGED], "only the binary and its marker, no staging");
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
        let tmp = tempfile::tempdir().unwrap();
        let fixture = OneShotFixture::spawn(ok(&bytes));
        let err = download_with(&format!("http://{}/mise.tar.gz", fixture.addr), &"0".repeat(64), plain_http(), tmp.path()).unwrap_err();
        drop(fixture);
        assert_eq!(err.code, "setup_failed", "{err:?}");
        assert!(err.to_string().contains("expected"), "{err}");
        assert!(!dir.path().join("mise").exists());
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0, "a refused download leaves nothing");

        let bytes = archive("mise/README.md", b"x");
        let fixture = OneShotFixture::spawn(ok(&bytes));
        let verified = download_with(&format!("http://{}/mise.tar.gz", fixture.addr), &crate::hash::sha256_hex(&bytes), plain_http(), tmp.path()).unwrap();
        drop(fixture);
        let err = install(verified, dir.path()).unwrap_err();
        assert!(err.to_string().contains("does not contain"), "{err}");
        assert!(!dir.path().join("mise").exists());
    }

    #[test]
    fn a_failed_download_is_setup_failed_with_the_install_hint() {
        // The transport, redirect and status rules themselves are tested in `runtime::fetch`.
        let fixture = OneShotFixture::spawn(b"HTTP/1.1 302 Found\r\nLocation: ../../escape?token=secret-escape\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec());
        let err = download_with(&format!("http://{}/mise.tar.gz", fixture.addr), &"0".repeat(64), plain_http(), tempfile::tempdir().unwrap().path()).unwrap_err();
        drop(fixture);
        assert_eq!(err.code, "setup_failed", "{err:?}");
        assert_eq!(err.hint.as_deref(), Some(MISE_INSTALL_HINT), "{err:?}");
        assert!(err.message.starts_with("cannot download http://"), "{}", err.message);
        assert!(err.message.ends_with(fetch::BAD_REDIRECT), "{}", err.message);
        assert!(!err.message.contains("secret-escape"), "{}", err.message);

        // More than the cap is refused, here from the length the reply announces.
        let fixture = OneShotFixture::spawn(b"HTTP/1.1 200 OK\r\nContent-Length: 268435457\r\nConnection: close\r\n\r\n".to_vec());
        let err = download_with(&format!("http://{}/mise.tar.gz", fixture.addr), &"0".repeat(64), plain_http(), tempfile::tempdir().unwrap().path()).unwrap_err();
        drop(fixture);
        assert_eq!(err.code, "setup_failed", "{err:?}");
        assert!(err.message.ends_with("archive exceeds 256 MiB"), "{}", err.message);
    }

    #[test]
    fn every_shipped_platform_has_a_pinned_build() {
        assert!(asset().is_some(), "stack ships for this platform, so setup must too");
    }
}
