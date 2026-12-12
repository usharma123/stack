//! Best-effort Stack diagnostics. A writable poll result does not reserve space in a pipe,
//! and changing O_NONBLOCK here would also change the parent's and the command's descriptor.
//! Only the writer thread can block in a write. Callers share one wait budget for the process.
//! The cancellation and shutdown paths have their own reserved writers in `process`.

use std::sync::{mpsc, LazyLock, Mutex};
use std::time::{Duration, Instant};

const BUDGET: Duration = Duration::from_secs(2);

type Write = Box<dyn FnOnce() + Send>;

struct Writer {
    send: mpsc::Sender<Write>,
    done: mpsc::Receiver<()>,
    left: Duration,
}

impl Writer {
    fn start(budget: Duration) -> Option<Self> {
        let (send, requests) = mpsc::channel::<Write>();
        let (ack, done) = mpsc::channel();
        std::thread::Builder::new()
            .name("stack-stderr".into())
            .spawn(move || {
                for write in requests {
                    write();
                    if ack.send(()).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        Some(Self { send, done, left: budget })
    }

    // Serialized by the caller. At most one write can be outstanding, even if the reader
    // never drains the pipe. Successful writes spend their wait time too.
    fn write(&mut self, write: Write) {
        if self.left.is_zero() {
            return;
        }
        let start = Instant::now();
        if self.send.send(write).is_err() || self.done.recv_timeout(self.left.saturating_sub(start.elapsed())).is_err() {
            self.left = Duration::ZERO;
        } else {
            self.left = self.left.saturating_sub(start.elapsed());
        }
    }
}

fn dispatch(write: impl FnOnce() + Send + 'static) {
    // Lazy so the supervisor can fork before starting any threads. The worker never needs
    // this lock. If it cannot start, skip the diagnostic instead of writing synchronously.
    static STDERR: LazyLock<Option<Mutex<Writer>>> = LazyLock::new(|| Writer::start(BUDGET).map(Mutex::new));
    if let Some(writer) = STDERR.as_ref() {
        writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .write(Box::new(write));
    }
}

pub(crate) fn bytes(bytes: Vec<u8>) {
    if !bytes.is_empty() {
        dispatch(move || crate::process::write_stderr_direct(&bytes));
    }
}

/// Write one diagnostic line, preserving the command's outcome if stderr fails.
pub fn note(line: std::fmt::Arguments<'_>) {
    bytes(format!("{line}\n").into_bytes());
}

/// Let clap choose the stream, styling and exit code. Only stderr needs the diagnostic budget.
pub fn usage(error: clap::Error) -> std::process::ExitCode {
    if !error.use_stderr() {
        error.exit();
    }
    let code = error.exit_code();
    dispatch(move || {
        let _ = error.print();
    });
    std::process::ExitCode::from(code as u8)
}

/// One best-effort stderr line.
#[macro_export]
macro_rules! diagnostic {
    ($($arg:tt)*) => {
        $crate::diagnostics::note(format_args!($($arg)*))
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn successful_diagnostics_spend_the_same_budget_and_a_stalled_writer_never_queues_more() {
        let mut writer = Writer::start(Duration::from_secs(30)).unwrap();
        let (sent, received) = mpsc::channel();
        for n in 0..3 {
            let before = writer.left;
            let report = sent.clone();
            writer.write(Box::new(move || report.send(n).unwrap()));
            assert!(writer.left < before && !writer.left.is_zero());
            assert_eq!(received.try_recv().unwrap(), n);
        }
        // Hold one write until after its caller has given up, then offer a second one.
        let (release, blocked) = mpsc::channel();
        writer.left = Duration::from_millis(50);
        let report = sent.clone();
        writer.write(Box::new(move || {
            blocked.recv_timeout(Duration::from_secs(10)).unwrap();
            report.send(3).unwrap();
        }));
        assert!(writer.left.is_zero());
        writer.write(Box::new(move || sent.send(4).unwrap()));
        drop(writer);
        release.send(()).unwrap();
        assert_eq!(received.recv_timeout(Duration::from_secs(10)), Ok(3));
        assert_eq!(received.recv_timeout(Duration::from_secs(10)), Err(mpsc::RecvTimeoutError::Disconnected));
    }
}
