//! CLI output. Keep std's formatting and line buffering, but observe errors (even
//! EBADF, which std's stdout hides). Never retry buffered bytes once a write has failed.
//! JSON results use only the unbuffered writer. MCP and child streams are independent.

use std::io::{self, LineWriter, Write};
use std::os::fd::RawFd;
use std::sync::{LazyLock, Mutex};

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
pub fn write_fd(fd: RawFd, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        let written = write_some(fd, bytes)?;
        bytes = &bytes[written..];
    }
    Ok(())
}

/// The same system call for text and structured output. Never change inherited fd flags.
fn write_some(fd: RawFd, bytes: &[u8]) -> io::Result<usize> {
    if bytes.is_empty() {
        return Ok(0);
    }
    // Darwin refuses a single write of more than INT_MAX bytes.
    let len = bytes.len().min(i32::MAX as usize - 1);
    loop {
        // SAFETY: bytes is readable for len bytes and write only reads them.
        match unsafe { libc::write(fd, bytes.as_ptr().cast(), len) } {
            n if n > 0 => return Ok(n as usize),
            0 => return Err(io::ErrorKind::WriteZero.into()),
            _ => {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }
    }
}

struct Raw {
    fd: RawFd,
    failure: Option<io::Error>,
}

fn copy_error(error: &io::Error) -> io::Error {
    error.raw_os_error().map_or_else(|| error.kind().into(), io::Error::from_raw_os_error)
}

impl Raw {
    fn check(&self) -> io::Result<()> {
        match &self.failure {
            Some(e) => Err(copy_error(e)),
            None => Ok(()),
        }
    }
}

impl Write for Raw {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // The latch sits below LineWriter. Even a flush on drop cannot resubmit a prefix.
        self.check()?;
        let mut offered = buf;
        loop {
            match write_some(self.fd, offered) {
                Ok(n) => return Ok(n),
                // LineWriter passes a large fragment straight through. A datagram too large to
                // send delivered no bytes, so it is safe to offer a smaller piece of this text.
                Err(e) if e.raw_os_error() == Some(libc::EMSGSIZE) && offered.len() > 1 => {
                    offered = &offered[..offered.len() / 2];
                }
                Err(e) => {
                    self.failure = Some(copy_error(&e));
                    if e.kind() != io::ErrorKind::BrokenPipe {
                        crate::diagnostic!("error[io]: cannot write to stdout: {e}");
                    }
                    return Err(e);
                }
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.check()
    }
}

/// Preserve the original formatting calls, including how they split long lines and scripts.
/// An output failure stops only rendering. Validation, diagnostics and side effects continue.
pub(crate) fn with_stdout(write: impl FnOnce(&mut dyn Write) -> io::Result<()>) -> io::Result<()> {
    static STDOUT: LazyLock<Mutex<LineWriter<Raw>>> = LazyLock::new(|| {
        Mutex::new(LineWriter::with_capacity(
            1024,
            Raw {
                fd: libc::STDOUT_FILENO,
                failure: None,
            },
        ))
    });
    let mut out = STDOUT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    out.get_ref().check()?;
    write(&mut *out)
}

pub fn print(args: std::fmt::Arguments<'_>) {
    let _ = with_stdout(|out| out.write_fmt(args));
}

/// Flush a final fragment and return the first error, if any.
pub fn flush() -> io::Result<()> {
    with_stdout(|out| out.flush())
}

/// clap_complete can panic if the writer returns an error. Record failures as for every
/// other text command, but let the generator finish successfully.
pub struct Completions;

impl Write for Completions {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let _ = with_stdout(|out| out.write_all(buf));
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let _ = flush();
        Ok(())
    }
}

/// A line of human-readable output on stdout.
#[macro_export]
macro_rules! outln {
    ($($arg:tt)*) => {
        $crate::out::print(format_args!("{}\n", format_args!($($arg)*)))
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::fd::AsRawFd;

    #[test]
    fn even_dropping_the_line_buffer_cannot_write_after_the_first_failure() {
        let (gone, closed) = std::io::pipe().unwrap();
        drop(gone);
        let mut output = LineWriter::new(Raw {
            fd: closed.as_raw_fd(),
            failure: None,
        });
        write!(output, "held").unwrap();
        assert_eq!(output.flush().unwrap_err().raw_os_error(), Some(libc::EPIPE));

        let (mut reader, writer) = std::io::pipe().unwrap();
        output.get_mut().fd = writer.as_raw_fd();
        assert_eq!(writeln!(output, "later").unwrap_err().raw_os_error(), Some(libc::EPIPE));
        drop(output);
        drop(writer);
        let mut got = Vec::new();
        reader.read_to_end(&mut got).unwrap();
        assert!(got.is_empty(), "{got:?}");
    }
}
