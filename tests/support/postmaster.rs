//! Lifecycle shared by direct PostgreSQL tests and Stack's exec-in-place preset.

use super::child;
use std::fs;
use std::io;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// PostgreSQL 17 and 18 publish the postmaster PID, port and status on lines
/// 1, 4 and 8. A previous postmaster may have crashed, leaving its file behind.
/// A listening socket precedes recovery and log messages can go to the collector.
pub fn ready(record: &str, pid: u32, port: u16) -> bool {
    let mut lines = record.lines();
    lines.next().and_then(|s| s.parse().ok()) == Some(pid)
        && lines.nth(2).and_then(|s| s.parse().ok()) == Some(port)
        && lines.nth(3).map(str::trim) == Some("ready")
}

pub struct Server(Option<child::Group>);

impl Server {
    pub fn pid(&self) -> u32 {
        self.0.as_ref().unwrap().id()
    }

    /// The preset can spend most of this watchdog building a template with initdb.
    pub fn launch(command: &mut Command, data: &Path, port: u16, log: &Path) -> Self {
        let limit = Duration::from_secs(90);
        command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(fs::File::create(log).unwrap());
        let mut server = Self(Some(child::Group::spawn(command).unwrap()));
        let pidfile = data.join("postmaster.pid");
        let pid = server.pid();
        let result = child::poll(Instant::now() + limit, || {
            let record = fs::read_to_string(&pidfile).unwrap_or_default();
            if server.0.as_ref().unwrap().exited().unwrap() {
                return Some(false);
            }
            ready(&record, pid, port).then_some(true)
        });
        if result != Some(true) {
            let reason = if result.is_none() {
                format!("was not ready within {limit:?}")
            } else {
                let status = server.0.take().unwrap().wait_until(Instant::now()).unwrap();
                format!("exited ({status}) before it was ready")
            };
            panic!("Postgres in {} {reason} on {port}: {}", data.display(), fs::read_to_string(log).unwrap_or_default());
        }
        server
    }

    pub fn halt(&mut self, signal: i32) -> io::Result<ExitStatus> {
        let group = self.0.take().unwrap();
        group.signal(signal)?;
        group.wait_until(Instant::now() + Duration::from_secs(15))
    }

    pub fn stop(mut self) {
        let status = self.halt(libc::SIGINT).expect("fast Postgres shutdown");
        assert!(status.success(), "Postgres shutdown: {status}");
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // Even on assertion failure try a fast shutdown first, so the postmaster
        // can remove its shared memory. Group handles a stuck or dead child.
        if self.0.is_some() {
            let _ = self.halt(libc::SIGINT);
        }
    }
}

/// Run SQL exactly once. Retrying a write on a substring in a diagnostic
/// could duplicate it. Neither libpq configuration nor a password prompt from
/// the runner may redirect or hold up the query.
pub fn psql(bin: &Path, port: u16, sql: &str) -> String {
    let mut command = Command::new(bin.join("psql"));
    command
        .args(["-X", "-w", "-q", "-At", "-v", "ON_ERROR_STOP=1"])
        .args(["-h", "127.0.0.1", "-p", &port.to_string(), "-U", "postgres", "-d", "postgres", "-c", sql])
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("LC_ALL", "C.UTF-8");
    let out = child::output(&mut command, None, Duration::from_secs(30)).unwrap();
    assert!(out.status.success(), "psql {sql}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}
