//! Copy-on-write file cloning, shared by the Postgres template ([`crate::pgtemplate`]) and
//! snapshots ([`crate::snapshot`]), and the probe `stack doctor` runs on the snapshot store.

use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// What [`clone_file`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cloned {
    /// The file shares `from`'s extents (Linux `FICLONE`, macOS `fclonefileat`).
    Shared,
    /// The file was written again, by a transfer that cannot share extents: its logical
    /// length (as the open source reported it), not a measure of the blocks the copy takes.
    Copied(u64),
}

/// What a tree whose every file [`clone_file`] shared is reported as on this platform.
pub const FILE_CLONE: &str = if cfg!(target_os = "macos") { "clonefile" } else { "reflink" };

/// Copy the regular file `from` to `to` (which must not exist), with `from`'s permission bits
/// (read through the open file, whatever the umask). `from` is opened without following a link
/// and must be a regular file.
///
/// The file is first cloned copy-on-write: `FICLONE` on Linux (Btrfs, XFS), `fclonefileat` on
/// macOS (APFS, which also keeps extended attributes and times). Where that is refused the
/// file is written again by a routine that cannot share extents, and its logical length is
/// returned: `sendfile` on Linux (a read and write loop where the kernel refuses it before
/// moving a byte), `fcopyfile` on macOS with data, extended attributes, times and ACLs but
/// never `COPYFILE_CLONE`, a read and write loop elsewhere. Never `std::fs::copy`, `io::copy`
/// or `copy_file_range`: each may clone, and whether it did is not reported. On Linux and
/// macOS a copy keeps holes where the filesystems support sparse transfers.
///
/// The length is the file's, not a count of writes: copyfile's own count leaves out a
/// compressed file, whose data travels as an attribute.
///
/// Set-user-ID, set-group-ID and sticky bits: on Linux never given to the new file. On macOS
/// the system decides, in the clone and in `fcopyfile`'s `COPYFILE_STAT` alike (which drops
/// the two set-ID bits across a `nosuid` mount, for one). `COPYFILE_STAT` can miss the mode
/// and still succeed, so the permission bits are checked afterwards and set if they differ,
/// with the special bits left as the system left them.
///
/// On Linux and in the macOS fallback `to` stays open from its exclusive creation until its
/// mode is set; a macOS clone is made, mode included, by the one call.
pub fn clone_file(from: &Path, to: &Path) -> io::Result<Cloned> {
    use std::os::unix::fs::OpenOptionsExt;
    // Never blocks on a FIFO put in its place since it was checked; refused unless regular.
    let source = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(from)?;
    let meta = source.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{} is not a regular file", from.display())));
    }
    // A regular file never blocks; the flag has done its work, and must not reach a transfer.
    // SAFETY: a valid open descriptor.
    if unsafe { libc::fcntl(source.as_raw_fd(), libc::F_SETFL, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // The permission bits alone: no set-ID or sticky bit is ours to hand on.
    let mode = meta.permissions().mode() & 0o777;
    #[cfg(target_os = "macos")]
    if !denied(Step::FileClone) {
        use std::os::unix::ffi::OsStrExt;
        let dst = std::ffi::CString::new(to.as_os_str().as_bytes()).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        // SAFETY: a valid open descriptor and a valid NUL-terminated path. fclonefileat makes
        // `to` a clone of the open file (data, mode, attributes) or fails and makes nothing; it
        // never replaces a file.
        if unsafe { libc::fclonefileat(source.as_raw_fd(), libc::AT_FDCWD, dst.as_ptr(), 0) } == 0 {
            return Ok(Cloned::Shared);
        }
    }
    let dest = fs::OpenOptions::new().write(true).create_new(true).mode(mode & 0o700).open(to)?;
    #[cfg(target_os = "linux")]
    if !denied(Step::FileClone) {
        // SAFETY: two valid open descriptors; FICLONE shares the source's extents or fails.
        if unsafe { libc::ioctl(dest.as_raw_fd(), libc::FICLONE, source.as_raw_fd()) } == 0 {
            dest.set_permissions(fs::Permissions::from_mode(mode))?;
            return Ok(Cloned::Shared);
        }
        // A clone that failed part way (Btrfs works extent by extent) may have left some.
        dest.set_len(0)?;
    }
    transfer(&source, &dest, meta.len())?;
    // On macOS COPYFILE_STAT has set the mode, with the system's own filtering of the set-ID
    // bits, which are left as it left them. It can also fail to set it and still report
    // success: the permission bits are checked, and put right or the copy fails.
    #[cfg(target_os = "macos")]
    {
        let made = dest.metadata()?.permissions().mode() & 0o7777;
        if made & 0o777 != mode {
            dest.set_permissions(fs::Permissions::from_mode(mode | (made & 0o7000)))?;
        }
    }
    #[cfg(not(target_os = "macos"))]
    dest.set_permissions(fs::Permissions::from_mode(mode))?;
    Ok(Cloned::Copied(meta.len()))
}

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux::transfer;

/// Copy data, extended attributes, times, flags, mode and ACLs without COPYFILE_CLONE.
/// COPYFILE_DATA lets fcopyfile copy normally when it cannot keep holes. The source
/// starts at offset zero, aligned to any minimum hole size.
#[cfg(target_os = "macos")]
fn transfer(source: &fs::File, dest: &fs::File, _len: u64) -> io::Result<()> {
    const FLAGS: libc::copyfile_flags_t =
        libc::COPYFILE_ACL | libc::COPYFILE_STAT | libc::COPYFILE_XATTR | libc::COPYFILE_DATA | libc::COPYFILE_DATA_SPARSE;
    // SAFETY: two valid open descriptors and a permitted null state.
    if unsafe { libc::fcopyfile(source.as_raw_fd(), dest.as_raw_fd(), std::ptr::null_mut(), FLAGS) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // A test's stand-in for copyfile failing to set the mode without saying so: the new file
    // is left as it was created.
    if denied(Step::CopiedMode) {
        dest.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn transfer(source: &fs::File, dest: &fs::File, _len: u64) -> io::Result<()> {
    read_write(source, dest)
}

/// Read and write every byte: no `io::copy`, which hands file-to-file copies to the kernel.
#[cfg(not(target_os = "macos"))]
fn read_write(mut source: &fs::File, mut dest: &fs::File) -> io::Result<()> {
    use std::io::{Read, Write};
    let mut buf = vec![0u8; 1 << 18];
    loop {
        let n = match source.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        dest.write_all(&buf[..n])?;
    }
}

/// Clone the directory (or file) `src` to `dst`, which must not exist, with one `clonefile`
/// that follows no link: the whole tree shares its extents, or nothing is made.
#[cfg(target_os = "macos")]
pub fn clonefile(src: &Path, dst: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    const CLONE_NOFOLLOW: u32 = 0x0001;
    if denied(Step::TreeClone) {
        return Err(io::Error::from_raw_os_error(libc::ENOTSUP));
    }
    let c = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e));
    let (s, d) = (c(src)?, c(dst)?);
    // SAFETY: both are valid NUL-terminated paths; clonefile only reads them.
    match unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), CLONE_NOFOLLOW) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// A step of a copy that a unit test can have refused, to reach the one after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum Step {
    /// The macOS `clonefile` of a whole tree.
    TreeClone,
    /// The clone of one file (`FICLONE`, `fclonefileat`).
    FileClone,
    /// Linux `sendfile` after a refused clone, leaving the read and write loop.
    KernelCopy,
    /// The mode macOS `fcopyfile` sets on what it copied: the file keeps the one it was made with.
    CopiedMode,
}

/// Whether a test on this thread refused `step`. Compiled only into unit tests: a built
/// `stack` has no such switch, and no environment variable reaches this.
#[cfg(test)]
fn denied(step: Step) -> bool {
    tests::DENIED.with(|d| d.borrow().contains(&step))
}

#[cfg(not(test))]
#[allow(dead_code)]
fn denied(_: Step) -> bool {
    false
}

/// Refuse `steps` on this thread until the guard is dropped (unit tests only).
#[cfg(test)]
pub(crate) fn deny(steps: &[Step]) -> impl Drop {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            tests::DENIED.with(|d| d.borrow_mut().clear());
        }
    }
    tests::DENIED.with(|d| *d.borrow_mut() = steps.to_vec());
    Reset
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
        ("clonefile", clonefile(src, dst))
    }
    #[cfg(target_os = "linux")]
    {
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

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod sparse_tests;

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        pub(super) static DENIED: std::cell::RefCell<Vec<Step>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// Every way a file can be copied on this platform, by the steps refused to reach it, and
    /// whether it then shares extents. `None` leaves the filesystem to decide.
    fn branches() -> Vec<(Vec<Step>, Option<bool>)> {
        let mut all = vec![(vec![], cfg!(target_os = "macos").then_some(true)), (vec![Step::FileClone], Some(false))];
        if cfg!(target_os = "linux") {
            all.push((vec![Step::FileClone, Step::KernelCopy], Some(false)));
        }
        all
    }

    #[test]
    fn every_branch_keeps_contents_and_the_exact_mode_and_says_what_it_did() {
        // Longer than one read of the loop, and not a multiple of it.
        let data: Vec<u8> = (0..(1usize << 19) + 4097).map(|i| (i % 251) as u8).collect();
        for (steps, shared) in branches() {
            let dir = tempfile::tempdir().unwrap();
            let (from, to) = (dir.path().join("a"), dir.path().join("b"));
            fs::write(&from, &data).unwrap();
            // Wider than any umask leaves a new file.
            fs::set_permissions(&from, fs::Permissions::from_mode(0o666)).unwrap();
            let _denied = deny(&steps);
            let cloned = clone_file(&from, &to).unwrap();
            match shared {
                Some(true) => assert_eq!(cloned, Cloned::Shared, "{steps:?}"),
                Some(false) => assert_eq!(cloned, Cloned::Copied(data.len() as u64), "{steps:?}"),
                None => assert!(matches!(cloned, Cloned::Shared) || cloned == Cloned::Copied(data.len() as u64), "{steps:?} {cloned:?}"),
            }
            assert!(fs::read(&to).unwrap() == data, "{steps:?}");
            assert_eq!(fs::metadata(&to).unwrap().permissions().mode() & 0o7777, 0o666, "{steps:?}: the umask does not narrow it");
            assert_eq!(clone_file(&from, &to).unwrap_err().kind(), io::ErrorKind::AlreadyExists, "{steps:?}: never over an existing file");
            assert!(fs::read(&to).unwrap() == data, "{steps:?}");

            let empty = dir.path().join("empty");
            fs::write(&empty, b"").unwrap();
            let cloned = clone_file(&empty, &dir.path().join("e")).unwrap();
            assert!(matches!(cloned, Cloned::Shared | Cloned::Copied(0)), "{steps:?} {cloned:?}");
            assert_eq!(fs::metadata(dir.path().join("e")).unwrap().len(), 0);

            // Neither a link nor a FIFO is followed or blocked on.
            std::os::unix::fs::symlink(&from, dir.path().join("link")).unwrap();
            assert!(clone_file(&dir.path().join("link"), &dir.path().join("c")).is_err());
            let fifo = dir.path().join("fifo");
            let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
            // SAFETY: a valid NUL-terminated path.
            assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
            assert_eq!(clone_file(&fifo, &dir.path().join("d")).unwrap_err().kind(), io::ErrorKind::InvalidData);
            assert!(!dir.path().join("c").exists() && !dir.path().join("d").exists());
        }
    }

    /// What the pre-0.1.27 `std::fs::copy` fallback kept on macOS, the clone and the copy keep.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_copies_keep_extended_attributes_and_times() {
        use std::os::unix::ffi::OsStrExt;
        let c = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
        let name = c(Path::new("com.example.stack-test"));
        let dense = branches().into_iter().map(|(steps, shared)| (steps, shared, false));
        for (steps, shared, sparse) in dense.chain([(vec![Step::FileClone], Some(false), true)]) {
            let dir = tempfile::tempdir().unwrap();
            let (from, to) = (dir.path().join("a"), dir.path().join("b"));
            if sparse {
                sparse_tests::leading_hole(&from);
            } else {
                fs::write(&from, b"data").unwrap();
            }
            fs::set_permissions(&from, fs::Permissions::from_mode(0o640)).unwrap();
            // SAFETY: valid NUL-terminated strings and a five-byte value.
            assert_eq!(unsafe { libc::setxattr(c(&from).as_ptr(), name.as_ptr(), b"value".as_ptr().cast(), 5, 0, 0) }, 0);
            let then = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
            fs::File::options().write(true).open(&from).unwrap().set_modified(then).unwrap();

            let _denied = deny(&steps);
            let cloned = clone_file(&from, &to).unwrap();
            assert_eq!(cloned == Cloned::Shared, shared == Some(true), "{steps:?} {cloned:?}");
            let mut value = [0u8; 16];
            // SAFETY: valid NUL-terminated strings and a buffer of the length given.
            let n = unsafe { libc::getxattr(c(&to).as_ptr(), name.as_ptr(), value.as_mut_ptr().cast(), value.len(), 0, 0) };
            assert_eq!(&value[..n.max(0) as usize], b"value", "{steps:?}: the extended attribute");
            let meta = fs::metadata(&to).unwrap();
            assert_eq!(meta.modified().unwrap(), then, "{steps:?}: the modification time");
            assert_eq!(meta.permissions().mode() & 0o7777, 0o640, "{steps:?}");
            if sparse {
                sparse_tests::check_allocation(&from, &to);
            }
        }
    }

    /// A copy hands on no privilege the platform's own copy would not: nothing on Linux, and
    /// on macOS what the system's clone and `COPYFILE_STAT` leave (as `std::fs::copy`, the
    /// fallback before 0.1.27, did). A `nosuid` destination, where `COPYFILE_STAT` drops the
    /// bit, needs a second mount and is not reached here: what is held is that the copy
    /// branch sets no mode after it.
    #[test]
    fn set_id_bits_are_not_added() {
        for (steps, _) in branches() {
            let dir = tempfile::tempdir().unwrap();
            let (from, to) = (dir.path().join("a"), dir.path().join("b"));
            fs::write(&from, b"data").unwrap();
            fs::set_permissions(&from, fs::Permissions::from_mode(0o4755)).unwrap();
            let _denied = deny(&steps);
            clone_file(&from, &to).unwrap();
            let mode = fs::metadata(&to).unwrap().permissions().mode() & 0o7777;
            assert_eq!(mode & 0o777, 0o755, "{steps:?}");
            // A macOS clone drops the bit itself; the copy keeps what COPYFILE_STAT left, which
            // on one ordinary volume is the source's.
            let kept = cfg!(target_os = "macos") && steps.contains(&Step::FileClone);
            assert_eq!(mode & 0o7000, if kept { 0o4000 } else { 0 }, "{steps:?}");
        }
    }

    /// A compressed file's data can travel as an attribute, which copyfile's own
    /// count leaves out. Build a synthetic decmpfs file with zlib data in the xattr.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_compressed_file_counts_its_logical_length() {
        use std::io::Write;
        use std::os::darwin::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("compressed"), dir.path().join("copy"));
        let data = [b'x'; 8192];
        // decmpfs_disk_header, little endian: magic, type 3 (inline zlib), size.
        let mut header = b"fpmc".to_vec();
        header.extend_from_slice(&3u32.to_le_bytes());
        header.extend_from_slice(&(data.len() as u64).to_le_bytes());
        let mut encoder = flate2::write::ZlibEncoder::new(header, flate2::Compression::default());
        encoder.write_all(&data).unwrap();
        let attr = encoder.finish().unwrap();
        let file = fs::File::create(&from).unwrap();
        // SAFETY: an open file, a NUL-terminated name and a buffer of the given length.
        assert_eq!(unsafe { libc::fsetxattr(file.as_raw_fd(), c"com.apple.decmpfs".as_ptr(), attr.as_ptr().cast(), attr.len(), 0, 0) }, 0);
        // SAFETY: the same open file, now with the compression attribute in place.
        assert_eq!(unsafe { libc::fchflags(file.as_raw_fd(), libc::UF_COMPRESSED) }, 0);
        drop(file);
        assert_ne!(fs::metadata(&from).unwrap().st_flags() & libc::UF_COMPRESSED, 0);
        assert!(fs::read(&from).unwrap() == data);
        let _denied = deny(&[Step::FileClone]);
        assert_eq!(clone_file(&from, &to).unwrap(), Cloned::Copied(data.len() as u64));
        assert!(fs::read(&to).unwrap() == data);
    }

    /// copyfile can fail to set the mode and report success: the permission bits are still
    /// the source's, and no set-ID bit the system did not copy is added in putting them right.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_copy_that_missed_the_mode_is_given_the_permission_bits_alone() {
        for (source, expected) in [(0o666, 0o666), (0o640, 0o640), (0o4755, 0o755)] {
            let dir = tempfile::tempdir().unwrap();
            let (from, to) = (dir.path().join("a"), dir.path().join("b"));
            fs::write(&from, b"data").unwrap();
            fs::set_permissions(&from, fs::Permissions::from_mode(source)).unwrap();
            let _denied = deny(&[Step::FileClone, Step::CopiedMode]);
            assert_eq!(clone_file(&from, &to).unwrap(), Cloned::Copied(4));
            assert_eq!(fs::metadata(&to).unwrap().permissions().mode() & 0o7777, expected, "{source:o}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_refused_tree_clone_makes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("a")).unwrap();
        fs::write(dir.path().join("a/f"), b"data").unwrap();
        {
            let _denied = deny(&[Step::TreeClone]);
            assert_eq!(clonefile(&dir.path().join("a"), &dir.path().join("b")).unwrap_err().raw_os_error(), Some(libc::ENOTSUP));
            assert!(!dir.path().join("b").exists());
        }
        clonefile(&dir.path().join("a"), &dir.path().join("b")).unwrap();
        assert_eq!(fs::read(dir.path().join("b/f")).unwrap(), b"data");
        assert!(clonefile(&dir.path().join("a"), &dir.path().join("b")).is_err(), "never over an existing directory");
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
        if cfg!(target_os = "macos") {
            assert_eq!(found, Support::Yes("clonefile"), "APFS clones");
        }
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
