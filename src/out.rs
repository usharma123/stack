//! Text for people on stdout, written so that a closed or failing stdout never panics.
//!
//! `println!` panics when a write fails (a pipe whose reader is gone: `stack ps | head -1`), and
//! std's stdout hides `EBADF` (a descriptor open for reading only) and keeps what a failed write
//! left in its buffer for a flush at exit. [`outln!`](crate::outln) and [`out!`](crate::out)
//! write each piece with `write(2)` itself instead (see [`write_fd`]). The first failure is
//! latched: nothing is written to stdout after it ([`stopped`]), so a reader can never get output
//! from past the point it was lost, and a command printing in a loop can stop. A reader that has
//! gone away (`EPIPE`: `stack ps | head -1`, `stack status | grep -q x`) is an ordinary way to
//! use a command and is not a failure: nothing is said and the exit code is unchanged. Any other
//! failure is said once on stderr, best effort, and [`failed`] then holds: a command that did
//! work keeps its code, one whose only product was the text exits 70 as an undelivered `--json`
//! result does.
//!
//! Diagnostics on stderr go through [`write_stderr_bounded`], which never waits long for a full
//! stderr whose reader is alive but not reading.

use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Set by the first write to stdout that failed. Nothing is written to stdout after it.
static STOPPED: AtomicBool = AtomicBool::new(false);

/// Set when that failure was not a reader gone away (`EPIPE`): it was said on stderr.
static FAILED: AtomicBool = AtomicBool::new(false);

/// Write all of `bytes` to `fd` with `write(2)` itself: no buffer that could deliver them later,
/// and every error the system reports comes back. std's `Stdout` is not used for results because
/// it reports success for a descriptor that is not open for writing (it discards `EBADF`), and
/// because its line buffer keeps what a failed write left behind and flushes it at exit, after
/// the failure was reported.
///
/// A short write continues and `EINTR` retries. Anything else ends the write, including `EAGAIN`
/// from a non-blocking descriptor that is full: whoever made stdout non-blocking asked that
/// writers not wait, std's `write_all` fails there too, and waiting would hold a timed command
/// past its deadline for a reader that may never come. No write is repeated after an error, so
/// nothing can follow a reported failure; at most a prefix was written before it.
pub fn write_fd(fd: RawFd, mut bytes: &[u8]) -> std::io::Result<()> {
    while !bytes.is_empty() {
        // Darwin refuses a single write of more than `INT_MAX` bytes.
        let len = bytes.len().min(i32::MAX as usize - 1);
        // SAFETY: `bytes` is valid for `len` bytes, and `write` only reads them.
        let written = unsafe { libc::write(fd, bytes.as_ptr().cast(), len) };
        match written {
            n if n > 0 => bytes = &bytes[n as usize..],
            0 => return Err(std::io::ErrorKind::WriteZero.into()),
            _ => {
                let e = std::io::Error::last_os_error();
                if e.kind() != std::io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }
    }
    Ok(())
}

/// Whether a write to stdout has failed in this process for a reason other than its reader
/// going away (`EPIPE`), and the failure was said on stderr.
pub fn failed() -> bool {
    FAILED.load(Ordering::Relaxed)
}

/// Whether a write to stdout has failed in this process for any reason, a reader gone away
/// included: nothing more will be written to stdout.
pub fn stopped() -> bool {
    STOPPED.load(Ordering::Relaxed)
}

/// Write `bytes` to stdout unless an earlier write failed. The first failure is returned and,
/// unless it is `EPIPE`, said on stderr (never panicking); every later call returns an error
/// without writing.
pub fn write_bytes(bytes: &[u8]) -> std::io::Result<()> {
    write_bytes_to(libc::STDOUT_FILENO, bytes)
}

/// [`write_bytes`] on `fd` (stdout, but for a test).
fn write_bytes_to(fd: RawFd, bytes: &[u8]) -> std::io::Result<()> {
    if stopped() {
        return Err(earlier());
    }
    write_fd(fd, bytes).inspect_err(|e| {
        if !STOPPED.swap(true, Ordering::Relaxed) && e.kind() != std::io::ErrorKind::BrokenPipe {
            FAILED.store(true, Ordering::Relaxed);
            write_stderr_bounded(format!("error[io]: cannot write to stdout: {e}\n").as_bytes());
        }
    })
}

/// What a write after the first failure returns.
fn earlier() -> std::io::Error {
    std::io::Error::other("an earlier write to stdout failed")
}

/// Format and write to stdout, as [`write_bytes`]. Nothing is formatted once stdout has failed.
pub fn try_print(args: std::fmt::Arguments) -> std::io::Result<()> {
    if stopped() {
        return Err(earlier());
    }
    match args.as_str() {
        Some(s) => write_bytes(s.as_bytes()),
        None => write_bytes(args.to_string().as_bytes()),
    }
}

/// [`try_print`] for a caller with nothing to do about a failure: it was latched (and said, but
/// for `EPIPE`).
pub fn print(args: std::fmt::Arguments) {
    let _ = try_print(args);
}

/// How long the diagnostics of one process may wait in all for room on a full stderr: past
/// it, a diagnostic is written only as far as there is room at once.
const STDERR_WAIT: Duration = Duration::from_secs(2);

/// Set once a diagnostic gave up waiting for room on stderr. Later ones do not wait.
static STDERR_STALLED: AtomicBool = AtomicBool::new(false);

/// Write a diagnostic to stderr, best effort and never panicking: an error is ignored. A full
/// stderr whose reader does not read holds it for [`STDERR_WAIT`] at most, once per process;
/// what did not fit by then is dropped. Neither the descriptor's flags (its open file
/// description is shared with the caller's shell) nor any thread are involved: see
/// [`write_bounded`].
pub fn write_stderr_bounded(bytes: &[u8]) {
    let wait = if STDERR_STALLED.load(Ordering::Relaxed) { Duration::ZERO } else { STDERR_WAIT };
    if let Err(e) = write_bounded(libc::STDERR_FILENO, bytes, wait) {
        if e.kind() == std::io::ErrorKind::TimedOut {
            STDERR_STALLED.store(true, Ordering::Relaxed);
        }
    }
}

/// Write `bytes` to a blocking `fd`, waiting at most `wait` in all for room. Each piece of at
/// most `_POSIX_PIPE_BUF` (512) bytes is written only once `poll` reports `fd` writable: for a
/// pipe that means room for at least `PIPE_BUF` bytes (Linux: a free page; macOS: 512 bytes),
/// so the blocking write that follows completes at once. A descriptor `poll` cannot watch
/// (`POLLNVAL`: macOS character devices such as `/dev/null`, or one that is not open) gets a
/// plain write. Another process filling the same pipe between the `poll` and the write can still
/// block it, as before.
fn write_bounded(fd: RawFd, mut bytes: &[u8], wait: Duration) -> std::io::Result<()> {
    const PIECE: usize = 512;
    let deadline = Instant::now() + wait;
    while !bytes.is_empty() {
        let mut pfd = libc::pollfd { fd, events: libc::POLLOUT, revents: 0 };
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let ms = left.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as libc::c_int;
            // SAFETY: one valid pollfd.
            match unsafe { libc::poll(&mut pfd, 1, ms) } {
                0 => return Err(std::io::ErrorKind::TimedOut.into()),
                n if n > 0 => break,
                _ if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => {}
                _ => return Err(std::io::Error::last_os_error()),
            }
        }
        if pfd.revents & libc::POLLNVAL != 0 {
            return write_fd(fd, bytes);
        }
        // POLLOUT, or POLLERR/POLLHUP: the write says which.
        let piece = &bytes[..bytes.len().min(PIECE)];
        // SAFETY: `piece` is valid for its length, and `write` only reads it.
        let written = unsafe { libc::write(fd, piece.as_ptr().cast(), piece.len()) };
        match written {
            n if n > 0 => bytes = &bytes[n as usize..],
            0 => return Err(std::io::ErrorKind::WriteZero.into()),
            _ => {
                let e = std::io::Error::last_os_error();
                if e.kind() != std::io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }
    }
    Ok(())
}

/// `println!` that cannot panic: see the [module](crate::out).
#[macro_export]
macro_rules! outln {
    () => {
        $crate::out::print(format_args!("\n"))
    };
    ($($arg:tt)*) => {
        $crate::out::print(format_args!("{}\n", format_args!($($arg)*)))
    };
}

/// `print!` that cannot panic: see the [module](crate::out).
#[macro_export]
macro_rules! out {
    ($($arg:tt)*) => {
        $crate::out::print(format_args!($($arg)*))
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::fd::AsRawFd;

    /// After one failed write nothing more is written, even to a descriptor that would take it.
    #[test]
    fn nothing_is_written_after_the_first_failure() {
        let (mut reader, writer) = std::io::pipe().unwrap();
        write_bytes_to(writer.as_raw_fd(), b"before\n").unwrap();
        // A pipe whose reader is gone: EPIPE (Rust ignores SIGPIPE).
        let (gone_r, gone_w) = std::io::pipe().unwrap();
        drop(gone_r);
        assert!(write_bytes_to(gone_w.as_raw_fd(), b"lost\n").is_err());
        // Latched, and not a failure to report: the reader went away.
        assert!(stopped());
        assert!(!failed());
        assert!(write_bytes_to(writer.as_raw_fd(), b"after\n").is_err());
        drop(writer);
        let mut got = String::new();
        reader.read_to_string(&mut got).unwrap();
        assert_eq!(got, "before\n");
    }

    /// A full pipe whose reader is alive but not reading holds a write for the wait and no
    /// longer; one with room takes it at once, whatever it held before.
    #[test]
    fn a_full_pipe_holds_a_bounded_write_for_its_wait_only() {
        use std::io::Write;
        let (mut reader, mut writer) = std::io::pipe().unwrap();
        // Fill it without blocking, then make it blocking again, as an inherited stderr is.
        // SAFETY: fcntl on descriptors this test owns.
        let flags = unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_GETFL) };
        unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) };
        let mut filled = 0;
        while let Ok(n) = writer.write(&[b'x'; 4096]) {
            filled += n;
        }
        unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_SETFL, flags) };
        let started = Instant::now();
        let e = write_bounded(writer.as_raw_fd(), &[b'y'; 2000], Duration::from_millis(300)).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::TimedOut);
        let took = started.elapsed();
        assert!(took >= Duration::from_millis(290) && took < Duration::from_secs(10), "{took:?}");
        // The flags were left as they were: blocking.
        assert_eq!(unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_GETFL) } & libc::O_NONBLOCK, 0);
        let mut held = vec![0; filled];
        reader.read_exact(&mut held).unwrap();
        write_bounded(writer.as_raw_fd(), b"after\n", Duration::ZERO).unwrap();
        drop(writer);
        let mut got = String::new();
        reader.read_to_string(&mut got).unwrap();
        assert_eq!(got, "after\n");
    }
}
