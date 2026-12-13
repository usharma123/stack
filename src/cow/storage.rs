//! Storage checks never create a directory entry. A name can be replaced between
//! checking its identity and removing it, even inside a private scratch directory.

use super::Support;
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

/// Whether the filesystem at `dir` supports copy-on-write clones.
pub fn probe(dir: &Path) -> Support {
    match ProbeDir::open(dir) {
        Ok(dir) => probe_at(&dir.file),
        Err(e) => Support::Unknown(format!("{}: {e}", dir.display())),
    }
}

/// The state directory, held from the write check through the storage check.
/// Its resolved name is used only to turn a store path into relative components.
pub(crate) struct ProbeDir {
    real: PathBuf,
    file: File,
}

impl ProbeDir {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let real = path.canonicalize()?;
        let relative = real.strip_prefix("/").map_err(|_| io::Error::other("expected an absolute directory"))?;
        let file = descend(open_dir(libc::AT_FDCWD, c"/")?, relative)?;
        Ok(Self { real, file })
    }

    pub(crate) fn writable(&self) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        match anonymous(&self.file) {
            Ok(_) => return Ok(()),
            // A filesystem or sandbox may disallow anonymous files while permitting ordinary ones.
            Err(e) if matches!(e.raw_os_error(), Some(libc::EOPNOTSUPP | libc::EINVAL | libc::EISDIR | libc::ENOENT | libc::ENOSYS | libc::EPERM)) => {}
            Err(e) => return Err(e),
        }
        write_access(&self.file)
    }

    /// Resolve pre-existing aliases inside the state directory. After that, no
    /// component may be a link. Both observations use the same open directory.
    pub(crate) fn probe_inside(&self, path: &Path) -> io::Result<(Support, u64)> {
        let real = path.canonicalize()?;
        let relative = real.strip_prefix(&self.real).map_err(|_| {
            io::Error::other(format!("{} is outside the state directory and was not probed", real.display()))
        })?;
        let dir = descend(self.file.try_clone()?, relative)?;
        let dev = dir.metadata()?.dev();
        Ok((probe_at(&dir), dev))
    }
}

/// Open one component at a time, including the ancestors of the state directory.
/// Search permission suffices, even if the directory cannot be listed.
fn open_dir(parent: RawFd, name: &CStr) -> io::Result<File> {
    #[cfg(target_os = "linux")]
    let access = libc::O_PATH;
    #[cfg(target_os = "macos")]
    let access = libc::O_SEARCH;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let access = libc::O_RDONLY;
    open_at(parent, name, access | libc::O_DIRECTORY)
}

fn open_at(parent: RawFd, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    // SAFETY: a held directory (AT_FDCWD for /), a NUL-terminated name and the
    // required creation mode for O_TMPFILE, ignored when opening a directory.
    let flags = flags | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = unsafe { libc::openat(parent, name.as_ptr(), flags, 0o600 as libc::c_uint) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new descriptor owned here.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn descend(mut dir: File, relative: &Path) -> io::Result<File> {
    for part in relative.components() {
        let Component::Normal(name) = part else { return Err(io::Error::other("expected a relative directory without traversal")) };
        dir = open_dir(dir.as_raw_fd(), &CString::new(name.as_bytes())?)?;
    }
    Ok(dir)
}

fn write_access(dir: &File) -> io::Result<()> {
    // SAFETY: the directory stays open and "." is NUL-terminated. Like setup's
    // executable check, avoid requiring faccessat2 for an ordinary Linux process.
    let rc = unsafe {
        let flags = if libc::getuid() == libc::geteuid() && libc::getgid() == libc::getegid() { 0 } else { libc::AT_EACCESS };
        libc::faccessat(dir.as_raw_fd(), c".".as_ptr(), libc::W_OK | libc::X_OK, flags)
    };
    if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

#[cfg(target_os = "linux")]
fn anonymous(dir: &File) -> io::Result<File> {
    // O_EXCL also prevents giving this unnamed inode a name via linkat.
    open_at(dir.as_raw_fd(), c".", libc::O_TMPFILE | libc::O_EXCL | libc::O_RDWR)
}

#[cfg(target_os = "linux")]
fn probe_at(dir: &File) -> Support {
    use std::io::Write;
    let files = || -> io::Result<_> {
        let mut src = anonymous(dir)?;
        src.write_all(b"stack")?;
        Ok((src, anonymous(dir)?))
    };
    // A refusal to create anonymous files says nothing about reflink support.
    let (src, dst) = match files() {
        Ok(pair) => pair,
        Err(e) => return Support::Unknown(format!("cannot prepare anonymous files for the clone check ({e})")),
    };
    classify(super::linux::reflink(&src, &dst))
}

#[cfg(target_os = "linux")]
fn classify(result: io::Result<()>) -> Support {
    match result {
        Ok(()) => Support::Yes("reflink"),
        Err(e) if matches!(e.raw_os_error(), Some(libc::EOPNOTSUPP | libc::ENOTTY | libc::EINVAL | libc::EXDEV | libc::ENOSYS)) => {
            Support::No(format!("the filesystem refused reflink ({e})"))
        }
        Err(e) => Support::Unknown(e.to_string()),
    }
}

/// A clone on macOS requires a destination name. Ask the volume instead.
#[cfg(target_os = "macos")]
fn probe_at(dir: &File) -> Support {
    if let Err(e) = write_access(dir) {
        return Support::Unknown(format!("cannot write in the directory ({e})"));
    }
    let mut attrs = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: 0,
        volattr: libc::ATTR_VOL_INFO | libc::ATTR_VOL_CAPABILITIES,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    #[repr(C)]
    struct Reply {
        len: u32,
        caps: libc::vol_capabilities_attr_t,
    }
    let mut reply = Reply { len: 0, caps: libc::vol_capabilities_attr_t { capabilities: [0; 4], valid: [0; 4] } };
    let size = std::mem::size_of_val(&reply);
    // SAFETY: the descriptor stays open and both C-layout buffers live through the call.
    let rc = unsafe { libc::fgetattrlist(dir.as_raw_fd(), std::ptr::addr_of_mut!(attrs).cast(), std::ptr::addr_of_mut!(reply).cast(), size, 0) };
    if rc != 0 {
        return Support::Unknown(io::Error::last_os_error().to_string());
    }
    if reply.len as usize != size {
        return Support::Unknown("incomplete volume capabilities".into());
    }
    clone_capability(&reply.caps)
}

#[cfg(target_os = "macos")]
fn clone_capability(caps: &libc::vol_capabilities_attr_t) -> Support {
    let interfaces = libc::VOL_CAPABILITIES_INTERFACES;
    if caps.valid[interfaces] & libc::VOL_CAP_INT_CLONE == 0 {
        Support::Unknown("the volume did not report clone support".into())
    } else if caps.capabilities[interfaces] & libc::VOL_CAP_INT_CLONE != 0 {
        Support::Yes("clonefile")
    } else {
        Support::No("the volume does not support clonefile".into())
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn probe_at(_: &File) -> Support {
    Support::Unknown("copy-on-write is not checked on this platform".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[cfg(target_os = "linux")]
    #[test]
    fn only_a_refused_reflink_reports_no_support() {
        assert_eq!(classify(Ok(())), Support::Yes("reflink"));
        for errno in [libc::EOPNOTSUPP, libc::ENOTTY, libc::EINVAL, libc::EXDEV, libc::ENOSYS] {
            assert!(matches!(classify(Err(io::Error::from_raw_os_error(errno))), Support::No(_)), "{errno}");
        }
        for errno in [libc::EACCES, libc::EROFS, libc::EIO] {
            assert!(matches!(classify(Err(io::Error::from_raw_os_error(errno))), Support::Unknown(_)), "{errno}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn only_a_valid_volume_capability_is_an_answer() {
        let mut caps = libc::vol_capabilities_attr_t { capabilities: [0; 4], valid: [0; 4] };
        assert!(matches!(clone_capability(&caps), Support::Unknown(_)));
        caps.valid[libc::VOL_CAPABILITIES_INTERFACES] = libc::VOL_CAP_INT_CLONE;
        assert!(matches!(clone_capability(&caps), Support::No(_)));
        caps.capabilities[libc::VOL_CAPABILITIES_INTERFACES] = libc::VOL_CAP_INT_CLONE;
        assert_eq!(clone_capability(&caps), Support::Yes("clonefile"));
        caps.valid[libc::VOL_CAPABILITIES_INTERFACES] = 0;
        assert!(matches!(clone_capability(&caps), Support::Unknown(_)));
    }

    #[test]
    fn a_link_substituted_after_resolution_is_refused_at_any_depth() {
        let tmp = tempfile::tempdir().unwrap();
        let base = ProbeDir::open(tmp.path()).unwrap();
        let relative = Path::new("state/snapshots/project");
        fs::create_dir_all(tmp.path().join(relative)).unwrap();
        for part in relative.ancestors().filter(|p| !p.as_os_str().is_empty()) {
            let original = tmp.path().join(part);
            let moved = tmp.path().join("moved");
            fs::rename(&original, &moved).unwrap();
            symlink(&moved, &original).unwrap();
            // Even a link to the same directory must fail after resolution.
            assert!(descend(base.file.try_clone().unwrap(), relative).is_err(), "{part:?}");
            fs::remove_file(original).unwrap();
            fs::rename(moved, tmp.path().join(part)).unwrap();
        }
        for path in ["/", "../"] {
            assert!(descend(base.file.try_clone().unwrap(), Path::new(path)).is_err());
        }
    }

    #[test]
    fn a_replacement_cannot_redirect_the_open_probe_or_be_cleaned_up() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("state");
        fs::create_dir(&path).unwrap();
        let held = ProbeDir::open(&path).unwrap();
        let expected = probe(&path);
        let moved = tmp.path().join("moved");
        fs::rename(&path, &moved).unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("keep"), b"sentinel").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o500)).unwrap();
        let result = held.probe_inside(&path);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(result.unwrap(), (expected, fs::metadata(&moved).unwrap().dev()));
        assert_eq!(fs::read(path.join("keep")).unwrap(), b"sentinel");
        assert_eq!(fs::read_dir(&moved).unwrap().count(), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_probe_files_have_no_names_even_while_open() {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let dir = ProbeDir::open(tmp.path()).unwrap();
        let mut src = match anonymous(&dir.file) {
            Ok(file) => file,
            Err(e) => {
                // Accept an unsupported filesystem only if an independent open fails too.
                let direct = fs::OpenOptions::new().read(true).write(true).custom_flags(libc::O_TMPFILE | libc::O_EXCL).open(tmp.path());
                assert!(direct.is_err(), "O_TMPFILE works here but the probe failed: {e}");
                assert!(matches!(probe_at(&dir.file), Support::Unknown(_)), "{e}");
                return;
            }
        };
        let dst = anonymous(&dir.file).unwrap();
        assert_eq!(src.metadata().unwrap().nlink(), 0);
        assert_eq!(dst.metadata().unwrap().nlink(), 0);
        assert_ne!(src.metadata().unwrap().ino(), dst.metadata().unwrap().ino());
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
        src.write_all(b"stack").unwrap();
        assert_eq!(probe_at(&dir.file), classify(crate::cow::linux::reflink(&src, &dst)));
    }
}
