//! Copy-on-write file cloning, shared by the Postgres template ([`crate::pgtemplate`]) and
//! snapshots ([`crate::snapshot`]), and the probe `stack doctor` runs on the snapshot store.

use std::fs;
use std::io;
use std::ffi::{CStr, CString};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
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
/// returned: on Linux each data range `SEEK_DATA`/`SEEK_HOLE` reports, moved by `sendfile` (a
/// read and write loop where the kernel refuses it before moving a byte), every byte where
/// the filesystem reports no holes; `fcopyfile` on macOS with data (sparse where it can),
/// extended attributes, times and ACLs but never `COPYFILE_CLONE`; a read and write loop
/// elsewhere. Never `std::fs::copy`, `io::copy` or `copy_file_range`: each may clone, and
/// whether it did is not reported. The copy keeps holes where the platform and filesystem
/// report them (Linux, macOS); elsewhere a sparse file is written out at its full length.
/// The source must not change while it is copied (see `transfer`).
///
/// The length is the file's logical length, not a count of writes or of the blocks the copy
/// takes: copyfile's own count leaves out a compressed file, whose data travels as an
/// attribute, and a hole is counted at its length though nothing was written for it.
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

/// Write `source`'s `len` bytes to `dest` (both at their start, `dest` empty), extents never
/// shared, holes kept where the filesystem reports them: each data range `lseek` finds
/// (`SEEK_DATA`, then `SEEK_HOLE`) is moved to the same offset by `sendfile` (by a positioned
/// read and write loop where the kernel refuses it before moving a byte), and `dest` is then
/// given the full length, so holes between, after and instead of data stay holes. Where the
/// filesystem answers neither seek before a byte moved, every byte is written ([`dense`]).
///
/// `len` is the source's length when it was opened, and the source is not changed while it
/// is copied (a snapshot's service is stopped; a template is never started): data past `len`
/// is not copied, and a read that meets the end of the file inside a data range fails the
/// copy. A source changed some other way (cut short between ranges, say) is outside that
/// assumption, and its copy is whatever the ranges then read.
#[cfg(target_os = "linux")]
fn transfer(source: &fs::File, dest: &fs::File, len: u64) -> io::Result<()> {
    if !denied(Step::SparseSeek) {
        match sparse(source, dest, len)? {
            Sparse::Copied => return Ok(()),
            // Nothing was written, and `dest` was never seeked: it is empty and at offset 0.
            // A seek that answered moved the source's position, put back to its start; one
            // that did not (a file that cannot seek at all) moved nothing, and the sequential
            // copy below still works for it, as it did before holes were kept.
            Sparse::Dense { rewind } => {
                debug_assert_eq!(dest.metadata().map(|m| m.len()).ok(), Some(0));
                // SAFETY: a valid open descriptor.
                if rewind && unsafe { libc::lseek(source.as_raw_fd(), 0, libc::SEEK_SET) } != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
        }
    }
    dense(source, dest)
}

/// What [`sparse`] did.
#[cfg(target_os = "linux")]
enum Sparse {
    /// Every data range was copied and the length set.
    Copied,
    /// Nothing was written: copy every byte instead, after putting the source back to its
    /// start if `rewind` (a seek on it succeeded).
    Dense { rewind: bool },
}

/// The most one `sendfile` call transfers.
#[cfg(target_os = "linux")]
const SENDFILE_MAX: usize = 0x7fff_f000;

/// Copy `source`'s data ranges below `len` to the same offsets of `dest` and give `dest` the
/// length `len`; [`Sparse::Dense`], with nothing written, where a seek fails before the first
/// byte moved.
///
/// Before a byte has moved, any seek error but `ENXIO` (no data from there on) and `EINTR`
/// (tried again) leaves the copy to [`dense`]: it reads every byte, so a real I/O error shows
/// itself there, and no file the sequential copy handled (one on a filesystem that cannot
/// seek, as some FUSE ones) starts failing. After a byte has moved, such an error fails the
/// copy.
#[cfg(target_os = "linux")]
fn sparse(source: &fs::File, dest: &fs::File, len: u64) -> io::Result<Sparse> {
    let offset = |n: u64| libc::off_t::try_from(n).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "file offset out of range"));
    let seek = |f: &fs::File, at: u64, whence: libc::c_int| -> io::Result<u64> {
        let at = offset(at)?;
        loop {
            // SAFETY: a valid open descriptor.
            let r = unsafe { libc::lseek(f.as_raw_fd(), at, whence) };
            // Never negative unless -1: the error.
            match u64::try_from(r) {
                Ok(n) => return Ok(n),
                Err(_) => {
                    let e = io::Error::last_os_error();
                    if e.raw_os_error() != Some(libc::EINTR) {
                        return Err(e);
                    }
                }
            }
        }
    };
    let mut moved = false;
    // Whether a seek on the source succeeded, moving its position.
    let mut rewind = false;
    // Whether sendfile still may be tried: once refused, ranges go by hand.
    let mut kernel = !denied(Step::KernelCopy);
    let mut pos = 0;
    while pos < len {
        let start = match seek(source, pos, libc::SEEK_DATA) {
            Ok(n) => n,
            // No data at or after `pos`: the rest is hole.
            Err(e) if e.raw_os_error() == Some(libc::ENXIO) => break,
            Err(_) if !moved => return Ok(Sparse::Dense { rewind }),
            Err(e) => return Err(e),
        };
        rewind = true;
        if start >= len {
            break;
        }
        let end = match seek(source, start, libc::SEEK_HOLE) {
            Ok(n) => n.min(len),
            Err(_) if !moved => return Ok(Sparse::Dense { rewind }),
            Err(e) => return Err(e),
        };
        if end <= start {
            // A filesystem that answers SEEK_HOLE before its own SEEK_DATA: unusable.
            if !moved {
                return Ok(Sparse::Dense { rewind });
            }
            return Err(io::Error::other("the source's data and holes changed while it was copied"));
        }
        let mut at = start;
        if kernel {
            seek(dest, start, libc::SEEK_SET)?;
            while at < end {
                let mut off = offset(at)?;
                let count = usize::try_from(end - at).unwrap_or(SENDFILE_MAX).min(SENDFILE_MAX);
                // SAFETY: two valid open descriptors and a valid offset, which sendfile reads
                // from (leaving the source's position alone) and advances; it writes at
                // `dest`'s position, through the page cache, and never remaps.
                let n = unsafe { libc::sendfile(dest.as_raw_fd(), source.as_raw_fd(), &mut off, count) };
                if n > 0 {
                    moved = true;
                    at = u64::try_from(off).map_err(|_| io::Error::other("sendfile returned a negative offset"))?;
                    continue;
                }
                if n == 0 {
                    return Err(shrunk());
                }
                let e = io::Error::last_os_error();
                if e.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                if moved {
                    return Err(e);
                }
                // Refused before a byte moved (unsupported for the pair, or denied by a
                // sandbox, as seccomp does with EPERM): by hand, where a real I/O error shows
                // itself again.
                kernel = false;
                break;
            }
        }
        if at < end {
            read_write_range(source, dest, at, end)?;
            moved = true;
        }
        pos = end;
    }
    // Holes after the last data, or a file that is all hole, end where the source does.
    dest.set_len(len)?;
    Ok(Sparse::Copied)
}

/// A source with less data than its length said: it changed while it was copied.
#[cfg(target_os = "linux")]
fn shrunk() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "the source ended before its length: it changed while it was copied")
}

/// Read `source`'s bytes from `start` to `end` and write them at the same offsets of `dest`.
#[cfg(target_os = "linux")]
fn read_write_range(source: &fs::File, dest: &fs::File, start: u64, end: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    let mut buf = vec![0u8; 1 << 18];
    let mut at = start;
    while at < end {
        let want = usize::try_from(end - at).unwrap_or(buf.len()).min(buf.len());
        let n = match source.read_at(&mut buf[..want], at) {
            Ok(0) => return Err(shrunk()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        dest.write_all_at(&buf[..n], at)?;
        at += n as u64;
    }
    Ok(())
}

/// Write every byte of `source` to `dest` (both at their start), extents never shared.
#[cfg(target_os = "linux")]
fn dense(source: &fs::File, dest: &fs::File) -> io::Result<()> {
    let mut moved = false;
    while !denied(Step::KernelCopy) {
        // SAFETY: two valid open descriptors; a null offset reads from, and advances, the
        // source's own position. sendfile copies through the page cache and never remaps.
        let n = unsafe { libc::sendfile(dest.as_raw_fd(), source.as_raw_fd(), std::ptr::null_mut(), SENDFILE_MAX) };
        if n == 0 {
            return Ok(());
        }
        if n > 0 {
            moved = true;
            continue;
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        if moved {
            return Err(e);
        }
        // Refused before a byte moved (unsupported for the pair, or denied by a sandbox, as
        // seccomp does with EPERM): by hand, where a real I/O error shows itself again.
        break;
    }
    read_write(source, dest)
}

/// Write every byte of `source` to `dest`, with `source`'s extended attributes, times, flags,
/// mode and ACL, holes kept where copyfile can. The flags are `COPYFILE_ALL` and
/// `COPYFILE_DATA_SPARSE`, so no `COPYFILE_CLONE`: copyfile reads and writes the data (and
/// fcopyfile never clones, whatever the flags). With `COPYFILE_DATA` also given, copyfile(3)
/// falls back to a full copy where a sparse one cannot be made (a source that is not sparse,
/// a filesystem without holes), rather than fail. `len` is not needed: copyfile copies to the
/// source's end.
#[cfg(target_os = "macos")]
fn transfer(source: &fs::File, dest: &fs::File, _len: u64) -> io::Result<()> {
    const COPYFILE_ALL: libc::copyfile_flags_t = libc::COPYFILE_ACL | libc::COPYFILE_STAT | libc::COPYFILE_XATTR | libc::COPYFILE_DATA;
    // A test's stand-in for a copy that writes every byte: the flags of 0.1.27 and before.
    let flags = if denied(Step::SparseSeek) { COPYFILE_ALL } else { COPYFILE_ALL | libc::COPYFILE_DATA_SPARSE };
    // SAFETY: two valid open descriptors (the source at offset 0, a multiple of any hole size,
    // as a sparse fcopyfile requires); a null state is allowed.
    if unsafe { libc::fcopyfile(source.as_raw_fd(), dest.as_raw_fd(), std::ptr::null_mut(), flags) } != 0 {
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
    /// Copying data ranges alone (Linux `SEEK_DATA`/`SEEK_HOLE`, macOS `COPYFILE_DATA_SPARSE`),
    /// leaving a copy that writes every byte, holes included.
    SparseSeek,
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

/// [`probe`] relative to the open directory `dir` (`shown` names it in messages), which may be
/// open for search alone: a scratch directory is made in it (`mkdirat`) and opened, and the
/// rest happens relative to that descriptor ([`probe_in`]), so nothing is made anywhere but
/// inside the directory that was opened, even if a path to it now leads elsewhere. The
/// scratch directory is removed only while its name still holds the directory opened.
pub fn probe_at(dir: BorrowedFd<'_>, shown: &Path) -> Support {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
    let name = CString::new(format!(".stack-cow-probe-{}-{nanos}", std::process::id())).expect("no NUL");
    // SAFETY: a valid directory descriptor and a NUL-terminated name.
    if unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
        return Support::Unknown(format!("cannot write in {}: {}", shown.display(), io::Error::last_os_error()));
    }
    match adopt(dir, name) {
        Ok(made) => probe_in(made.fd.as_fd(), shown),
        Err(e) => Support::Unknown(format!("cannot write in {}: {e}", shown.display())),
    }
}

/// Open `name` in `dir` with no link followed: a directory, owned by this user, and empty, as
/// far as can be told the one just made there (an error, and nothing removed, otherwise).
fn adopt(dir: BorrowedFd<'_>, name: CString) -> io::Result<Made<'_>> {
    let fd = open_in(dir, &name, libc::O_RDONLY | libc::O_DIRECTORY)?;
    let st = stat(fd.as_fd(), None)?;
    // SAFETY: geteuid has no preconditions.
    if st.st_uid != unsafe { libc::geteuid() } || !is_empty(fd.as_fd())? {
        return Err(io::Error::other("the scratch directory was replaced before it was opened"));
    }
    Ok(Made { parent: dir, name, id: (st.st_dev, st.st_ino), fd })
}

/// The scratch directory, open, and how to remove it: by name only while that name still
/// holds the same directory (device and inode), and never if it holds something else.
struct Made<'a> {
    parent: BorrowedFd<'a>,
    name: CString,
    id: (libc::dev_t, libc::ino_t),
    fd: OwnedFd,
}

impl Drop for Made<'_> {
    fn drop(&mut self) {
        if stat(self.parent, Some(&self.name)).is_ok_and(|st| (st.st_dev, st.st_ino) == self.id) {
            // SAFETY: a valid directory descriptor and a NUL-terminated name; a directory that
            // is not empty is left.
            unsafe { libc::unlinkat(self.parent.as_raw_fd(), self.name.as_ptr(), libc::AT_REMOVEDIR) };
        }
    }
}

/// Removes the file `.1` from the directory `.0` when dropped: armed only once the file was
/// created, so nothing that was there before is removed.
struct Remove<'a>(BorrowedFd<'a>, &'static CStr);

impl Drop for Remove<'_> {
    fn drop(&mut self) {
        // SAFETY: a valid directory descriptor and a NUL-terminated name.
        unsafe { libc::unlinkat(self.0.as_raw_fd(), self.1.as_ptr(), 0) };
    }
}

/// In the scratch directory `scratch`: create `a` (exclusively), clone it to `b`, and remove
/// what was created, on every way out.
fn probe_in(scratch: BorrowedFd<'_>, shown: &Path) -> Support {
    use std::io::Write;
    let cannot = |e: io::Error| Support::Unknown(format!("cannot write in {}: {e}", shown.display()));
    let mut source = match open_in(scratch, c"a", libc::O_RDWR | libc::O_CREAT | libc::O_EXCL) {
        Ok(fd) => fs::File::from(fd),
        Err(e) => return cannot(e),
    };
    let _a = Remove(scratch, c"a");
    if let Err(e) = source.write_all(b"stack") {
        return cannot(e);
    }
    #[cfg(target_os = "macos")]
    let result = {
        // SAFETY: valid descriptors and a NUL-terminated name; fclonefileat makes `b` in
        // `scratch`, or nothing, and never replaces a file.
        let made = unsafe { libc::fclonefileat(source.as_raw_fd(), scratch.as_raw_fd(), c"b".as_ptr(), 0) } == 0;
        let r = if made { Ok(()) } else { Err(io::Error::last_os_error()) };
        ("clonefile", r)
    };
    #[cfg(target_os = "macos")]
    let _b = result.1.is_ok().then(|| Remove(scratch, c"b"));
    #[cfg(target_os = "linux")]
    let (_b, result) = match open_in(scratch, c"b", libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL) {
        Err(e) => (None, ("reflink", Err(e))),
        Ok(dest) => {
            let armed = Remove(scratch, c"b");
            // SAFETY: two valid open descriptors; FICLONE shares the source's extents or fails.
            let r = match unsafe { libc::ioctl(dest.as_raw_fd(), libc::FICLONE, source.as_raw_fd()) } {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            };
            (Some(armed), ("reflink", r))
        }
    };
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let result = {
        let _ = (&source, scratch);
        ("", Err(io::Error::new(io::ErrorKind::Unsupported, "copy-on-write is not checked on this platform")))
    };
    classify(result)
}

/// Open `name` in `dir`, never following a link.
fn open_in(dir: BorrowedFd<'_>, name: &CStr, flags: libc::c_int) -> io::Result<OwnedFd> {
    // SAFETY: a valid directory descriptor and a NUL-terminated name; the mode is read only
    // with O_CREAT.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0o600 as libc::c_uint) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a descriptor just opened, owned by nothing else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// `fstat` of `fd`, or with a name `fstatat` of `name` in it, no link followed.
fn stat(fd: BorrowedFd<'_>, name: Option<&CStr>) -> io::Result<libc::stat> {
    // SAFETY: a zeroed stat is a valid buffer to fill.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: a valid descriptor, a NUL-terminated name and a buffer.
    let r = unsafe {
        match name {
            Some(name) => libc::fstatat(fd.as_raw_fd(), name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW),
            None => libc::fstat(fd.as_raw_fd(), &mut st),
        }
    };
    if r == 0 { Ok(st) } else { Err(io::Error::last_os_error()) }
}

/// Whether the directory open at `fd` (for reading) holds nothing but `.` and `..`.
fn is_empty(fd: BorrowedFd<'_>) -> io::Result<bool> {
    let dup = fd.try_clone_to_owned()?;
    // SAFETY: a descriptor of our own, which the stream takes over (and closes) on success.
    let stream = unsafe { libc::fdopendir(dup.as_raw_fd()) };
    if stream.is_null() {
        return Err(io::Error::last_os_error());
    }
    std::mem::forget(dup);
    let mut empty = true;
    loop {
        // SAFETY: an open directory stream.
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            break;
        }
        // SAFETY: readdir returned an entry whose name is NUL-terminated.
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        if name != c"." && name != c".." {
            empty = false;
            break;
        }
    }
    // SAFETY: the open stream, closed once.
    unsafe { libc::closedir(stream) };
    Ok(empty)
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
        for (steps, shared) in branches() {
            let dir = tempfile::tempdir().unwrap();
            let (from, to) = (dir.path().join("a"), dir.path().join("b"));
            fs::write(&from, b"data").unwrap();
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

    /// A compressed file's data travels as an attribute, which copyfile's own count of bytes
    /// leaves out: the copy is still reported at the file's length. The source is a file the
    /// system ships compressed (`ditto --hfsCompression` clones, and compresses nothing, where
    /// this was written); without one the other branch tests still hold the accounting.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_compressed_file_copied_in_full_counts_its_length() {
        use std::os::darwin::fs::MetadataExt;
        const UF_COMPRESSED: u32 = 0x20;
        let compressed = |p: &Path| fs::metadata(p).is_ok_and(|m| m.is_file() && m.st_flags() & UF_COMPRESSED != 0);
        let Some(from) = ["/usr/share/man/man1/ls.1", "/usr/share/man/man1/cp.1", "/usr/bin/true"].iter().map(Path::new).find(|p| compressed(p)) else {
            eprintln!("no compressed system file to copy: skipped");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let to = dir.path().join("b");
        let data = fs::read(from).unwrap();
        let _denied = deny(&[Step::FileClone]);
        assert_eq!(clone_file(from, &to).unwrap(), Cloned::Copied(data.len() as u64));
        assert!(fs::read(&to).unwrap() == data);
        eprintln!("copied {} ({} bytes), compressed after: {}", from.display(), data.len(), compressed(&to));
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

    const MIB: u64 = 1 << 20;

    /// A file of `len` bytes holding `chunks` (offset, length, in order) of data and holes
    /// elsewhere, written at those offsets alone so the filesystem may leave the rest
    /// unallocated. Each chunk is written past the end and the length set last: APFS keeps a
    /// hole of 16 MiB or more before a file's first data, and zero-fills any other a write or
    /// a longer length opens (the measurement test shows how much).
    fn sparse_file(path: &Path, len: u64, chunks: &[(u64, usize)]) -> Vec<u8> {
        use std::os::unix::fs::FileExt;
        let f = fs::File::create(path).unwrap();
        let mut whole = vec![0u8; usize::try_from(len).unwrap()];
        for (n, &(at, size)) in chunks.iter().enumerate() {
            let data: Vec<u8> = (0..size).map(|i| ((i + n * 7) % 253) as u8 + 1).collect();
            f.write_all_at(&data, at).unwrap();
            let at = usize::try_from(at).unwrap();
            whole[at..at + size].copy_from_slice(&data);
        }
        f.set_len(len).unwrap();
        f.sync_all().unwrap();
        whole
    }

    /// The bytes the filesystem allocated to `path`.
    fn allocated(path: &Path) -> u64 {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(path).unwrap().blocks() * 512
    }

    /// Every way a file is copied rather than cloned, by the steps refused to reach it, with
    /// whether that way keeps holes.
    fn copy_branches() -> Vec<(Vec<Step>, bool)> {
        let mut all = Vec::new();
        for (steps, shared) in branches() {
            if shared == Some(false) {
                let mut dense = steps.clone();
                dense.push(Step::SparseSeek);
                all.push((steps, cfg!(any(target_os = "linux", target_os = "macos"))));
                all.push((dense, false));
            }
        }
        all
    }

    /// Whether the filesystem reports a hole in `path` (`SEEK_DATA` past 0, or `SEEK_HOLE`
    /// before its end): a file may be stored sparsely and still be reported as all data,
    /// and then a copy that follows the reports is rightly dense.
    fn reports_holes(path: &Path) -> String {
        let f = fs::File::open(path).unwrap();
        let len = f.metadata().unwrap().len();
        let at = |whence| {
            // SAFETY: a valid open descriptor.
            let r = unsafe { libc::lseek(f.as_raw_fd(), 0, whence) };
            if r < 0 { format!("{}", io::Error::last_os_error()) } else { r.to_string() }
        };
        let (data, hole) = (at(libc::SEEK_DATA), at(libc::SEEK_HOLE));
        let holes = data.parse::<u64>().is_ok_and(|d| d > 0) || hole.parse::<u64>().is_ok_and(|h| h < len);
        if holes { String::new() } else { format!("SEEK_DATA from 0 gave {data}, SEEK_HOLE from 0 gave {hole}, length {len}") }
    }

    /// Copy two sparse files the way `steps` reach and check their length, bytes and mode, and,
    /// where `keeps_holes`, that the copy takes no more space than the source, give or take a
    /// block or two. The bound needs a source the filesystem stored and reports as sparse: when
    /// it is not, the test fails under `CI` (where a pass is the evidence) and otherwise says
    /// so and skips the bound alone.
    fn copy_sparse(steps: &[Step], keeps_holes: bool) {
        // Holes before, between and after two data chunks at offsets no block size divides
        // (stored sparsely where expected: Linux); and one hole of 20 MiB before data that ends
        // the file, the shape APFS keeps sparse too (it zero-fills a hole under 16 MiB, and any
        // after a file's first data).
        // Length, data chunks (offset, length), and whether the filesystem should store it sparsely.
        type Layout = (u64, &'static [(u64, usize)], bool);
        let layouts: [Layout; 2] =
            [(9 * MIB + 77, &[(3 * MIB + 123, 5000), (7 * MIB + 4321, 7000)], cfg!(target_os = "linux")), (20 * MIB + 9077, &[(20 * MIB + 77, 9000)], true)];
        for (len, chunks, expected) in layouts {
            let dir = tempfile::tempdir().unwrap();
            let (from, to) = (dir.path().join("a"), dir.path().join("b"));
            let whole = sparse_file(&from, len, chunks);
            fs::set_permissions(&from, fs::Permissions::from_mode(0o640)).unwrap();
            let _denied = deny(steps);
            assert_eq!(clone_file(&from, &to).unwrap(), Cloned::Copied(len), "{steps:?}: the logical length");
            assert_eq!(fs::metadata(&to).unwrap().len(), len, "{steps:?}");
            assert!(fs::read(&to).unwrap() == whole, "{steps:?}: every byte");
            assert_eq!(fs::metadata(&to).unwrap().permissions().mode() & 0o7777, 0o640, "{steps:?}");
            if !keeps_holes {
                continue;
            }
            let (source, copy) = (allocated(&from), allocated(&to));
            // At least a 3 MiB hole allocated nothing, and the filesystem says where it is.
            let reported = reports_holes(&from);
            if source + 2 * MIB > len || !reported.is_empty() {
                let why = format!("{steps:?} {chunks:?} in {}: the source took {source} of {len} bytes; {reported}", dir.path().display());
                assert!(!expected || std::env::var_os("CI").is_none(), "the filesystem did not store or report the source as sparse: {why}");
                eprintln!("holes not measured: {why}");
                continue;
            }
            assert!(copy <= source + (64 << 10), "{steps:?}: the copy took {copy} bytes of {len}, the source {source}");
            if source < len / 8 {
                assert!(copy < len / 4, "{steps:?}: the copy took {copy} bytes of {len} (source {source})");
            }
        }
    }

    /// The copy after a refused clone: `sendfile` of each data range on Linux, a sparse
    /// `fcopyfile` on macOS.
    #[test]
    fn a_copy_keeps_a_sparse_files_holes_its_length_bytes_and_mode() {
        copy_sparse(&[Step::FileClone], cfg!(any(target_os = "linux", target_os = "macos")));
    }

    /// Linux with `sendfile` refused: each data range read and written at its offset.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_read_write_copy_keeps_a_sparse_files_holes_its_length_bytes_and_mode() {
        copy_sparse(&[Step::FileClone, Step::KernelCopy], true);
    }

    /// Ranges not asked for (Linux) or a sparse copy not asked for (macOS): every byte written,
    /// as before holes were kept, byte for byte the same file.
    #[test]
    fn a_dense_copy_of_a_sparse_file_is_byte_identical() {
        copy_sparse(&[Step::FileClone, Step::SparseSeek], false);
        if cfg!(target_os = "linux") {
            copy_sparse(&[Step::FileClone, Step::KernelCopy, Step::SparseSeek], false);
        }
    }

    /// A source that cannot seek at all (a pipe stands in for a FUSE file that refuses
    /// `lseek`): the sparse walk gives up with nothing written and nothing to put back, and the
    /// sequential copy still reads it through, as it did before holes were kept.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_source_that_cannot_seek_is_still_copied_in_sequence() {
        use std::io::Write;
        use std::os::fd::FromRawFd;
        let data: Vec<u8> = (0..10_000).map(|i| (i % 241) as u8).collect();
        let pipe = || {
            let mut fds = [0; 2];
            // SAFETY: a valid two-element array for pipe to fill.
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            // SAFETY: two descriptors pipe just returned, owned by nothing else.
            let (r, mut w) = unsafe { (fs::File::from_raw_fd(fds[0]), fs::File::from_raw_fd(fds[1])) };
            // Less than a pipe holds: written whole before it is read.
            w.write_all(&data).unwrap();
            r
        };
        let dir = tempfile::tempdir().unwrap();
        let dest = fs::File::options().write(true).create_new(true).open(dir.path().join("probe")).unwrap();
        assert!(matches!(sparse(&pipe(), &dest, data.len() as u64).unwrap(), Sparse::Dense { rewind: false }));
        assert_eq!(dest.metadata().unwrap().len(), 0, "nothing written");
        let dest = fs::File::options().write(true).create_new(true).open(dir.path().join("b")).unwrap();
        transfer(&pipe(), &dest, data.len() as u64).unwrap();
        assert!(fs::read(dir.path().join("b")).unwrap() == data);
    }

    #[test]
    fn a_copy_of_a_file_all_hole_or_ending_in_one_keeps_its_exact_length() {
        for (steps, _) in copy_branches() {
            let dir = tempfile::tempdir().unwrap();
            let _denied = deny(&steps);
            for (name, len, chunks) in [("all-hole", 4 * MIB + 1, &[][..]), ("trailing", 5 * MIB + 3, &[(10, 100)][..]), ("one-byte-hole", 1, &[][..])] {
                let (from, to) = (dir.path().join(name), dir.path().join(format!("{name}.copy")));
                let whole = sparse_file(&from, len, chunks);
                assert_eq!(clone_file(&from, &to).unwrap(), Cloned::Copied(len), "{steps:?} {name}");
                assert_eq!(fs::metadata(&to).unwrap().len(), len, "{steps:?} {name}");
                assert!(fs::read(&to).unwrap() == whole, "{steps:?} {name}");
            }
        }
    }

    #[test]
    fn a_copy_of_a_dense_or_empty_file_is_byte_identical() {
        // Longer than a read of the loop and one sparse range, a multiple of no block size.
        let data: Vec<u8> = (0..(3usize << 18) + 4093).map(|i| (i % 249) as u8).collect();
        for (steps, _) in copy_branches() {
            let dir = tempfile::tempdir().unwrap();
            let _denied = deny(&steps);
            for (name, bytes) in [("dense", &data[..]), ("empty", &[][..])] {
                let (from, to) = (dir.path().join(name), dir.path().join(format!("{name}.copy")));
                fs::write(&from, bytes).unwrap();
                assert_eq!(clone_file(&from, &to).unwrap(), Cloned::Copied(bytes.len() as u64), "{steps:?} {name}");
                assert!(fs::read(&to).unwrap() == bytes, "{steps:?} {name}");
            }
        }
    }

    /// The sparse copy on macOS is still copyfile's, with what it carries besides the data.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_macos_sparse_copy_keeps_extended_attributes_and_times() {
        use std::os::unix::ffi::OsStrExt;
        let c = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
        let name = c(Path::new("com.example.stack-test"));
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("a"), dir.path().join("b"));
        // The 20 MiB leading hole APFS keeps: a source that is really sparse, so the sparse
        // copy runs rather than copyfile's fallback to a full one.
        let len = 20 * MIB + 3077;
        let whole = sparse_file(&from, len, &[(20 * MIB + 77, 3000)]);
        if allocated(&from) > len / 4 || !reports_holes(&from).is_empty() {
            eprintln!("the filesystem stored the source densely ({} of {len} bytes; {}): skipped", allocated(&from), reports_holes(&from));
            return;
        }
        // SAFETY: valid NUL-terminated strings and a five-byte value.
        assert_eq!(unsafe { libc::setxattr(c(&from).as_ptr(), name.as_ptr(), b"value".as_ptr().cast(), 5, 0, 0) }, 0);
        let then = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        fs::File::options().write(true).open(&from).unwrap().set_modified(then).unwrap();
        let _denied = deny(&[Step::FileClone]);
        assert_eq!(clone_file(&from, &to).unwrap(), Cloned::Copied(len));
        assert!(fs::read(&to).unwrap() == whole);
        assert!(allocated(&to) <= allocated(&from) + (64 << 10), "the copy kept the hole: {} bytes", allocated(&to));
        let mut value = [0u8; 16];
        // SAFETY: valid NUL-terminated strings and a buffer of the length given.
        let n = unsafe { libc::getxattr(c(&to).as_ptr(), name.as_ptr(), value.as_mut_ptr().cast(), value.len(), 0, 0) };
        assert_eq!(&value[..n.max(0) as usize], b"value");
        assert_eq!(fs::metadata(&to).unwrap().modified().unwrap(), then);
    }

    /// Prints, for two 32 MiB files holding 64 KiB of data (four scattered 16 KiB chunks;
    /// one chunk at the end), the bytes allocated to the source and to a copy made each way,
    /// one line per file and way:
    /// `sparse-copy-measure: os=<os> layout=<scattered|tail> way=<way> holes=<kept|written> logical=<n> source_allocated=<n> copy_allocated=<n>`.
    /// Run with `--nocapture` to see the lines.
    #[test]
    fn a_sparse_copy_measurement_prints_allocated_bytes() {
        let len = 32 * MIB;
        let scattered: Vec<(u64, usize)> = (0..4).map(|i| (i * 8 * MIB + 3 * MIB + 17, 16 << 10)).collect();
        let tail = vec![(len - (64 << 10), 64 << 10)];
        for ((steps, _), (layout, chunks)) in copy_branches().into_iter().flat_map(|b| [(b.clone(), ("scattered", &scattered)), (b, ("tail", &tail))]) {
            let dir = tempfile::tempdir().unwrap();
            let (from, to) = (dir.path().join("a"), dir.path().join("b"));
            let whole = sparse_file(&from, len, chunks);
            let _denied = deny(&steps);
            assert_eq!(clone_file(&from, &to).unwrap(), Cloned::Copied(len));
            assert!(fs::read(&to).unwrap() == whole);
            let way = match (cfg!(target_os = "macos"), steps.contains(&Step::KernelCopy)) {
                (true, _) => "fcopyfile",
                (false, true) => "read-write",
                (false, false) if cfg!(target_os = "linux") => "sendfile",
                _ => "read-write",
            };
            let holes = if steps.contains(&Step::SparseSeek) { "written" } else { "kept" };
            eprintln!(
                "sparse-copy-measure: os={} layout={layout} way={way} holes={holes} logical={len} source_allocated={} copy_allocated={}",
                std::env::consts::OS,
                allocated(&from),
                allocated(&to)
            );
        }
    }

    /// A name taken in the scratch directory before the probe made it (it was replaced by
    /// another directory meanwhile): the exclusive create fails, and what was there stays.
    #[test]
    fn a_file_already_in_the_scratch_directory_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a"), b"theirs").unwrap();
        let held = fs::File::open(dir.path()).unwrap();
        assert!(matches!(probe_in(held.as_fd(), dir.path()), Support::Unknown(why) if why.contains("exists")));
        assert_eq!(fs::read(dir.path().join("a")).unwrap(), b"theirs");
        assert!(!dir.path().join("b").exists());
    }

    /// A scratch name that holds another directory than the one made: one with something in it
    /// is not taken for it, and one swapped in after it was opened is not removed.
    #[test]
    fn a_scratch_name_swapped_for_another_directory_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let held = fs::File::open(dir.path()).unwrap();
        fs::create_dir(dir.path().join("full")).unwrap();
        fs::write(dir.path().join("full/f"), b"theirs").unwrap();
        assert!(adopt(held.as_fd(), c"full".into()).is_err());
        assert_eq!(fs::read(dir.path().join("full/f")).unwrap(), b"theirs");

        fs::create_dir(dir.path().join("x")).unwrap();
        let made = adopt(held.as_fd(), c"x".into()).unwrap();
        fs::rename(dir.path().join("x"), dir.path().join("moved")).unwrap();
        fs::create_dir(dir.path().join("x")).unwrap();
        drop(made);
        assert!(dir.path().join("x").is_dir() && dir.path().join("moved").is_dir(), "neither is removed");

        // The one made, still in place, is removed.
        fs::create_dir(dir.path().join("y")).unwrap();
        drop(adopt(held.as_fd(), c"y".into()).unwrap());
        assert!(!dir.path().join("y").exists());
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

        let open = |p: &Path| fs::File::open(p).unwrap();
        let held = open(dir.path());
        let by_fd = probe_at(std::os::fd::AsFd::as_fd(&held), dir.path());
        assert_eq!(by_fd, found, "the same answer by descriptor");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0, "the probe by descriptor cleaned up");

        let missing = dir.path().join("missing");
        assert!(matches!(probe(&missing), Support::Unknown(_)));
        assert!(!missing.exists(), "nothing is created");

        let locked = dir.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
        // SAFETY: geteuid has no preconditions. Root writes through a read-only mode.
        if unsafe { libc::geteuid() } != 0 {
            assert!(matches!(probe(&locked), Support::Unknown(_)));
            assert!(matches!(probe_at(std::os::fd::AsFd::as_fd(&open(&locked)), &locked), Support::Unknown(_)));
            assert_eq!(fs::read_dir(&locked).unwrap().count(), 0);
        }
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    }
}
