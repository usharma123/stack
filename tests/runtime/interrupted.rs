//! A plain timed command interrupted before its deadline. The worker stays in the session,
//! in a group Stack cannot safely signal. Untimed attached commands have no session to sweep.

use super::{fill, gone_soon, pid_alive, python, set_nonblocking, take, unread, Fixture};
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Child, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

// Timed exec inherits stdout. Use a socket there so the worker can report its identity,
// receive the group to join and wait for EOF. The leader waits for the worker or SIGTERM.
// An EOF sent before either read is still there when the worker reaches it.
const COMMAND: &str = r#"
import os, signal
signal.signal(signal.SIGTERM, signal.SIG_DFL)
signal.alarm(60)
leader = os.getpid()
worker = os.fork()
if worker:
    os.close(1)
    os.waitpid(worker, 0)
    os._exit(0)
signal.alarm(60)
os.close(2)
control = os.fdopen(1, 'rb')
def report(pid):
    os.write(1, pid.to_bytes(4, 'big'))
report(leader)
report(os.getpid())
group = control.read(4)
if group:
    os.setpgid(0, int.from_bytes(group, 'big'))
    report(os.getpgrp())
    control.read(1)
os._exit(0)
"#;

struct Run {
    stack: Child,
    control: UnixStream,
}

impl Run {
    fn start(fixture: &Fixture, stderr: Stdio) -> Self {
        let (control, peer) = UnixStream::pair().unwrap();
        control.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        control.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut command = fixture.command(&["exec", "--timeout", "60s", "--", python::python().to_str().unwrap(), "-I", "-S", "-c", COMMAND]);
        command.env_remove("STACK_TIMINGS").stdin(Stdio::null()).stdout(OwnedFd::from(peer)).stderr(stderr);
        #[cfg(target_os = "linux")]
        deny_pidfd_open(&mut command);
        Self { stack: command.spawn().unwrap(), control }
    }

    fn number(&mut self) -> u32 {
        let mut bytes = [0; 4];
        self.control.read_exact(&mut bytes).expect("worker did not report");
        u32::from_be_bytes(bytes)
    }

    fn exit_within(&mut self, limit: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + limit;
        loop {
            match self.stack.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                _ => return None,
            }
        }
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        // Also releases a worker still waiting for its target group, e.g. if helper
        // discovery failed. Keep the read half open until all writers have gone away.
        let _ = self.control.shutdown(Shutdown::Write);
        if self.exit_within(Duration::from_secs(10)).is_none() {
            let _ = self.stack.kill();
            let _ = self.stack.wait();
        }
        let _ = self.control.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = std::io::copy(&mut (&self.control).take(16), &mut std::io::sink());
    }
}

/// A refusal confined to this invocation and its descendants. This leaves Stack unable
/// to bind the secondary worker's PID on Linux, even when the host supports pidfds.
#[cfg(target_os = "linux")]
fn deny_pidfd_open(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    let instruction = |code: u32, k, jf| libc::sock_filter { code: code as u16, jt: 0, jf, k };
    let mut filter = [
        instruction(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0),
        instruction(libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K, libc::SYS_pidfd_open as u32, 1),
        instruction(libc::BPF_RET | libc::BPF_K, libc::SECCOMP_RET_ERRNO | libc::EPERM as u32, 0),
        instruction(libc::BPF_RET | libc::BPF_K, libc::SECCOMP_RET_ALLOW, 0),
    ];
    // SAFETY: the pre-exec hook only uses prctl with the filter it owns, with no allocation.
    unsafe {
        command.pre_exec(move || {
            let program = libc::sock_fprog { len: filter.len() as u16, filter: filter.as_mut_ptr() };
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                || libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &program, 0, 0) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[test]
fn abandoning_helper_discovery_releases_the_worker_before_it_joins_a_group() {
    let fixture = Fixture::new();
    let mut run = Run::start(&fixture, Stdio::null());
    let (leader, worker) = (run.number(), run.number());
    drop(run);
    assert!(gone_soon(worker) && gone_soon(leader), "worker {worker} or leader {leader} missed the release");
}

#[test]
fn an_interrupted_plain_timed_exec_warns_when_cleanup_is_unconfirmed_and_keeps_its_exit_code() {
    let fixture = Fixture::new();
    for mode in ["open", "closed", "full"] {
        let (reader, mut writer) = std::io::pipe().unwrap();
        set_nonblocking(&reader, true);
        let mut reader = (mode != "closed").then_some(reader);
        let filled = if mode == "full" {
            let size = fill(&mut writer);
            set_nonblocking(&writer, false);
            size
        } else {
            0
        };
        let mut run = Run::start(&fixture, writer.into());
        let (leader, worker) = (run.number(), run.number());
        // On macOS the in-session helper must not signal its own group. On Linux the
        // worker creates a group of its own and the pidfd refusal prevents signalling it.
        #[cfg(target_os = "macos")]
        let target = {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let helper = stack::procinfo::in_session(leader).ok()
                    .and_then(|scan| scan.members.into_iter().find(|p| p.pid != leader && p.pid != worker && p.group == p.pid));
                if let Some(helper) = helper {
                    break helper.group;
                }
                assert!(Instant::now() < deadline, "no in-session helper for {leader}");
                thread::sleep(Duration::from_millis(10));
            }
        };
        #[cfg(target_os = "linux")]
        let target = 0u32;
        run.control.write_all(&target.to_be_bytes()).unwrap();
        let group = run.number();
        assert_eq!(group, if target == 0 { worker } else { target });
        assert_ne!(group, leader);
        assert_eq!(stack::procinfo::session(worker), Some(leader));

        // SAFETY: the only signal this test sends goes to its own unreaped child.
        assert_eq!(unsafe { libc::kill(run.stack.id() as libc::pid_t, libc::SIGTERM) }, 0);
        let status = run.exit_within(Duration::from_secs(25)).expect("Stack did not exit after SIGTERM");
        assert_eq!(status.code(), Some(143), "{mode}: {status}");
        assert!(pid_alive(worker), "{mode}: worker {worker} did not survive");
        if let Some(reader) = reader.as_mut() {
            if mode == "full" {
                assert_eq!(unread(reader), filled);
            } else {
                let mut bytes = Vec::new();
                take(reader, &mut bytes);
                let said = String::from_utf8_lossy(&bytes);
                let warning = said.lines().find(|line| line.contains("cleanup after interruption could not be confirmed"));
                assert!(warning.is_some_and(|line| line.contains(&worker.to_string())), "worker {worker}: {said}");
                assert!(!said.contains("panicked"), "{said}");
            }
        }
        drop(run);
        assert!(gone_soon(worker) && gone_soon(leader), "{mode}: worker {worker} or leader {leader} outlived release");
    }
}
