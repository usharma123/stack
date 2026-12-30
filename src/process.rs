//! Running short programs with bounded time and output, and stopping processes for certain.

use crate::procinfo::Process;
use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// What a program answered. Output past the limit is read and dropped.
#[derive(Debug)]
pub struct Captured {
    /// `None` when it was killed at the time limit.
    pub status: Option<ExitStatus>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Run `command` in a process group of its own with `input` on stdin, keeping at most `limit`
/// bytes of each output. The whole group is killed when the program ends or after `timeout`,
/// so a child it left behind can neither outlive it nor hold its output open.
pub fn capture(command: &mut Command, input: &[u8], timeout: Duration, limit: usize) -> io::Result<Captured> {
    let mut child =
        command.process_group(0).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let end = Instant::now() + timeout;
    let (mut stdin, stdout, stderr) =
        (child.stdin.take().unwrap(), child.stdout.take().unwrap(), child.stderr.take().unwrap());
    thread::scope(|scope| {
        scope.spawn(move || stdin.write_all(input));
        let stdout = scope.spawn(move || keep(stdout, limit));
        let stderr = scope.spawn(move || keep(stderr, limit));
        let mut ended = exited(child.id())?;
        while !ended && Instant::now() < end {
            thread::sleep(Duration::from_millis(5));
            ended = exited(child.id())?;
        }
        unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
        let status = child.wait()?;
        Ok(Captured {
            status: ended.then_some(status),
            stdout: stdout.join().unwrap()?,
            stderr: stderr.join().unwrap()?,
        })
    })
}

fn keep(mut from: impl Read, limit: usize) -> io::Result<Vec<u8>> {
    let mut kept = Vec::new();
    from.by_ref().take(limit as u64).read_to_end(&mut kept)?;
    io::copy(&mut from, &mut io::sink())?;
    Ok(kept)
}

/// Whether the child `pid` has exited. It is not reaped, so its number still names its group.
fn exited(pid: u32) -> io::Result<bool> {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    match unsafe { libc::waitid(libc::P_PID, pid, &mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT) } {
        0 => Ok(unsafe { info.si_pid() } != 0),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Stop everything `find` lists, asking again until it lists nothing: `SIGTERM` first, `SIGKILL`
/// once `grace` has passed. Returns what is still there two seconds after that.
pub fn stop(find: impl Fn() -> Vec<Process>, grace: Duration) -> Vec<Process> {
    let kill_at = Instant::now() + grace;
    let mut asked: Vec<Process> = Vec::new();
    loop {
        let left = find();
        let now = Instant::now();
        if left.is_empty() || now > kill_at + Duration::from_secs(2) {
            return left;
        }
        for process in left {
            if now >= kill_at {
                process.signal(libc::SIGKILL);
            } else if !asked.contains(&process) {
                process.signal(libc::SIGTERM);
                asked.push(process);
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::procinfo;

    fn sh(script: &str, input: &[u8], timeout: u64, limit: usize) -> Captured {
        capture(Command::new("sh").args(["-c", script]), input, Duration::from_millis(timeout), limit).unwrap()
    }

    #[test]
    fn a_program_gets_its_input_and_answers_within_the_limit() {
        let ran = sh("cat; echo oops >&2; exit 3", b"hello", 10_000, 3);
        assert_eq!((ran.status.unwrap().code(), &ran.stdout[..], &ran.stderr[..]), (Some(3), &b"hel"[..], &b"oop"[..]));
    }

    #[test]
    fn a_program_that_reads_no_input_does_not_block_the_call() {
        assert!(sh("exit 0", &vec![b'x'; 1 << 20], 10_000, 10).status.unwrap().success());
    }

    #[test]
    fn a_child_left_behind_ends_with_the_program() {
        let started = Instant::now();
        let ran = sh("sleep 60 & echo $!", b"", 10_000, 100);
        assert!(started.elapsed() < Duration::from_secs(9));
        let child: u32 = String::from_utf8(ran.stdout).unwrap().trim().parse().unwrap();
        assert!(stop(|| procinfo::process(child).into_iter().collect(), Duration::from_secs(5)).is_empty());
    }

    #[test]
    fn a_program_that_hangs_is_killed_at_its_time_limit() {
        let started = Instant::now();
        assert!(sh("trap '' TERM; echo first; sleep 60", b"", 300, 100).status.is_none());
        assert!(started.elapsed() < Duration::from_secs(9));
    }

    #[test]
    fn stopping_asks_first_and_then_kills_what_ignores_it() {
        let mut deaf = Command::new("sh")
            .args(["-c", "trap '' TERM; while :; do sleep 0.05; done"])
            .process_group(0)
            .spawn()
            .unwrap();
        let group = deaf.id();
        thread::sleep(Duration::from_millis(200));
        let reaper = thread::spawn(move || deaf.wait());
        assert!(stop(
            || procinfo::all().into_iter().filter(|p| p.group == group).collect(),
            Duration::from_millis(300)
        )
        .is_empty());
        reaper.join().unwrap().unwrap();
    }
}
