//! The helper needs its two descriptors between fork and exec. No successful exec,
//! including an unrelated Command::spawn racing setup, should inherit either end.
//! In particular, pipe followed by F_SETFD leaves a window no registry lock can
//! close for callers outside the registry.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

#[cfg(test)]
thread_local! {
    pub(super) static FORCE_FIFO: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(super) fn make() -> io::Result<(OwnedFd, OwnedFd)> {
    #[cfg(test)]
    if FORCE_FIFO.with(std::cell::Cell::get) {
        return fifo();
    }
    // pipe2 is available starting with macOS 27. Keep the binary loadable on macOS 13.
    type Pipe2 = unsafe extern "C" fn(*mut libc::c_int, libc::c_int) -> libc::c_int;
    // SAFETY: lookup in the current process, with a NUL-terminated symbol name.
    let symbol = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"pipe2".as_ptr()) };
    if symbol.is_null() {
        return fifo();
    }
    // SAFETY: the non-null symbol has sys/unistd.h's pipe2 signature. A successful
    // call initializes two new descriptors owned exclusively here.
    unsafe {
        let pipe2 = std::mem::transmute::<*mut libc::c_void, Pipe2>(symbol);
        let mut fds = [-1; 2];
        super::os_check(pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC))?;
        Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])))
    }
}

/// Older systems support atomic close-on-exec on open. Open both ends of a private
/// FIFO without waiting for a peer, then remove the name before starting the command.
/// Use local temporary storage even if the checkout or TMPDIR is on a remote filesystem.
fn fifo() -> io::Result<(OwnedFd, OwnedFd)> {
    let dir = tempfile::Builder::new().permissions(std::fs::Permissions::from_mode(0o700)).tempdir_in("/tmp")?;
    let path = dir.path().join("control");
    let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
    // SAFETY: valid private path, mode grants access only to its owner.
    super::os_check(unsafe { libc::mkfifo(name.as_ptr(), 0o600) })?;
    let flags = libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
    let read = std::fs::OpenOptions::new().read(true).custom_flags(flags).open(&path)?;
    let write = std::fs::OpenOptions::new().write(true).custom_flags(flags).open(&path)?;
    std::fs::remove_file(path)?;
    dir.close()?;
    for fd in [read.as_raw_fd(), write.as_raw_fd()] {
        // SAFETY: both ends are open, owned and have no other mutable status flags.
        super::os_check(unsafe { libc::fcntl(fd, libc::F_SETFL, 0) })?;
    }
    Ok((read.into(), write.into()))
}
