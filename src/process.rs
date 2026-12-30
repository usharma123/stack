//! Running short programs with bounded time and output, and stopping processes for certain.

use crate::procinfo::{self, Process};
use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// What a program answered.
#[derive(Debug)]
pub struct Captured {
    /// `None` when it was killed at the time limit.
    pub status: Option<ExitStatus>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// Whether output past the limit was dropped, of either kind.
    pub cut: bool,
}

/// Carried by the scorers and other short programs that a driver runs, so that the next driver of its run can
/// end what a dead one left. What a backend starts must not carry it.
pub const DRIVER: &str = "STACK_DRIVER";

/// How long output that was already written may take to arrive once the program is gone.
const DRAIN: Duration = Duration::from_millis(500);

/// How long a process may take to be gone after `SIGKILL`.
const KILLED: Duration = Duration::from_secs(2);

/// Give `command` a session of its own, so that it outlives this program and its terminal.
pub fn detach(command: &mut Command) -> &mut Command {
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        })
    }
}

/// Between fork and exec: let the kernel end the program after `seconds`, whatever this one ignores or blocks.
/// No alarm if that is 0.
pub fn end_after(seconds: u32) {
    unsafe {
        let mut alarm = std::mem::zeroed();
        libc::sigemptyset(&mut alarm);
        libc::sigaddset(&mut alarm, libc::SIGALRM);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &alarm, std::ptr::null_mut());
        libc::signal(libc::SIGALRM, libc::SIG_DFL);
        libc::alarm(seconds);
    }
}

/// Run `command` in a session of its own with `input` on stdin, keeping at most `limit` bytes of
/// each output. The program and its group are killed when it ends or after `timeout`. A child that
/// left the group may live on, but never holds up the answer. An alarm ends the program soon after `timeout` if
/// this one has died.
pub fn capture(command: &mut Command, input: Vec<u8>, timeout: Duration, limit: usize) -> io::Result<Captured> {
    let command = detach(command);
    let alarm = u32::try_from(timeout.as_secs()).map_or(0, |seconds| seconds.saturating_add(2));
    unsafe {
        command.pre_exec(move || {
            end_after(alarm);
            Ok(())
        });
    }
    let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let began = Instant::now();
    let mut stdin = child.stdin.take().unwrap();
    thread::spawn(move || stdin.write_all(&input));
    let (stdout, stderr) = (keep(child.stdout.take().unwrap(), limit), keep(child.stderr.take().unwrap(), limit));
    let mut ended = exited(child.id());
    while matches!(ended, Ok(false)) && began.elapsed() < timeout {
        thread::sleep(Duration::from_millis(5).min(timeout.saturating_sub(began.elapsed())));
        ended = exited(child.id());
    }
    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    child.kill()?;
    let status = child.wait()?;
    let end = Instant::now() + DRAIN;
    let ((stdout, long), (stderr, also)) = (stdout(end), stderr(end));
    Ok(Captured { status: ended?.then_some(status), stdout, stderr, cut: long || also })
}

/// Read `from` to its end on another thread. The answer is what had come by a given time, at most
/// `limit` bytes of it, and whether there was more.
pub fn keep(mut from: impl Read + Send + 'static, limit: usize) -> impl FnOnce(Instant) -> (Vec<u8>, bool) {
    let output = Arc::new(Mutex::new(Some((Vec::new(), false))));
    let (shared, (reading, ended)) = (output.clone(), mpsc::channel::<()>());
    thread::spawn(move || {
        let _reading = reading;
        let mut buf = vec![0; 1 << 16];
        while let Ok(n @ 1..) = from.read(&mut buf) {
            let mut output = shared.lock().unwrap();
            let Some((kept, cut)) = output.as_mut() else { break };
            let fits = n.min(limit - kept.len());
            kept.extend_from_slice(&buf[..fits]);
            *cut |= fits < n;
        }
    });
    move |end| {
        _ = ended.recv_timeout(end.saturating_duration_since(Instant::now()));
        output.lock().unwrap().take().expect("it is taken once")
    }
}

/// Whether the child `pid` has exited. It is not reaped, so its number still names its group.
fn exited(pid: u32) -> io::Result<bool> {
    loop {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        if unsafe { libc::waitid(libc::P_PID, pid, &mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT) } == 0 {
            return Ok(unsafe { info.si_pid() } != 0);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Stop every process `ours` recognises, and every one it once recognised: `SIGTERM` first,
/// `SIGKILL` once `grace` has passed. All that one search finds are asked at once: a parent may end with its child. Returns what is still there two seconds after that or after the
/// last find, ten seconds at most, or an error when the processes could not be listed. Gone means that
/// two searches in a row found nothing, however long they take: what starts during one may escape it.
pub fn stop(ours: impl Fn(&Process) -> bool, grace: Duration) -> io::Result<Vec<Process>> {
    let began = Instant::now();
    let (mut known, mut empty): (Vec<Process>, u8) = (Vec::new(), 0);
    let mut limit = grace + KILLED;
    loop {
        let listed = procinfo::all();
        let late = began.elapsed() > grace;
        known.retain(Process::alive);
        if late {
            known.iter().for_each(|p| p.signal(libc::SIGKILL));
        }
        let found: Vec<&Process> = listed.iter().flatten().filter(|p| ours(p)).collect();
        for process in found {
            if !known.contains(process) {
                process.signal(if late { libc::SIGKILL } else { libc::SIGTERM });
                known.push(process.clone());
                limit = limit.max((began.elapsed() + KILLED).min(grace + 5 * KILLED));
            }
        }
        empty = if known.is_empty() && listed.is_ok() { empty + 1 } else { 0 };
        if empty == 2 {
            return Ok(known);
        }
        if empty == 0 && began.elapsed() > limit {
            return listed.map(|_| known);
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str, input: &[u8], timeout: u64, limit: usize) -> Captured {
        capture(Command::new("sh").args(["-c", script]), input.to_vec(), Duration::from_millis(timeout), limit).unwrap()
    }

    #[test]
    fn a_program_gets_its_input_and_answers() {
        let ran = sh("cat; echo oops >&2; exit 3", b"hello", 10_000, 100);
        assert_eq!(
            (ran.status.unwrap().code(), &ran.stdout[..], &ran.stderr[..], ran.cut),
            (Some(3), &b"hello"[..], &b"oops\n"[..], false)
        );
    }

    #[test]
    fn output_past_the_limit_is_dropped_and_said_to_be() {
        let ran = sh("printf '{}{}'", b"", 10_000, 2);
        assert_eq!((&ran.stdout[..], ran.cut), (&b"{}"[..], true));
        assert!(!sh("printf '{}'", b"", 10_000, 2).cut);
        let ran = sh("printf abcd >&2", b"", 10_000, 2);
        assert_eq!((&ran.stderr[..], ran.cut), (&b"ab"[..], true));
    }

    #[test]
    fn output_past_the_limit_takes_no_memory() {
        let peak = || {
            let mut used: libc::rusage = unsafe { std::mem::zeroed() };
            unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut used) };
            used.ru_maxrss as usize / if cfg!(target_os = "macos") { 1 << 20 } else { 1 << 10 }
        };
        let before = peak();
        let ran = sh("dd if=/dev/zero bs=1048576 count=512 2>/dev/null", b"", 30_000, 1024);
        assert_eq!((ran.stdout.len(), ran.cut, ran.status.unwrap().success()), (1024, true, true));
        assert!(peak() < before + 256, "{} MiB more were held", peak() - before);
    }

    #[test]
    fn a_program_that_reads_no_input_does_not_block_the_call() {
        assert!(sh("exit 0", &vec![b'x'; 1 << 20], 10_000, 10).status.unwrap().success());
    }

    #[test]
    fn a_child_left_behind_ends_with_the_program() {
        let ran = sh("sleep 60 & echo $!", b"", 10_000, 100);
        let child: u32 = String::from_utf8(ran.stdout).unwrap().trim().parse().unwrap();
        assert!(stop(|p| p.pid == child, Duration::from_secs(5)).unwrap().is_empty());
    }

    #[test]
    fn a_program_that_hangs_is_killed_at_its_time_limit() {
        let began = Instant::now();
        assert!(sh("trap '' TERM; echo first; sleep 60", b"", 300, 100).status.is_none());
        assert!(began.elapsed() < Duration::from_secs(9));
        assert!(capture(&mut Command::new("true"), Vec::new(), Duration::MAX, 1).unwrap().status.unwrap().success());
    }

    #[test]
    fn a_program_has_an_end_even_if_who_started_it_has_died() {
        let mut left = Command::new("python3");
        left.args(["-c", "import signal as s; print(s.alarm(0), len(s.pthread_sigmask(s.SIG_BLOCK, [])))"]);
        unsafe {
            let mut all = std::mem::zeroed();
            libc::sigfillset(&mut all);
            libc::pthread_sigmask(libc::SIG_BLOCK, &all, std::ptr::null_mut());
        }
        let ran = capture(&mut left, Vec::new(), Duration::from_secs(10), 100).unwrap();
        let said = String::from_utf8(ran.stdout).unwrap();
        let (alarm, blocked) = said.trim().split_once(' ').unwrap();
        assert!(["11", "12"].contains(&alarm) && blocked != "0", "{said}");
    }

    #[test]
    fn a_child_that_escaped_with_the_output_open_does_not_hold_up_the_answer() {
        let began = Instant::now();
        let script = "import os,sys,time\nif os.fork() == 0:\n os.setsid(); time.sleep(20); os._exit(0)\nprint('answer', flush=True)";
        let ran =
            capture(Command::new("python3").args(["-c", script]), Vec::new(), Duration::from_secs(15), 100).unwrap();
        assert_eq!(ran.stdout, b"answer\n");
        assert!(began.elapsed() < Duration::from_secs(15));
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
        assert!(stop(|p| p.group == group, Duration::from_millis(300)).unwrap().is_empty());
        reaper.join().unwrap().unwrap();
    }

    #[test]
    fn a_process_that_shows_itself_only_in_the_second_search_is_stopped_after_a_slow_first() {
        let mut late = Command::new("sleep").arg("60").spawn().unwrap();
        let (pid, slow) = (late.id(), std::cell::Cell::new(true));
        let reaper = thread::spawn(move || late.wait());
        let ours = |p: &Process| {
            if p.pid == pid && slow.replace(false) {
                thread::sleep(Duration::from_millis(2100));
                return false;
            }
            p.pid == pid
        };
        assert!(stop(ours, Duration::ZERO).unwrap().is_empty());
        assert!(procinfo::process(pid).is_none(), "it still runs");
        reaper.join().unwrap().unwrap();
    }

    #[test]
    fn a_process_no_longer_recognised_is_still_stopped() {
        let mut deaf = Command::new("sh").args(["-c", "trap '' TERM; while :; do sleep 0.05; done"]).spawn().unwrap();
        thread::sleep(Duration::from_millis(200));
        let (pid, seen) = (deaf.id(), std::cell::Cell::new(false));
        let reaper = thread::spawn(move || deaf.wait());
        assert!(stop(|p| p.pid == pid && !seen.replace(true), Duration::from_millis(300)).unwrap().is_empty());
        reaper.join().unwrap().unwrap();
    }
}
