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

use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};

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
            let _ = std::io::Write::write_fmt(&mut std::io::stderr(), format_args!("error[io]: cannot write to stdout: {e}\n"));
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

/// Stdout as an [`std::io::Write`] for a writer that must never see an error (`clap_complete`
/// panics on one). Written as std's stdout writes: through a `LineWriter` of std's capacity, so
/// the pieces that reach `write(2)` end where std's would, a line or more at a time; each by
/// [`write_bytes`], so a failure is latched and said as there. The caller is always told the
/// write succeeded. Flush it at the end.
pub struct Lines(std::io::LineWriter<Raw>);

/// What [`Lines`] buffers into: [`write_bytes`] itself.
struct Raw;

impl std::io::Write for Raw {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        write_bytes(buf).map(|()| buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Default for Lines {
    fn default() -> Self {
        // std's stdout buffers 1 KiB.
        Self(std::io::LineWriter::with_capacity(1024, Raw))
    }
}

impl std::io::Write for Lines {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if !stopped() {
            let _ = self.0.write_all(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if !stopped() {
            let _ = self.0.flush();
        }
        Ok(())
    }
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
}
