//! Copy-on-write file cloning, shared by the Postgres template ([`crate::pgtemplate`]) and
//! snapshots ([`crate::snapshot`]), and the probe `stack doctor` runs on the state directory.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// Copy the regular file `from` to `to` (which must not exist), with the permission bits of
/// `mode`. On Linux the file is first reflinked (`FICLONE`, which Btrfs and XFS support), sharing
/// `from`'s extents; anywhere else, or where the filesystem refuses, every byte is copied.
/// `Ok(true)` when it was reflinked.
pub fn clone_file(from: &Path, to: &Path, mode: u32) -> io::Result<bool> {
    let mode = mode & 0o7777;
    #[cfg(target_os = "linux")]
    let reflinked = {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        let source = fs::File::open(from)?;
        let dest = fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(to)?;
        // SAFETY: two valid open descriptors; FICLONE shares the source's extents or fails.
        let shared = unsafe { libc::ioctl(dest.as_raw_fd(), libc::FICLONE, source.as_raw_fd()) } == 0;
        if !shared {
            drop(dest);
            fs::remove_file(to)?;
        }
        shared
    };
    #[cfg(not(target_os = "linux"))]
    let reflinked = false;
    if !reflinked {
        fs::copy(from, to)?;
    }
    // Set whatever the umask took off at creation.
    fs::set_permissions(to, fs::Permissions::from_mode(mode))?;
    Ok(reflinked)
}

/// Whether a directory's filesystem clones files copy-on-write, as [`probe`] found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Support {
    /// It clones, the way named (`clonefile` or `reflink`).
    Yes(&'static str),
    /// It refused to clone: copies there are full copies.
    No(String),
    /// It could not be checked (missing or unwritable directory, another error, an unchecked
    /// platform).
    Unknown(String),
}

/// Clone a tiny file inside a fresh directory under `dir` and remove both again: whether `dir`'s
/// filesystem supports copy-on-write clones. Nothing is written outside `dir`, and nothing is
/// created when `dir` does not exist.
pub fn probe(dir: &Path) -> Support {
    if let Err(e) = fs::metadata(dir) {
        return Support::Unknown(format!("{}: {e}", dir.display()));
    }
    let scratch = match tempfile::Builder::new().prefix(".stack-cow-probe").tempdir_in(dir) {
        Ok(t) => t,
        Err(e) => return Support::Unknown(format!("cannot write in {}: {e}", dir.display())),
    };
    let (src, dst) = (scratch.path().join("a"), scratch.path().join("b"));
    if let Err(e) = fs::write(&src, b"stack") {
        return Support::Unknown(format!("cannot write in {}: {e}", dir.display()));
    }
    classify(clone_once(&src, &dst))
}

/// The way a single clone of `src` to `dst` was attempted, and what it returned.
#[allow(unused_variables)]
fn clone_once(src: &Path, dst: &Path) -> (&'static str, io::Result<()>) {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e));
        let result = c(src).and_then(|s| {
            let d = c(dst)?;
            // SAFETY: both are valid NUL-terminated paths; clonefile only reads them.
            match unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), 0) } {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            }
        });
        ("clonefile", result)
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let result = fs::File::open(src).and_then(|source| {
            let dest = fs::OpenOptions::new().write(true).create_new(true).open(dst)?;
            // SAFETY: two valid open descriptors; FICLONE shares the source's extents or fails.
            match unsafe { libc::ioctl(dest.as_raw_fd(), libc::FICLONE, source.as_raw_fd()) } {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            }
        });
        ("reflink", result)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        ("", Err(io::Error::new(io::ErrorKind::Unsupported, "copy-on-write is not checked on this platform")))
    }
}

/// A refusal that says the filesystem cannot clone is `No`; any other error says nothing about
/// it, and is `Unknown`.
fn classify((how, result): (&'static str, io::Result<()>)) -> Support {
    match result {
        Ok(()) => Support::Yes(how),
        Err(e) if e.raw_os_error().is_some_and(|n| [libc::EOPNOTSUPP, libc::ENOTSUP, libc::ENOTTY, libc::EINVAL, libc::EXDEV, libc::ENOSYS].contains(&n)) => {
            Support::No(format!("the filesystem refused {how} ({e})"))
        }
        Err(e) => Support::Unknown(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clone_keeps_contents_and_the_exact_mode() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("a"), dir.path().join("b"));
        fs::write(&from, b"data").unwrap();
        clone_file(&from, &to, 0o100_666).unwrap();
        assert_eq!(fs::read(&to).unwrap(), b"data");
        assert_eq!(fs::metadata(&to).unwrap().permissions().mode() & 0o7777, 0o666, "the umask does not narrow it");
        #[cfg(target_os = "linux")]
        assert!(clone_file(&from, &to, 0o600).is_err(), "never over an existing file");
    }

    #[test]
    fn refusals_are_no_and_other_errors_unknown() {
        assert_eq!(classify(("reflink", Ok(()))), Support::Yes("reflink"));
        for errno in [libc::EOPNOTSUPP, libc::ENOTTY, libc::EINVAL, libc::EXDEV] {
            assert!(matches!(classify(("reflink", Err(io::Error::from_raw_os_error(errno)))), Support::No(_)), "{errno}");
        }
        for errno in [libc::EACCES, libc::EROFS, libc::EIO] {
            assert!(matches!(classify(("clonefile", Err(io::Error::from_raw_os_error(errno)))), Support::Unknown(_)), "{errno}");
        }
    }

    #[test]
    fn the_probe_leaves_nothing_behind_and_tolerates_what_it_cannot_write() {
        let dir = tempfile::tempdir().unwrap();
        let found = probe(dir.path());
        #[cfg(target_os = "macos")]
        assert_eq!(found, Support::Yes("clonefile"), "APFS clones");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0, "the probe cleaned up");

        let missing = dir.path().join("missing");
        assert!(matches!(probe(&missing), Support::Unknown(_)));
        assert!(!missing.exists(), "nothing is created");

        let locked = dir.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
        // SAFETY: geteuid has no preconditions. Root writes through a read-only mode.
        if unsafe { libc::geteuid() } != 0 {
            assert!(matches!(probe(&locked), Support::Unknown(_)));
        }
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    }
}
