//! Short-lived Unix fixtures. Each test binary uses a different subset of these helpers.
#![allow(dead_code)]

use std::io::{self, Read, Seek, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// Say that `what` was not tested here and why, on GitHub also in the job's summary, which shows it
/// for a test that passed.
pub fn skipped(what: &str, why: &str) {
    eprintln!("SKIPPED {what}: {why}");
    if let Some(summary) = std::env::var_os("GITHUB_STEP_SUMMARY") {
        let mut file = std::fs::OpenOptions::new().append(true).create(true).open(summary).unwrap();
        writeln!(file, "- SKIPPED {what}: {why}").unwrap();
    }
}

/// A port nothing listens on, from below the ranges Stack and the system hand ports out from, so
/// that neither gives it to another process before the caller's server takes it.
pub fn free_port() -> u16 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    std::iter::repeat_with(|| 10_000 + ((std::process::id() * 16 + NEXT.fetch_add(1, Ordering::Relaxed)) % 10_000) as u16)
        .find(|port| std::net::TcpListener::bind(("127.0.0.1", *port)).is_ok())
        .unwrap()
}

/// Check once after observing the deadline, even if the test itself was descheduled.
pub fn poll<T>(until: Instant, mut check: impl FnMut() -> Option<T>) -> Option<T> {
    loop {
        let remaining = until.saturating_duration_since(Instant::now());
        if let Some(value) = check() {
            return Some(value);
        }
        if remaining.is_zero() {
            return None;
        }
        std::thread::sleep(remaining.min(Duration::from_millis(10)));
    }
}

/// Observe the leader without reaping it or cleaning up any descendants.
pub fn exited(id: u32) -> io::Result<bool> {
    let pid = id as libc::pid_t;
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        if libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOWAIT | libc::WNOHANG) < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(info.si_pid() == pid)
    }
}

/// A child leading its own session. Keep the leader waitable until after the last group signal.
pub struct Group {
    child: Child,
    stopped: bool,
}

impl Group {
    /// For a single use of `command`. The child setup stays on the Command.
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(Self { child: command.spawn()?, stopped: false })
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    pub fn close_stdin(&mut self) {
        drop(self.child.stdin.take());
    }

    pub fn exited(&self) -> io::Result<bool> {
        exited(self.id())
    }

    /// Signal just the leader, e.g. for a postmaster's fast shutdown.
    pub fn signal(&self, signal: i32) -> io::Result<()> {
        if self.exited()? {
            return Err(io::Error::other("fixture already exited"));
        }
        if unsafe { libc::kill(self.id() as libc::pid_t, signal) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn wait_until(mut self, until: Instant) -> io::Result<ExitStatus> {
        let exited = poll(until, || match self.exited() {
            Ok(false) => None,
            result => Some(result),
        })
        .transpose()?;
        let status = self.stop()?;
        if exited.is_none() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, format!("fixture {} did not exit", self.id())));
        }
        Ok(status)
    }

    fn stop(&mut self) -> io::Result<ExitStatus> {
        self.stopped = true;
        let until = Instant::now() + Duration::from_secs(3);
        let done = self.exited()?;
        let signal = unsafe { libc::killpg(self.id() as libc::pid_t, libc::SIGKILL) };
        let error = (signal < 0).then(io::Error::last_os_error).filter(|e| match e.raw_os_error() {
            Some(libc::ESRCH) => false,
            #[cfg(target_os = "macos")]
            Some(libc::EPERM) => !(done || self.exited().unwrap_or(false)),
            _ => true,
        });
        if error.is_some() && !done {
            let _ = self.child.kill();
        }
        let status = poll(until, || self.child.try_wait().transpose())
            .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, format!("could not reap fixture {}", self.id())))??;
        if let Some(e) = error {
            return Err(e);
        }
        Ok(status)
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if !self.stopped {
            let _ = self.stop();
        }
    }
}

/// Files for all streams. On timeout include both streams.
pub fn output(command: &mut Command, input: Option<&str>, limit: Duration) -> io::Result<Output> {
    let stdin = if let Some(text) = input {
        let mut file = tempfile::tempfile()?;
        file.write_all(text.as_bytes())?;
        file.rewind()?;
        Stdio::from(file)
    } else {
        Stdio::null()
    };
    let (stdout, stderr) = (tempfile::tempfile()?, tempfile::tempfile()?);
    command.stdin(stdin).stdout(stdout.try_clone()?).stderr(stderr.try_clone()?);
    let until = Instant::now() + limit;
    let status = Group::spawn(command)?.wait_until(until);
    let read = |mut file: std::fs::File| -> io::Result<Vec<u8>> {
        let size = file.metadata()?.len();
        file.rewind()?;
        let mut bytes = Vec::new();
        file.take(size).read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    let (stdout, stderr) = (read(stdout)?, read(stderr)?);
    let status = status.map_err(|e| {
        io::Error::new(
            e.kind(),
            format!(
                "{:?} (limit {limit:?}): {e}\nstdout: {}\nstderr: {}",
                command.get_program(),
                String::from_utf8_lossy(&stdout),
                String::from_utf8_lossy(&stderr)
            ),
        )
    })?;
    Ok(Output { status, stdout, stderr })
}
