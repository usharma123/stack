use super::*;

mod mcp;
mod shutdown;

/// Whether `pid` still runs, as [`ends_soon`] judges it: a process that exited but is not yet
/// reaped (a zombie, which `kill(pid, 0)` still finds) runs no more, so it does not count on
/// either Linux or Darwin.
fn alive(pid: i32) -> bool {
    u32::try_from(pid).is_ok_and(|p| crate::procinfo::process(p).is_some())
}

/// Whether `pid` ends within a second (treating zombies as already ended on both Linux and
/// Darwin so tests never wait on external reaping).
fn ends_soon(pid: u32) -> bool {
    let deadline = Instant::now() + Duration::from_secs(1);
    while crate::procinfo::process(pid).is_some() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

#[test]
fn deadline_scopes_nest_and_restore_the_enclosing_deadline() {
    assert_eq!(deadline(), None);
    let at = Instant::now() + Duration::from_secs(60);
    let outer = deadline_scope(Some(at));
    assert_eq!(deadline(), Some(at));
    assert!(bounded(Duration::from_secs(600)) <= Duration::from_secs(60));
    {
        let _inner = deadline_scope(None);
        assert_eq!(remaining(), None);
        assert_eq!(bounded(Duration::from_secs(600)), Duration::from_secs(600));
    }
    assert_eq!(deadline(), Some(at));
    drop(outer);
    assert_eq!(deadline(), None);
    assert!(!expired());
}

#[test]
fn a_grace_scope_extends_only_an_existing_deadline() {
    let _expired = deadline_scope(Some(Instant::now()));
    assert!(expired());
    {
        let _grace = grace_scope(Duration::from_secs(10));
        assert!(remaining().unwrap() > Duration::from_secs(9));
    }
    assert!(expired());
    let _none = deadline_scope(None);
    let _grace = grace_scope(Duration::from_secs(10));
    assert_eq!(deadline(), None);
}

#[test]
fn a_cancel_acts_as_a_deadline_that_passed_when_it_fired() {
    let cancel = Cancel::new();
    let _scope = cancellation_scope(Some(cancel.clone()));
    assert!(interruptible() && !expired() && deadline().is_none());
    let inherited = inherit();
    cancel.cancel();
    assert!(cancelled() && expired());
    // A thread given this one's bound before the cancel sees it too.
    assert!(std::thread::spawn(move || {
        let _bound = inherited.enter();
        expired() && cancelled()
    })
    .join()
    .unwrap());
    {
        // Recording what was launched still gets its grace period.
        let _grace = grace_scope(Duration::from_secs(5));
        assert!(!cancelled() && !expired());
        assert!(remaining().unwrap() > Duration::from_secs(4));
    }
    assert!(expired());
    {
        // A later deadline does not lift the cancellation.
        let _later = deadline_scope(Some(Instant::now() + Duration::from_secs(60)));
        assert!(expired());
    }
    drop(_scope);
    assert!(!cancelled() && !interruptible() && deadline().is_none());
}

#[test]
fn cancelling_a_call_kills_its_running_command_with_the_group() {
    let tmp = tempfile::tempdir().unwrap();
    let started = tmp.path().join("started");
    let cancel = Cancel::new();
    let worker = {
        let (cancel, started) = (cancel.clone(), started.clone());
        std::thread::spawn(move || {
            // No deadline: the cancellation alone ends the command's whole group.
            let _scope = cancellation_scope(Some(cancel));
            let script = "sleep 30 & echo $!; touch \"$1\"; wait";
            let out = output(Command::new("sh").args(["-c", script, "sh"]).arg(&started)).unwrap();
            let child: u32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
            let captured = capture(Command::new("sleep").arg("30"), Duration::from_secs(30), 1024).unwrap();
            (out.status.success(), child, captured.timed_out)
        })
    };
    let waiting = Instant::now();
    while !started.exists() && !worker.is_finished() {
        assert!(waiting.elapsed() < Duration::from_secs(20), "the command never started");
        std::thread::sleep(Duration::from_millis(10));
    }
    let start = Instant::now();
    cancel.cancel();
    let (succeeded, child, later_timed_out) = worker.join().unwrap();
    assert!(start.elapsed() < Duration::from_secs(10), "the command outlived its cancellation");
    assert!(!succeeded);
    assert!(ends_soon(child), "cancelling left {child} running");
    assert!(later_timed_out, "an already cancelled capture runs nothing for long");
}

#[test]
fn output_under_a_deadline_kills_the_whole_group_and_keeps_what_was_written() {
    use std::os::unix::process::ExitStatusExt;
    let start = Instant::now();
    let _deadline = deadline_scope(Some(start + Duration::from_millis(300)));
    let out = output(Command::new("sh").args(["-c", "sleep 20 & echo $!; echo partial >&2; wait"])).unwrap();
    assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());
    assert_eq!(out.status.signal(), Some(libc::SIGKILL));
    assert_eq!(String::from_utf8_lossy(&out.stderr), "partial\n");
    let descendant: u32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
    assert!(ends_soon(descendant), "the deadline left {descendant} running");
}

#[test]
fn output_that_finishes_in_time_leaves_what_it_started_running() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("started");
    let gate = Gate::new(&base);
    let _deadline = deadline_scope(Some(Instant::now() + Duration::from_secs(30)));
    let script = format!(r#"exec 9<>"$1.alive"; (exec {WAITS}) >/dev/null 2>&1 & echo $!"#);
    let out = output(Command::new("sh").args(["-c", &script, "sh"]).arg(&base)).unwrap();
    assert!(out.status.success());
    let started: i32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
    // As a supervisor client leaves the supervisor it started.
    assert!(gate.running(), "a command that finished lost {started}");
    gate.finish(started);
}

#[test]
fn output_is_not_started_once_the_deadline_passed() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("ran");
    let _deadline = deadline_scope(Some(Instant::now()));
    let err = output(Command::new("touch").arg(&marker)).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    assert!(!marker.exists());
}

#[test]
fn another_thread_can_end_output_with_its_group_and_nothing_starts_after() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    let tmp = tempfile::tempdir().unwrap();
    let started = tmp.path().join("started");
    let flag = Arc::new(AtomicBool::new(false));
    let worker = {
        let flag = flag.clone();
        let started = started.clone();
        std::thread::spawn(move || {
            // No deadline: cancellation alone must still end the command's whole group.
            let _cancel = cancel_scope(flag);
            let script = "sleep 30 & echo $!; touch \"$1\"; wait";
            let out = output(Command::new("sh").args(["-c", script, "sh"]).arg(&started)).unwrap();
            let child: i32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
            (out.status.success(), child, output(&mut Command::new("true")).map(|_| ()).unwrap_err().kind())
        })
    };
    // Cancelled only once the command is running, however long a busy machine takes to get
    // there; the bound keeps a command that never starts from hanging the test.
    let waiting = Instant::now();
    while !started.exists() && !worker.is_finished() {
        assert!(waiting.elapsed() < Duration::from_secs(20), "the command never started");
        std::thread::sleep(Duration::from_millis(10));
    }
    let start = Instant::now();
    flag.store(true, Ordering::SeqCst);
    let (succeeded, child, later) = worker.join().unwrap();
    assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());
    assert!(!succeeded);
    assert!(ends_soon(child as u32), "the group's sleep survived");
    assert_eq!(later, io::ErrorKind::Interrupted);
}

#[test]
fn commands_run_at_once_are_each_named_for_forwarding_and_released_once() {
    let _deadline = deadline_scope(Some(Instant::now() + Duration::from_secs(30)));
    let running: Vec<_> = (0..8)
        .map(|n| {
            let deadline = deadline();
            std::thread::spawn(move || {
                let _deadline = deadline_scope(deadline);
                output(Command::new("sh").args(["-c", &format!("sleep 0.{n}; exit {n}")])).unwrap().status.code()
            })
        })
        .collect();
    let codes: Vec<_> = running.into_iter().map(|t| t.join().unwrap()).collect();
    assert_eq!(codes, (0..8).map(Some).collect::<Vec<_>>());
    // Other tests may run commands meanwhile; once all are done nothing stays named.
    let until = Instant::now() + Duration::from_secs(20);
    while registry().commands.iter().any(|c| !matches!(c.phase, Phase::Reaped { .. })) {
        assert!(Instant::now() < until, "commands stayed named");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_signal_is_decided_by_the_commands_named_when_it_arrived() {
    let decide = |commands: &mut [Named], arrival, signal| {
        let decision = dispatch::decide(commands, arrival, signal, Instant::now() + Duration::from_secs(1)).unwrap();
        (decision.targets, decision.goes_on)
    };
    let named = |group, passing, since, phase| Named {
        group,
        program: String::new(),
        passing,
        since,
        phase,
        leader: false,
        forwarded: 0,
        unconfirmed: None,
    };
    let term = libc::SIGTERM;
    // exec's command (passing) and a provider command, both named from arrival 0.
    let mut commands = vec![named(10, true, 0, Phase::Running), named(20, false, 0, Phase::Running)];
    assert_eq!(decide(&mut commands, 1, term), (vec![(10, false), (20, false)], false), "reaches both, ends stack");
    // The provider command is reaped at arrival 1: a signal numbered 1 is still its,
    // so it still ends stack, but its group is no longer signalled.
    commands[1].phase = Phase::Reaped { until: 1 };
    assert_eq!(decide(&mut commands, 1, term), (vec![(10, false)], false));
    // One that arrived after only reaches exec's command, and stack goes on.
    assert_eq!(decide(&mut commands, 2, term), (vec![(10, false)], true));
    // Each command counts what was passed on to it.
    assert_eq!((commands[0].forwarded, commands[1].forwarded), (3, 1));
    // A user's command reaped as it exited, after the signal arrived for it: nothing is
    // signalled, but the signal was its, so stack goes on and owes the signal its end.
    assert_eq!(decide(&mut [named(50, true, 0, Phase::Reaped { until: 3 })], 3, term), (vec![], true));
    // One settling, its leader not yet reaped and natural-exit decision still open, stays
    // eligible for subsequent arrivals and forwards to its group until closed into Reaped.
    let mut held = [named(60, true, 0, Phase::Settling)];
    assert_eq!(decide(&mut held, 3, term), (vec![(60, false)], true));
    assert_eq!(decide(&mut held, 4, term), (vec![(60, false)], true));
    assert_eq!(held[0].forwarded, 2);
    held[0].phase = Phase::Reaped { until: 4 };
    assert_eq!(decide(&mut held, 5, term), (vec![], false), "once closed into Reaped, later arrivals are not its");
    // One sweeping its session outside the registry lock keeps stack from taking the default
    // action if a signal arrives during the sweep, without forwarding to its killed group.
    let mut sweeping = [named(70, true, 0, Phase::Sweeping)];
    assert_eq!(decide(&mut sweeping, 5, term), (vec![], true));
    assert_eq!(sweeping[0].forwarded, 0);
    // A command named after a signal arrived is not its; with no command it ends stack. Such
    // a signal is handled before that command is spawned (see `admitted`).
    assert_eq!(decide(&mut [named(30, true, 5, Phase::Running)], 5, term), (vec![], false));
    assert_eq!(decide(&mut [], 1, term), (vec![], false));
    // A terminal's foreground command is passed SIGTERM alone, as its own PID; the
    // terminal's interrupt already reached it, and still ends stack as it did.
    let mut attached = vec![Named { leader: true, ..named(40, true, 0, Phase::Running) }];
    assert_eq!(decide(&mut attached, 1, term), (vec![(40, true)], true));
    assert_eq!(decide(&mut attached, 2, libc::SIGINT), (vec![], false));
    assert_eq!(decide(&mut attached, 3, libc::SIGHUP), (vec![], false));
}

/// Set, to a scratch directory, in the process [`run_alone`] starts.
const ALONE: &str = "STACK_PROCESS_TEST_ALONE";

/// Run ignored test `name` of this module in a process of its own, which it may send signals
/// that would end it, and return how that process ended. Bounded, so one that hangs fails.
fn run_alone(name: &str, scratch: &std::path::Path) -> Captured {
    let name = format!("{}::{name}", module_path!().split_once("::").unwrap().1);
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args([name.as_str(), "--exact", "--ignored", "--test-threads=1", "--nocapture"]).env(ALONE, scratch);
    let run = capture(&mut command, Duration::from_secs(60), 1 << 20).unwrap();
    assert!(!run.timed_out, "{name} did not finish within 60s\nstdout:\n{}\nstderr:\n{}", run.stdout, run.stderr);
    run
}

/// Wait until stack's handler counted `n` signals.
fn arrived(n: u64) {
    let until = Instant::now() + Duration::from_secs(10);
    while ARRIVALS.load(std::sync::atomic::Ordering::SeqCst) < n {
        assert!(Instant::now() < until, "no signal arrived");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_signal_a_command_got_counts_once_its_run_returns_however_late_it_is_handled() {
    let dir = tempfile::tempdir().unwrap();
    let run = run_alone("late_signal_for_a_command", dir.path());
    assert!(run.exit_code == Some(0) && run.stdout.contains("1 passed"), "stdout:\n{}\nstderr:\n{}", run.stdout, run.stderr);
}

#[test]
#[ignore = "run by a_signal_a_command_got_counts_once_its_run_returns_however_late_it_is_handled"]
fn late_signal_for_a_command() {
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    let go = dir.join("go");
    let path = std::ffi::CString::new(go.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: a valid path.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    // The signal is read but not handled until this is dropped, as a busy machine may delay it.
    let gate = READER_GATE.lock().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let fifo = go.clone();
    std::thread::spawn(move || {
        // A setup that handles SIGTERM: it sends stack (this process) one, then exits 0.
        let mut sh = Command::new("sh");
        sh.args(["-c", "kill -TERM $PPID && read go < \"$1\" && exit 0", "sh"]).arg(fifo);
        let out = capture_redacted(&mut sh, Duration::from_secs(30), 1024, None).map(|o| o.exit_code);
        tx.send((out.map_err(|e| e.to_string()), passed_on())).unwrap();
    });
    // The signal arrived while the command ran; only then may it exit.
    arrived(1);
    std::fs::write(&go, "\n").unwrap();
    if let Ok(early) = rx.recv_timeout(Duration::from_secs(2)) {
        panic!("the run returned before the signal it got was handled: {early:?}");
    }
    drop(gate);
    let (out, passed) = rx.recv_timeout(Duration::from_secs(10)).expect("the run returns once the signal is handled");
    assert_eq!(out, Ok(Some(0)));
    assert_eq!(passed, Some(libc::SIGTERM), "the signal is owed, though the command exited 0");
}

#[test]
fn nothing_starts_while_a_signal_that_arrived_is_still_to_be_handled() {
    let dir = tempfile::tempdir().unwrap();
    let run = run_alone("late_signal_between_commands", dir.path());
    // The signal came while no command ran, so it ended stack (this child) as it asked,
    // before the next command could start.
    assert_eq!((run.exit_code, run.signal), (None, Some(libc::SIGTERM)), "stdout:\n{}\nstderr:\n{}", run.stdout, run.stderr);
    assert!(!dir.path().join("started").exists(), "a command started before the signal was handled");
}

#[test]
#[ignore = "run by nothing_starts_while_a_signal_that_arrived_is_still_to_be_handled"]
fn late_signal_between_commands() {
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    forwarder().unwrap();
    let gate = READER_GATE.lock().unwrap();
    // SAFETY: signals this process alone, which runs no other test.
    unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
    arrived(1);
    let started = dir.join("started");
    std::thread::spawn(move || capture_redacted(Command::new("touch").arg(started), Duration::from_secs(30), 1024, None));
    std::thread::sleep(Duration::from_secs(1));
    drop(gate);
    std::thread::sleep(Duration::from_secs(20));
    panic!("still running after the signal was handled");
}

/// Run `hook` in the thread running a command, the first time one reaches `stage`.
fn at_stage(stage: Stage, hook: impl FnOnce() + Send + 'static) {
    let mut hook = Some(hook);
    *STAGE_HOOK.lock().unwrap() = Some(Box::new(move |reached| {
        if reached == stage {
            if let Some(hook) = hook.take() {
                hook();
            }
        }
    }));
}

#[test]
fn a_deadline_spent_during_admission_starts_no_session() {
    // The admission hook is process-wide.
    passes_alone("expired_at_admission");
}

#[test]
#[ignore = "run by a_deadline_spent_during_admission_starts_no_session"]
fn expired_at_admission() {
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    let marker = dir.join("late-launch");
    for captured in [false, true] {
        let timeout = Duration::from_secs(30);
        let _deadline = deadline_scope(Some(Instant::now() + timeout));
        let (tx, rx) = std::sync::mpsc::channel();
        let _hook = on_next_spawn(Box::new(move |pid| tx.send(pid).unwrap()));
        at_stage(Stage::Admitted, || DEADLINE.with(|at| at.set(Some(Instant::now()))));
        let mut command = Command::new("touch");
        command.arg(&marker);
        let err = if captured {
            capture_redacted(&mut command, timeout, 1024, None).err().expect("captured command launched")
        } else {
            run_with_deadline(&mut command, timeout).unwrap_err()
        };
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(err.get_ref().is_some_and(|e| e.is::<LaunchExpired>()));
        assert!(rx.try_recv().is_err());
        assert!(expired() && !marker.exists() && registry().commands.is_empty());
    }
    // A refusal leaves the process able to run the next call.
    let out = capture_redacted(&mut Command::new("true"), Duration::from_secs(30), 1024, None).unwrap();
    assert_eq!(out.exit_code, Some(0));
}

/// Send this process SIGTERM, and wait until stack's handler counted it as arrival `n`.
fn terminate_self(n: u64) {
    // SAFETY: signals this process alone, which runs no other test.
    unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
    arrived(n);
}

/// Wait until `done`, bounded so a schedule that never gets there fails.
fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The waiter inherits the gate FIFO as fd 9. Only a voluntary release writes its own PID
/// back to the test. Removing the fixture or hitting the watchdog also ends it.
macro_rules! waits {
    () => {
        r#"perl -e '
            my ($base) = @ARGV;
            my $end = time() + 60;
            until (-e "$base.release") {
                exit 1 if !-p "$base.alive" || time() >= $end;
                select(undef, undef, undef, 0.02);
            }
            open my $done, ">", "$base.done" or die $!;
            print $done $$;
            close $done or die $!;
        ' "$1""#
    };
}

const WAITS: &str = waits!();
/// Write the PID atomically and wait for release in that same process, the only one to hold fd 9:
/// `mv` may still be exiting once the PID is there.
const STARTS: &str = concat!(r#"exec 9<>"$1.alive"; echo $$ > "$1.tmp" && mv "$1.tmp" "$1" 9>&- && exec "#, waits!());

/// The PID a command running [`STARTS`] wrote to `file`.
fn pid_in(file: &std::path::Path) -> Option<i32> {
    std::fs::read_to_string(file).ok()?.trim().parse().ok()
}

/// The release gate and liveness check of what a fixture run with `$1` = `base` leaves
/// running: its processes hold the FIFO `{base}.alive` open and exit by themselves once
/// `{base}.release` exists (see [`waits!`]). Whether any still runs is read from the FIFO
/// alone, so it cannot be mistaken for another process that reuses a PID: once none holds
/// it, a read sees end of file, as it does once one has ended but is not yet reaped.
/// Releases on drop.
struct Gate {
    base: std::path::PathBuf,
    alive: std::fs::File,
}

impl Gate {
    /// Make the FIFO, before what holds it is started, and open it.
    fn new(base: &std::path::Path) -> Self {
        fifo(&Self::path(base, "alive"));
        Self::open(base)
    }

    /// Open the FIFO another made.
    fn open(base: &std::path::Path) -> Self {
        use std::os::unix::fs::OpenOptionsExt;
        let alive = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(Self::path(base, "alive"))
            .unwrap();
        Self { base: base.to_path_buf(), alive }
    }

    fn path(base: &std::path::Path, suffix: &str) -> std::path::PathBuf {
        let mut path = base.as_os_str().to_owned();
        path.push(format!(".{suffix}"));
        path.into()
    }

    /// Whether a process holding the FIFO still runs.
    fn running(&self) -> bool {
        match io::Read::read(&mut &self.alive, &mut [0u8; 1]) {
            Ok(0) => false,
            Ok(_) => true,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => true,
            Err(e) => panic!("cannot read {}: {e}", Self::path(&self.base, "alive").display()),
        }
    }

    fn release(&self) {
        std::fs::write(Self::path(&self.base, "release"), "go\n").unwrap();
    }

    /// What still runs, released so a failing schedule leaves nothing behind: the PID
    /// written to `base` (0 if none was), or `None` if nothing runs.
    fn left(&self) -> Option<i32> {
        if !self.running() {
            return None;
        }
        self.release();
        Some(pid_in(&self.base).unwrap_or(0))
    }

    /// EOF alone could also mean a pending SIGKILL landed. Require the waiter identified
    /// by the command to acknowledge our release before it closes its last descriptor.
    fn finish(&self, pid: i32) {
        self.release();
        wait_for("the released command to end", || !self.running());
        assert_eq!(pid_in(&Self::path(&self.base, "done")), Some(pid), "waiter {pid} did not exit voluntarily");
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        let _ = std::fs::write(Self::path(&self.base, "release"), "go\n");
    }
}

/// As a command that was passed a signal and orphaned is, until its new parent reaps it.
#[cfg(target_os = "linux")]
#[test]
fn a_command_that_ended_but_is_not_yet_reaped_is_not_left_running() {
    let dir = tempfile::tempdir().unwrap();
    let started = dir.path().join("started");
    let gate = Gate::new(&started);
    let mut child = Command::new("sh").args(["-c", STARTS, "sh"]).arg(&started).spawn().unwrap();
    wait_for("the command to start", || pid_in(&started).is_some());
    let pid = pid_in(&started).unwrap();
    assert_eq!(child.id(), pid as u32);
    assert!(alive(pid) && gate.running(), "a running command is left");
    gate.finish(pid);
    wait_for("the released command to end", || exited(&child).unwrap());
    assert!(!alive(pid), "a zombie runs no more");
    // SAFETY: signal 0 only checks that the process exists; it is this test's unreaped child.
    assert_eq!(unsafe { libc::kill(pid, 0) }, 0, "{pid} is unreaped, so still found");
    child.wait().unwrap();
}

#[test]
fn a_signal_that_arrives_as_a_command_is_admitted_is_handled_before_it_starts() {
    let dir = tempfile::tempdir().unwrap();
    let gate = Gate::new(&dir.path().join("started"));
    let run = run_alone("signal_during_admission", dir.path());
    let left = gate.left();
    let shown = format!("stdout:\n{}\nstderr:\n{}", run.stdout, run.stderr);
    assert_eq!(left, None, "a command admitted after the signal arrived, but before it was handled, outlived stack\n{shown}");
    // With no command to pass it on to, the signal ended stack (this child) as it asked.
    assert_eq!((run.exit_code, run.signal), (None, Some(libc::SIGTERM)), "{shown}");
    assert!(!dir.path().join("started").exists(), "a command started after the signal that ended stack\n{shown}");
}

#[test]
#[ignore = "run by a_signal_that_arrives_as_a_command_is_admitted_is_handled_before_it_starts"]
fn signal_during_admission() {
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    forwarder().unwrap();
    // The signal is read but not handled until this is dropped, as a busy machine may delay it.
    let gate = READER_GATE.lock().unwrap();
    // It arrives after any settling an earlier admission did, before this one's decision.
    at_stage(Stage::Deciding, || terminate_self(1));
    let waits = SETTLE_WAITS.load(std::sync::atomic::Ordering::SeqCst);
    let started = dir.join("started");
    let file = started.clone();
    std::thread::spawn(move || capture_redacted(Command::new("sh").args(["-c", STARTS, "sh"]).arg(file), Duration::from_secs(30), 1024, None));
    // The admission waits for the signal to be handled, or (wrongly) the command starts.
    wait_for("the admission to wait or its command to start", || started.exists() || SETTLE_WAITS.load(std::sync::atomic::Ordering::SeqCst) > waits);
    drop(gate);
    std::thread::sleep(Duration::from_secs(20));
    panic!("still running after the signal was handled");
}

#[test]
fn a_signal_after_a_commands_admission_boundary_reaches_it() {
    let dir = tempfile::tempdir().unwrap();
    let started = dir.path().join("started");
    let gate = Gate::new(&started);
    let run = run_alone("signal_after_admission", dir.path());
    let pid = pid_in(&started);
    let ended = pid.is_some_and(|pid| ends_soon(pid as u32));
    let left = gate.left();
    let shown = format!("stdout:\n{}\nstderr:\n{}", run.stdout, run.stderr);
    assert!(pid.is_some() && ended && left.is_none(), "the admitted command {pid:?} was not passed the signal (ended within 1s: {ended}, still running: {left:?})\n{shown}");
    // A provider command's signal is passed on, then ends stack.
    assert_eq!((run.exit_code, run.signal), (None, Some(libc::SIGTERM)), "{shown}");
}

#[test]
#[ignore = "run by a_signal_after_a_commands_admission_boundary_reaches_it"]
fn signal_after_admission() {
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    forwarder().unwrap();
    let gate = READER_GATE.lock().unwrap();
    // Holding the registry's lock, the boundary checked: the signal is the command's.
    at_stage(Stage::Admitted, || terminate_self(1));
    let started = dir.join("started");
    let file = started.clone();
    std::thread::spawn(move || capture(Command::new("sh").args(["-c", STARTS, "sh"]).arg(file), Duration::from_secs(30), 1024));
    wait_for("the command to start", || started.exists());
    drop(gate);
    std::thread::sleep(Duration::from_secs(20));
    panic!("still running after the signal was handled");
}

#[test]
fn a_signal_for_a_running_command_is_handled_before_another_is_admitted() {
    let dir = tempfile::tempdir().unwrap();
    let gate = Gate::new(&dir.path().join("first"));
    let run = run_alone("signal_between_overlapping_admissions", dir.path());
    let left = gate.left();
    let shown = format!("stdout:\n{}\nstderr:\n{}", run.stdout, run.stderr);
    assert_eq!(left, None, "the running command outlived stack\n{shown}");
    assert!(run.exit_code == Some(0) && run.stdout.contains("1 passed"), "{shown}");
}

#[test]
#[ignore = "run by a_signal_for_a_running_command_is_handled_before_another_is_admitted"]
fn signal_between_overlapping_admissions() {
    use std::sync::atomic::Ordering::SeqCst;
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    let (first, second) = (dir.join("first"), dir.join("second"));
    // A user's command running throughout: the signal is its, so stack goes on.
    let file = first.clone();
    let running = std::thread::spawn(move || capture_redacted(Command::new("sh").args(["-c", STARTS, "sh"]).arg(file), Duration::from_secs(30), 1024, None).unwrap());
    wait_for("the first command to start", || first.exists());
    let gate = READER_GATE.lock().unwrap();
    at_stage(Stage::Deciding, || terminate_self(1));
    let waits = SETTLE_WAITS.load(SeqCst);
    let file = second.clone();
    let admitted = std::thread::spawn(move || capture_redacted(Command::new("sh").args(["-c", r#"echo $$ > "$1""#, "sh"]).arg(file), Duration::from_secs(30), 1024, None).unwrap());
    wait_for("the admission to wait or its command to start", || second.exists() || SETTLE_WAITS.load(SeqCst) > waits);
    assert!(!second.exists(), "the second command started before the signal that arrived first was handled");
    assert_eq!((HANDLED.load(SeqCst), passed_on()), (0, None));
    // What the admission saw once it went ahead.
    let (tx, rx) = std::sync::mpsc::channel();
    at_stage(Stage::Admitted, move || tx.send((HANDLED.load(SeqCst), passed_on())).unwrap());
    drop(gate);
    let running = running.join().unwrap();
    let admitted = admitted.join().unwrap();
    assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok((1, Some(libc::SIGTERM))), "admitted before the signal was handled");
    assert_eq!(running.signal, Some(libc::SIGTERM), "the running command was passed the signal");
    assert_eq!((admitted.exit_code, admitted.signal), (Some(0), None), "the command admitted after it was not");
    assert_eq!(passed_on(), Some(libc::SIGTERM));
    // Both retired once done, and forgotten: every signal they received was handled.
    assert!(registry().commands.is_empty());
}

/// Starts a background waiter, writes its PID to `$1` whole and waits for it, both ignoring
/// SIGTERM: a user's command that keeps working after a cancellation.
const IGNORES: &str = concat!(r#"exec 9<>"$1.alive"; trap '' TERM; "#, waits!(), r#" & echo $! > "$1.tmp" && mv "$1.tmp" "$1"; wait"#);

/// An unrelated process, in a group of its own, that no signal of stack's may reach; killed
/// once dropped.
struct Sentinel(std::process::Child);

impl Sentinel {
    fn start() -> Self {
        use std::os::unix::process::CommandExt;
        Self(Command::new("sleep").arg("60").process_group(0).spawn().unwrap())
    }

    fn alive(&mut self) -> bool {
        self.0.try_wait().unwrap().is_none()
    }
}

impl Drop for Sentinel {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The runs that watch a user's command for the signals passed on to it.
#[derive(Clone, Copy)]
enum Watched {
    Captured,
    Deadline,
    Attached,
}

/// Run [`watched_after_a_signal`] for `how` in a process of its own (`name`); nothing it
/// started may be left.
fn signal_before_watching(name: &str) {
    let dir = tempfile::tempdir().unwrap();
    let gate = Gate::new(&dir.path().join("started"));
    let run = run_alone(name, dir.path());
    let left = gate.left();
    let shown = format!("stdout:\n{}\nstderr:\n{}", run.stdout, run.stderr);
    assert_eq!(left, None, "the command's group outlived its run\n{shown}");
    assert!(run.exit_code == Some(0) && run.stdout.contains("1 passed"), "{shown}");
}

/// A user's command is passed SIGTERM, and that is fully handled, once it is named but before
/// its run watches it. It ignores the signal. With no second signal, its group must still be
/// killed once the cancel grace passes: not at the run's own deadline, and not never. The
/// grace is shortened to 2 s (this runs in a process of its own), still far from the 40 s
/// deadline and the 30 s bound.
fn watched_after_a_signal(how: Watched) {
    use std::os::unix::process::ExitStatusExt;
    use std::sync::atomic::Ordering::SeqCst;
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    let grace = Duration::from_secs(2);
    *CANCEL_GRACE_OVERRIDE.lock().unwrap() = Some(grace);
    forwarder().unwrap();
    let mut sentinel = Sentinel::start();
    let started = dir.join("started");
    let file = started.clone();
    let signalled = std::sync::Arc::new(std::sync::Mutex::new(None::<Instant>));
    let at = signalled.clone();
    at_stage(Stage::Registered, move || {
        wait_for("the command to start", || file.exists());
        *at.lock().unwrap() = Some(Instant::now());
        terminate_self(1);
        wait_for("the signal to be passed on", || HANDLED.load(SeqCst) >= 1);
    });
    let mut command = Command::new("sh");
    command.args(["-c", IGNORES, "sh"]).arg(&started);
    let start = Instant::now();
    let (signal, timed_out) = match how {
        Watched::Captured => {
            let out = capture_redacted(&mut command, Duration::from_secs(40), 1024, None).unwrap();
            (out.signal, out.timed_out)
        }
        Watched::Deadline => {
            let run = run_with_deadline(&mut command, Duration::from_secs(40)).unwrap();
            (run.exit_code.map(|c| c - 128), run.timed_out)
        }
        Watched::Attached => (run_attached(&mut command).unwrap().signal(), false),
    };
    let took = start.elapsed();
    // From the signal, not from the start: a slow start must not stand in for the grace.
    let waited = signalled.lock().unwrap().expect("the signal was sent").elapsed();
    assert!(!timed_out && took < Duration::from_secs(30), "the grace never started: ended after {took:?}, timed out {timed_out}");
    assert!(waited >= grace, "killed {waited:?} after the signal, before the grace passed");
    assert_eq!(signal, Some(libc::SIGKILL), "the command was killed with its group");
    assert_eq!((ARRIVALS.load(SeqCst), passed_on()), (1, Some(libc::SIGTERM)), "one signal, owed");
    let child = pid_in(&started).unwrap();
    assert!(ends_soon(child as u32), "the group's waiter {child} survived");
    assert!(sentinel.alive(), "an unrelated process was signalled");
}

#[test]
fn a_signal_handled_before_a_capture_watches_its_command_still_starts_the_grace() {
    signal_before_watching("signal_before_watching_a_capture");
}

#[test]
#[ignore = "run by a_signal_handled_before_a_capture_watches_its_command_still_starts_the_grace"]
fn signal_before_watching_a_capture() {
    watched_after_a_signal(Watched::Captured);
}

#[test]
fn a_signal_handled_before_a_deadline_run_watches_its_command_still_starts_the_grace() {
    signal_before_watching("signal_before_watching_a_deadline_run");
}

#[test]
#[ignore = "run by a_signal_handled_before_a_deadline_run_watches_its_command_still_starts_the_grace"]
fn signal_before_watching_a_deadline_run() {
    watched_after_a_signal(Watched::Deadline);
}

#[test]
fn a_signal_handled_before_an_attached_run_watches_its_command_still_starts_the_grace() {
    signal_before_watching("signal_before_watching_an_attached_run");
}

#[test]
#[ignore = "run by a_signal_handled_before_an_attached_run_watches_its_command_still_starts_the_grace"]
fn signal_before_watching_an_attached_run() {
    watched_after_a_signal(Watched::Attached);
}

/// Starts a background waiter (ignoring SIGTERM when `ignoring`) and writes its PID to `$1`
/// whole, sends stack (its parent) SIGTERM, waits for a line from the FIFO `$2`, then exits 0:
/// a command that ends on its own just after it was cancelled.
fn queues(ignoring: bool) -> String {
    let sleep = if ignoring { format!("(trap '' TERM; exec {WAITS})") } else { WAITS.to_string() };
    format!(r#"exec 9<>"$1.alive"; {sleep} & echo $! > "$1.tmp" && mv "$1.tmp" "$1"; kill -TERM $PPID && read go < "$2"; exit 0"#)
}

/// Starts a background waiter that ignores SIGTERM, writes its PID to `$1` whole, and exits
/// 0 at once: a command that leaves something running, meant to outlive it.
const LEAVES: &str = concat!(r#"exec 9<>"$1.alive"; (trap '' TERM; exec "#, waits!(), r#") & echo $! > "$1.tmp" && mv "$1.tmp" "$1"; exit 0"#);

/// A FIFO at `path`, for a test to release a command that waits on it.
fn fifo(path: &std::path::Path) {
    let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: a valid path.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
}

/// Run `name` in a process of its own, expecting it to pass, with nothing it started left.
fn passes_alone(name: &str) {
    let dir = tempfile::tempdir().unwrap();
    let gate = Gate::new(&dir.path().join("started"));
    let run = run_alone(name, dir.path());
    let left = gate.left();
    let shown = format!("stdout:\n{}\nstderr:\n{}", run.stdout, run.stderr);
    assert_eq!(left, None, "what the command started outlived its run\n{shown}");
    assert!(run.exit_code == Some(0) && run.stdout.contains("1 passed"), "{shown}");
}

#[test]
fn a_signal_queued_as_an_attached_command_exits_still_ends_its_group() {
    passes_alone("attached_signal_queued_as_it_exits");
}

#[test]
#[ignore = "run by a_signal_queued_as_an_attached_command_exits_still_ends_its_group"]
fn attached_signal_queued_as_it_exits() {
    use std::sync::atomic::Ordering::SeqCst;
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    forwarder().unwrap();
    let mut sentinel = Sentinel::start();
    let (started, go) = (dir.join("started"), dir.join("go"));
    fifo(&go);
    // The signal is counted while the command runs, but not handled until this is dropped.
    let gate = READER_GATE.lock().unwrap();
    let waits = SETTLE_WAITS.load(SeqCst);
    let (tx, rx) = std::sync::mpsc::channel();
    let mut command = Command::new("sh");
    command.args(["-c", &queues(true), "sh"]).arg(&started).arg(&go);
    std::thread::spawn(move || tx.send((run_attached(&mut command).map(|s| s.code()).map_err(|e| e.to_string()), passed_on())).unwrap());
    arrived(1);
    // Only now may the command exit 0, its SIGTERM-ignoring waiter still running.
    std::fs::write(&go, "\n").unwrap();
    wait_for("the run to retire its command with the signal unhandled", || SETTLE_WAITS.load(SeqCst) > waits);
    assert!(rx.try_recv().is_err(), "the run returned before the signal it got was handled");
    drop(gate);
    let (status, passed) = rx.recv_timeout(Duration::from_secs(10)).expect("the run returns once the signal is handled");
    assert_eq!((status, passed), (Ok(Some(0)), Some(libc::SIGTERM)), "the command's own exit, and the signal owed");
    let child = pid_in(&started).unwrap();
    assert!(ends_soon(child as u32), "the cancelled command's waiter {child} was left running");
    assert!(sentinel.alive(), "an unrelated process was signalled");
}

#[test]
fn a_signal_handled_as_an_attached_command_is_retired_still_ends_its_group() {
    passes_alone("attached_signal_as_it_is_retired");
}

#[test]
#[ignore = "run by a_signal_handled_as_an_attached_command_is_retired_still_ends_its_group"]
fn attached_signal_as_it_is_retired() {
    use std::sync::atomic::Ordering::SeqCst;
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    forwarder().unwrap();
    let mut sentinel = Sentinel::start();
    let started = dir.join("started");
    // The command has exited and its run is done watching; the signal is passed on to it,
    // and handled, before retirement takes the lock.
    at_stage(Stage::Retiring, || {
        terminate_self(1);
        wait_for("the signal to be passed on", || HANDLED.load(SeqCst) >= 1);
    });
    let status = run_attached(Command::new("sh").args(["-c", LEAVES, "sh"]).arg(&started)).unwrap();
    assert_eq!((status.code(), passed_on()), (Some(0), Some(libc::SIGTERM)), "the command's own exit, and the signal owed");
    let child = pid_in(&started).unwrap();
    assert!(ends_soon(child as u32), "the cancelled command's waiter {child} was left running");
    assert!(sentinel.alive(), "an unrelated process was signalled");
}

#[test]
fn an_attached_command_that_ends_unsignalled_keeps_what_it_started() {
    passes_alone("attached_ends_unsignalled");
}

#[test]
#[ignore = "run by an_attached_command_that_ends_unsignalled_keeps_what_it_started"]
fn attached_ends_unsignalled() {
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    forwarder().unwrap();
    let started = dir.join("started");
    let status = run_attached(Command::new("sh").args(["-c", LEAVES, "sh"]).arg(&started)).unwrap();
    assert_eq!((status.code(), passed_on()), (Some(0), None));
    // As a shell would: what a command that ended on its own started is left running.
    let child = pid_in(&started).unwrap();
    let gate = Gate::open(&started);
    assert!(gate.running(), "the waiter {child} was killed though no signal came");
    assert!(registry().commands.is_empty(), "the command stayed named");
    gate.finish(child);
}

#[test]
fn a_signal_queued_as_a_provider_command_exits_still_reaches_its_group() {
    let dir = tempfile::tempdir().unwrap();
    let mut sentinel = Sentinel::start();
    let started = dir.path().join("started");
    let gate = Gate::new(&started);
    let run = run_alone("provider_signal_queued_as_it_exits", dir.path());
    let pid = pid_in(&started);
    let ended = pid.is_some_and(|pid| ends_soon(pid as u32));
    let left = gate.left();
    let shown = format!("stdout:\n{}\nstderr:\n{}", run.stdout, run.stderr);
    assert!(pid.is_some() && ended && left.is_none(), "the signal never reached {pid:?}, which the command started (ended within 1s: {ended}, still running: {left:?})\n{shown}");
    // A provider command's signal is passed on, then ends stack.
    assert_eq!((run.exit_code, run.signal), (None, Some(libc::SIGTERM)), "{shown}");
    assert!(sentinel.alive(), "an unrelated process was signalled");
}

#[test]
#[ignore = "run by a_signal_queued_as_a_provider_command_exits_still_reaches_its_group"]
fn provider_signal_queued_as_it_exits() {
    use std::sync::atomic::Ordering::SeqCst;
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    forwarder().unwrap();
    let (started, go) = (dir.join("started"), dir.join("go"));
    fifo(&go);
    let gate = READER_GATE.lock().unwrap();
    let waits = SETTLE_WAITS.load(SeqCst);
    let mut command = Command::new("sh");
    command.args(["-c", &queues(false), "sh"]).arg(&started).arg(&go);
    std::thread::spawn(move || {
        // Under a deadline, so the command is named for forwarding (see `output`).
        let _deadline = deadline_scope(Some(Instant::now() + Duration::from_secs(30)));
        output(&mut command)
    });
    arrived(1);
    std::fs::write(&go, "\n").unwrap();
    wait_for("the run to retire its command with the signal unhandled", || SETTLE_WAITS.load(SeqCst) > waits);
    drop(gate);
    std::thread::sleep(Duration::from_secs(20));
    panic!("still running after the signal was handled");
}

#[test]
fn output_without_a_deadline_is_a_plain_command_output() {
    let out = output(Command::new("sh").args(["-c", "echo out; echo err >&2; exit 3"])).unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(out.stdout, b"out\n");
    assert_eq!(out.stderr, b"err\n");
}

#[test]
fn capture_is_cut_short_by_the_deadline() {
    let start = Instant::now();
    let _deadline = deadline_scope(Some(start + Duration::from_millis(200)));
    let out = capture(Command::new("sleep").arg("20"), Duration::from_secs(60), 1024).unwrap();
    assert!(out.timed_out && start.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_detached_command_still_running_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pid");
    let gate = Gate::new(&pid_file);
    // `exec`, so the recorded PID is the whole command.
    let status = run_detached(Command::new("sh").args(["-c", STARTS, "sh"]).arg(&pid_file), Duration::from_millis(300)).unwrap();
    assert!(status.is_none());
    wait_for("the command to write its PID", || pid_in(&pid_file).is_some());
    let pid = pid_in(&pid_file).unwrap();
    assert!(gate.running());
    // In a session of its own, so no group signal of stack's reaches it. Checked while it
    // still holds the gate, so `pid` is still its own.
    // SAFETY: getsid only reads.
    assert_eq!(unsafe { libc::getsid(pid) }, pid);
    assert!(gate.running());
    gate.finish(pid);
    let quick = run_detached(Command::new("sh").args(["-c", "exit 4"]), Duration::from_secs(10)).unwrap();
    assert_eq!(quick.and_then(|s| s.code()), Some(4));
}

// A released worker must also exit before its TempDir drops, or it can miss the file.
struct ReleaseOnDrop(std::path::PathBuf);

impl ReleaseOnDrop {
    fn finish(self, pid: u32) {
        drop(self);
        assert!(ends_soon(pid), "fixture worker {pid} missed the release");
    }

    fn finish_sweep(self) {
        let pid = pid_in(&self.0.with_file_name("moved")).expect("missing sweep worker PID");
        self.finish(pid as u32);
    }
}

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.0, "go\n");
    }
}

/// Starts two gated workers (each polling `$1/release` with a 60s outer watchdog so survivors
/// exit on gate release without PID-based teardown signals): one moved to a secondary process
/// group of its own (as a task runner may move a task) and ignoring SIGTERM, and one detached in a
/// session of its own. Records `pid pgid leader_sid` in `$1/moved` and `$1/left`.
const SCATTERS: &str = r#"
        perl -e 'setpgrp(0, 0); $SIG{TERM} = "IGNORE"; open my $f, ">", "$ARGV[0].tmp" or die; print $f "$$ ", getpgrp(0), " $ARGV[1]\n"; close $f; rename "$ARGV[0].tmp", $ARGV[0]; my $end = time() + 60; while (!-e $ARGV[2] && time() < $end) { select(undef, undef, undef, 0.02); }' "$1/moved" "$$" "$1/release" >/dev/null 2>&1 &
        perl -MPOSIX -e 'setsid(); open my $f, ">", "$ARGV[0].tmp" or die; print $f "$$ ", getpgrp(0), " $ARGV[1]\n"; close $f; rename "$ARGV[0].tmp", $ARGV[0]; my $end = time() + 60; while (!-e $ARGV[2] && time() < $end) { select(undef, undef, undef, 0.02); }' "$1/left" "$$" "$1/release" >/dev/null 2>&1 &
        until [ -s "$1/moved" ] && [ -s "$1/left" ]; do sleep 0.05; done
    "#;

/// Parse a `pid pgid leader_sid` record written by [`SCATTERS`].
fn parse_pid_pgid_sid(path: &std::path::Path) -> (u32, u32, u32) {
    let raw = std::fs::read_to_string(path).unwrap();
    let nums: Vec<u32> = raw.split_whitespace().map(|s| s.parse().unwrap()).collect();
    assert_eq!(nums.len(), 3, "expected pid pgid sid in {}: {raw:?}", path.display());
    (nums[0], nums[1], nums[2])
}

/// Run [`SCATTERS`], then `then`, under each kind of deadline run; asserts `moved` actually
/// joined a secondary group (`pgid == pid != leader_sid`) and `left` started its own group,
/// returning the temp directory (keeping `$1/release` valid until drop), whether it timed out,
/// and the two PIDs.
fn scatter(deadline_run: bool, then: &str, timeout: Duration) -> (tempfile::TempDir, bool, u32, u32) {
    let dir = tempfile::tempdir().unwrap();
    let mut command = Command::new("sh");
    command.args(["-c", &format!("{SCATTERS}\n{then}"), "sh"]).arg(dir.path());
    let timed_out = if deadline_run {
        run_with_deadline(&mut command, timeout).unwrap().timed_out
    } else {
        capture_redacted(&mut command, timeout, 1024, None).unwrap().timed_out
    };
    let (moved_pid, moved_pgid, moved_sid) = parse_pid_pgid_sid(&dir.path().join("moved"));
    let (left_pid, left_pgid, left_leader) = parse_pid_pgid_sid(&dir.path().join("left"));
    assert_eq!(moved_pgid, moved_pid, "moved worker did not enter its own process group");
    assert_ne!(moved_pgid, moved_sid, "moved worker stayed in leader's primary group");
    assert_eq!(left_pgid, left_pid, "detached worker did not start its own group");
    assert_ne!(left_pid, left_leader);
    (dir, timed_out, moved_pid, left_pid)
}

#[test]
fn a_deadline_run_spends_its_timeout_from_the_call_not_from_a_slow_spawn() {
    // Alone: the forked child holds copies of every open descriptor until it execs, which
    // would hold other tests' file locks for the whole slow spawn.
    passes_alone("deadline_run_with_a_slow_spawn");
}

#[test]
#[ignore = "run by a_deadline_run_spends_its_timeout_from_the_call_not_from_a_slow_spawn"]
fn deadline_run_with_a_slow_spawn() {
    use std::os::unix::process::CommandExt;
    if std::env::var_os(ALONE).is_none() {
        return;
    }
    for captured in [false, true] {
        let mut command = Command::new("sleep");
        command.arg("30");
        // `spawn` returns only once exec succeeds, so this holds the spawn for three seconds.
        // SAFETY: sleep(3) is async-signal-safe.
        unsafe {
            command.pre_exec(|| {
                libc::sleep(3);
                Ok(())
            });
        }
        let start = Instant::now();
        let timeout = Duration::from_secs(4);
        let (timed_out, exit_code) = if captured {
            let run = capture_redacted(&mut command, timeout, 1024, None).unwrap();
            (run.timed_out, run.exit_code)
        } else {
            let run = run_with_deadline(&mut command, timeout).unwrap();
            (run.timed_out, run.exit_code)
        };
        let took = start.elapsed();
        assert!(timed_out && exit_code.is_none(), "captured={captured}: timed_out={timed_out}, exit_code={exit_code:?}");
        // The deadline falls 1 s after the spawn returns. Restarting the clock after the spawn
        // would take at least 3 + 4 seconds. Allow 2.5 s for the helper handshake, sweep and reap.
        assert!(took >= Duration::from_secs(3) && took < Duration::from_millis(6500), "captured={captured}: {took:?}");
    }
}

#[test]
fn a_users_command_cut_short_ends_what_moved_to_another_group_but_not_what_left_its_session() {
    let mut sentinel = Sentinel::start();
    for deadline_run in [false, true] {
        let start = Instant::now();
        let (dir, timed_out, moved, left) = scatter(deadline_run, "wait", Duration::from_secs(2));
        let release = ReleaseOnDrop(dir.path().join("release"));
        assert!(timed_out && start.elapsed() < Duration::from_secs(8), "deadline_run={deadline_run}");
        assert!(ends_soon(moved), "deadline_run={deadline_run}: {moved} moved to another group and survived");
        let detached = alive(left as i32);
        release.finish(left);
        assert!(detached, "deadline_run={deadline_run}: {left} left the session and was killed");
    }
    assert!(sentinel.alive(), "an unrelated process was signalled");
}

#[test]
fn a_users_command_that_ends_in_time_leaves_what_moved_to_another_group() {
    for deadline_run in [false, true] {
        let (dir, timed_out, moved, left) = scatter(deadline_run, "exit 0", Duration::from_secs(30));
        let release = ReleaseOnDrop(dir.path().join("release"));
        let kept = alive(moved as i32) && alive(left as i32);
        drop(release);
        assert!(!timed_out && kept, "deadline_run={deadline_run}");
        assert!(ends_soon(left) && ends_soon(moved), "workers missed the release");
    }
}

#[cfg(target_os = "macos")]
#[test]
fn macos_helper_descriptors_are_sealed_before_concurrent_exec() {
    // An unrelated test forking at the instant we check EOF could transiently
    // hold one of our descriptors until its own exec.
    passes_alone("macos_helper_descriptor_inheritance");
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "run by macos_helper_descriptors_are_sealed_before_concurrent_exec"]
fn macos_helper_descriptor_inheritance() {
    use std::os::fd::AsRawFd;

    if std::env::var_os(ALONE).is_none() {
        return;
    }

    for fallback in [false, true] {
        macos_pipe::FORCE_FIFO.with(|flag| flag.set(fallback));
        let mut unused = Command::new("true");
        let pipes = own_session(&mut unused, false, None).unwrap();
        macos_pipe::FORCE_FIFO.with(|flag| flag.set(false));
        for end in [&pipes._req_r, &pipes.req_w, &pipes.ack_r, &pipes._ack_w] {
            // SAFETY: query a descriptor owned by this test.
            let flags = unsafe { libc::fcntl(end.as_raw_fd(), libc::F_GETFD) };
            assert!(flags >= 0 && flags & libc::FD_CLOEXEC != 0, "inheritable control descriptor");
        }
        assert!(fd_still_open(pipes.ack_r.as_raw_fd()));
        // An unrelated exec, deliberately outside Stack's registry. Its success is
        // a barrier: any descriptor it inherited would now be held until we release it.
        let mut other = std::thread::spawn(|| Command::new("cat").stdin(Stdio::piped()).spawn().unwrap()).join().unwrap();
        drop(pipes._ack_w);
        drop(pipes._req_r);
        let writer_leaked = fd_still_open(pipes.ack_r.as_raw_fd());
        let reader_leaked = write_all_fd(pipes.req_w.as_raw_fd(), &[0]);
        assert!(other.try_wait().unwrap().is_none());
        drop(other.stdin.take());
        assert!(other.wait().unwrap().success());
        assert!(!writer_leaked && !reader_leaked, "fallback={fallback}: writer={writer_leaked} reader={reader_leaked}");
    }
}

#[cfg(target_os = "macos")]
#[test]
fn macos_legacy_control_pipes_run_a_real_helper_and_disarm_old_callbacks() {
    for fallback in [true, false] {
        macos_pipe::FORCE_FIFO.with(|flag| flag.set(fallback));
        let mut command = Command::new("cat");
        command.stdin(Stdio::piped()).stdout(Stdio::null());
        // A failed spawn or a refused admission leaves its callbacks on Command.
        drop(own_session(&mut command, false, None).unwrap());
        let pending = own_session(&mut command, false, None).unwrap();
        macos_pipe::FORCE_FIFO.with(|flag| flag.set(false));
        let mut child = command.spawn().unwrap();
        let helper = pending.finish(child.id());
        let pid = helper.pid().expect("a handshake on this attempt's descriptors");
        assert_eq!(crate::procinfo::session(pid), Some(child.id()));
        helper.shutdown();
        assert!(ends_soon(pid), "helper {pid} held open after shutdown");
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
    }
}

#[cfg(target_os = "macos")]
#[test]
fn a_stalled_macos_pre_exec_allows_spawns_and_accounts_for_both_signals() {
    passes_alone("macos_pre_exec_stall");
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "run by a_stalled_macos_pre_exec_allows_spawns_and_accounts_for_both_signals"]
fn macos_pre_exec_stall() {
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    use std::sync::atomic::Ordering::SeqCst;
    if std::env::var_os(ALONE).is_none() {
        return;
    }
    forwarder().unwrap();
    let mut sentinel = Sentinel::start();
    let mut arrival = 0;
    for ignore in [false, true] {
        let (mut gate, child_gate) = UnixStream::pair().unwrap();
        gate.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let worker = std::thread::spawn(move || {
            let mut command = Command::new("sleep");
            command.arg("30");
            // SAFETY: only async-signal-safe syscalls after fork. This blocks the
            // actual spawn until the parent has exercised the in-flight reservation.
            unsafe {
                command.pre_exec(move || {
                    let fd = child_gate.as_raw_fd();
                    if ignore {
                        libc::signal(libc::SIGTERM, libc::SIG_IGN);
                    }
                    let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
                    if !write_all_raw(fd, b"R") || libc::poll(&mut pfd, 1, 15_000) != 1 || !read_exact_raw(fd, &mut [0]) {
                        return Err(io::Error::from_raw_os_error(libc::ETIMEDOUT));
                    }
                    Ok(())
                });
            }
            capture_redacted(&mut command, Duration::from_secs(5), 1024, None).unwrap()
        });
        gate.read_exact(&mut [0]).unwrap();
        assert!(try_lock_registry().is_some(), "pre_exec held the registry");
        let other = capture_redacted(&mut Command::new("true"), Duration::from_secs(5), 1024, None).unwrap();
        assert_eq!(other.exit_code, Some(0));
        for _ in 0..if ignore { 2 } else { 1 } {
            arrival += 1;
            terminate_self(arrival);
            wait_for("dispatch during pre_exec", || HANDLED.load(SeqCst) == arrival);
        }
        gate.write_all(b"G").unwrap();
        let result = worker.join().unwrap();
        assert!(!result.timed_out && result.cleanup.confirmed(), "{:?}", result.cleanup);
        assert_eq!(result.signal, Some(if ignore { libc::SIGKILL } else { libc::SIGTERM }));
        assert!(registry().commands.is_empty());
        assert!(sentinel.alive());
    }
    let mut missing = Command::new("/nonexistent/stack-missing-test-executable");
    assert!(capture_redacted(&mut missing, Duration::from_secs(5), 1024, None).is_err());
    assert!(registry().commands.is_empty(), "failed exec left an admission behind");
}

/// On macOS, the in-session helper uses the kernel's same-session `setpgid` check before
/// `kill(0, SIGKILL)`: asking it to target a live process group in another session (as if a
/// secondary PGID were recycled) is refused by XNU without delivering any signal, while a
/// secondary group inside the command's own session is killed, and shutting down the helper
/// leaves no helper process behind.
#[cfg(target_os = "macos")]
#[test]
fn macos_session_helper_refuses_other_session_group_and_kills_same_session_group() {
    for fallback in [false, true] {
        exercise_session_helper(fallback);
    }
}

#[cfg(target_os = "macos")]
fn exercise_session_helper(fallback: bool) {
    let dir = tempfile::tempdir().unwrap();
    let moved_file = dir.path().join("moved");
    let mut bystander = Sentinel::start();
    let bystander_pgid = bystander.0.id();
    let mut command = Command::new("sh");
    let script = r#"
            perl -e 'setpgrp(0, 0); $SIG{TERM} = "IGNORE"; exec @ARGV' sh -c 'echo $$ >"$1.tmp" && mv "$1.tmp" "$1"; exec sleep 60' sh "$1" >/dev/null 2>&1 &
            until [ -s "$1" ]; do sleep 0.05; done
            exec sleep 60
        "#;
    command.args(["-c", script, "sh"]).arg(&moved_file).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    macos_pipe::FORCE_FIFO.with(|flag| flag.set(fallback));
    let pending = own_session(&mut command, false, None).unwrap();
    macos_pipe::FORCE_FIFO.with(|flag| flag.set(false));
    let mut child = command.spawn().unwrap();
    let mut helper = pending.finish(child.id());
    let helper_pid = helper.pid().expect("in-session helper started");
    assert_eq!(crate::procinfo::session(helper_pid), Some(child.id()));
    wait_for("secondary-group worker to start", || moved_file.exists());
    let worker_pid = pid_in(&moved_file).unwrap() as u32;
    let worker = crate::procinfo::process(worker_pid).unwrap();
    assert_eq!(crate::procinfo::session(worker_pid), Some(child.id()));
    assert_ne!(worker.group, child.id());

    // Attempting to target the helper's own PGID is refused as Unbound (never Gone).
    let own_group = helper.kill_group(helper_pid, Duration::from_secs(2));
    assert!(matches!(own_group, crate::stopping::SessionSignal::Unbound(_)), "{own_group:?}");

    // Attempting to target a live PGID in another session (simulating PGID reuse) is rejected
    // by XNU's setpgid same-session check: bystander receives zero signals.
    let refused = helper.kill_group(bystander_pgid, Duration::from_secs(2));
    assert_eq!(refused, crate::stopping::SessionSignal::Gone);
    std::thread::sleep(Duration::from_millis(50));
    assert!(bystander.alive(), "helper signalled a process group in another session");

    // Targeting the secondary group inside the command's own session succeeds.
    // Note: `child` (`exec sleep 60`) is still alive and does not reap `worker_pid`, so
    // `worker_pid` transitions to a zombie; `procinfo::process` treats zombies as gone.
    let killed = helper.kill_group(worker.group, Duration::from_secs(2));
    assert_eq!(killed, crate::stopping::SessionSignal::Delivered);
    wait_for("same-session worker to exit", || crate::procinfo::process(worker_pid).is_none());

    // Shutting down the helper exits it promptly before the leader is reaped.
    helper.shutdown();
    assert!(ends_soon(helper_pid), "helper {helper_pid} lingered after shutdown");
    let _ = child.kill();
    let _ = child.wait();
    assert!(ends_soon(worker_pid), "reparented worker zombie {worker_pid} was not reaped");
    assert!(bystander.alive());
}

/// Seam test for XNU's `setpgid` -> `enterpgrp` lookup gap: if `setpgid(0, pgid)` succeeds
/// after the group number was recycled into another session, the post-join `getsid(0)` check
/// catches the foreign SID and returns without calling `kill(0, SIGKILL)`. Also verifies
/// lookup/join failure classification and handshake SID validation.
#[test]
fn disposable_helper_refuses_to_signal_after_recycled_foreign_session_join() {
    use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering::SeqCst};

    static SID_CALLS: AtomicUsize = AtomicUsize::new(0);
    static SID_AFTER: AtomicI32 = AtomicI32::new(0);
    static PGRP_AFTER: AtomicI32 = AtomicI32::new(0);
    static SETPGID_ERR: AtomicI32 = AtomicI32::new(0);
    static KILL_CALLS: AtomicUsize = AtomicUsize::new(0);

    fn mock_getsid(_: libc::pid_t) -> libc::pid_t {
        if SID_CALLS.fetch_add(1, SeqCst) == 0 { 100 } else { SID_AFTER.load(SeqCst) }
    }
    fn mock_setpgid(_: libc::pid_t, _: libc::pid_t) -> Result<(), libc::c_int> {
        let err = SETPGID_ERR.load(SeqCst);
        if err == 0 { Ok(()) } else { Err(err) }
    }
    fn mock_getpgrp() -> libc::pid_t {
        PGRP_AFTER.load(SeqCst)
    }
    fn mock_kill() -> libc::c_int {
        KILL_CALLS.fetch_add(1, SeqCst);
        0
    }

    // 1. Successful setpgid that landed in a recycled foreign session (SID 999 != 100):
    //    must NOT call kill(0, SIGKILL), and exits with DISPOSABLE_EXIT_RECYCLED_SESSION.
    SID_CALLS.store(0, SeqCst);
    SID_AFTER.store(999, SeqCst);
    PGRP_AFTER.store(200, SeqCst);
    SETPGID_ERR.store(0, SeqCst);
    KILL_CALLS.store(0, SeqCst);
    let code = disposable_join_and_kill(200, 300, 150, 100, mock_getsid, mock_setpgid, mock_getpgrp, mock_kill);
    assert_eq!(code, DISPOSABLE_EXIT_RECYCLED_SESSION);
    assert_eq!(KILL_CALLS.load(SeqCst), 0, "must never signal after joining a foreign session");
    assert_eq!(classify_disposable_status(code << 8), HELPER_NOT_IN_SESSION);

    // 2. Post-join getsid(0) lookup error (< 0) -> UNBOUND, never signals.
    SID_CALLS.store(0, SeqCst);
    SID_AFTER.store(-1, SeqCst);
    KILL_CALLS.store(0, SeqCst);
    let code = disposable_join_and_kill(200, 300, 150, 100, mock_getsid, mock_setpgid, mock_getpgrp, mock_kill);
    assert_eq!(code, DISPOSABLE_EXIT_UNBOUND);
    assert_eq!(KILL_CALLS.load(SeqCst), 0);
    assert_eq!(classify_disposable_status(code << 8), HELPER_UNBOUND);

    // 3. Post-join getpgrp() mismatch -> UNBOUND, never signals.
    SID_CALLS.store(0, SeqCst);
    SID_AFTER.store(100, SeqCst);
    PGRP_AFTER.store(201, SeqCst);
    KILL_CALLS.store(0, SeqCst);
    let code = disposable_join_and_kill(200, 300, 150, 100, mock_getsid, mock_setpgid, mock_getpgrp, mock_kill);
    assert_eq!(code, DISPOSABLE_EXIT_UNBOUND);
    assert_eq!(KILL_CALLS.load(SeqCst), 0);
    assert_eq!(classify_disposable_status(code << 8), HELPER_UNBOUND);

    // 4. setpgid EPERM -> NOT_IN_SESSION; unexpected errno (EINVAL) -> UNBOUND.
    SID_CALLS.store(0, SeqCst);
    SETPGID_ERR.store(libc::EPERM, SeqCst);
    KILL_CALLS.store(0, SeqCst);
    let code = disposable_join_and_kill(200, 300, 150, 100, mock_getsid, mock_setpgid, mock_getpgrp, mock_kill);
    assert_eq!(code, DISPOSABLE_EXIT_NOT_IN_SESSION);
    assert_eq!(classify_disposable_status(code << 8), HELPER_NOT_IN_SESSION);
    SID_CALLS.store(0, SeqCst);
    SETPGID_ERR.store(libc::EINVAL, SeqCst);
    let code = disposable_join_and_kill(200, 300, 150, 100, mock_getsid, mock_setpgid, mock_getpgrp, mock_kill);
    assert_eq!(code, DISPOSABLE_EXIT_UNBOUND);
    assert_eq!(classify_disposable_status(code << 8), HELPER_UNBOUND);
    assert_eq!(KILL_CALLS.load(SeqCst), 0);

    // 5. Target matching helper_pid is rejected as invalid -> UNBOUND (never claims Gone).
    SID_CALLS.store(0, SeqCst);
    SETPGID_ERR.store(0, SeqCst);
    let code = disposable_join_and_kill(150, 300, 150, 100, mock_getsid, mock_setpgid, mock_getpgrp, mock_kill);
    assert_eq!(code, DISPOSABLE_EXIT_INVALID_TARGET);
    assert_eq!(classify_disposable_status(code << 8), HELPER_UNBOUND);
    assert_eq!(KILL_CALLS.load(SeqCst), 0);

    // 6. Verified same-session join calls kill(0, SIGKILL) once.
    SID_CALLS.store(0, SeqCst);
    SID_AFTER.store(100, SeqCst);
    PGRP_AFTER.store(200, SeqCst);
    SETPGID_ERR.store(0, SeqCst);
    KILL_CALLS.store(0, SeqCst);
    let code = disposable_join_and_kill(200, 300, 150, 100, mock_getsid, mock_setpgid, mock_getpgrp, mock_kill);
    assert_eq!(code, DISPOSABLE_EXIT_KILL_FAILED);
    assert_eq!(KILL_CALLS.load(SeqCst), 1);
    assert_eq!(classify_disposable_status(libc::SIGKILL), HELPER_KILLED);

    // 7. Handshake validation rejects mismatched SID or helper_pid == leader_pid.
    let encode = |pid: libc::pid_t, sid: libc::pid_t| {
        let mut buf = [0u8; std::mem::size_of::<[libc::pid_t; 2]>()];
        let half = std::mem::size_of::<libc::pid_t>();
        buf[..half].copy_from_slice(&pid.to_ne_bytes());
        buf[half..].copy_from_slice(&sid.to_ne_bytes());
        buf
    };
    assert_eq!(validate_helper_handshake(&encode(150, 100), 100), Some(150));
    assert_eq!(validate_helper_handshake(&encode(150, 999), 100), None);
    assert_eq!(validate_helper_handshake(&encode(100, 100), 100), None);
    assert_eq!(validate_helper_handshake(&encode(1, 100), 100), None);
}

/// Forwarded SIGTERM kills the wrapper promptly while a same-session worker in a secondary
/// group ignores SIGTERM: the secondary-group worker must still be swept, while a detached
/// `setsid` worker survives and the wrapper's SIGTERM status is preserved.
fn forwarded_sigterm_sweeps_secondary_group(deadline_run: bool) {
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    forwarder().unwrap();
    let mut sentinel = Sentinel::start();
    let moved_file = dir.join("moved");
    let left_file = dir.join("left");
    let release = ReleaseOnDrop(dir.join("release"));
    let dir_arg = dir.clone();
    let script = format!("{SCATTERS}\nexec sleep 60");
    let runner = std::thread::spawn(move || {
        let mut command = Command::new("sh");
        command.args(["-c", &script, "sh"]).arg(&dir_arg);
        if deadline_run {
            let run = run_with_deadline(&mut command, Duration::from_secs(30)).unwrap();
            assert_eq!(run.cleanup, Cleanup::Confirmed);
            (run.exit_code, run.timed_out)
        } else {
            let out = capture_redacted(&mut command, Duration::from_secs(30), 1024, None).unwrap();
            assert_eq!(out.exit_code, None);
            assert_eq!(out.cleanup, Cleanup::Confirmed);
            (out.signal.map(|s| 128 + s), out.timed_out)
        }
    });
    wait_for("workers to start", || moved_file.exists() && left_file.exists());
    let (moved, moved_pgid, leader_sid) = parse_pid_pgid_sid(&moved_file);
    let (left, left_pgid, _) = parse_pid_pgid_sid(&left_file);
    assert_eq!(moved_pgid, moved, "worker did not move to its own process group");
    assert_ne!(moved_pgid, leader_sid, "worker stayed in primary group");
    assert_eq!(crate::procinfo::session(moved), Some(leader_sid), "moved worker must be in leader's session");
    assert_eq!(left_pgid, left, "detached worker must lead its own group");
    assert_eq!(crate::procinfo::session(left), Some(left), "detached worker must lead its own session");
    assert_ne!(left, leader_sid);
    terminate_self(1);
    let (code, timed_out) = runner.join().unwrap();
    // Check disappearance and survival while both workers remain gated (no PID-based SIGKILL).
    let moved_gone = ends_soon(moved);
    let detached_kept = alive(left as i32);
    release.finish(left);
    assert!(!timed_out, "deadline_run={deadline_run}: should not report timed_out");
    assert_eq!(code, Some(128 + libc::SIGTERM), "deadline_run={deadline_run}: wrapper SIGTERM status lost");
    assert_eq!(passed_on(), Some(libc::SIGTERM));
    assert!(moved_gone, "deadline_run={deadline_run}: secondary-group worker {moved} survived forwarded SIGTERM");
    assert!(detached_kept, "deadline_run={deadline_run}: setsid worker {left} was killed");
    assert!(sentinel.alive(), "an unrelated sentinel was signalled");
}

#[test]
fn a_forwarded_sigterm_to_deadline_run_sweeps_secondary_group_worker() {
    passes_alone("forwarded_sigterm_deadline_run_worker");
}

#[test]
#[ignore = "run by a_forwarded_sigterm_to_deadline_run_sweeps_secondary_group_worker"]
fn forwarded_sigterm_deadline_run_worker() {
    forwarded_sigterm_sweeps_secondary_group(true);
}

#[test]
fn a_forwarded_sigterm_to_captured_run_sweeps_secondary_group_worker() {
    passes_alone("forwarded_sigterm_captured_run_worker");
}

#[test]
#[ignore = "run by a_forwarded_sigterm_to_captured_run_sweeps_secondary_group_worker"]
fn forwarded_sigterm_captured_run_worker() {
    forwarded_sigterm_sweeps_secondary_group(false);
}

/// S1 regression 1: a second SIGTERM arriving while a retiring session command is in
/// `Phase::Settling` (settling the first signal before transitioning to `Phase::Sweeping`)
/// must still be owned by that command instead of making the forwarder take the default
/// action and kill Stack before the session sweep runs.
#[test]
fn a_second_signal_during_settling_still_sweeps_the_session() {
    passes_alone("second_signal_during_settling");
}

#[test]
#[ignore = "run by a_second_signal_during_settling_still_sweeps_the_session"]
fn second_signal_during_settling() {
    use std::sync::atomic::Ordering::SeqCst;
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    forwarder().unwrap();
    let moved_file = dir.join("moved");
    let release_file = dir.join("release");
    let _release_guard = ReleaseOnDrop(release_file.clone());
    let go = dir.join("go");
    fifo(&go);
    let gate = READER_GATE.lock().unwrap();
    let waits = SETTLE_WAITS.load(SeqCst);
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    // Hold `retire` after `settle(1)` before it reacquires `REGISTRY` and transitions from
    // `Phase::Settling` to `Phase::Sweeping`, guaranteeing signal 2 is dispatched while the
    // command is STILL in `Phase::Settling`.
    *AFTER_SETTLE_HOOK.lock().unwrap() = Some(Box::new(move || {
        resume_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("AFTER_SETTLE_HOOK watchdog expired before test verified Settling dispatch");
    }));
    let script = r#"
            perl -e '
                setpgrp(0, 0);
                $SIG{TERM} = "IGNORE";
                open my $f, ">", "$ARGV[0].tmp" or die;
                print $f "$$ ", getpgrp(0), " $ARGV[1]\n";
                close $f;
                rename "$ARGV[0].tmp", $ARGV[0];
                my $deadline = time() + 60;
                while (!-e $ARGV[2] && time() < $deadline) { select(undef, undef, undef, 0.02); }
            ' "$1" "$$" "$3" >/dev/null 2>&1 &
            until [ -s "$1" ]; do sleep 0.05; done
            kill -TERM $PPID
            read _ <"$2"
            exit 0
        "#;
    let moved_arg = moved_file.clone();
    let go_arg = go.clone();
    let release_arg = release_file.clone();
    let runner = std::thread::spawn(move || {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script, "sh"]).arg(&moved_arg).arg(&go_arg).arg(&release_arg);
        capture_redacted(&mut cmd, Duration::from_secs(30), 1024, None).unwrap()
    });
    arrived(1);
    std::fs::write(&go, "\n").unwrap();
    wait_for("retire to enter settling wait", || SETTLE_WAITS.load(SeqCst) > waits);
    // Second signal arrives while the command is in Phase::Settling (arrival 2 > pending 1).
    terminate_self(2);
    drop(gate);
    // Wait until forwarder has dispatched BOTH signal 1 and signal 2 before letting retire
    // transition out of Phase::Settling.
    wait_for("forwarder to handle both signals during Settling", || HANDLED.load(SeqCst) >= 2);
    {
        let reg = registry();
        let entry = reg.commands.iter().find(|c| c.passing).expect("command still registered in Settling");
        assert_eq!(entry.phase, Phase::Settling, "second signal must be dispatched while command is still in Phase::Settling");
        assert_eq!(entry.forwarded, 2, "both signals must have been forwarded in Phase::Settling");
    }
    resume_tx
        .send(())
        .expect("AFTER_SETTLE_HOOK exited before test released retirement transition");
    let out = runner.join().unwrap();
    assert_eq!(out.exit_code, Some(0));
    assert_eq!(out.cleanup, Cleanup::Confirmed);
    assert_eq!(passed_on(), Some(libc::SIGTERM));
    let line = std::fs::read_to_string(&moved_file).unwrap();
    let nums: Vec<u32> = line.split_whitespace().map(|s| s.parse().unwrap()).collect();
    assert_eq!(nums.len(), 3, "{line:?}");
    assert_ne!(nums[1], nums[2], "worker must be in a secondary group (pgid != sid): {nums:?}");
    let gone = ends_soon(nums[0]);
    assert!(gone, "secondary-group worker {} survived second signal during Settling", nums[0]);
}

/// S1 regression 2: when a non-passing provider command overlaps with a user command actively
/// in `Phase::Sweeping`, a SIGTERM still forwards to the provider and ends Stack, but waits
/// for the active session sweep to finish before taking the default action so the swept
/// secondary-group worker is not abandoned.
#[test]
fn a_provider_signal_waits_for_an_active_sweep_before_ending_stack() {
    let dir = tempfile::tempdir().unwrap();
    let release = dir.path().join("release");
    let _release_guard = ReleaseOnDrop(release);
    let run = run_alone("provider_signal_waits_for_active_sweep", dir.path());
    let shown = format!("stdout:\n{}\nstderr:\n{}", run.stdout, run.stderr);
    let moved_pid = pid_in(&dir.path().join("moved"));
    let provider_pid = pid_in(&dir.path().join("provider"));
    let moved_gone = moved_pid.is_some_and(|p| ends_soon(p as u32));
    let provider_gone = provider_pid.is_some_and(|p| ends_soon(p as u32));
    assert_eq!((run.exit_code, run.signal), (None, Some(libc::SIGTERM)), "{shown}");
    assert!(provider_gone, "provider command {provider_pid:?} survived\n{shown}");
    assert!(moved_gone, "swept secondary-group worker {moved_pid:?} survived overlapping provider SIGTERM\n{shown}");
}

#[test]
#[ignore = "run by a_provider_signal_waits_for_an_active_sweep_before_ending_stack"]
fn provider_signal_waits_for_active_sweep() {
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    forwarder().unwrap();
    let moved_file = dir.join("moved");
    let release_file = dir.join("release");
    let provider_file = dir.join("provider");
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    *SWEEP_HOOK.lock().unwrap() = Some(Box::new(move || {
        entered_tx.send(()).expect("entered_rx dropped");
        release_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("SWEEP_HOOK watchdog expired before test released active sweep");
    }));
    let cancel = Cancel::new();
    let cancel_runner = cancel.clone();
    let moved_arg = moved_file.clone();
    let release_arg = release_file.clone();
    let script = r#"
            perl -e '
                setpgrp(0, 0);
                $SIG{TERM} = "IGNORE";
                open my $f, ">", "$ARGV[0].tmp" or die;
                print $f "$$\n";
                close $f;
                rename "$ARGV[0].tmp", $ARGV[0];
                my $deadline = time() + 60;
                while (!-e $ARGV[1] && time() < $deadline) { select(undef, undef, undef, 0.02); }
            ' "$1" "$2" >/dev/null 2>&1 &
            until [ -s "$1" ]; do sleep 0.05; done
            exec sleep 60
        "#;
    let sweeping = std::thread::spawn(move || {
        let _scope = cancellation_scope(Some(cancel_runner));
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script, "sh"]).arg(&moved_arg).arg(&release_arg);
        capture_redacted(&mut cmd, Duration::from_secs(30), 1024, None)
    });
    // Gate worker startup before driving the command into Phase::Sweeping (no fixed-ms race).
    wait_for("moved worker to start before cancelling", || moved_file.exists());
    cancel.cancel();
    entered_rx.recv_timeout(Duration::from_secs(20)).expect("first command reached Sweeping");

    // Start an overlapping non-passing provider command under a deadline.
    let prov_arg = provider_file.clone();
    let prov_release = release_file.clone();
    let _provider = std::thread::spawn(move || {
        let _deadline = deadline_scope(Some(Instant::now() + Duration::from_secs(30)));
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            r#"echo $$ > "$1.tmp" && mv "$1.tmp" "$1"; i=0; while [ ! -e "$2" ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done"#,
            "sh",
        ])
        .arg(&prov_arg)
        .arg(&prov_release);
        output(&mut cmd)
    });
    wait_for("provider command to start", || provider_file.exists());

    // Deliver SIGTERM: forwarder forwards to the provider and must wait for the sweep before
    // taking the default action.
    terminate_self(1);
    let provider_pid = pid_in(&provider_file).unwrap() as u32;
    wait_for("provider command to die from forwarded SIGTERM", || !alive(provider_pid as i32));
    // Still alive because the sweep is held! Release the sweep so it kills `moved` and then
    // deferred shutdown takes the default action and terminates this test process.
    release_tx.send(()).expect("SWEEP_HOOK exited before test sent release");
    let _ = sweeping.join();
    std::thread::sleep(Duration::from_secs(20));
    panic!("still running after active sweep finished and default action should have ended stack");
}

/// B1 regression: when the first SIGTERM arrives while BOTH a passing user command (with a
/// secondary-group worker ignoring SIGTERM) and an overlapping non-passing provider command
/// are in `Phase::Running`, Stack must defer its default SIGTERM termination until the user
/// command finishes sweeping its session, then still exit by SIGTERM.
#[test]
fn a_provider_signal_while_user_command_is_running_sweeps_secondary_group_before_ending_stack() {
    let dir = tempfile::tempdir().unwrap();
    let release = dir.path().join("release");
    let marker = dir.path().join("marker");
    let _release_guard = ReleaseOnDrop(release.clone());
    let run = run_alone("provider_signal_while_user_command_running", dir.path());
    let shown = format!("stdout:\n{}\nstderr:\n{}", run.stdout, run.stderr);
    let moved_line = std::fs::read_to_string(dir.path().join("moved")).unwrap_or_default();
    let moved_pid = moved_line.split_whitespace().next().and_then(|s| s.parse::<i32>().ok());
    let provider_pid = pid_in(&dir.path().join("provider"));
    let moved_gone = moved_pid.is_some_and(|p| ends_soon(p as u32));
    let provider_gone = provider_pid.is_some_and(|p| ends_soon(p as u32));
    // Release the worker's gate AFTER observing disappearance: any survivor writes the marker
    // and exits cleanly on its own without sending SIGKILL to a possibly recycled PID.
    let _ = std::fs::write(&release, "go\n");
    if !moved_gone {
        std::thread::sleep(Duration::from_millis(150));
    }
    let marker_written = marker.exists();
    assert_eq!((run.exit_code, run.signal), (None, Some(libc::SIGTERM)), "{shown}");
    assert!(provider_gone, "provider command {provider_pid:?} survived\n{shown}");
    assert!(moved_gone, "secondary-group worker {moved_pid:?} survived overlapping provider SIGTERM (marker_written={marker_written})\n{shown}");
    assert!(!marker_written, "secondary-group worker wrote marker after Stack exited\n{shown}");
}

#[test]
#[ignore = "run by a_provider_signal_while_user_command_is_running_sweeps_secondary_group_before_ending_stack"]
fn provider_signal_while_user_command_running() {
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    forwarder().unwrap();
    let moved_file = dir.join("moved");
    let release_file = dir.join("release");
    let marker_file = dir.join("marker");
    let provider_file = dir.join("provider");
    let script = r#"
            perl -e '
                setpgrp(0, 0);
                $SIG{TERM} = "IGNORE";
                open my $f, ">", "$ARGV[0].tmp" or die;
                print $f "$$ ", getpgrp(0), " $ARGV[3]\n";
                close $f;
                rename "$ARGV[0].tmp", $ARGV[0];
                my $deadline = time() + 60;
                while (!-e $ARGV[1] && time() < $deadline) { select(undef, undef, undef, 0.02); }
                if (-e $ARGV[1]) {
                    open my $m, ">", $ARGV[2] or die;
                    print $m "wrote\n";
                    close $m;
                }
            ' "$1" "$2" "$3" "$$" >/dev/null 2>&1 &
            until [ -s "$1" ]; do sleep 0.02; done
            exec sleep 60
        "#;
    let moved_arg = moved_file.clone();
    let release_arg = release_file.clone();
    let marker_arg = marker_file.clone();
    let _user_cmd = std::thread::spawn(move || {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script, "sh"]).arg(&moved_arg).arg(&release_arg).arg(&marker_arg);
        capture_redacted(&mut cmd, Duration::from_secs(30), 1024, None)
    });
    wait_for("secondary-group worker to report PID/PGID/SID", || moved_file.exists());
    let (moved_pid, moved_pgid, leader_sid) = parse_pid_pgid_sid(&moved_file);
    assert_eq!(moved_pgid, moved_pid, "worker must lead its own secondary group");
    assert_ne!(moved_pgid, leader_sid, "worker must be outside leader's primary group");
    assert_eq!(crate::procinfo::session(moved_pid), Some(leader_sid));

    let prov_arg = provider_file.clone();
    let prov_release = release_file.clone();
    let _provider = std::thread::spawn(move || {
        let _deadline = deadline_scope(Some(Instant::now() + Duration::from_secs(30)));
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            r#"echo $$ > "$1.tmp" && mv "$1.tmp" "$1"; i=0; while [ ! -e "$2" ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done"#,
            "sh",
        ])
        .arg(&prov_arg)
        .arg(&prov_release);
        output(&mut cmd)
    });
    wait_for("provider command to start", || provider_file.exists());

    // Deliver the FIRST SIGTERM while BOTH commands are actively Running.
    terminate_self(1);
    std::thread::sleep(Duration::from_secs(20));
    panic!("still running after deferred default action should have ended stack");
}

/// S3 regression: during provider overlap with a wrapper that ignores SIGTERM, a second
/// SIGTERM must release the wrapper well before `CANCEL_GRACE`, sweep its secondary-group
/// worker, and terminate Stack by SIGTERM.
#[test]
fn a_second_signal_during_provider_overlap_releases_ignoring_wrapper_before_grace() {
    let dir = tempfile::tempdir().unwrap();
    let release = dir.path().join("release");
    let marker = dir.path().join("marker");
    let _release_guard = ReleaseOnDrop(release.clone());
    let start = Instant::now();
    let run = run_alone("provider_overlap_ignoring_wrapper_second_signal", dir.path());
    let elapsed = start.elapsed();
    let shown = format!("stdout:\n{}\nstderr:\n{}", run.stdout, run.stderr);
    let moved_line = std::fs::read_to_string(dir.path().join("moved")).unwrap_or_default();
    let moved_pid = moved_line.split_whitespace().next().and_then(|s| s.parse::<u32>().ok());
    let provider_pid = pid_in(&dir.path().join("provider"));
    let moved_gone = moved_pid.is_some_and(ends_soon);
    let provider_gone = provider_pid.is_some_and(|p| ends_soon(p as u32));
    let _ = std::fs::write(&release, "go\n");
    if !moved_gone {
        std::thread::sleep(Duration::from_millis(150));
    }
    let marker_written = marker.exists();
    assert_eq!((run.exit_code, run.signal), (None, Some(libc::SIGTERM)), "{shown}");
    assert!(
        dir.path().join("survived_first_signal").exists(),
        "child must prove the ignoring wrapper remained alive and Running after first SIGTERM before sending the second\n{shown}"
    );
    assert!(elapsed < Duration::from_secs(20), "second signal did not release before 60s grace ({elapsed:?})\n{shown}");
    assert!(provider_gone, "provider command {provider_pid:?} survived\n{shown}");
    assert!(moved_gone, "secondary-group worker {moved_pid:?} survived second signal during provider overlap\n{shown}");
    assert!(!marker_written, "secondary-group worker wrote marker after Stack exited\n{shown}");
}

#[test]
#[ignore = "run by a_second_signal_during_provider_overlap_releases_ignoring_wrapper_before_grace"]
fn provider_overlap_ignoring_wrapper_second_signal() {
    use std::sync::atomic::Ordering::SeqCst;
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    forwarder().unwrap();
    // Set grace far longer than the outer assertion so ONLY the second signal can end it.
    *CANCEL_GRACE_OVERRIDE.lock().unwrap() = Some(Duration::from_secs(60));
    *SHUTDOWN_LIMIT_OVERRIDE.lock().unwrap() = Some(Duration::from_secs(65));
    let moved_file = dir.join("moved");
    let release_file = dir.join("release");
    let marker_file = dir.join("marker");
    let provider_file = dir.join("provider");
    let survived_file = dir.join("survived_first_signal");
    let script = r#"
            trap '' TERM
            exec perl -e '
                $SIG{TERM} = "IGNORE";
                my $pid = fork();
                die unless defined $pid;
                if ($pid == 0) {
                    setpgrp(0, 0);
                    $SIG{TERM} = "IGNORE";
                    open my $f, ">", "$ARGV[0].tmp" or die;
                    print $f "$$ ", getpgrp(0), " $ARGV[3]\n";
                    close $f;
                    rename "$ARGV[0].tmp", $ARGV[0];
                    my $deadline = time() + 60;
                    while (!-e $ARGV[1] && time() < $deadline) { select(undef, undef, undef, 0.02); }
                    if (-e $ARGV[1]) {
                        open my $m, ">", $ARGV[2] or die;
                        print $m "wrote\n";
                        close $m;
                    }
                    exit 0;
                }
                my $deadline = time() + 60;
                while (!-e $ARGV[1] && time() < $deadline) { select(undef, undef, undef, 0.02); }
            ' "$1" "$2" "$3" "$$" >/dev/null 2>&1
        "#;
    let moved_arg = moved_file.clone();
    let release_arg = release_file.clone();
    let marker_arg = marker_file.clone();
    let _user_cmd = std::thread::spawn(move || {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script, "sh"]).arg(&moved_arg).arg(&release_arg).arg(&marker_arg);
        capture_redacted(&mut cmd, Duration::from_secs(60), 1024, None)
    });
    wait_for("secondary-group worker to report PID/PGID/SID", || moved_file.exists());
    let (moved_pid, moved_pgid, leader_sid) = parse_pid_pgid_sid(&moved_file);
    assert_eq!(moved_pgid, moved_pid);
    assert_ne!(moved_pgid, leader_sid);

    let prov_arg = provider_file.clone();
    let prov_release = release_file.clone();
    let _provider = std::thread::spawn(move || {
        let _deadline = deadline_scope(Some(Instant::now() + Duration::from_secs(60)));
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            r#"echo $$ > "$1.tmp" && mv "$1.tmp" "$1"; i=0; while [ ! -e "$2" ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done"#,
            "sh",
        ])
        .arg(&prov_arg)
        .arg(&prov_release);
        output(&mut cmd)
    });
    wait_for("provider command to start", || provider_file.exists());
    let provider_pid = pid_in(&provider_file).unwrap();

    // First SIGTERM starts deferred shutdown and kills the provider, while the ignoring
    // wrapper stays alive and in Phase::Running waiting on the 60s grace.
    terminate_self(1);
    wait_for("first SIGTERM handled and provider dead", || {
        HANDLED.load(SeqCst) >= 1 && !alive(provider_pid) && deferred_signal() == Some(libc::SIGTERM)
    });
    assert!(alive(leader_sid as i32), "ignoring session leader {leader_sid} must still be alive after first SIGTERM");
    assert!(alive(moved_pid as i32), "secondary-group worker {moved_pid} must still be alive after first SIGTERM");
    assert!(
        registry()
            .commands
            .iter()
            .any(|c| c.passing && c.group == leader_sid as i32 && c.phase == Phase::Running && c.forwarded == 1),
        "ignoring wrapper must still be in Phase::Running with forwarded == 1 before second SIGTERM"
    );
    std::fs::write(&survived_file, "ok\n").unwrap();
    // Second SIGTERM during deferred shutdown must immediately expire grace and sweep.
    terminate_self(2);
    std::thread::sleep(Duration::from_secs(20));
    panic!("still running after second SIGTERM should have swept and ended stack");
}

/// S3 regression: during provider overlap with a wrapper that ignores SIGTERM, expiry of
/// `CANCEL_GRACE` alone (without a second signal) must still sweep the secondary-group worker
/// and terminate Stack by SIGTERM.
#[test]
fn grace_expiry_during_provider_overlap_sweeps_ignoring_wrapper_and_secondary_worker() {
    let dir = tempfile::tempdir().unwrap();
    let release = dir.path().join("release");
    let marker = dir.path().join("marker");
    let _release_guard = ReleaseOnDrop(release.clone());
    let run = run_alone("provider_overlap_ignoring_wrapper_grace_expiry", dir.path());
    let shown = format!("stdout:\n{}\nstderr:\n{}", run.stdout, run.stderr);
    let moved_line = std::fs::read_to_string(dir.path().join("moved")).unwrap_or_default();
    let moved_pid = moved_line.split_whitespace().next().and_then(|s| s.parse::<u32>().ok());
    let provider_pid = pid_in(&dir.path().join("provider"));
    let moved_gone = moved_pid.is_some_and(ends_soon);
    let provider_gone = provider_pid.is_some_and(|p| ends_soon(p as u32));
    let _ = std::fs::write(&release, "go\n");
    if !moved_gone {
        std::thread::sleep(Duration::from_millis(150));
    }
    let marker_written = marker.exists();
    assert_eq!((run.exit_code, run.signal), (None, Some(libc::SIGTERM)), "{shown}");
    assert!(
        dir.path().join("survived_first_signal").exists(),
        "child must prove the ignoring wrapper survived first SIGTERM and stayed Running before advancing grace\n{shown}"
    );
    assert!(provider_gone, "provider command {provider_pid:?} survived\n{shown}");
    assert!(moved_gone, "secondary-group worker {moved_pid:?} survived grace expiry during provider overlap\n{shown}");
    assert!(!marker_written, "secondary-group worker wrote marker after Stack exited\n{shown}");
}

#[test]
#[ignore = "run by grace_expiry_during_provider_overlap_sweeps_ignoring_wrapper_and_secondary_worker"]
fn provider_overlap_ignoring_wrapper_grace_expiry() {
    use std::sync::atomic::Ordering::SeqCst;
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    forwarder().unwrap();
    // Hold grace open until this test has explicitly proven the wrapper survived the first
    // SIGTERM and is still in Phase::Running, then expire the grace clock with no second signal.
    *CANCEL_GRACE_OVERRIDE.lock().unwrap() = Some(Duration::from_secs(60));
    *SHUTDOWN_LIMIT_OVERRIDE.lock().unwrap() = Some(Duration::from_secs(65));
    let moved_file = dir.join("moved");
    let release_file = dir.join("release");
    let marker_file = dir.join("marker");
    let provider_file = dir.join("provider");
    let survived_file = dir.join("survived_first_signal");
    let script = r#"
            trap '' TERM
            exec perl -e '
                $SIG{TERM} = "IGNORE";
                my $pid = fork();
                die unless defined $pid;
                if ($pid == 0) {
                    setpgrp(0, 0);
                    $SIG{TERM} = "IGNORE";
                    open my $f, ">", "$ARGV[0].tmp" or die;
                    print $f "$$ ", getpgrp(0), " $ARGV[3]\n";
                    close $f;
                    rename "$ARGV[0].tmp", $ARGV[0];
                    my $deadline = time() + 60;
                    while (!-e $ARGV[1] && time() < $deadline) { select(undef, undef, undef, 0.02); }
                    if (-e $ARGV[1]) {
                        open my $m, ">", $ARGV[2] or die;
                        print $m "wrote\n";
                        close $m;
                    }
                    exit 0;
                }
                my $deadline = time() + 60;
                while (!-e $ARGV[1] && time() < $deadline) { select(undef, undef, undef, 0.02); }
            ' "$1" "$2" "$3" "$$" >/dev/null 2>&1
        "#;
    let moved_arg = moved_file.clone();
    let release_arg = release_file.clone();
    let marker_arg = marker_file.clone();
    let _user_cmd = std::thread::spawn(move || {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script, "sh"]).arg(&moved_arg).arg(&release_arg).arg(&marker_arg);
        capture_redacted(&mut cmd, Duration::from_secs(60), 1024, None)
    });
    wait_for("secondary-group worker to report PID/PGID/SID", || moved_file.exists());
    let (moved_pid, moved_pgid, leader_sid) = parse_pid_pgid_sid(&moved_file);
    assert_eq!(moved_pgid, moved_pid);
    assert_ne!(moved_pgid, leader_sid);

    let prov_arg = provider_file.clone();
    let prov_release = release_file.clone();
    let _provider = std::thread::spawn(move || {
        let _deadline = deadline_scope(Some(Instant::now() + Duration::from_secs(60)));
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            r#"echo $$ > "$1.tmp" && mv "$1.tmp" "$1"; i=0; while [ ! -e "$2" ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done"#,
            "sh",
        ])
        .arg(&prov_arg)
        .arg(&prov_release);
        output(&mut cmd)
    });
    wait_for("provider command to start", || provider_file.exists());
    let provider_pid = pid_in(&provider_file).unwrap();

    // Deliver ONLY ONE SIGTERM: verify wrapper and worker survive and stay Running, then
    // advance the test grace clock to 0 with no second signal.
    terminate_self(1);
    wait_for("first SIGTERM handled and provider dead", || {
        HANDLED.load(SeqCst) >= 1 && !alive(provider_pid) && deferred_signal() == Some(libc::SIGTERM)
    });
    assert!(alive(leader_sid as i32), "ignoring session leader {leader_sid} must survive first SIGTERM until grace expires");
    assert!(alive(moved_pid as i32), "secondary-group worker {moved_pid} must survive first SIGTERM until grace expires");
    assert!(
        registry()
            .commands
            .iter()
            .any(|c| c.passing && c.group == leader_sid as i32 && c.phase == Phase::Running && c.forwarded == 1),
        "ignoring wrapper must still be in Phase::Running with forwarded == 1 before grace expires"
    );
    assert_eq!(ARRIVALS.load(SeqCst), 1, "only one signal should be sent");
    std::fs::write(&survived_file, "ok\n").unwrap();
    *CANCEL_GRACE_OVERRIDE.lock().unwrap() = Some(Duration::ZERO);
    std::thread::sleep(Duration::from_secs(20));
    panic!("still running after grace expiry should have swept and ended stack");
}

/// Hold a cancellation sweep past the test's shutdown limit, with a provider
/// also running. The parent releases the secondary worker after checking exit.
fn stall_sweep_with_provider(dir: &std::path::Path, enter_secs: u64, watchdog_secs: u64) {
    let moved_file = dir.join("moved");
    let release_file = dir.join("release");
    let provider_file = dir.join("provider");
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    *SWEEP_HOOK.lock().unwrap() = Some(Box::new(move || {
        let _ = entered_tx.send(());
        std::thread::sleep(Duration::from_secs(30));
    }));
    let cancel = Cancel::new();
    let cancel_runner = cancel.clone();
    let moved_arg = moved_file.clone();
    let release_arg = release_file.clone();
    let script = r#"
            perl -e '
                setpgrp(0, 0);
                $SIG{TERM} = "IGNORE";
                open my $f, ">", "$ARGV[0].tmp" or die;
                print $f "$$\n";
                close $f;
                rename "$ARGV[0].tmp", $ARGV[0];
                my $deadline = time() + $ARGV[2];
                while (!-e $ARGV[1] && time() < $deadline) { select(undef, undef, undef, 0.02); }
            ' "$1" "$2" "$3" >/dev/null 2>&1 &
            until [ -s "$1" ]; do sleep 0.02; done
            exec sleep "$3"
        "#;
    let _sweeping = std::thread::spawn(move || {
        let _scope = cancellation_scope(Some(cancel_runner));
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script, "sh"]).arg(moved_arg).arg(release_arg).arg(watchdog_secs.to_string());
        capture_redacted(&mut cmd, Duration::from_secs(30), 1024, None)
    });
    wait_for("moved worker to start", || moved_file.exists());
    cancel.cancel();
    entered_rx.recv_timeout(Duration::from_secs(enter_secs)).expect("user command entered Sweeping");

    let prov_arg = provider_file.clone();
    let prov_release = release_file;
    let _provider = std::thread::spawn(move || {
        let _deadline = deadline_scope(Some(Instant::now() + Duration::from_secs(30)));
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            r#"echo $$ > "$1.tmp" && mv "$1.tmp" "$1"; i=0; while [ ! -e "$2" ] && [ $i -lt "$3" ]; do sleep 0.1; i=$((i+1)); done"#,
            "sh",
        ])
        .arg(prov_arg)
        .arg(prov_release)
        .arg((watchdog_secs * 10).to_string());
        output(&mut cmd)
    });
    wait_for("provider command to start", || provider_file.exists());
}

/// B1 regression: deferred default-action shutdown closes new admissions immediately
/// (independently of `HANDLED`) and, if a live user command does not retire within the
/// shutdown wait limit, explicitly reports unconfirmed cleanup on stderr before terminating
/// Stack with the received signal.
#[test]
fn deferred_shutdown_closes_admissions_and_reports_limit_overrun_on_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let release = ReleaseOnDrop(dir.path().join("release"));
    let run = run_alone("deferred_shutdown_limit_overrun", dir.path());
    let shown = format!("stdout:\n{}\nstderr:\n{}", run.stdout, run.stderr);
    assert_eq!((run.exit_code, run.signal), (None, Some(libc::SIGTERM)), "{shown}");
    assert!(
        dir.path().join("admission_rejected").exists(),
        "new command admission must fail immediately once deferred shutdown begins\n{shown}"
    );
    assert!(
        run.stderr.contains("shutdown limit elapsed") && run.stderr.contains("cleanup could not be confirmed"),
        "stderr must explicitly report unconfirmed cleanup when shutdown limit elapses\n{shown}"
    );
    release.finish_sweep();
}

/// B1 regression: a full, unread stderr pipe must never make deferred shutdown hang past its
/// documented limit or deadlock `REGISTRY`.
#[test]
fn deferred_shutdown_bounds_full_stderr_pipe_without_blocking() {
    use std::os::fd::FromRawFd;
    use std::os::unix::process::ExitStatusExt;

    let dir = tempfile::tempdir().unwrap();
    let release = ReleaseOnDrop(dir.path().join("release"));

    // Create a real blocking pipe and fill its kernel buffer completely before spawning the
    // child so any blocking write to stderr stalls until the parent drains the read end.
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: pipe writes two descriptors into fds.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    // SAFETY: we own both descriptors.
    let _read_end = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let write_end = unsafe { std::fs::File::from_raw_fd(fds[1]) };
    // SAFETY: toggle O_NONBLOCK to fill the pipe buffer, then restore blocking mode.
    unsafe {
        let flags = libc::fcntl(fds[1], libc::F_GETFL);
        assert!(flags >= 0);
        assert_eq!(libc::fcntl(fds[1], libc::F_SETFL, flags | libc::O_NONBLOCK), 0);
        let chunk = [b'x'; 4096];
        loop {
            let n = libc::write(fds[1], chunk.as_ptr().cast(), chunk.len());
            if n <= 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock {
                    break;
                }
                panic!("unexpected pipe fill error: {err}");
            }
        }
        assert_eq!(libc::fcntl(fds[1], libc::F_SETFL, flags), 0);
    }

    let name = format!("{}::deferred_shutdown_stalled_stderr_child", module_path!().split_once("::").unwrap().1);
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([name.as_str(), "--exact", "--ignored", "--test-threads=1", "--nocapture"])
        .env(ALONE, dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(write_end));
    let mut child = command.spawn().unwrap();
    let signal_sent = dir.path().join("signal_sent");
    let startup_deadline = Instant::now() + Duration::from_secs(20);
    let mut shutdown_deadline: Option<Instant> = None;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Ok(status);
        }
        if shutdown_deadline.is_none() && signal_sent.exists() {
            // Start the shutdown bound clock only after the fixture has started and sent SIGTERM.
            shutdown_deadline = Some(Instant::now() + Duration::from_secs(6));
        }
        if let Some(deadline) = shutdown_deadline {
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                break Err("deferred shutdown hung past limit when stderr pipe was full");
            }
        } else if Instant::now() >= startup_deadline {
            let _ = child.kill();
            let _ = child.wait();
            break Err("full-stderr child fixture did not reach SIGTERM within 20s");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let status = status.unwrap_or_else(|msg| panic!("{msg}"));
    assert_eq!(status.signal(), Some(libc::SIGTERM), "child must still terminate by SIGTERM: {status:?}");
    release.finish_sweep();
}

#[test]
#[ignore = "run by deferred_shutdown_bounds_full_stderr_pipe_without_blocking"]
fn deferred_shutdown_stalled_stderr_child() {
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    forwarder().unwrap();
    *SHUTDOWN_LIMIT_OVERRIDE.lock().unwrap() = Some(Duration::from_millis(400));
    let signal_sent = dir.join("signal_sent");
    stall_sweep_with_provider(&dir, 10, 30);

    std::fs::write(&signal_sent, "sent\n").unwrap();
    terminate_self(1);
    std::thread::sleep(Duration::from_secs(10));
    panic!("still running after shutdown limit elapsed with full stderr pipe");
}

/// B1 regression: deferred shutdown must release `REGISTRY` before writing diagnostics and
/// bound a stalled diagnostic sink so Stack still takes the signal's default action.
#[test]
fn deferred_shutdown_releases_registry_and_bounds_stalled_diagnostic_sink() {
    let dir = tempfile::tempdir().unwrap();
    let release = ReleaseOnDrop(dir.path().join("release"));
    let run = run_alone("deferred_shutdown_stalled_sink_child", dir.path());
    let shown = format!("stdout:\n{}\nstderr:\n{}", run.stdout, run.stderr);
    assert_eq!((run.exit_code, run.signal), (None, Some(libc::SIGTERM)), "{shown}");
    assert!(
        dir.path().join("registry_unlocked_during_sink").exists(),
        "REGISTRY must be released before writing shutdown diagnostics\n{shown}"
    );
    release.finish_sweep();
}

/// B1 regression: if spawning the bounded diagnostic writer thread fails, deferred shutdown
/// must skip the emergency stderr write completely (never writing directly to the blocking
/// descriptor) and take the signal's default action immediately.
#[test]
fn deferred_shutdown_skips_stderr_write_when_writer_thread_cannot_spawn() {
    let dir = tempfile::tempdir().unwrap();
    let release = ReleaseOnDrop(dir.path().join("release"));
    let run = run_alone("deferred_shutdown_spawn_fail_child", dir.path());
    let shown = format!("stdout:\n{}\nstderr:\n{}", run.stdout, run.stderr);
    assert_eq!((run.exit_code, run.signal), (None, Some(libc::SIGTERM)), "{shown}");
    assert!(
        !run.stderr.contains("shutdown limit elapsed"),
        "must skip stderr write when writer thread spawn fails instead of writing to blocking fd\n{shown}"
    );
    release.finish_sweep();
}

#[test]
#[ignore = "run by deferred_shutdown_skips_stderr_write_when_writer_thread_cannot_spawn"]
fn deferred_shutdown_spawn_fail_child() {
    use std::sync::atomic::Ordering::SeqCst;
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    forwarder().unwrap();
    FORCE_DIAG_SPAWN_FAIL.store(true, SeqCst);
    *SHUTDOWN_LIMIT_OVERRIDE.lock().unwrap() = Some(Duration::from_millis(300));
    stall_sweep_with_provider(&dir, 10, 30);

    terminate_self(1);
    std::thread::sleep(Duration::from_secs(10));
    panic!("still running after shutdown limit elapsed with failed writer thread spawn");
}

/// B3 regression (all Unix): when raising the default signal returns without ending the
/// process (as on Linux PID 1 where `SIG_DFL` is ignored), deferred finalization must exit
/// with `128 + signal` and emit the warning exactly once instead of spinning.
#[test]
fn deferred_shutdown_exits_128_plus_signal_once_when_default_raise_returns() {
    use std::os::unix::process::ExitStatusExt;
    let dir = tempfile::tempdir().unwrap();
    let release = ReleaseOnDrop(dir.path().join("release"));
    let name = format!("{}::deferred_shutdown_non_terminating_raise_child", module_path!().split_once("::").unwrap().1);
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([name.as_str(), "--exact", "--ignored", "--test-threads=1", "--nocapture"])
        .env(ALONE, dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut stderr = String::new();
    if let Some(mut err) = child.stderr.take() {
        let _ = std::io::Read::read_to_string(&mut err, &mut stderr);
    }
    let status = status.unwrap_or_else(|| panic!("deferred shutdown spun when raise returned\nstderr:\n{stderr}"));
    assert_eq!(
        (status.code(), status.signal()),
        (Some(128 + libc::SIGTERM), None),
        "must exit 128 + SIGTERM when default raise returns\nstderr:\n{stderr}"
    );
    assert_eq!(
        stderr.matches("shutdown limit elapsed").count(),
        1,
        "must print the overrun warning exactly once\nstderr:\n{stderr}"
    );
    release.finish_sweep();
}

#[test]
#[ignore = "run by deferred_shutdown_exits_128_plus_signal_once_when_default_raise_returns"]
fn deferred_shutdown_non_terminating_raise_child() {
    use std::sync::atomic::Ordering::SeqCst;
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    forwarder().unwrap();
    SIMULATE_NON_TERMINATING_RAISE.store(true, SeqCst);
    *SHUTDOWN_LIMIT_OVERRIDE.lock().unwrap() = Some(Duration::from_millis(300));
    stall_sweep_with_provider(&dir, 10, 30);

    terminate_self(1);
    std::thread::sleep(Duration::from_secs(10));
    panic!("still running after non-terminating raise should have exited 143");
}

/// B3 regression (real Linux PID 1 in a PID namespace): runs the deferred-shutdown limit
/// scenario as genuine PID 1 (`getpid() == 1`, where Linux `SIGNAL_UNKILLABLE` makes
/// `SIG_DFL` ignore `SIGTERM`) and proves Stack exits with `128 + SIGTERM` (143) and prints
/// the warning exactly once. Clearly skipped with a printed reason on non-Linux or when the
/// environment does not permit creating a PID namespace.
#[test]
fn linux_pid1_deferred_shutdown_exits_128_plus_signal_with_single_warning() {
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("SKIPPING linux_pid1_deferred_shutdown_exits_128_plus_signal_with_single_warning: Linux-only PID namespace test");
    }
    #[cfg(target_os = "linux")]
    for cold in [false, true] {
        use std::os::unix::process::ExitStatusExt;
        let dir = tempfile::tempdir().unwrap();
        if cold {
            std::fs::write(dir.path().join("cold_mcp"), b"").unwrap();
        }
        let release = dir.path().join("release");
        let _release_guard = ReleaseOnDrop(release);
        // Output goes to scratch files, not pipes: the launcher's descendants inherit it, and
        // a stalled one must not hold a read open past the wait below. The inner launcher's
        // own watchdog reaps its child.
        let logs = tempfile::tempdir().unwrap();
        let (out_log, err_log) = (logs.path().join("stdout"), logs.path().join("stderr"));
        let name = format!("{}::linux_pid1_launcher", module_path!().split_once("::").unwrap().1);
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([name.as_str(), "--exact", "--ignored", "--test-threads=1", "--nocapture"])
            .env(ALONE, dir.path())
            .stdin(Stdio::null())
            .stdout(std::fs::File::create(&out_log).unwrap())
            .stderr(std::fs::File::create(&err_log).unwrap())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(35);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let stderr = std::fs::read_to_string(&err_log).unwrap_or_default();
        let status = status.unwrap_or_else(|| panic!("Linux PID 1 deferred shutdown hung or spun\nstderr:\n{stderr}"));
        if status.code() == Some(77) {
            let required = std::env::var_os("STACK_REQUIRE_LINUX_NAMESPACES").is_some();
            assert!(
                !required,
                "STACK_REQUIRE_LINUX_NAMESPACES is set, but PID namespace creation failed: {}",
                stderr.trim()
            );
            eprintln!("SKIPPING linux_pid1_deferred_shutdown_exits_128_plus_signal_with_single_warning: {}", stderr.trim());
            return;
        }
        assert_eq!(
            (status.code(), status.signal()),
            (Some(128 + libc::SIGTERM), None),
            "PID 1 deferred shutdown must exit 128 + SIGTERM\nstderr:\n{stderr}"
        );
        assert!(
            dir.path().join("ran_as_pid1").exists(),
            "child did not verify getpid() == 1\nstderr:\n{stderr}"
        );
        if cold {
            assert!(dir.path().join("ping").exists(), "PID 1 did not answer the initial MCP ping");
            assert!(!stderr.contains("shutdown limit elapsed"), "{stderr}");
            continue;
        }
        assert_eq!(
            stderr.matches("shutdown limit elapsed").count(),
            1,
            "PID 1 deferred shutdown must print the warning exactly once\nstderr:\n{stderr}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "run by linux_pid1_deferred_shutdown_exits_128_plus_signal_with_single_warning"]
fn linux_pid1_launcher() {
    use std::os::unix::process::ExitStatusExt;
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    if std::env::var_os("STACK_PID1_IN_USERNS").is_some() {
        let _ = std::fs::write(dir.join("in_userns"), "1\n");
    }
    // Try `CLONE_NEWPID` directly (works as root or once inside our own user namespace). If
    // unprivileged, `libtest` is already multi-threaded so `unshare(CLONE_NEWUSER)` would
    // return `EINVAL`; re-exec this launcher once inside a single-threaded `unshare -r` user
    // namespace so `CLONE_NEWPID` succeeds and we still inspect the PID 1 child's raw wait
    // status directly.
    // SAFETY: `unshare(CLONE_NEWPID)` is safe in an isolated launcher process.
    let unshared = unsafe { libc::unshare(libc::CLONE_NEWPID) } == 0;
    if !unshared {
        let e1 = io::Error::last_os_error();
        if std::env::var_os("STACK_PID1_IN_USERNS").is_none() {
            let name = format!("{}::linux_pid1_launcher", module_path!().split_once("::").unwrap().1);
            match Command::new("unshare")
                .arg("-r")
                .arg(std::env::current_exe().unwrap())
                .args([name.as_str(), "--exact", "--ignored", "--test-threads=1", "--nocapture"])
                .env(ALONE, &dir)
                .env("STACK_PID1_IN_USERNS", "1")
                .stdin(Stdio::null())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .status()
            {
                Ok(s) if dir.join("in_userns").exists() => match (s.code(), s.signal()) {
                    (Some(code), None) => std::process::exit(code),
                    (code, sig) => {
                        eprintln!("inner PID 1 launcher ended unexpectedly (code={code:?}, signal={sig:?})");
                        std::process::exit(98);
                    }
                },
                Ok(s) => {
                    eprintln!("unshare(CLONE_NEWPID) failed ({e1}); `unshare -r` failed before entering user namespace ({s})");
                    std::process::exit(77);
                }
                Err(e2) => {
                    eprintln!("unshare(CLONE_NEWPID) failed ({e1}); spawning `unshare -r` failed ({e2})");
                    std::process::exit(77);
                }
            }
        }
        eprintln!("unshare(CLONE_NEWPID) failed inside user namespace ({e1})");
        std::process::exit(77);
    }
    // First child spawned after `unshare(CLONE_NEWPID)` becomes genuine PID 1 in the new namespace.
    let name = format!("{}::linux_pid1_deferred_shutdown_child", module_path!().split_once("::").unwrap().1);
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([name.as_str(), "--exact", "--ignored", "--test-threads=1", "--nocapture"])
        .env(ALONE, &dir)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    match status {
        Some(s) => match (s.code(), s.signal()) {
            (Some(code), None) => std::process::exit(code),
            (code, sig) => {
                eprintln!("PID 1 child ended with unexpected wait status (code={code:?}, signal={sig:?}) instead of numeric exit");
                std::process::exit(98);
            }
        },
        None => {
            eprintln!("PID 1 child timed out (spun or hung)");
            std::process::exit(99);
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "run by linux_pid1_launcher"]
fn linux_pid1_deferred_shutdown_child() {
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    // SAFETY: getpid only reads.
    let pid = unsafe { libc::getpid() };
    assert_eq!(pid, 1, "expected to run as real PID 1 in PID namespace, got {pid}");
    std::fs::write(dir.join("ran_as_pid1"), "1\n").unwrap();
    if dir.join("cold_mcp").exists() {
        return mcp::idle_server(&dir, false);
    }
    forwarder().unwrap();
    *SHUTDOWN_LIMIT_OVERRIDE.lock().unwrap() = Some(Duration::from_millis(300));
    let moved_file = dir.join("moved");
    let release_file = dir.join("release");
    let provider_file = dir.join("provider");
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    *SWEEP_HOOK.lock().unwrap() = Some(Box::new(move || {
        let _ = entered_tx.send(());
        std::thread::sleep(Duration::from_secs(30));
    }));
    let cancel = Cancel::new();
    let cancel_runner = cancel.clone();
    let moved_arg = moved_file.clone();
    let release_arg = release_file.clone();
    let script = r#"
            sh -c 'echo $$ >"$1.tmp" && mv "$1.tmp" "$1"; i=0; while [ ! -e "$2" ] && [ $i -lt 300 ]; do sleep 0.05; i=$((i+1)); done' sh "$1" "$2" >/dev/null 2>&1 &
            until [ -s "$1" ]; do sleep 0.02; done
            exec sleep 30
        "#;
    let _sweeping = std::thread::spawn(move || {
        let _scope = cancellation_scope(Some(cancel_runner));
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script, "sh"]).arg(&moved_arg).arg(&release_arg);
        capture_redacted(&mut cmd, Duration::from_secs(30), 1024, None)
    });
    wait_for("moved worker to start", || moved_file.exists());
    cancel.cancel();
    entered_rx.recv_timeout(Duration::from_secs(10)).expect("user command entered Sweeping");

    let prov_arg = provider_file.clone();
    let prov_release = release_file.clone();
    let _provider = std::thread::spawn(move || {
        let _deadline = deadline_scope(Some(Instant::now() + Duration::from_secs(30)));
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            r#"echo $$ > "$1.tmp" && mv "$1.tmp" "$1"; i=0; while [ ! -e "$2" ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done"#,
            "sh",
        ])
        .arg(&prov_arg)
        .arg(&prov_release);
        output(&mut cmd)
    });
    wait_for("provider command to start", || provider_file.exists());

    terminate_self(1);
    std::thread::sleep(Duration::from_secs(10));
    panic!("PID 1 child still running after shutdown limit elapsed");
}

#[test]
#[ignore = "run by deferred_shutdown_releases_registry_and_bounds_stalled_diagnostic_sink"]
fn deferred_shutdown_stalled_sink_child() {
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    forwarder().unwrap();
    *SHUTDOWN_LIMIT_OVERRIDE.lock().unwrap() = Some(Duration::from_millis(400));
    let unlocked_proof = dir.join("registry_unlocked_during_sink");
    let unlocked_in_sink = unlocked_proof.clone();
    let (_stall_tx, stall_rx) = std::sync::mpsc::channel::<()>();
    let stall_rx = std::sync::Mutex::new(stall_rx);
    *SHUTDOWN_DIAGNOSTIC_SINK.lock().unwrap() = Some(std::sync::Arc::new(move |bytes: &[u8]| {
        assert!(
            std::str::from_utf8(bytes).unwrap_or("").contains("shutdown limit elapsed"),
            "expected overrun diagnostic payload"
        );
        // Prove `REGISTRY` is NOT held while diagnostics are being written: if `forwarder`
        // held `REGISTRY` across `write_bounded_stderr`, `try_lock()` would fail.
        let reg = REGISTRY
            .try_lock()
            .expect("REGISTRY must not be held while writing shutdown diagnostics");
        assert_eq!(deferred_signal(), Some(libc::SIGTERM));
        drop(reg);
        std::fs::write(&unlocked_in_sink, "ok\n").unwrap();
        // Now stall far longer than `shutdown_wait_limit()` to prove the shutdown waiter
        // bounds the sink and still terminates Stack by SIGTERM.
        let _ = stall_rx.lock().unwrap().recv_timeout(Duration::from_secs(30));
    }));
    stall_sweep_with_provider(&dir, 10, 30);

    terminate_self(1);
    std::thread::sleep(Duration::from_secs(10));
    panic!("still running after stalled diagnostic sink budget elapsed");
}

/// B2 regression 1: if SIGTERM arrives during provider overlap and signal dispatch is delayed
/// until an unconfirmed user command has already transitioned to `Phase::Reaped { until }`,
/// deferred shutdown must still deliver that command's unconfirmed cleanup diagnostic (with
/// command identity even when `pids` is empty) on stderr before terminating by SIGTERM.
#[test]
fn deferred_shutdown_preserves_unconfirmed_report_when_dispatch_delayed_past_reap() {
    let dir = tempfile::tempdir().unwrap();
    let release = dir.path().join("release");
    let _release_guard = ReleaseOnDrop(release);
    let run = run_alone("deferred_shutdown_delayed_dispatch_past_reap", dir.path());
    let shown = format!("stdout:\n{}\nstderr:\n{}", run.stdout, run.stderr);
    let user_pid = pid_in(&dir.path().join("user_pid")).expect("user pid recorded");
    assert_eq!((run.exit_code, run.signal), (None, Some(libc::SIGTERM)), "{shown}");
    assert!(
        run.stderr.contains("cleanup could not be confirmed") && run.stderr.contains("no longer waitable"),
        "stderr must preserve the unconfirmed cleanup report when dispatch is delayed past Reaped\n{shown}"
    );
    assert!(
        run.stderr.contains("sh") && run.stderr.contains(&user_pid.to_string()),
        "stderr diagnostic must identify the user command (sh / pid {user_pid}) even when pids is empty\n{shown}"
    );
}

#[test]
#[ignore = "run by deferred_shutdown_preserves_unconfirmed_report_when_dispatch_delayed_past_reap"]
fn deferred_shutdown_delayed_dispatch_past_reap() {
    use std::sync::atomic::Ordering::SeqCst;
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    forwarder().unwrap();
    let user_pid_file = dir.join("user_pid");
    let provider_file = dir.join("provider");
    let release_file = dir.join("release");
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_sweep_tx, release_sweep_rx) = std::sync::mpsc::channel();
    *SWEEP_HOOK.lock().unwrap() = Some(Box::new(move || {
        entered_tx.send(()).expect("entered_rx dropped");
        release_sweep_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("SWEEP_HOOK watchdog expired");
    }));

    let cancel = Cancel::new();
    let cancel_runner = cancel.clone();
    let user_pid_arg = user_pid_file.clone();
    let _user_cmd = std::thread::spawn(move || {
        let _scope = cancellation_scope(Some(cancel_runner));
        let _hook = on_next_spawn(Box::new(move |pid| {
            let tmp = user_pid_arg.with_extension("tmp");
            std::fs::write(&tmp, format!("{pid}\n")).unwrap();
            std::fs::rename(&tmp, &user_pid_arg).unwrap();
        }));
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exec sleep 30"]);
        capture_redacted(&mut cmd, Duration::from_secs(30), 1024, None)
    });
    wait_for("user command pid to be recorded", || user_pid_file.exists());
    let user_pid = pid_in(&user_pid_file).unwrap();

    let prov_arg = provider_file.clone();
    let prov_release = release_file.clone();
    let _provider = std::thread::spawn(move || {
        let _deadline = deadline_scope(Some(Instant::now() + Duration::from_secs(30)));
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            r#"echo $$ > "$1.tmp" && mv "$1.tmp" "$1"; i=0; while [ ! -e "$2" ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done"#,
            "sh",
        ])
        .arg(&prov_arg)
        .arg(&prov_release);
        output(&mut cmd)
    });
    wait_for("provider command to start", || provider_file.exists());

    // Drive the user command into Phase::Sweeping and hold it at SWEEP_HOOK.
    cancel.cancel();
    entered_rx.recv_timeout(Duration::from_secs(10)).expect("user command reached Sweeping");

    // Hold signal dispatch, deliver SIGTERM (arrival 1), induce unconfirmed cleanup (ECHILD
    // waitability loss with empty pids), and let the user command finish retiring to
    // `Phase::Reaped { until: 1 }` BEFORE releasing `READER_GATE`.
    let gate = READER_GATE.lock().unwrap();
    let waits = SETTLE_WAITS.load(SeqCst);
    terminate_self(1);
    let mut raw_status: libc::c_int = 0;
    // SAFETY: reaping our own already-killed test child out-of-band to force Unverifiable.
    let reaped = unsafe { libc::waitpid(user_pid, &mut raw_status, 0) };
    assert_eq!(reaped, user_pid, "expected out-of-band reap of killed leader {user_pid}");
    release_sweep_tx.send(()).expect("SWEEP_HOOK exited early");
    wait_for("user command to reach Phase::Reaped and enter settle(1)", || {
        SETTLE_WAITS.load(SeqCst) > waits
            && registry()
                .commands
                .iter()
                .any(|c| c.passing && c.group == user_pid && matches!(c.phase, Phase::Reaped { until: 1 }))
    });
    // Now dispatch SIGTERM after the unconfirmed user command is already `Phase::Reaped`.
    assert!(!cancel.shutdown_owned_report(), "ownership must not transfer before dispatcher drains the report");
    drop(gate);
    wait_for("dispatcher to transfer saved unconfirmed report ownership", || {
        cancel.shutdown_owned_report()
    });
    std::thread::sleep(Duration::from_secs(10));
    panic!("still running after deferred shutdown should have reported and terminated");
}

/// B2 regression 2: when worker commands (user + provider, as in MCP) finish ahead of the
/// deferred-shutdown diagnostic flush, routing process return through
/// `wait_for_deferred_shutdown()` must keep Stack from exiting normally with code 143 so the
/// diagnostic flushes and Stack terminates by SIGTERM.
#[test]
fn deferred_shutdown_prevents_normal_exit_before_diagnostics_and_signal_termination() {
    let dir = tempfile::tempdir().unwrap();
    let release = dir.path().join("release");
    let _release_guard = ReleaseOnDrop(release);
    let run = run_alone("deferred_shutdown_workers_finish_ahead_of_reporter", dir.path());
    let shown = format!("stdout:\n{}\nstderr:\n{}", run.stdout, run.stderr);
    assert_eq!((run.exit_code, run.signal), (None, Some(libc::SIGTERM)), "{shown}");
    assert!(
        dir.path().join("entered_exit_wait").exists(),
        "main thread must have entered wait_for_deferred_shutdown before releasing diagnostic sink\n{shown}"
    );
    assert!(
        dir.path().join("diagnostic_flushed").exists(),
        "deferred shutdown diagnostic must flush before termination\n{shown}"
    );
    assert!(
        !dir.path().join("exited_early_143").exists(),
        "main return path must not exit 143 ahead of deferred shutdown\n{shown}"
    );
}

#[test]
#[ignore = "run by deferred_shutdown_prevents_normal_exit_before_diagnostics_and_signal_termination"]
fn deferred_shutdown_workers_finish_ahead_of_reporter() {
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    forwarder().unwrap();
    let user_pid_file = dir.join("user_pid");
    let provider_file = dir.join("provider");
    let release_file = dir.join("release");
    let entered_wait_file = dir.join("entered_exit_wait");
    let flushed_file = dir.join("diagnostic_flushed");
    let early_exit_file = dir.join("exited_early_143");

    // Hold both the diagnostic sink and the dispatcher until the main thread
    // has joined BOTH workers and acknowledged entering `wait_for_deferred_shutdown()`.
    let (sink_release_tx, sink_release_rx) = std::sync::mpsc::channel();
    let (budget_start_tx, budget_start_rx) = std::sync::mpsc::channel();
    let sink_release_rx = std::sync::Mutex::new(sink_release_rx);
    let flushed_in_sink = flushed_file.clone();
    *SHUTDOWN_DIAGNOSTIC_SINK.lock().unwrap() = Some(std::sync::Arc::new(move |bytes: &[u8]| {
        let text = std::str::from_utf8(bytes).unwrap_or("");
        assert!(text.contains("cleanup could not be confirmed"), "unexpected diagnostic: {text:?}");
        sink_release_rx
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(30))
            .expect("SHUTDOWN_DIAGNOSTIC_SINK watchdog expired before exit wait acknowledged");
        std::fs::write(&flushed_in_sink, text).unwrap();
    }));
    *SHUTDOWN_DIAG_BUDGET_GATE.lock().unwrap() = Some(Box::new(move || {
        budget_start_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("SHUTDOWN_DIAG_BUDGET_GATE watchdog expired before exit wait acknowledged");
    }));
    let entered_wait_in_hook = entered_wait_file.clone();
    *SHUTDOWN_EXIT_WAIT_HOOK.lock().unwrap() = Some(Box::new(move || {
        std::fs::write(&entered_wait_in_hook, "waiting\n").unwrap();
        budget_start_tx
            .send(())
            .expect("SHUTDOWN_DIAG_BUDGET_GATE dropped before exit wait");
        sink_release_tx
            .send(())
            .expect("SHUTDOWN_DIAGNOSTIC_SINK dropped before exit wait");
    }));

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_sweep_tx, release_sweep_rx) = std::sync::mpsc::channel();
    *SWEEP_HOOK.lock().unwrap() = Some(Box::new(move || {
        entered_tx.send(()).expect("entered_rx dropped");
        release_sweep_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("SWEEP_HOOK watchdog expired");
    }));

    let cancel = Cancel::new();
    let cancel_runner = cancel.clone();
    let user_pid_arg = user_pid_file.clone();
    let user_cmd = std::thread::spawn(move || {
        let _scope = cancellation_scope(Some(cancel_runner));
        let _hook = on_next_spawn(Box::new(move |pid| {
            let tmp = user_pid_arg.with_extension("tmp");
            std::fs::write(&tmp, format!("{pid}\n")).unwrap();
            std::fs::rename(&tmp, &user_pid_arg).unwrap();
        }));
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exec sleep 30"]);
        capture_redacted(&mut cmd, Duration::from_secs(30), 1024, None)
    });
    wait_for("user command pid to be recorded", || user_pid_file.exists());
    let user_pid = pid_in(&user_pid_file).unwrap();

    let prov_arg = provider_file.clone();
    let prov_release = release_file.clone();
    let provider = std::thread::spawn(move || {
        let _deadline = deadline_scope(Some(Instant::now() + Duration::from_secs(30)));
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            r#"echo $$ > "$1.tmp" && mv "$1.tmp" "$1"; i=0; while [ ! -e "$2" ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done"#,
            "sh",
        ])
        .arg(&prov_arg)
        .arg(&prov_release);
        output(&mut cmd)
    });
    wait_for("provider command to start", || provider_file.exists());

    cancel.cancel();
    entered_rx.recv_timeout(Duration::from_secs(10)).expect("user command reached Sweeping");
    terminate_self(1);
    wait_for("dispatcher to claim deferred shutdown", || deferred_signal() == Some(libc::SIGTERM));

    // Force unconfirmed cleanup on the retiring user command, then let both workers finish
    // completely while the shutdown reporter is still held in the diagnostic sink.
    let mut raw_status: libc::c_int = 0;
    // SAFETY: reaping our own already-killed test child out-of-band.
    assert_eq!(unsafe { libc::waitpid(user_pid, &mut raw_status, 0) }, user_pid);
    release_sweep_tx.send(()).expect("SWEEP_HOOK exited early");
    let _ = user_cmd.join().unwrap();
    let _ = provider.join().unwrap();
    assert_eq!(passed_on(), Some(libc::SIGTERM));
    assert!(
        cancel.shutdown_owned_report(),
        "retiring under active deferred shutdown must mark the call's report as dispatcher-owned"
    );

    // Entering `wait_for_deferred_shutdown()` fires `SHUTDOWN_EXIT_WAIT_HOOK`, starting the
    // diagnostic writer budget and releasing the sink only after main is in the exit wait.
    wait_for_deferred_shutdown();
    std::fs::write(&early_exit_file, "143\n").unwrap();
    std::process::exit(143);
}

/// B1 regression: `wait_for_deferred_shutdown` must release `REGISTRY` before parking so the
/// signal dispatcher can still acquire `REGISTRY`, deliver saved unconfirmed warnings, and
/// terminate Stack within its shutdown bound even when main enters the exit wait before the
/// dispatcher takes its next registry snapshot.
#[test]
fn deferred_shutdown_exit_waiter_releases_registry_before_parking() {
    let dir = tempfile::tempdir().unwrap();
    let release = dir.path().join("release");
    let _release_guard = ReleaseOnDrop(release);
    let run = run_alone("deferred_shutdown_exit_waiter_releases_registry_child", dir.path());
    let shown = format!("stdout:\n{}\nstderr:\n{}", run.stdout, run.stderr);
    assert_eq!((run.exit_code, run.signal), (None, Some(libc::SIGTERM)), "{shown}");
    assert!(
        dir.path().join("entered_exit_wait").exists(),
        "main thread must have entered wait_for_deferred_shutdown before releasing dispatcher\n{shown}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("registry_state")).unwrap_or_default().trim(),
        "unlocked",
        "wait_for_deferred_shutdown must not hold REGISTRY while parked\n{shown}"
    );
    assert!(
        run.stderr.contains("cleanup could not be confirmed") && run.stderr.contains("no longer waitable"),
        "dispatcher must acquire REGISTRY and deliver the saved unconfirmed warning\n{shown}"
    );
}

#[test]
#[ignore = "run by deferred_shutdown_exit_waiter_releases_registry_before_parking"]
fn deferred_shutdown_exit_waiter_releases_registry_child() {
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    forwarder().unwrap();
    *SHUTDOWN_LIMIT_OVERRIDE.lock().unwrap() = Some(Duration::from_millis(600));
    let user_pid_file = dir.join("user_pid");
    let provider_file = dir.join("provider");
    let release_file = dir.join("release");
    let entered_wait_file = dir.join("entered_exit_wait");
    let registry_state_file = dir.join("registry_state");

    // Pause the dispatcher right after it claims termination and drops `REGISTRY`
    // (before it enters the shutdown loop's registry snapshot), and release it only after main
    // has entered `wait_for_deferred_shutdown()`'s park.
    let (release_disp_tx, release_disp_rx) = std::sync::mpsc::channel();
    *SHUTDOWN_WAIT_HOOK.lock().unwrap() = Some(Box::new(move || {
        release_disp_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("SHUTDOWN_WAIT_HOOK watchdog expired before exit wait entered");
    }));
    let entered_in_hook = entered_wait_file.clone();
    let state_in_hook = registry_state_file.clone();
    *SHUTDOWN_EXIT_WAIT_HOOK.lock().unwrap() = Some(Box::new(move || {
        let state = match REGISTRY.try_lock() {
            Ok(guard) => {
                drop(guard);
                "unlocked\n"
            }
            Err(_) => "locked\n",
        };
        std::fs::write(&state_in_hook, state).unwrap();
        std::fs::write(&entered_in_hook, "waiting\n").unwrap();
        release_disp_tx
            .send(())
            .expect("SHUTDOWN_WAIT_HOOK dropped before exit wait");
    }));

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_sweep_tx, release_sweep_rx) = std::sync::mpsc::channel();
    *SWEEP_HOOK.lock().unwrap() = Some(Box::new(move || {
        entered_tx.send(()).expect("entered_rx dropped");
        release_sweep_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("SWEEP_HOOK watchdog expired");
    }));

    let cancel = Cancel::new();
    let cancel_runner = cancel.clone();
    let user_pid_arg = user_pid_file.clone();
    let user_cmd = std::thread::spawn(move || {
        let _scope = cancellation_scope(Some(cancel_runner));
        let _hook = on_next_spawn(Box::new(move |pid| {
            let tmp = user_pid_arg.with_extension("tmp");
            std::fs::write(&tmp, format!("{pid}\n")).unwrap();
            std::fs::rename(&tmp, &user_pid_arg).unwrap();
        }));
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exec sleep 30"]);
        capture_redacted(&mut cmd, Duration::from_secs(30), 1024, None)
    });
    wait_for("user command pid to be recorded", || user_pid_file.exists());
    let user_pid = pid_in(&user_pid_file).unwrap();

    let prov_arg = provider_file.clone();
    let prov_release = release_file.clone();
    let provider = std::thread::spawn(move || {
        let _deadline = deadline_scope(Some(Instant::now() + Duration::from_secs(30)));
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            r#"echo $$ > "$1.tmp" && mv "$1.tmp" "$1"; i=0; while [ ! -e "$2" ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done"#,
            "sh",
        ])
        .arg(&prov_arg)
        .arg(&prov_release);
        output(&mut cmd)
    });
    wait_for("provider command to start", || provider_file.exists());

    cancel.cancel();
    entered_rx.recv_timeout(Duration::from_secs(10)).expect("user command reached Sweeping");
    terminate_self(1);
    wait_for("dispatcher to claim deferred shutdown", || deferred_signal() == Some(libc::SIGTERM));

    // Force unconfirmed cleanup on the retiring user command, then let both workers finish
    // while the dispatcher is still paused before its shutdown snapshot.
    let mut raw_status: libc::c_int = 0;
    // SAFETY: reaping our own already-killed test child out-of-band.
    assert_eq!(unsafe { libc::waitpid(user_pid, &mut raw_status, 0) }, user_pid);
    release_sweep_tx.send(()).expect("SWEEP_HOOK exited early");
    let _ = user_cmd.join().unwrap();
    let _ = provider.join().unwrap();

    wait_for_deferred_shutdown();
    std::process::exit(143);
}

/// S1 regression: explicit MCP cancellation stderr warnings cap outstanding blocked writers at
/// one, drop and count additional warnings while that writer is occupied, and accept new
/// warnings again once the writer finishes.
#[test]
fn best_effort_stderr_caps_concurrent_writers_and_counts_drops() {
    let dir = tempfile::tempdir().unwrap();
    let run = run_alone("best_effort_stderr_caps_writers_child", dir.path());
    let shown = format!("stdout:\n{}\nstderr:\n{}", run.stdout, run.stderr);
    assert_eq!((run.exit_code, run.signal), (Some(0), None), "{shown}");
}

#[test]
#[ignore = "run by best_effort_stderr_caps_concurrent_writers_and_counts_drops"]
fn best_effort_stderr_caps_writers_child() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    if std::env::var_os(ALONE).is_none() {
        return;
    }
    let calls = std::sync::Arc::new(AtomicUsize::new(0));
    let (first_entered_tx, first_entered_rx) = std::sync::mpsc::channel();
    let (release_first_tx, release_first_rx) = std::sync::mpsc::channel();
    let (after_release_tx, after_release_rx) = std::sync::mpsc::channel();
    let first_entered_tx = std::sync::Mutex::new(Some(first_entered_tx));
    let release_first_rx = std::sync::Mutex::new(release_first_rx);
    let after_release_tx = std::sync::Mutex::new(after_release_tx);
    let calls_in_sink = std::sync::Arc::clone(&calls);

    *SHUTDOWN_DIAGNOSTIC_SINK.lock().unwrap() = Some(std::sync::Arc::new(move |bytes: &[u8]| {
        let n = calls_in_sink.fetch_add(1, SeqCst) + 1;
        if n == 1 {
            if let Some(tx) = first_entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            release_first_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30))
                .expect("first writer release watchdog expired");
        } else {
            let text = String::from_utf8_lossy(bytes).into_owned();
            let _ = after_release_tx.lock().unwrap().send(text);
        }
    }));

    // The first caller returns while its writer remains stalled in the sink.
    let (budget_ready_tx, budget_ready_rx) = std::sync::mpsc::channel();
    let wait_started = std::thread::spawn(move || {
        first_entered_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("first writer entered sink");
        budget_ready_tx.send(()).expect("budget gate dropped");
    });
    *SHUTDOWN_DIAG_BUDGET_GATE.lock().unwrap() = Some(Box::new(move || {
        budget_ready_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("first writer did not enter sink before the dispatcher waited");
    }));
    write_best_effort_stderr(b"first warning\n", Duration::from_millis(500));
    wait_started.join().unwrap();
    assert_eq!(calls.load(SeqCst), 1, "first writer must have started");

    // Additional calls while the slot is occupied must not spawn more writers and must be counted.
    write_best_effort_stderr(b"dropped-1\n", Duration::from_millis(50));
    write_best_effort_stderr(b"dropped-2\n", Duration::from_millis(50));
    assert_eq!(
        calls.load(SeqCst),
        1,
        "capped best-effort writer must drop extra warnings instead of spawning more threads"
    );
    assert_eq!(
        best_effort_stderr_dropped(),
        2,
        "dropped warnings while the writer slot is occupied must be counted"
    );

    // Once the first writer completes and releases the slot, a subsequent warning is written.
    release_first_tx.send(()).expect("first writer exited early");
    wait_for("first writer slot to be released", || BEST_EFFORT_STDERR_IN_FLIGHT.load(SeqCst) == 0);
    write_best_effort_stderr(b"after-release\n", Duration::from_secs(5));
    assert_eq!(
        after_release_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("subsequent warning written after slot release"),
        "after-release\n"
    );
    assert_eq!(calls.load(SeqCst), 2, "writer slot must be reusable after release");
    assert_eq!(best_effort_stderr_dropped(), 2, "no further drops after slot release");
}

#[test]
#[ignore = "run by deferred_shutdown_closes_admissions_and_reports_limit_overrun_on_stderr"]
fn deferred_shutdown_limit_overrun() {
    use std::sync::atomic::Ordering::SeqCst;
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    forwarder().unwrap();
    *SHUTDOWN_LIMIT_OVERRIDE.lock().unwrap() = Some(Duration::from_millis(300));
    let rejected_file = dir.join("admission_rejected");
    // Hold the dispatcher until the admission-rejection check has run. The
    // time spent here is part of the same shutdown allowance.
    let (release_dispatch_tx, release_dispatch_rx) = std::sync::mpsc::channel();
    *SHUTDOWN_WAIT_HOOK.lock().unwrap() = Some(Box::new(move || {
        release_dispatch_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("SHUTDOWN_WAIT_HOOK watchdog expired before admission check completed");
    }));
    stall_sweep_with_provider(&dir, 20, 60);

    terminate_self(1);
    wait_for("forwarder to advance HANDLED during deferred shutdown", || HANDLED.load(SeqCst) >= 1);
    // Even though HANDLED advanced, admissions MUST be closed independently by the deferred signal.
    let err = capture_redacted(&mut Command::new("true"), Duration::from_secs(5), 1024, None).err().unwrap();
    assert_eq!(err.kind(), io::ErrorKind::Interrupted, "unexpected error: {err}");
    std::fs::write(&rejected_file, "rejected\n").unwrap();
    release_dispatch_tx
        .send(())
        .expect("SHUTDOWN_WAIT_HOOK exited before test released dispatcher");
    std::thread::sleep(Duration::from_secs(10));
    panic!("still running after shutdown limit elapsed");
}

/// S1 regression 3: when MCP/call cancellation is already fired as the wrapper exits,
/// `collect` must still take the cut-short sweep path and stop secondary-group workers.
#[test]
fn cancellation_already_fired_at_wrapper_exit_still_sweeps_secondary_group() {
    passes_alone("cancel_racing_wrapper_exit");
}

#[test]
#[ignore = "run by cancellation_already_fired_at_wrapper_exit_still_sweeps_secondary_group"]
fn cancel_racing_wrapper_exit() {
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    let moved_file = dir.join("moved");
    let release_file = dir.join("release");
    let _release_guard = ReleaseOnDrop(release_file.clone());
    let cancel = Cancel::new();
    let cancel_at_reg = cancel.clone();
    let moved_at_reg = moved_file.clone();
    // Hold right after spawn (before `collect` starts polling) until the wrapper has launched
    // its secondary-group worker AND actually exited as an unreaped zombie (observed directly
    // via `waitid(WNOWAIT)`, never a fixed sleep), then fire `cancel`. Both
    // `child.check_exited()` and `cancelled()` are now deterministically true on the first poll!
    at_stage(Stage::Registered, move || {
        wait_for("worker to report PID/PGID/leader SID", || moved_at_reg.exists());
        let (_, _, leader_pid) = parse_pid_pgid_sid(&moved_at_reg);
        wait_for("wrapper to exit without reaping it", || exited_pid(leader_pid).unwrap_or(false));
        assert!(exited_pid(leader_pid).unwrap(), "wrapper must have exited before cancel fires");
        cancel_at_reg.cancel();
    });
    let script = r#"
            perl -e '
                setpgrp(0, 0);
                $SIG{TERM} = "IGNORE";
                open my $f, ">", "$ARGV[0].tmp" or die;
                print $f "$$ ", getpgrp(0), " $ARGV[1]\n";
                close $f;
                rename "$ARGV[0].tmp", $ARGV[0];
                my $deadline = time() + 60;
                while (!-e $ARGV[2] && time() < $deadline) { select(undef, undef, undef, 0.02); }
            ' "$1" "$$" "$2" >/dev/null 2>&1 &
            until [ -s "$1" ]; do sleep 0.05; done
            exit 0
        "#;
    let out = {
        let _scope = cancellation_scope(Some(cancel));
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script, "sh"]).arg(&moved_file).arg(&release_file);
        capture_redacted(&mut cmd, Duration::from_secs(30), 1024, None).unwrap()
    };
    let line = std::fs::read_to_string(&moved_file).unwrap();
    let nums: Vec<u32> = line.split_whitespace().map(|s| s.parse().unwrap()).collect();
    assert_eq!(nums.len(), 3, "{line:?}");
    assert_ne!(nums[1], nums[2], "worker must be in a secondary group: {nums:?}");
    let gone = ends_soon(nums[0]);
    assert!(out.timed_out, "cancelled capture should report timed_out/cut-short");
    assert_eq!(out.cleanup, Cleanup::Confirmed);
    assert!(gone, "secondary-group worker {} survived cancellation racing wrapper exit", nums[0]);
}

/// While one timed-out command is held in its bounded session sweep, an independent command
/// can still spawn and complete without blocking on the registry lock, and a SIGTERM arriving
/// during the sweep is handled without blocking or ending stack prematurely.
#[test]
fn a_session_sweep_does_not_block_independent_spawns_or_signal_handling() {
    passes_alone("sweep_does_not_block_spawns_or_signals");
}

#[test]
#[ignore = "run by a_session_sweep_does_not_block_independent_spawns_or_signal_handling"]
fn sweep_does_not_block_spawns_or_signals() {
    use std::sync::atomic::Ordering::SeqCst;
    let Some(_dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    forwarder().unwrap();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    *SWEEP_HOOK.lock().unwrap() = Some(Box::new(move || {
        entered_tx.send(()).expect("entered_rx dropped");
        release_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("SWEEP_HOOK watchdog expired before test sent release (REGISTRY held across sweep?)");
    }));

    let sweeping = std::thread::spawn(|| {
        capture_redacted(Command::new("sleep").arg("30"), Duration::from_millis(150), 1024, None).unwrap()
    });
    entered_rx.recv_timeout(Duration::from_secs(20)).expect("first command reached Stage::Sweeping");

    // While the first command is held mid-sweep, an independent command spawns and completes
    // before `release_tx` is ever sent (proving `REGISTRY` is not held during the sweep).
    let independent = capture_redacted(Command::new("sh").args(["-c", "echo ok"]), Duration::from_secs(5), 1024, None).unwrap();
    assert_eq!((independent.exit_code, independent.stdout.trim()), (Some(0), "ok"));

    // A SIGTERM arriving while only the sweeping command is left in the registry must be
    // handled immediately without ending stack prematurely, and recorded in `passed_on`.
    terminate_self(1);
    wait_for("signal during sweep to be handled", || HANDLED.load(SeqCst) >= 1);
    assert_eq!(passed_on(), Some(libc::SIGTERM));

    release_tx.send(()).expect("SWEEP_HOOK exited before test sent release");
    let first = sweeping.join().unwrap();
    assert!(first.timed_out);
    assert!(registry().commands.is_empty(), "commands stayed registered after sweep");
}

/// S2 regression: on ordinary completion (macOS), helper shutdown runs strictly outside
/// `REGISTRY` so independent spawns complete while shutdown is held; and a non-immediate
/// leader reap wait runs outside `REGISTRY` too (with `handoff_reaper` reporting
/// `StillRunning` rather than `Confirmed` if a leader does not exit).
#[cfg(target_os = "macos")]
#[test]
fn macos_ordinary_helper_shutdown_runs_outside_registry_lock() {
    passes_alone("helper_shutdown_outside_registry");
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "run by macos_ordinary_helper_shutdown_runs_outside_registry_lock"]
fn helper_shutdown_outside_registry() {
    let Some(_dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    forwarder().unwrap();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    *HELPER_SHUTDOWN_HOOK.lock().unwrap() = Some(Box::new(move || {
        entered_tx.send(()).expect("entered_rx dropped");
        release_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("HELPER_SHUTDOWN_HOOK watchdog expired before test sent release (REGISTRY held across helper shutdown?)");
    }));
    let retiring = std::thread::spawn(|| {
        capture_redacted(&mut Command::new("true"), Duration::from_secs(10), 1024, None).unwrap()
    });
    entered_rx.recv_timeout(Duration::from_secs(20)).expect("ordinary completion reached helper shutdown");
    // Proves REGISTRY is NOT held during helper shutdown: this spawns and completes before release_tx.
    let independent = capture_redacted(Command::new("sh").args(["-c", "echo free"]), Duration::from_secs(10), 1024, None).unwrap();
    assert_eq!((independent.exit_code, independent.stdout.trim()), (Some(0), "free"));
    release_tx.send(()).expect("HELPER_SHUTDOWN_HOOK exited before test sent release");
    let first = retiring.join().unwrap();
    assert_eq!(first.exit_code, Some(0));
}

#[test]
fn blocking_reap_wait_runs_outside_registry_and_handoff_never_confirms() {
    passes_alone("reap_wait_outside_registry");
}

#[test]
#[ignore = "run by blocking_reap_wait_runs_outside_registry_and_handoff_never_confirms"]
fn reap_wait_outside_registry() {
    let Some(_dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    forwarder().unwrap();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    *REAP_WAIT_HOOK.lock().unwrap() = Some(Box::new(move || {
        entered_tx.send(()).expect("entered_rx dropped");
        release_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("REAP_WAIT_HOOK watchdog expired before test sent release (REGISTRY held across reap wait?)");
    }));
    // Use a live child whose `retire` kills its primary group and enters `wait_exited_unreaped`
    // if `try_reap` sees it still exiting — or exercise `retire` directly on an unkilled live
    // child with `kill_group = false` so `try_reap` deterministically returns `false` and enters
    // `wait_exited_unreaped` outside `REGISTRY`!
    let dir = tempfile::tempdir().unwrap();
    let release = dir.path().join("release");
    let guard = ReleaseOnDrop(release.clone());
    let mut cmd = Command::new("sh");
    cmd.args([
        "-c",
        r#"i=0; while [ ! -e "$1" ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done"#,
        "sh",
    ])
    .arg(&release)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    let (child, _passed) = spawn_named(&mut cmd, true, false, |c| {
        use std::os::unix::process::CommandExt;
        c.process_group(0).spawn()
    })
    .unwrap();
    let child_pid = child.id();
    let mut owned = OwnedChild::new(child);
    let retiring = std::thread::spawn(move || {
        retire(&mut owned, false, false);
        owned.cleanup.clone()
    });
    entered_rx.recv_timeout(Duration::from_secs(10)).expect("retire entered wait_exited_unreaped");
    // Strictly while held in `wait_exited_unreaped`, an independent command spawns and completes.
    let independent = capture_redacted(Command::new("sh").args(["-c", "echo unblocked"]), Duration::from_secs(10), 1024, None).unwrap();
    assert_eq!((independent.exit_code, independent.stdout.trim()), (Some(0), "unblocked"));
    // Release the hook: the gated sleeper still won't exit within `REAP_LIMIT`, so
    // `handoff_reaper` takes it and reports `StillRunning` with `child_pid` (never `Confirmed`).
    release_tx.send(()).expect("REAP_WAIT_HOOK exited before test sent release");
    let cleanup = retiring.join().unwrap();
    // Release the gate so the sleeper exits cleanly and the background reaper finishes promptly.
    guard.finish(child_pid);
    assert!(
        matches!(cleanup, Cleanup::StillRunning { ref pids, .. } if pids == &[child_pid]),
        "handoff_reaper must report StillRunning with leader PID, got {cleanup:?}"
    );
}

/// The handle must survive a failed spawn or send, and a caller can reap it later.
#[test]
fn failed_reaper_submission_retains_the_live_child() {
    use std::os::unix::process::CommandExt;
    let mut child = Command::new("sh")
        .args(["-c", "read line; exit 0"])
        .process_group(0)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let release = child.stdin.take().unwrap();
    let mut owner = OwnedChild::new(child);
    owner.handoff_reaper(Err(io::Error::other("no threads")));
    assert_eq!(owner.teardown, Teardown::ReapOnly);
    assert!(owner.child.is_some());
    assert!(matches!(owner.cleanup, Cleanup::StillRunning { ref pids, .. } if pids == &[owner.pid]));
    let err = wrap_wait_error(io::Error::other("wait failed"), &owner);
    assert!(err.to_string().contains("cannot start background reaper (no threads)"), "{err}");
    let (send, receive) = std::sync::mpsc::channel();
    drop(receive);
    owner.handoff_reaper(Ok(send));
    assert_eq!(owner.teardown, Teardown::ReapOnly);
    assert!(owner.child.is_some());
    assert_eq!(owner.reap_error.as_deref(), Some("background reaper disconnected"));
    assert!(!owner.try_reap());
    drop(release);
    wait_for("the child to exit voluntarily", || owner.try_reap());
    assert!(owner.status.is_some_and(|status| status.success()));
    assert_eq!(owner.teardown, Teardown::Done);
}

/// Fail every attempt to start a reaper in an isolated process. Neither an unreaped live
/// child nor an already exited command may trigger another group kill on drop.
#[test]
fn a_failed_reaper_handoff_never_repeats_teardown() {
    passes_alone("failed_reaper_handoff");
}

#[test]
#[ignore = "run by a_failed_reaper_handoff_never_repeats_teardown"]
fn failed_reaper_handoff() {
    use std::os::unix::process::CommandExt;
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    // Even a disconnected receiver for a detached command must leave its
    // child with a waiter, without changing signal handling.
    let (send, receive) = std::sync::mpsc::channel();
    drop(receive);
    let child = Command::new("cat").stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap();
    let pid = child.id();
    assert!(handoff_detached(send, child).is_err());
    wait_for("the detached fallback to reap", || inspect_waitable_pid(pid) == Waitability::Lost);
    assert_eq!(SHUTDOWN_WAKE.load(std::sync::atomic::Ordering::SeqCst), -1);

    forwarder().unwrap();
    FAIL_REAPER_SPAWN.with(|f| f.set(true));

    let unstarted = dir.join("unstarted");
    let result = run_detached(Command::new("touch").arg(&unstarted), Duration::ZERO);
    assert!(result.is_err() && !unstarted.exists(), "detached launch without a reaper");

    let base = dir.join("started");
    let gate = Gate::open(&base);
    TEST_REAP_ERRORS.lock().unwrap().extend([libc::EINVAL, libc::EINVAL]);
    let err = run_attached(Command::new("sh").args(["-c", LEAVES, "sh"]).arg(&base)).unwrap_err();
    let detail = wait_error_detail(&err).expect("a wait error");
    assert!(detail.reap_error.as_deref().is_some_and(|e| e.contains("cannot start background reaper")), "{detail:?}");
    assert!(matches!(detail.cleanup, Some(Cleanup::Unverifiable { .. })), "lost the earlier failure: {detail:?}");
    assert!(TEST_REAP_ERRORS.lock().unwrap().is_empty());
    assert!(gate.running());
    gate.finish(pid_in(&base).unwrap());

    // Drop a live child too. The existing dispatcher must eventually collect its
    // exit status without needing either another command or another signal.
    let base = dir.join("live");
    let gate = Gate::new(&base);
    let child = Command::new("sh").args(["-c", STARTS, "sh"]).arg(&base).process_group(0).spawn().unwrap();
    let pid = child.id();
    let mut owner = OwnedChild::new(child);
    wait_for("the command to start", || pid_in(&base) == Some(pid as i32));
    owner.handoff_reaper(start_reaper());
    drop(owner);
    assert!(is_waitable_pid(pid));
    gate.finish(pid as i32);
    wait_for("the dispatcher to reap the voluntarily exited child", || inspect_waitable_pid(pid) == Waitability::Lost);

    // Child::wait closes a piped stdin. Its fallback must do the same or it
    // could keep a reader waiting forever while polling for its exit.
    let marker = dir.join("eof");
    let child = Command::new("sh")
        .args(["-c", "read line || echo done > \"$1\"", "sh"])
        .arg(&marker)
        .stdin(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let pid = child.id();
    let mut owner = OwnedChild::new(child);
    owner.handoff_reaper(start_reaper());
    drop(owner);
    wait_for("stdin EOF and a voluntary exit", || marker.exists() && inspect_waitable_pid(pid) == Waitability::Lost);
}

#[test]
fn sigchld_disposition_check_fails_closed_on_auto_reap_and_syscall_error() {
    assert!(sigchld_disposition_allows_wait(0, libc::SIG_DFL, 0).is_ok());
    assert!(sigchld_disposition_allows_wait(0, libc::SIG_IGN, 0).is_err());
    assert!(sigchld_disposition_allows_wait(0, libc::SIG_DFL, libc::SA_NOCLDWAIT).is_err());
    let err = sigchld_disposition_allows_wait(-1, libc::SIG_DFL, 0).unwrap_err();
    assert!(err.contains("cannot inspect SIGCHLD"), "{err}");
}

#[test]
fn sigchld_auto_reap_is_rejected_at_library_boundary_and_restored_by_ensure_waitable_children() {
    passes_alone("sigchld_auto_reap_boundary");
}

#[test]
#[ignore = "run by sigchld_auto_reap_is_rejected_at_library_boundary_and_restored_by_ensure_waitable_children"]
fn sigchld_auto_reap_boundary() {
    let Some(_dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    // SAFETY: sets SIGCHLD = SIG_IGN in this isolated test process.
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) };
    assert!(check_sigchld_waitable().is_err());
    let err = run_with_deadline(&mut Command::new("true"), Duration::from_secs(5)).unwrap_err();
    assert!(err.to_string().contains("SIGCHLD"), "{err}");
    let err = capture_redacted(&mut Command::new("true"), Duration::from_secs(5), 1024, None).err().unwrap();
    assert!(err.to_string().contains("SIGCHLD"), "{err}");

    // Also test SA_NOCLDWAIT with default handler.
    // SAFETY: installs SIG_DFL + SA_NOCLDWAIT in this isolated test process.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = libc::SIG_DFL;
        sa.sa_flags = libc::SA_NOCLDWAIT;
        libc::sigemptyset(&mut sa.sa_mask);
        assert_eq!(libc::sigaction(libc::SIGCHLD, &sa, std::ptr::null_mut()), 0);
    }
    assert!(check_sigchld_waitable().is_err());
    assert!(capture_redacted(&mut Command::new("true"), Duration::from_secs(5), 1024, None).is_err());

    // Restoring waitability makes spawning succeed normally.
    ensure_waitable_children().unwrap();
    assert!(check_sigchld_waitable().is_ok());
    let out = capture_redacted(&mut Command::new("true"), Duration::from_secs(5), 1024, None).unwrap();
    assert_eq!(out.exit_code, Some(0));
}

/// S3 regression: once a registered command's direct child loses waitability (reaped out of
/// band -> `ECHILD`), the registry's `forwarder` must skip sending numeric `kill(-group, sig)`
/// even though `decide()` still accounts for the signal under the command's entry.
#[test]
fn forwarder_skips_numeric_group_signal_after_loss_of_waitability() {
    passes_alone("forwarder_after_lost_waitability");
}

#[test]
#[ignore = "run by forwarder_skips_numeric_group_signal_after_loss_of_waitability"]
fn forwarder_after_lost_waitability() {
    use std::sync::atomic::Ordering::SeqCst;
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    forwarder().unwrap();
    let pid_file = dir.join("sleeper");
    let release = dir.join("release");
    let guard = ReleaseOnDrop(release.clone());
    let gate = READER_GATE.lock().unwrap();
    let mut command = Command::new("sh");
    command
        .args([
            "-c",
            r#"(i=0; while [ ! -e "$2" ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done) & echo $! >"$1.tmp" && mv "$1.tmp" "$1"; exit 0"#,
            "sh",
        ])
        .arg(&pid_file)
        .arg(&release)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let (child, _passed) = spawn_named(&mut command, true, false, |c| {
        use std::os::unix::process::CommandExt;
        c.process_group(0).spawn()
    })
    .unwrap();
    let leader_pid = child.id();
    let mut owned = OwnedChild::new(child);
    wait_for("same-group sleeper to record PID", || pid_file.exists());
    let sleeper_pid = pid_in(&pid_file).unwrap();
    let sleeper_proc = crate::procinfo::process(sleeper_pid as u32).unwrap();
    assert_eq!(sleeper_proc.group, leader_pid, "sleeper must remain in the leader's primary group");

    // Reap the direct child out-of-band while its registry entry is still `Phase::Running`.
    let mut status: libc::c_int = 0;
    // SAFETY: waiting on our own child process to simulate loss of waitability.
    let reaped = unsafe { libc::waitpid(leader_pid as libc::pid_t, &mut status, 0) };
    assert_eq!(reaped, leader_pid as libc::pid_t);
    assert!(!is_waitable_pid(leader_pid));

    // Deliver SIGTERM and release the forwarder: it handles the signal (`HANDLED` advances,
    // `passed_on()` records SIGTERM), but skips `libc::kill(-group, SIGTERM)` because
    // `is_waitable_pid(leader_pid)` is false, leaving the same-group sleeper untouched.
    terminate_self(1);
    drop(gate);
    wait_for("forwarder to handle SIGTERM", || HANDLED.load(SeqCst) >= 1);
    assert_eq!(passed_on(), Some(libc::SIGTERM));
    std::thread::sleep(Duration::from_millis(50));
    let survived = crate::procinfo::process(sleeper_pid as u32).is_some();
    // Clean up the registry entry and release the sleeper gate.
    retire(&mut owned, true, true);
    guard.finish(sleeper_pid as u32);
    assert!(survived, "forwarder sent numeric kill(-group, SIGTERM) after waitability was lost");
}

#[test]
fn lost_waitability_skips_numeric_group_and_session_signalling() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("sleeper");
    let release = dir.path().join("release");
    let guard = ReleaseOnDrop(release.clone());
    let mut command = Command::new("sh");
    command
        .args([
            "-c",
            r#"(i=0; while [ ! -e "$2" ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done) & echo $! >"$1.tmp" && mv "$1.tmp" "$1"; exit 0"#,
            "sh",
        ])
        .arg(&pid_file)
        .arg(&release)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let pending = own_session(&mut command, false, None).unwrap();
    let child = command.spawn().unwrap();
    let mut owned = OwnedChild::leading_session(child, pending);
    wait_for("background sleeper pid", || pid_file.exists());
    let sleeper_pid = pid_in(&pid_file).unwrap();
    // Wait for the shell leader to exit, then reap it directly out-of-band (simulating
    // auto-reap / ECHILD) so waitability is lost while the background sleeper still runs.
    let mut status: libc::c_int = 0;
    // SAFETY: waiting on our own child process.
    let reaped = unsafe { libc::waitpid(owned.pid() as libc::pid_t, &mut status, 0) };
    assert_eq!(reaped, owned.pid() as libc::pid_t);
    let err = owned.check_exited().unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::ECHILD));
    assert!(!owned.waitable);

    // Once waitability is lost, `terminate` must skip numeric group and session signalling
    // and report cleanup as unverifiable.
    owned.terminate();
    assert!(matches!(owned.cleanup, Cleanup::Unverifiable { .. }), "{:?}", owned.cleanup);
    std::thread::sleep(Duration::from_millis(100));
    let survived = alive(sleeper_pid);
    guard.finish(sleeper_pid as u32);
    assert!(survived, "numeric group or session signal ran after waitability was lost");
}

/// A retryable primary-group refusal (on macOS, `EPERM` once a member the scan listed has
/// exited and only the unreaped leader pins the group) makes the sweep rescan instead of
/// failing it; confirmation still takes two consecutive complete empty scans, and a refusal
/// that persists, or outlives the budget, is reported as unconfirmed with its reason and the
/// members still listed, never as running or confirmed.
#[test]
fn end_session_rescans_a_retryable_primary_group_refusal_within_a_bounded_grace() {
    use crate::procinfo::{Process, SessionScan};
    use crate::stopping::SessionSignal;
    use std::cell::Cell;
    let leader = 100u32;
    let in_primary = |pid: u32| Process { pid, parent: leader, group: leader, started: u64::from(pid) * 10 };
    let in_secondary = |pid: u32| Process { pid, parent: leader, group: pid, started: u64::from(pid) * 10 };
    let clean = |members: Vec<Process>| Ok(SessionScan { members, incomplete: None, unreadable_pids: Vec::new() });
    let reason = format!("primary group {leader} kill refused (Operation not permitted (os error 1))");
    let refused = || SessionSignal::RefusedRetryable(reason.clone());
    let after = |exit: &str, pids| Cleanup::Unverifiable { reason: format!("{reason}; {exit}"), pids };
    let last_seen = "processes were last observed running in the command's session after 0s";
    let base = Instant::now();
    let step = |clock: &Cell<Instant>, by: u64| clock.set(clock.get() + Duration::from_millis(by));

    // 1. Stale scan: the only member listed exited before the kill; two empty scans confirm.
    let clock = Cell::new(base);
    let mut scans = 0u32;
    let outcome = end_session_with_clock(
        None,
        Duration::from_secs(2),
        || clock.get(),
        || Waitability::Waitable,
        |_| {
            scans += 1;
            clean(if scans == 1 { vec![in_primary(201)] } else { Vec::new() })
        },
        |_, _| refused(),
    );
    assert_eq!(outcome, Cleanup::Confirmed);
    assert_eq!(scans, 3, "one refused pass, then two consecutive empty scans");

    //    A member appearing after the first empty scan restarts the count, and the empty scan
    //    between the two refusals ends the first streak (scans 200ms apart: without the reset
    //    the second refusal would be 400ms into a 250ms grace).
    let clock = Cell::new(base);
    let mut scans = 0u32;
    let mut signalled = Vec::new();
    let outcome = end_session_with_clock(
        None,
        Duration::from_secs(2),
        || clock.get(),
        || Waitability::Waitable,
        |_| {
            scans += 1;
            step(&clock, 200);
            clean(match scans {
                1 => vec![in_primary(201)],
                3 => vec![in_primary(202)],
                _ => Vec::new(),
            })
        },
        |m, _| {
            signalled.push(m.pid);
            refused()
        },
    );
    assert_eq!(outcome, Cleanup::Confirmed);
    assert_eq!(signalled, vec![201, 202]);
    assert_eq!(scans, 5, "the late member must be followed by two more consecutive empty scans");

    // 2. Persistent refusal: the member stays listed, so once the grace has passed since the
    //    first refusal the sweep reports it unconfirmed with the refusal reason, well before
    //    the overall budget.
    let clock = Cell::new(base);
    let mut scans = 0u32;
    let outcome = end_session_with_clock(
        None,
        Duration::from_secs(2),
        || clock.get(),
        || Waitability::Waitable,
        |_| {
            scans += 1;
            step(&clock, 50);
            clean(vec![in_primary(201)])
        },
        |_, _| refused(),
    );
    assert_eq!(outcome, Cleanup::Unverifiable { reason: reason.clone(), pids: vec![201] });
    assert_eq!(scans, 6, "first refusal at 50ms, grace of 250ms reached on the sixth scan");
    assert_eq!(clock.get() - base, Duration::from_millis(300));

    // 3. The overall deadline reached during a refused streak keeps the refusal reason
    //    instead of reporting the member as still running: (a) at the check before a pass
    //    signals anything (budget shorter than the grace),
    let clock = Cell::new(base);
    let outcome = end_session_with_clock(
        None,
        Duration::from_millis(200),
        || clock.get(),
        || Waitability::Waitable,
        |_| {
            step(&clock, 60);
            clean(vec![in_primary(201)])
        },
        |_, _| refused(),
    );
    assert_eq!(outcome, after(last_seen, vec![201]));

    //    (b) between members of the first refused pass,
    let clock = Cell::new(base);
    let outcome = end_session_with_clock(
        None,
        Duration::from_secs(2),
        || clock.get(),
        || Waitability::Waitable,
        |_| clean(vec![in_primary(201), in_primary(202)]),
        |_, _| {
            step(&clock, 3_000);
            refused()
        },
    );
    assert_eq!(outcome, after("cleanup budget elapsed while signalling session (2s); processes were last observed running", vec![201, 202]));

    //    (c) and at the top of the loop, before the next scan.
    let clock = Cell::new(base);
    let checks = Cell::new(0u32);
    let mut scans = 0u32;
    let outcome = end_session_with_clock(
        None,
        Duration::from_millis(200),
        || clock.get(),
        || {
            // Checked at the top of a pass and before each member: the third check opens the
            // second pass, which starts past the deadline.
            checks.set(checks.get() + 1);
            if checks.get() == 3 {
                step(&clock, 300);
            }
            Waitability::Waitable
        },
        |_| {
            scans += 1;
            clean(vec![in_primary(201)])
        },
        |_, _| refused(),
    );
    assert_eq!((scans, checks.get()), (1, 3));
    assert_eq!(outcome, after("cleanup budget elapsed (0s) before session cleanup could be confirmed", vec![201]));

    // 3d. Progress elsewhere in the session does not resolve the refusal: the primary group
    //     keeps refusing while a secondary member is signalled each pass, and the budget
    //     expiring before the next pass signals still reports the refusal, not StillRunning.
    let clock = Cell::new(base);
    let outcome = end_session_with_clock(
        None,
        Duration::from_millis(200),
        || clock.get(),
        || Waitability::Waitable,
        |_| {
            step(&clock, 50);
            clean(vec![in_primary(201), in_secondary(301)])
        },
        |m, _| if m.pid == 201 { refused() } else { SessionSignal::Delivered },
    );
    assert_eq!(outcome, after(last_seen, vec![201, 301]));
    //     The same with the secondary member found gone instead of signalled.
    let clock = Cell::new(base);
    let outcome = end_session_with_clock(
        None,
        Duration::from_millis(200),
        || clock.get(),
        || Waitability::Waitable,
        |_| {
            step(&clock, 50);
            clean(vec![in_primary(201), in_secondary(301)])
        },
        |m, _| if m.pid == 201 { refused() } else { SessionSignal::Gone },
    );
    //     (both were listed by the scan that met the deadline)
    assert_eq!(outcome, after(last_seen, vec![201, 301]));

    // 3e. The grace runs from the first refusal through passes that made progress elsewhere:
    //     the sweep goes on while the secondary member is still signalled (scans 1-8, past the
    //     grace), and the first pass with nothing but the refusal ends it (scan 9) instead of
    //     starting a new grace. Those scans get the overall deadline, as no pass was refusal-only.
    let clock = Cell::new(base);
    let mut deadlines = Vec::new();
    let outcome = end_session_with_clock(
        None,
        Duration::from_secs(2),
        || clock.get(),
        || Waitability::Waitable,
        |d| {
            deadlines.push(d);
            step(&clock, 50);
            clean(if deadlines.len() <= 8 { vec![in_primary(201), in_secondary(301)] } else { vec![in_primary(201)] })
        },
        |m, _| if m.pid == 201 { refused() } else { SessionSignal::Delivered },
    );
    assert_eq!(outcome, Cleanup::Unverifiable { reason: reason.clone(), pids: vec![201] });
    assert_eq!(deadlines.len(), 9, "the grace must not restart after progress elsewhere");
    assert!(deadlines.iter().all(|&d| d == base + Duration::from_secs(2)), "{deadlines:?}");

    //     A complete scan without the primary group resolves it, even one that signalled something
    //     else: the refusal on scan 3 starts a new grace (scans 200ms apart).
    let clock = Cell::new(base);
    let mut scans = 0u32;
    let outcome = end_session_with_clock(
        None,
        Duration::from_secs(2),
        || clock.get(),
        || Waitability::Waitable,
        |_| {
            scans += 1;
            step(&clock, 200);
            clean(match scans {
                1 => vec![in_primary(201), in_secondary(301)],
                2 => vec![in_secondary(301)],
                _ => vec![in_primary(201)],
            })
        },
        |m, _| if m.pid == 201 { refused() } else { SessionSignal::Delivered },
    );
    assert_eq!(outcome, Cleanup::Unverifiable { reason: reason.clone(), pids: vec![201] });
    assert_eq!(scans, 5);

    // 3f. A rescan after a refusal-only pass is bounded by the grace, and when it fails the
    //     result keeps the refusal and the members last listed next to the scan's error.
    let clock = Cell::new(base);
    let mut deadlines = Vec::new();
    let outcome = end_session_with_clock(
        None,
        Duration::from_secs(2),
        || clock.get(),
        || Waitability::Waitable,
        |d| {
            deadlines.push(d);
            step(&clock, 50);
            if deadlines.len() == 1 {
                clean(vec![in_primary(201)])
            } else {
                Err("cleanup budget elapsed during session enumeration".into())
            }
        },
        |_, _| refused(),
    );
    assert_eq!(deadlines, vec![base + Duration::from_secs(2), base + Duration::from_millis(50) + REFUSED_RESCAN_GRACE]);
    assert_eq!(outcome, after("cleanup budget elapsed during session enumeration", vec![201]));
}

mod session_refusal {
    use super::*;
    use crate::procinfo::{Process, SessionScan};
    use crate::stopping::SessionSignal;

    const REFUSED: &str = "primary group 100 kill refused (EPERM)";
    const INCOMPLETE: &str = "process 555 could not be read";

    fn primary(pid: u32) -> Process {
        Process { pid, parent: 100, group: 100, started: u64::from(pid) }
    }

    fn secondary(pid: u32) -> Process {
        Process { group: pid, ..primary(pid) }
    }

    fn complete(members: Vec<Process>) -> SessionScan {
        SessionScan { members, ..SessionScan::default() }
    }

    fn incomplete(members: Vec<Process>) -> SessionScan {
        SessionScan { members, incomplete: Some(INCOMPLETE.into()), unreadable_pids: vec![555] }
    }

    fn refuse_primary(member: &Process) -> SessionSignal {
        if member.group == 100 { SessionSignal::RefusedRetryable(REFUSED.into()) } else { SessionSignal::Delivered }
    }

    fn after_refusal(exit: &str, pids: Vec<u32>) -> Cleanup {
        Cleanup::Unverifiable { reason: format!("{REFUSED}; {exit}"), pids }
    }

    #[test]
    fn hard_failure_stops_the_first_pass_and_reports_both_reasons() {
        let base = Instant::now();
        let mut scan = Some(complete(vec![primary(201), secondary(301)]));
        let outcome = end_session_with_clock(
            None, SESSION_END_LIMIT, || base, || Waitability::Waitable,
            |_| Ok(scan.take().expect("hard failure must stop the sweep")),
            |m, _| match m.pid {
                201 => refuse_primary(m),
                _ => SessionSignal::Unbound("secondary group unavailable".into()),
            },
        );
        assert_eq!(outcome, after_refusal("secondary group unavailable", vec![201, 301]));
    }

    #[test]
    fn no_readable_members_does_not_resolve_the_refusal() {
        let base = Instant::now();
        let mut scans = [complete(vec![primary(201)]), incomplete(Vec::new())].into_iter();
        let outcome = end_session_with_clock(
            None, SESSION_END_LIMIT, || base, || Waitability::Waitable,
            |_| Ok(scans.next().expect("unexpected rescan")),
            |m, _| refuse_primary(m),
        );
        assert_eq!(outcome, after_refusal(INCOMPLETE, vec![555, 201]));
    }

    #[test]
    fn a_hard_secondary_failure_does_not_undo_a_successful_primary_retry() {
        for retry in [SessionSignal::Delivered, SessionSignal::Gone] {
            let base = Instant::now();
            let mut scans = [
                Ok(complete(vec![primary(201)])),
                Ok(complete(vec![primary(201), secondary(301)])),
                Err("session enumeration interrupted".into()),
            ].into_iter();
            let mut signals = Vec::new();
            let outcome = end_session_with_clock(
                None, SESSION_END_LIMIT, || base, || Waitability::Waitable,
                |_| scans.next().expect("unexpected rescan"),
                |m, _| {
                    signals.push(m.pid);
                    match signals.len() {
                        1 => refuse_primary(m),
                        2 => retry.clone(),
                        _ => SessionSignal::Unbound("secondary group unavailable".into()),
                    }
                },
            );
            assert_eq!(signals, [201, 201, 301]);
            assert_eq!(outcome, Cleanup::Unverifiable { reason: "session enumeration interrupted".into(), pids: vec![] });
        }
    }

    #[test]
    fn incomplete_secondary_only_pass_cannot_clear_a_refusal() {
        let base = Instant::now();
        let clock = Cell::new(base);
        let mut deadlines = Vec::new();
        let mut signals = Vec::new();
        let outcome = end_session_with_clock(
            None, SESSION_END_LIMIT, || clock.get(), || Waitability::Waitable,
            |deadline| {
                deadlines.push(deadline);
                Ok(match deadlines.len() {
                    1 => complete(vec![primary(201)]),
                    2 => incomplete(vec![secondary(301)]),
                    3 => {
                        clock.set(base + SESSION_END_LIMIT);
                        complete(vec![primary(201)])
                    }
                    _ => panic!("unexpected rescan"),
                })
            },
            |m, _| {
                signals.push(m.pid);
                refuse_primary(m)
            },
        );
        assert_eq!(signals, [201, 301]);
        assert_eq!(deadlines, [base + SESSION_END_LIMIT, base + REFUSED_RESCAN_GRACE, base + SESSION_END_LIMIT]);
        assert_eq!(outcome, after_refusal("processes were last observed running in the command's session after 2s", vec![201]));
    }

    #[test]
    fn only_a_complete_rescan_can_drop_absent_pids_at_expiry() {
        let expired = "processes were last observed running in the command's session after 2s";
        for (second, expected) in [
            (complete(vec![primary(201)]), after_refusal(expired, vec![201])),
            (complete(vec![primary(202)]), after_refusal(expired, vec![202])),
            (incomplete(vec![primary(201)]), after_refusal(INCOMPLETE, vec![201, 555, 301])),
        ] {
            let base = Instant::now();
            let clock = Cell::new(base);
            let mut scans = [complete(vec![primary(201), secondary(301)]), second].into_iter();
            let mut signals = Vec::new();
            let outcome = end_session_with_clock(
                None, SESSION_END_LIMIT, || clock.get(), || Waitability::Waitable,
                |deadline| {
                    let scan = scans.next().expect("unexpected rescan");
                    if scans.len() == 0 {
                        clock.set(deadline);
                    }
                    Ok(scan)
                },
                |m, _| {
                    signals.push(m.pid);
                    refuse_primary(m)
                },
            );
            assert_eq!(signals, [201, 301]);
            assert_eq!(outcome, expected);
        }
    }

    #[test]
    fn complete_scan_resolves_an_absent_group_before_the_budget_check() {
        // The original member may have disappeared or moved to another group.
        for remaining in [vec![301], vec![201, 302]] {
            let base = Instant::now();
            let clock = Cell::new(base);
            let mut signals = Vec::new();
            let mut first = Some(complete(vec![primary(201), secondary(301)]));
            let outcome = end_session_with_clock(
                None, SESSION_END_LIMIT, || clock.get(), || Waitability::Waitable,
                |_| Ok(first.take().unwrap_or_else(|| {
                    clock.set(base + SESSION_END_LIMIT);
                    complete(remaining.iter().copied().map(secondary).collect())
                })),
                |m, _| {
                    signals.push(m.pid);
                    refuse_primary(m)
                },
            );
            assert_eq!(signals, [201, 301]);
            assert_eq!(outcome, Cleanup::StillRunning {
                pids: remaining,
                reason: "processes were last observed running in the command's session after 2s".into(),
            });
        }
    }

    #[test]
    fn first_incomplete_pass_reports_the_refusal_at_expiry_between_or_after_signals() {
        for members in [vec![primary(201)], vec![primary(201), secondary(301)]] {
            let base = Instant::now();
            let clock = Cell::new(base);
            let mut signals = Vec::new();
            let outcome = end_session_with_clock(
                None, SESSION_END_LIMIT, || clock.get(), || Waitability::Waitable,
                |_| Ok(incomplete(members.clone())),
                |m, _| {
                    signals.push(m.pid);
                    clock.set(base + SESSION_END_LIMIT);
                    refuse_primary(m)
                },
            );
            assert_eq!(signals, [201]);
            let mut pids: Vec<_> = members.iter().map(|m| m.pid).collect();
            pids.push(555);
            assert_eq!(outcome, after_refusal(INCOMPLETE, pids));
        }
    }

    #[test]
    fn incomplete_rescan_at_grace_expiry_retains_the_first_refusal_and_hidden_member() {
        let base = Instant::now();
        let clock = Cell::new(base);
        let mut scans = [complete(vec![primary(201)]), incomplete(vec![primary(202)])].into_iter();
        let outcome = end_session_with_clock(
            None, SESSION_END_LIMIT, || clock.get(), || Waitability::Waitable,
            |_| Ok(scans.next().expect("the original grace must not restart")),
            |m, _| {
                if m.pid == 201 {
                    return refuse_primary(m);
                }
                clock.set(base + REFUSED_RESCAN_GRACE);
                SessionSignal::RefusedRetryable("later refusal".into())
            },
        );
        assert_eq!(outcome, after_refusal(INCOMPLETE, vec![202, 555, 201]));
    }

    #[test]
    fn waitability_failure_stops_before_the_next_scan_or_signal_and_keeps_the_refusal() {
        for (failure, before_scan, before_signal) in [
            (
                Waitability::Lost,
                "leader process is no longer waitable; numeric group and session signalling skipped",
                "leader process lost waitability during session cleanup",
            ),
            (
                Waitability::InspectionFailed("synthetic waitid failure".into()),
                "cannot inspect leader waitability (synthetic waitid failure); numeric group and session signalling skipped",
                "cannot inspect leader waitability during session cleanup (synthetic waitid failure); numeric group and session signalling skipped",
            ),
        ] {
            // Check 3 either opens the next pass or guards a second member of the
            // first. Check 4 guards the first signal after a partial rescan.
            for (scans, fail_at, exit, pids) in [
                (vec![complete(vec![primary(201)])], 3, before_scan, vec![201]),
                (vec![incomplete(vec![primary(201), secondary(301)])], 3, before_signal, vec![201, 301, 555]),
                (vec![complete(vec![primary(201)]), incomplete(vec![secondary(301)])], 4, before_signal, vec![301, 555, 201]),
            ] {
                let base = Instant::now();
                let clock = Cell::new(base);
                let mut checks = 0;
                let mut scans = scans.into_iter();
                let mut signals = Vec::new();
                let outcome = end_session_with_clock(
                    None, SESSION_END_LIMIT, || clock.get(),
                    || {
                        checks += 1;
                        if checks < fail_at {
                            return Waitability::Waitable;
                        }
                        // Even a coincident deadline cannot mask the failed check.
                        clock.set(base + SESSION_END_LIMIT);
                        failure.clone()
                    },
                    |_| Ok(scans.next().expect("must not rescan after losing waitability")),
                    |m, _| {
                        signals.push(m.pid);
                        refuse_primary(m)
                    },
                );
                assert_eq!((checks, signals), (fail_at, vec![201]));
                assert_eq!(outcome, after_refusal(exit, pids));
            }
        }
    }

    #[test]
    fn budget_expiring_after_secondary_progress_keeps_only_unresolved_pids() {
        for (secondary_result, pids) in [(SessionSignal::Delivered, vec![201, 301]), (SessionSignal::Gone, vec![201])] {
            let base = Instant::now();
            let clock = Cell::new(base);
            let outcome = end_session_with_clock(
                None, SESSION_END_LIMIT, || clock.get(), || Waitability::Waitable,
                |_| Ok(complete(vec![primary(201), secondary(301)])),
                |m, _| {
                    if m.pid == 201 {
                        return refuse_primary(m);
                    }
                    clock.set(base + SESSION_END_LIMIT);
                    secondary_result.clone()
                },
            );
            assert_eq!(outcome, after_refusal(
                "cleanup budget elapsed (2s) after signalling; survival of previously observed processes could not be confirmed",
                pids,
            ));
        }
    }

    #[test]
    fn interrupted_pass_cannot_restore_a_gone_pid_or_duplicate_an_unreadable_one() {
        let base = Instant::now();
        let clock = Cell::new(base);
        let mut scans = [
            complete(vec![primary(201), secondary(301), secondary(555)]),
            incomplete(vec![secondary(301), secondary(302)]),
        ].into_iter();
        let mut signals = Vec::new();
        let outcome = end_session_with_clock(
            None, SESSION_END_LIMIT, || clock.get(), || Waitability::Waitable,
            |_| Ok(scans.next().expect("unexpected rescan")),
            |m, _| {
                signals.push(m.pid);
                if signals.len() == 4 {
                    clock.set(base + SESSION_END_LIMIT);
                    SessionSignal::Gone
                } else {
                    refuse_primary(m)
                }
            },
        );
        assert_eq!(signals, [201, 301, 555, 301]);
        assert_eq!(outcome, after_refusal(INCOMPLETE, vec![302, 555, 201]));
    }

    #[test]
    fn grace_starts_at_the_end_of_a_slow_first_pass_and_never_extends_the_budget() {
        for millis in [500, 1900] {
            let base = Instant::now();
            let clock = Cell::new(base);
            let end = base + Duration::from_millis(millis);
            let mut deadlines = Vec::new();
            let outcome = end_session_with_clock(
                None, SESSION_END_LIMIT, || clock.get(), || Waitability::Waitable,
                |deadline| {
                    deadlines.push(deadline);
                    if deadlines.len() == 1 {
                        Ok(complete(vec![primary(201), primary(202)]))
                    } else {
                        Err("session enumeration interrupted".into())
                    }
                },
                |m, _| {
                    if m.pid == 202 {
                        clock.set(end);
                    }
                    refuse_primary(m)
                },
            );
            assert_eq!(deadlines, [base + SESSION_END_LIMIT, (end + REFUSED_RESCAN_GRACE).min(base + SESSION_END_LIMIT)]);
            assert_eq!(outcome, after_refusal("session enumeration interrupted", vec![201, 202]));
        }
    }
}

/// Pins the XNU behaviour the retryable refusal relies on, then drives the real primary
/// group kill: a session whose leader has exited and is held unreaped refuses
/// `kill(-leader, SIGKILL)` with `EPERM` (not `ESRCH`), and a sweep whose first scan still
/// listed a member of that group (a stale scan) is confirmed by the real scans that follow.
#[cfg(target_os = "macos")]
#[test]
fn a_stale_scan_of_a_group_only_its_exited_leader_pins_is_confirmed_on_macos() {
    use crate::procinfo::{Process, SessionScan};
    use std::os::unix::process::CommandExt;
    let mut command = Command::new("/usr/bin/true");
    // SAFETY: setsid is async-signal-safe, as pre_exec requires.
    unsafe {
        command.pre_exec(|| if libc::setsid() < 0 { Err(io::Error::last_os_error()) } else { Ok(()) });
    }
    // `true` exits on its own. Reap it on early failure, but never signal a PID
    // that might have been reused. Both waitid checks disarm the guard on ECHILD.
    struct ReapOnDrop {
        child: Child,
        waitable: bool,
    }
    impl Drop for ReapOnDrop {
        fn drop(&mut self) {
            if self.waitable {
                let _ = self.child.wait();
            }
        }
    }
    let mut guard = ReapOnDrop { child: command.spawn().expect("spawn session leader"), waitable: true };
    let leader = guard.child.id();
    // Block until the leader has exited, leaving it unreaped (WNOWAIT): no sleeping.
    loop {
        // SAFETY: waitid only writes the zeroed siginfo; WNOWAIT leaves the child waitable.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        if unsafe { libc::waitid(libc::P_PID, leader as libc::id_t, &mut info, libc::WEXITED | libc::WNOWAIT) } == 0 {
            break;
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ECHILD) {
            guard.waitable = false;
        }
        assert_eq!(err.kind(), io::ErrorKind::Interrupted, "waitid: {err}");
    }
    // SAFETY: the leader is our unreaped child, so its group number cannot be reused.
    let rc = unsafe { libc::kill(-(leader as libc::pid_t), libc::SIGKILL) };
    let raw = (rc, io::Error::last_os_error().raw_os_error());

    let mut scans = 0u32;
    let outcome = end_session_listed(leader, &mut guard.waitable, None, |deadline| {
        scans += 1;
        if scans == 1 {
            let stale = Process { pid: leader, parent: std::process::id(), group: leader, started: 0 };
            Ok(SessionScan { members: vec![stale], incomplete: None, unreadable_pids: Vec::new() })
        } else {
            crate::procinfo::in_session_before(leader, Some(deadline))
        }
    });
    assert!(guard.waitable, "lost the session leader during the sweep");
    guard.waitable = false;
    let reaped = guard.child.wait();

    assert_eq!(raw, (-1, Some(libc::EPERM)), "an exited, unreaped leader's group must refuse SIGKILL with EPERM");
    assert_eq!(outcome, Cleanup::Confirmed);
    assert!(scans >= 3, "a refused pass, then two empty real scans: {scans}");
    assert!(reaped.is_ok_and(|status| status.success()));
}

#[test]
fn end_session_with_distinguishes_confirmed_unverifiable_still_running_and_fork_races() {
    use crate::procinfo::{Process, SessionScan};
    use crate::stopping::SessionSignal;
    let member = |pid: u32| Process { pid, parent: 100, group: pid, started: u64::from(pid) * 10 };
    let clean = |members: Vec<Process>| Ok(SessionScan { members, incomplete: None, unreadable_pids: Vec::new() });

    // 1. Requires two consecutive empty scans: a process appearing on the second scan (as if
    //    forked during the initial kill) is caught and signalled, then confirmed after two
    //    subsequent empty scans.
    let mut scans = 0u32;
    let mut signalled = Vec::new();
    let outcome = end_session_with(
        None,
        Duration::from_secs(1),
        || Waitability::Waitable,
        |_| {
            scans += 1;
            match scans {
                1 => clean(Vec::new()),            // first empty scan (raced a fork)
                2 => clean(vec![member(201)]),     // newly forked member appears
                _ => clean(Vec::new()),            // two consecutive empty scans confirm
            }
        },
        |p, _| {
            signalled.push(p.pid);
            SessionSignal::Delivered
        },
    );
    assert_eq!(outcome, Cleanup::Confirmed);
    assert_eq!(signalled, vec![201]);
    assert_eq!(scans, 4, "must confirm with two consecutive empty scans after catching the fork");

    // 2. Unreadable enumeration (e.g. /proc PID namespace mismatch) reports Unverifiable.
    let outcome = end_session_with(
        None,
        Duration::from_secs(1),
        || Waitability::Waitable,
        |_| Err("/proc does not match this process's PID namespace".into()),
        |_, _| panic!("must not signal when enumeration failed"),
    );
    assert!(matches!(outcome, Cleanup::Unverifiable { ref reason, ref pids } if reason.contains("PID namespace") && pids.is_empty()), "{outcome:?}");

    // 3. Unbound signalling (e.g. pidfd denied by seccomp) stops immediately and reports
    //    Unverifiable with the surviving PIDs rather than spinning out the budget.
    let start = Instant::now();
    let outcome = end_session_with(
        None,
        Duration::from_secs(2),
        || Waitability::Waitable,
        |_| clean(vec![member(301), member(302)]),
        |_, _| SessionSignal::Unbound("pidfd_open refused (EPERM)".into()),
    );
    assert!(start.elapsed() < Duration::from_secs(1), "unbound cleanup spun out the budget: {:?}", start.elapsed());
    assert_eq!(
        outcome,
        Cleanup::Unverifiable {
            reason: "pidfd_open refused (EPERM)".into(),
            pids: vec![301, 302],
        }
    );

    // 4. Budget checked between members with a deterministic clock (no wall-clock sleeps):
    //    (a) mid-pass expiry AFTER sending to 401 (Gone) and 402 (Delivered) reports
    //        Unverifiable (survival unknown after signalling), excludes Gone 401, and stops
    //        before 403.
    let base = Instant::now();
    let clock = std::cell::Cell::new(base);
    let mut called = Vec::new();
    let outcome = end_session_with_clock(
        None,
        Duration::from_secs(2),
        || clock.get(),
        || Waitability::Waitable,
        |_| clean(vec![member(401), member(402), member(403)]),
        |m, _| {
            called.push(m.pid);
            if m.pid == 401 {
                SessionSignal::Gone
            } else {
                clock.set(base + Duration::from_secs(3));
                SessionSignal::Delivered
            }
        },
    );
    assert_eq!(called, vec![401, 402], "budget must be checked between members");
    assert!(
        matches!(outcome, Cleanup::Unverifiable { ref pids, ref reason } if pids == &[402, 403] && reason.contains("after signalling")),
        "post-send budget expiry must report Unverifiable excluding Gone PIDs: {outcome:?}"
    );

    //    (b) fresh scan observing live members right as the budget expires (before any send
    //        in that pass) accurately reports StillRunning with the freshly observed PIDs.
    let clock = std::cell::Cell::new(base);
    let outcome = end_session_with_clock(
        None,
        Duration::from_secs(2),
        || clock.get(),
        || Waitability::Waitable,
        |_| {
            clock.set(base + Duration::from_secs(2));
            clean(vec![member(411), member(412)])
        },
        |_, _| panic!("must not signal once budget elapsed during scan"),
    );
    assert!(
        matches!(outcome, Cleanup::StillRunning { ref pids, .. } if pids == &[411, 412]),
        "fresh scan at expiry must report StillRunning: {outcome:?}"
    );

    //    (c) late second empty scan after budget expiry never confirms.
    let clock = std::cell::Cell::new(base);
    let mut empty_scans = 0;
    let outcome = end_session_with_clock(
        None,
        Duration::from_secs(2),
        || clock.get(),
        || Waitability::Waitable,
        |_| {
            empty_scans += 1;
            if empty_scans == 2 {
                clock.set(base + Duration::from_secs(2));
            }
            clean(Vec::new())
        },
        |_, _| panic!("no members to signal"),
    );
    assert!(matches!(outcome, Cleanup::Unverifiable { .. }), "late second empty scan must not confirm: {outcome:?}");

    // 5. Lost waitability stops without signalling and reports Unverifiable; a failed
    //    waitability inspection preserves the original inspection error reason.
    let outcome = end_session_with(
        None,
        Duration::from_secs(1),
        || Waitability::Lost,
        |_| panic!("must not enumerate once waitability is lost"),
        |_, _| panic!("must not signal once waitability is lost"),
    );
    assert!(matches!(outcome, Cleanup::Unverifiable { ref reason, .. } if reason.contains("waitable")), "{outcome:?}");

    let outcome = end_session_with(
        None,
        Duration::from_secs(1),
        || Waitability::InspectionFailed("synthetic waitid EPERM".into()),
        |_| panic!("must not enumerate when waitability inspection fails"),
        |_, _| panic!("must not signal when waitability inspection fails"),
    );
    assert!(
        matches!(outcome, Cleanup::Unverifiable { ref reason, .. } if reason.contains("synthetic waitid EPERM") && !reason.contains("no longer waitable")),
        "failed waitability inspection must preserve original reason: {outcome:?}"
    );

    // 6. WaitError preserves teardown Cleanup, exit status, and reap_error across io::Error
    //    boundaries, and omits cleanup when no session sweep ran.
    let wrapped = io::Error::other(WaitError {
        source: io::Error::from_raw_os_error(libc::ECHILD),
        cleanup: Some(Cleanup::Unverifiable {
            reason: "leader process is no longer waitable".into(),
            pids: vec![901],
        }),
        exit_code: Some(0),
        signal: None,
        reap_error: Some("No child processes (os error 10)".into()),
    });
    let detail = wait_error_detail(&wrapped).expect("WaitError must downcast");
    assert_eq!(detail.exit_code, Some(0));
    assert!(matches!(detail.cleanup, Some(Cleanup::Unverifiable { ref pids, .. }) if pids == &[901]));
    assert!(detail.reap_error.as_deref().is_some_and(|r| r.contains("No child processes")));
    assert!(wrapped.to_string().contains("cleanup could not be confirmed"), "{wrapped}");
    assert!(wrapped.to_string().contains("child reap failed"), "{wrapped}");

    // 7. S2: skipped sweep on ordinary exit omits cleanup from WaitError; nonblocking reap
    //    error is retained and marks cleanup Unverifiable; waitid inspection error (non-ECHILD)
    //    skips numeric signalling without clearing waitable or suppressing reap.
    assert_eq!(classify_waitid_error(&io::Error::from_raw_os_error(libc::ECHILD)), Waitability::Lost);
    assert!(matches!(
        classify_waitid_error(&io::Error::from_raw_os_error(libc::EINVAL)),
        Waitability::InspectionFailed(_)
    ));
    let child = Command::new("true").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let mut owned = OwnedChild::new(child);
    owned.finish_reap();
    assert!(owned.status.is_some(), "ordinary child should reap cleanly");
    assert!(!owned.cleanup_ran, "ordinary completion without sweep must not mark cleanup_ran");
    let pipe_err = wrap_wait_error(io::Error::other("pipe read failed"), &owned);
    let pipe_detail = wait_error_detail(&pipe_err).expect("exit status preserved in WaitError");
    assert_eq!(pipe_detail.exit_code, Some(0));
    assert_eq!(pipe_detail.cleanup, None, "skipped sweep must omit cleanup rather than claim Confirmed");
    assert_eq!(pipe_detail.reap_error, None);

    let child2 = Command::new("true").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let mut owned2 = OwnedChild::new(child2);
    owned2.record_waitability_failure(Waitability::InspectionFailed("EINVAL".into()));
    assert!(owned2.waitable, "waitid inspection error must NOT clear waitable or suppress reaping");
    assert!(matches!(owned2.cleanup, Cleanup::Unverifiable { ref pids, .. } if pids == &[owned2.pid]));
    owned2.finish_reap();
    assert!(owned2.status.is_some(), "child must still be reaped after waitid inspection failure");

    let child3 = Command::new("true").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let mut owned3 = OwnedChild::new(child3);
    let reaped = owned3.try_reap_with(|_| Err(io::Error::from_raw_os_error(libc::EINVAL)));
    assert!(!reaped, "non-ECHILD reap error must return false so retry/handoff runs");
    assert!(owned3.teardown == Teardown::Active, "non-ECHILD reap error must not mark child terminated");
    assert!(owned3.child.is_some(), "non-ECHILD reap error must keep child handle owned");
    assert!(owned3.reap_error.is_some(), "reap error must be retained");
    assert!(matches!(owned3.cleanup, Cleanup::Unverifiable { ref pids, .. } if pids == &[owned3.pid]));
    let reap_wrapped = wrap_wait_error(io::Error::other("wait failed"), &owned3);
    let reap_detail = wait_error_detail(&reap_wrapped).unwrap();
    assert!(reap_detail.reap_error.is_some());
    assert!(matches!(reap_detail.cleanup, Some(Cleanup::Unverifiable { .. })));
    owned3.finish_reap();
    assert!(owned3.status.is_some(), "retained child handle must still be reapable on retry");
}

#[test]
fn end_session_never_excludes_helper_group_descendants_or_reused_helper_pid() {
    use crate::procinfo::{Process, SessionScan};
    use crate::stopping::SessionSignal;
    let helper = Process { pid: 500, parent: 1, group: 500, started: 1000 };
    let descendant_in_helper_group = Process { pid: 501, parent: 100, group: 500, started: 1001 };
    let reused_helper_pid = Process { pid: 500, parent: 100, group: 600, started: 2000 };
    let clean = |members: Vec<Process>| Ok(SessionScan { members, incomplete: None, unreadable_pids: Vec::new() });

    // 1. A descendant sharing the helper's process group is NOT excluded and reports Unverifiable.
    let outcome = end_session_with(
        Some(&helper),
        Duration::from_secs(1),
        || Waitability::Waitable,
        |_| clean(vec![helper.clone(), descendant_in_helper_group.clone()]),
        |p, _| {
            assert_eq!(p.pid, 501);
            SessionSignal::Unbound("process shares the in-session helper's process group".into())
        },
    );
    assert!(
        matches!(outcome, Cleanup::Unverifiable { ref pids, .. } if pids == &[501]),
        "descendant in helper group was wrongly excluded and confirmed: {outcome:?}"
    );

    // 2. A live process reusing a dead helper's numeric PID (different start time) is NOT excluded.
    let mut signalled = Vec::new();
    let mut pass = 0;
    let outcome = end_session_with(
        Some(&helper),
        Duration::from_secs(1),
        || Waitability::Waitable,
        |_| {
            pass += 1;
            if pass == 1 { clean(vec![reused_helper_pid.clone()]) } else { clean(Vec::new()) }
        },
        |p, _| {
            signalled.push(p.pid);
            SessionSignal::Delivered
        },
    );
    assert_eq!(outcome, Cleanup::Confirmed);
    assert_eq!(signalled, vec![500], "reused helper PID with different start time must be signalled");

    // 3. The identified helper itself (same PID and start time) is excluded cleanly.
    let outcome = end_session_with(
        Some(&helper),
        Duration::from_secs(1),
        || Waitability::Waitable,
        |_| clean(vec![helper.clone()]),
        |_, _| panic!("identified helper must not be signalled"),
    );
    assert_eq!(outcome, Cleanup::Confirmed);

    // 4. An incomplete scan still signals visible bound members, then reports Unverifiable
    //    (never Confirmed) with the unreadable PID.
    let visible_worker = Process { pid: 701, parent: 100, group: 701, started: 7010 };
    let mut signalled = Vec::new();
    let mut pass = 0;
    let outcome = end_session_with(
        None,
        Duration::from_secs(1),
        || Waitability::Waitable,
        |_| {
            pass += 1;
            Ok(SessionScan {
                members: if pass == 1 { vec![visible_worker.clone()] } else { Vec::new() },
                incomplete: Some("live process 702 in session 100 could not be inspected".into()),
                unreadable_pids: vec![702],
            })
        },
        |p, _| {
            signalled.push(p.pid);
            SessionSignal::Delivered
        },
    );
    assert_eq!(signalled, vec![701], "visible bound member must still be signalled despite partial scan");
    assert!(
        matches!(outcome, Cleanup::Unverifiable { ref pids, ref reason } if pids == &[702] && reason.contains("702")),
        "incomplete scan must report Unverifiable, not Confirmed: {outcome:?}"
    );
}

/// S1 regression: standalone missing exit status / reap failure must propagate as a wrapped
/// post-spawn `WaitError` on `capture_redacted`, `run_with_deadline`, and `run_attached`
/// (never returning `Ok` with `exit_code: None, signal: None` or a fake `SIGKILL`), while
/// retaining `timed_out: true` when the deadline had already fired.
#[test]
fn standalone_reap_failure_propagates_as_wait_error_across_capture_deadline_and_attached() {
    passes_alone("standalone_reap_failure_boundaries");
}

#[test]
#[ignore = "run by standalone_reap_failure_propagates_as_wait_error_across_capture_deadline_and_attached"]
fn standalone_reap_failure_boundaries() {
    let Some(_dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    forwarder().unwrap();

    // 1. `capture_redacted`: wrapper exits cleanly, then loses waitability before consuming
    //    reap -> MUST return `Err` with `WaitError` (never `Ok` with `exit_code: None`).
    let pid_slot = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let pid_for_spawn = pid_slot.clone();
    let pid_for_retire = pid_slot.clone();
    at_stage(Stage::Retiring, move || {
        let pid = pid_for_retire.load(std::sync::atomic::Ordering::SeqCst) as libc::pid_t;
        let mut raw = 0;
        // SAFETY: reaping our own already-exited test child out-of-band before retire().
        assert_eq!(unsafe { libc::waitpid(pid, &mut raw, 0) }, pid);
    });
    let captured = {
        let _hook = on_next_spawn(Box::new(move |pid| {
            pid_for_spawn.store(pid, std::sync::atomic::Ordering::SeqCst);
        }));
        capture_redacted(&mut Command::new("true"), Duration::from_secs(10), 1024, None)
    };
    let err = captured.err().expect("capture_redacted must not return Ok when exit status is missing");
    let detail = wait_error_detail(&err).expect("capture_redacted reap failure must be wrapped in WaitError");
    assert!(detail.cleanup.as_ref().is_some_and(|c| !c.confirmed()), "{detail:?}");

    // 2. `run_with_deadline`: wrapper exits cleanly, then loses waitability before consuming
    //    reap -> MUST return `Err` with `WaitError`.
    let pid_slot = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let pid_for_spawn = pid_slot.clone();
    let pid_for_retire = pid_slot.clone();
    at_stage(Stage::Retiring, move || {
        let pid = pid_for_retire.load(std::sync::atomic::Ordering::SeqCst) as libc::pid_t;
        let mut raw = 0;
        // SAFETY: reaping our own already-exited test child out-of-band before retire().
        assert_eq!(unsafe { libc::waitpid(pid, &mut raw, 0) }, pid);
    });
    let deadline_run = {
        let _hook = on_next_spawn(Box::new(move |pid| {
            pid_for_spawn.store(pid, std::sync::atomic::Ordering::SeqCst);
        }));
        run_with_deadline(&mut Command::new("true"), Duration::from_secs(10))
    };
    let err = deadline_run.expect_err("run_with_deadline must not return Ok when exit status is missing");
    let detail = wait_error_detail(&err).expect("run_with_deadline reap failure must be wrapped in WaitError");
    assert!(detail.cleanup.as_ref().is_some_and(|c| !c.confirmed()), "{detail:?}");

    // 3. `run_attached`: wrapper exits cleanly, then loses waitability before consuming reap
    //    -> MUST return `Err` with `WaitError` (never fabricate `SIGKILL`).
    let pid_slot = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let pid_for_spawn = pid_slot.clone();
    let pid_for_retire = pid_slot.clone();
    at_stage(Stage::Retiring, move || {
        let pid = pid_for_retire.load(std::sync::atomic::Ordering::SeqCst) as libc::pid_t;
        let mut raw = 0;
        // SAFETY: reaping our own already-exited test child out-of-band before retire().
        assert_eq!(unsafe { libc::waitpid(pid, &mut raw, 0) }, pid);
    });
    let attached = {
        let _hook = on_next_spawn(Box::new(move |pid| {
            pid_for_spawn.store(pid, std::sync::atomic::Ordering::SeqCst);
        }));
        run_attached(&mut Command::new("true"))
    };
    let err = attached.expect_err("run_attached must not fabricate SIGKILL when exit status is missing");
    assert!(wait_error_detail(&err).is_some(), "run_attached post-spawn failure must be wrapped in WaitError: {err}");

    // 4. Standalone consuming-wait (`try_reap`) non-ECHILD failure on both attempts hands the
    //    child off to the background reaper and propagates post-spawn `WaitError` with
    //    `reap_error` on `capture_redacted`, `run_with_deadline` and `run_attached`.
    {
        let mut q = TEST_REAP_ERRORS.lock().unwrap();
        q.push_back(libc::EINVAL);
        q.push_back(libc::EINVAL);
    }
    let err = capture_redacted(&mut Command::new("true"), Duration::from_secs(10), 1024, None)
        .err()
        .expect("standalone try_reap error must fail capture_redacted as WaitError");
    let detail = wait_error_detail(&err).expect("standalone reap error must be wrapped in WaitError");
    assert!(detail.reap_error.is_some(), "reap_error must be attached: {detail:?}");
    assert!(detail.cleanup.as_ref().is_some_and(|c| !c.confirmed()), "{detail:?}");

    {
        let mut q = TEST_REAP_ERRORS.lock().unwrap();
        q.push_back(libc::EINVAL);
        q.push_back(libc::EINVAL);
    }
    let err = run_with_deadline(&mut Command::new("true"), Duration::from_secs(10))
        .expect_err("standalone try_reap error must fail run_with_deadline as WaitError");
    let detail = wait_error_detail(&err).expect("standalone reap error must be wrapped in WaitError");
    assert!(detail.reap_error.is_some(), "reap_error must be attached: {detail:?}");
    assert!(detail.cleanup.as_ref().is_some_and(|c| !c.confirmed()), "{detail:?}");

    {
        let mut q = TEST_REAP_ERRORS.lock().unwrap();
        q.push_back(libc::EINVAL);
        q.push_back(libc::EINVAL);
    }
    let err = run_attached(&mut Command::new("true")).expect_err("standalone try_reap error must fail run_attached as WaitError");
    let detail = wait_error_detail(&err).expect("standalone reap error must be wrapped in WaitError");
    assert!(detail.reap_error.is_some(), "reap_error must be attached: {detail:?}");
    assert!(detail.cleanup.as_ref().is_some_and(|c| !c.confirmed()), "{detail:?}");

    // 5. When the deadline already fired, retain `timed_out: true` and carry `reap_error`
    //    alongside `cleanup` on both `capture_redacted` and `run_with_deadline`.
    {
        let mut q = TEST_REAP_ERRORS.lock().unwrap();
        q.push_back(libc::EINVAL);
        q.push_back(libc::EINVAL);
    }
    let timed_cap = capture_redacted(Command::new("sleep").arg("30"), Duration::from_millis(50), 1024, None)
        .expect("timed-out capture with reap failure must retain timed_out");
    assert!(timed_cap.timed_out);
    assert!(timed_cap.reap_error.is_some(), "timed-out capture must carry reap_error");
    assert!(!timed_cap.cleanup.confirmed(), "{:?}", timed_cap.cleanup);

    {
        let mut q = TEST_REAP_ERRORS.lock().unwrap();
        q.push_back(libc::EINVAL);
        q.push_back(libc::EINVAL);
    }
    let timed_dl = run_with_deadline(Command::new("sleep").arg("30"), Duration::from_millis(50))
        .expect("timed-out run_with_deadline with reap failure must retain timed_out");
    assert!(timed_dl.timed_out);
    assert!(timed_dl.reap_error.is_some(), "timed-out run_with_deadline must carry reap_error");
    assert!(!timed_dl.cleanup.confirmed(), "{:?}", timed_dl.cleanup);
}

#[cfg(target_os = "linux")]
#[test]
fn linux_sigchld_ignore_auto_reap_hits_echild_and_skips_signalling() {
    passes_alone("linux_sigchld_auto_reap_echild");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "run by linux_sigchld_ignore_auto_reap_hits_echild_and_skips_signalling"]
fn linux_sigchld_auto_reap_echild() {
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    let pid_file = dir.join("sleeper");
    let go = dir.join("go");
    fifo(&go);
    let release = dir.join("release");
    let guard = ReleaseOnDrop(release.clone());
    let mut command = Command::new("sh");
    command
        .args([
            "-c",
            r#"(i=0; while [ ! -e "$3" ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done) & echo $! >"$1.tmp" && mv "$1.tmp" "$1"; read _ <"$2"; exit 0"#,
            "sh",
        ])
        .arg(&pid_file)
        .arg(&go)
        .arg(&release)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let pending = own_session(&mut command, false, None).unwrap();
    let child = command.spawn().unwrap();
    let mut owned = OwnedChild::leading_session(child, pending);
    wait_for("background sleeper pid", || pid_file.exists());
    let sleeper_pid = pid_in(&pid_file).unwrap();
    // Set SIGCHLD = SIG_IGN after spawn so Linux auto-reaps the leader as soon as it exits.
    // SAFETY: isolated child test process.
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) };
    std::fs::write(&go, "\n").unwrap();
    wait_for("auto-reaped leader to hit ECHILD", || matches!(owned.check_exited(), Err(ref e) if e.raw_os_error() == Some(libc::ECHILD)));
    assert!(!owned.waitable);
    owned.terminate();
    std::thread::sleep(Duration::from_millis(100));
    let survived = alive(sleeper_pid);
    guard.finish(sleeper_pid as u32);
    assert!(survived, "numeric group or session signal ran after Linux auto-reap ECHILD");
}

/// Freshly `exec`'d Linux main-thread constructor for the zombie-leader + live-sibling-thread
/// fixture: runs on the real thread-group leader (`gettid() == getpid()`) before `main()` or
/// `libtest` creates any threads, using only `libc` calls (no `fork()` from a multithreaded
/// test harness). Returns immediately unless `STACK_ZOMBIE_WORKER_READY` is set.
#[cfg(target_os = "linux")]
#[used]
#[link_section = ".init_array"]
static LINUX_ZOMBIE_WORKER_CTOR: extern "C" fn() = linux_zombie_leader_worker_ctor;

#[cfg(target_os = "linux")]
static ZOMBIE_SIBLING_RELEASE: std::sync::atomic::AtomicPtr<libc::c_char> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());
#[cfg(target_os = "linux")]
static ZOMBIE_SIBLING_MARKER: std::sync::atomic::AtomicPtr<libc::c_char> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());
#[cfg(target_os = "linux")]
static ZOMBIE_SIBLING_PIPE_W: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[cfg(target_os = "linux")]
extern "C" fn linux_zombie_sibling_entry(_: *mut libc::c_void) -> *mut libc::c_void {
    use std::sync::atomic::Ordering::SeqCst;
    let wfd = ZOMBIE_SIBLING_PIPE_W.load(SeqCst);
    let release = ZOMBIE_SIBLING_RELEASE.load(SeqCst);
    let marker = ZOMBIE_SIBLING_MARKER.load(SeqCst);
    // SAFETY: pure libc calls in dedicated freshly exec'd helper process.
    unsafe {
        let b = 1u8;
        let _ = libc::write(wfd, std::ptr::addr_of!(b).cast(), 1);
        libc::close(wfd);
        let mut start: libc::timespec = std::mem::zeroed();
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut start);
        let step = libc::timespec { tv_sec: 0, tv_nsec: 10_000_000 };
        loop {
            if libc::access(release, libc::F_OK) == 0 {
                let fd = libc::open(marker, libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC, 0o644);
                if fd >= 0 {
                    let msg = b"wrote\n";
                    let _ = libc::write(fd, msg.as_ptr().cast(), msg.len());
                    libc::close(fd);
                }
                break;
            }
            let mut now: libc::timespec = std::mem::zeroed();
            libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now);
            if now.tv_sec.saturating_sub(start.tv_sec) >= 60 {
                break;
            }
            libc::nanosleep(&step, std::ptr::null_mut());
        }
        libc::_exit(0);
    }
}

#[cfg(target_os = "linux")]
extern "C" fn linux_zombie_leader_worker_ctor() {
    use std::sync::atomic::Ordering::SeqCst;
    // SAFETY: pure libc initialization check; returns immediately unless env vars are set.
    unsafe {
        let ready = libc::getenv(c"STACK_ZOMBIE_WORKER_READY".as_ptr());
        if ready.is_null() {
            return;
        }
        let release = libc::getenv(c"STACK_ZOMBIE_WORKER_RELEASE".as_ptr());
        let marker = libc::getenv(c"STACK_ZOMBIE_WORKER_MARKER".as_ptr());
        let ready_tmp = libc::getenv(c"STACK_ZOMBIE_WORKER_READY_TMP".as_ptr());
        if release.is_null() || marker.is_null() || ready_tmp.is_null() {
            libc::_exit(90);
        }
        if libc::setpgid(0, 0) != 0 {
            libc::_exit(91);
        }
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
        let pid = libc::getpid();
        let tid = libc::syscall(libc::SYS_gettid) as libc::pid_t;
        if tid != pid {
            libc::_exit(92);
        }
        let mut fds = [0 as libc::c_int; 2];
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            libc::_exit(93);
        }
        ZOMBIE_SIBLING_RELEASE.store(release, SeqCst);
        ZOMBIE_SIBLING_MARKER.store(marker, SeqCst);
        ZOMBIE_SIBLING_PIPE_W.store(fds[1], SeqCst);
        let mut thread: libc::pthread_t = std::mem::zeroed();
        if libc::pthread_create(&mut thread, std::ptr::null(), linux_zombie_sibling_entry, std::ptr::null_mut()) != 0 {
            libc::_exit(94);
        }
        let mut byte = 0u8;
        let _ = libc::read(fds[0], std::ptr::addr_of_mut!(byte).cast(), 1);
        libc::close(fds[0]);

        // Format "<pid> <pgid> <sid>\n" on the stack without touching Rust's allocator.
        fn push_i32(buf: &mut [u8], pos: &mut usize, mut n: i32) {
            if n < 0 {
                buf[*pos] = b'-';
                *pos += 1;
                n = -n;
            }
            let mut tmp = [0u8; 16];
            let mut len = 0;
            if n == 0 {
                tmp[0] = b'0';
                len = 1;
            } else {
                while n > 0 {
                    tmp[len] = b'0' + (n % 10) as u8;
                    n /= 10;
                    len += 1;
                }
            }
            while len > 0 {
                len -= 1;
                buf[*pos] = tmp[len];
                *pos += 1;
            }
        }
        let mut line = [0u8; 64];
        let mut pos = 0;
        push_i32(&mut line, &mut pos, pid);
        line[pos] = b' ';
        pos += 1;
        push_i32(&mut line, &mut pos, libc::getpgrp());
        line[pos] = b' ';
        pos += 1;
        push_i32(&mut line, &mut pos, libc::getsid(0));
        line[pos] = b'\n';
        pos += 1;
        let fd = libc::open(ready_tmp, libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC, 0o644);
        if fd < 0 {
            libc::_exit(95);
        }
        let _ = libc::write(fd, line.as_ptr().cast(), pos);
        libc::close(fd);
        if libc::rename(ready_tmp, ready) != 0 {
            libc::_exit(96);
        }
        // Exit ONLY the thread-group leader thread so `/proc/<pid>/stat` shows state `Z`
        // while the sibling thread remains alive (`num_threads >= 2`).
        libc::syscall(libc::SYS_exit, 0);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn linux_zombie_leader_with_live_sibling_thread_is_killed_on_timeout() {
    passes_alone("linux_zombie_leader_live_sibling_outer");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "run by linux_zombie_leader_with_live_sibling_thread_is_killed_on_timeout"]
fn linux_zombie_leader_live_sibling_outer() {
    let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
    let ready = dir.join("ready");
    let ready_tmp = dir.join("ready.tmp");
    let release = dir.join("release");
    let marker = dir.join("marker");
    let _release_guard = ReleaseOnDrop(release.clone());
    let exe = std::env::current_exe().unwrap();
    let cancel = Cancel::new();
    let cancel_runner = cancel.clone();
    let ready_arg = ready.clone();
    let ready_tmp_arg = ready_tmp.clone();
    let release_arg = release.clone();
    let marker_arg = marker.clone();
    let runner = std::thread::spawn(move || {
        let _scope = cancellation_scope(Some(cancel_runner));
        let mut cmd = Command::new("sh");
        cmd.args(["-c", r#""$1" </dev/null >/dev/null 2>&1 & exec sleep 30"#, "sh"])
            .arg(&exe)
            .env("STACK_ZOMBIE_WORKER_READY", &ready_arg)
            .env("STACK_ZOMBIE_WORKER_READY_TMP", &ready_tmp_arg)
            .env("STACK_ZOMBIE_WORKER_RELEASE", &release_arg)
            .env("STACK_ZOMBIE_WORKER_MARKER", &marker_arg);
        capture_redacted(&mut cmd, Duration::from_secs(30), 1024, None).unwrap()
    });
    wait_for("threaded worker to report PID/PGID/SID", || ready.exists());
    let (worker_pid, worker_pgid, leader_sid) = parse_pid_pgid_sid(&ready);
    assert_eq!(worker_pgid, worker_pid, "worker must lead its own secondary group");
    assert_ne!(worker_pgid, leader_sid, "worker must be outside leader's primary group");
    // Wait until the main thread has actually entered state Z while its sibling thread lives.
    wait_for("thread-group leader to enter state Z with live sibling thread", || {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{worker_pid}/stat")) else {
            return false;
        };
        let Some(after) = stat.rfind(')').and_then(|i| stat.get(i + 2..)) else {
            return false;
        };
        let fields: Vec<&str> = after.split(' ').collect();
        fields.first() == Some(&"Z") && fields.get(17).and_then(|s| s.parse::<u64>().ok()).is_some_and(|n| n >= 2)
    });
    // While the sibling thread lives behind the zombie leader, procinfo MUST see it as live.
    assert!(crate::procinfo::process(worker_pid).is_some(), "zombie leader with live sibling thread must not be dropped by procinfo::process");
    assert_eq!(crate::procinfo::liveness(worker_pid), crate::procinfo::Liveness::Running);
    // Trigger cancellation/sweep while the zombie leader + live sibling thread is active.
    cancel.cancel();
    let out = runner.join().unwrap();
    assert!(out.timed_out, "cancelled run should report timed_out");
    assert_eq!(out.cleanup, Cleanup::Confirmed, "session sweep should kill the live thread group before confirming");
    // Check disappearance BEFORE releasing the survivor gate (never kill a recorded PID).
    let liveness_before_release = crate::procinfo::liveness(worker_pid);
    assert!(!marker.exists(), "marker written before gate release");
    std::fs::write(&release, "go\n").unwrap();
    if liveness_before_release != crate::procinfo::Liveness::Gone {
        // Give a surviving sibling thread a chance to write its marker and exit cleanly.
        let end = Instant::now() + Duration::from_secs(2);
        while !marker.exists() && crate::procinfo::liveness(worker_pid) != crate::procinfo::Liveness::Gone && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let marker_written = marker.exists();
    assert_eq!(
        liveness_before_release,
        crate::procinfo::Liveness::Gone,
        "live sibling thread behind zombie leader survived sweep (marker_written={marker_written})"
    );
    assert!(!marker_written, "live sibling thread behind zombie leader survived sweep and wrote marker after response");
}

#[test]
fn timeout_terminates_descendants_without_waiting_for_their_pipes() {
    let start = Instant::now();
    let out = capture(
        Command::new("sh").args(["-c", "sleep 20 & echo $!; wait"]),
        Duration::from_millis(200),
        1024,
    )
    .unwrap();
    assert!(out.timed_out);
    assert!(start.elapsed() < Duration::from_secs(2));
    let pid = out.stdout.trim().parse::<u32>().unwrap();
    assert!(ends_soon(pid), "descendant {pid} survived timeout");
}

#[test]
fn successful_parent_cannot_leave_output_capture_waiting_on_background_children() {
    let start = Instant::now();
    let out = capture(
        Command::new("sh").args(["-c", "sleep 20 & echo done"]),
        Duration::from_secs(1),
        1024,
    )
    .unwrap();
    assert_eq!(out.exit_code, Some(0));
    assert_eq!(out.stdout.trim(), "done");
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[test]
fn large_stdout_and_stderr_are_drained_but_only_their_tails_are_retained() {
    let out = capture(Command::new("sh").args(["-c", "head -c 262144 /dev/zero; printf stdout-end; head -c 262144 /dev/zero >&2; printf stderr-end >&2"]), Duration::from_secs(5), 4096).unwrap();
    assert_eq!(out.exit_code, Some(0));
    assert!(out.stdout.starts_with("…[truncated]…"));
    assert!(out.stdout.ends_with("stdout-end"));
    assert!(out.stderr.ends_with("stderr-end"));
    assert!(out.stdout.len() < 4200 && out.stderr.len() < 4200);
}

#[test]
fn truncation_of_each_stream_and_its_full_size_are_reported() {
    let out = capture(Command::new("sh").args(["-c", "head -c 5000 /dev/zero; printf short >&2"]), Duration::from_secs(5), 4096).unwrap();
    assert!(out.stdout_truncated && !out.stderr_truncated);
    assert_eq!((out.stdout_bytes, out.stderr_bytes), (5000, 5));
    let out = capture(Command::new("sh").args(["-c", "head -c 5000 /dev/zero >&2"]), Duration::from_secs(5), 4096).unwrap();
    assert!(!out.stdout_truncated && out.stderr_truncated);
    assert_eq!(out.stderr_bytes, 5000);
    assert!(out.stderr.starts_with(TRUNCATED));
}

#[test]
fn output_and_exit_code_of_a_short_command_are_complete() {
    let out = capture(
        Command::new("sh").args([
            "-c",
            "for i in 1 2 3; do echo $i; done; echo err >&2; exit 3",
        ]),
        Duration::from_secs(5),
        1024,
    )
    .unwrap();
    assert_eq!(
        (out.exit_code, out.stdout.as_str(), out.stderr.as_str()),
        (Some(3), "1\n2\n3\n", "err\n")
    );
}

#[test]
fn timeout_still_applies_after_a_command_closes_its_pipes() {
    let start = Instant::now();
    let out = capture(
        Command::new("sh").args(["-c", "exec >/dev/null 2>&1; sleep 20"]),
        Duration::from_millis(200),
        1024,
    )
    .unwrap();
    assert!(
        out.timed_out && start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
}

fn redactor(pairs: &[(&str, &str)]) -> Redactor {
    let mut r = Redactor::default();
    for (key, value) in pairs {
        r.add(key, value.as_bytes());
    }
    r
}

/// `text` fed to a stream in pieces of `size` bytes.
fn streamed(r: &Redactor, text: &[u8], size: usize) -> Vec<u8> {
    let mut stream = r.stream();
    let mut out = Vec::new();
    for chunk in text.chunks(size.max(1)) {
        out.extend(stream.push(chunk));
    }
    out.extend(stream.finish());
    out
}

#[test]
fn values_are_replaced_wherever_the_stream_is_split() {
    let r = redactor(&[("API_TOKEN", "s3cr3t-value-0042"), ("OTHER", "another-secret")]);
    let text = "a s3cr3t-value-0042 b s3cr3t-value-0042\nanother-secret!s3cr3t-value-004";
    let expected = "a [redacted:API_TOKEN] b [redacted:API_TOKEN]\n[redacted:OTHER]!s3cr3t-value-004";
    for size in 1..=text.len() {
        assert_eq!(String::from_utf8(streamed(&r, text.as_bytes(), size)).unwrap(), expected, "chunks of {size}");
    }
    assert_eq!(r.redact(text), expected);
}

#[test]
fn overlapping_values_are_replaced_as_one_run_naming_each_key() {
    let r = redactor(&[("A", "abcdefgh"), ("B", "efghijkl")]);
    for size in 1..=12 {
        let out = String::from_utf8(streamed(&r, b"<abcdefghijkl>", size)).unwrap();
        assert_eq!(out, "<[redacted:A][redacted:B]>", "chunks of {size}");
    }
    // A value overlapping itself, and one value inside another.
    let r = redactor(&[("R", "aaaaaaaa"), ("IN", "xyz12345"), ("OUT", "--xyz12345--")]);
    assert_eq!(r.redact("aaaaaaaaaaa."), "[redacted:R].");
    assert_eq!(r.redact("(--xyz12345--)"), "([redacted:OUT][redacted:IN])");
    assert!(!r.redact("aaaaaaaaaaaaaaaaaaaaaaaa").contains("aaaaaaaa"));
}

#[test]
fn multibyte_values_and_context_are_matched_on_bytes() {
    let r = redactor(&[("K", "pässwörd✓")]);
    let text = "ü→pässwörd✓←ü".as_bytes();
    for size in 1..=text.len() {
        assert_eq!(String::from_utf8(streamed(&r, text, size)).unwrap(), "ü→[redacted:K]←ü", "chunks of {size}");
    }
}

#[test]
fn an_empty_redactor_changes_nothing() {
    let r = Redactor::default();
    assert!(r.is_empty());
    assert_eq!(r.redact("anything at all"), "anything at all");
    assert_eq!(format!("{:?}", redactor(&[("KEY", "value-never-shown")])), "Redactor { keys: [\"KEY\"] }");
}

#[test]
fn capture_redacts_both_streams_before_bounding_them() {
    let r = redactor(&[("TOKEN", "sentinel-0123456789")]);
    // The value straddles the start of the retained tail and arrives in separate writes.
    let script = "printf 'sentinel-01'; sleep 0.05; printf '23456789'; head -c 5000 /dev/zero | tr '\\0' x; \
                  printf 'sentinel-0123456789'; printf 'sentinel-0123456789' >&2";
    let out = capture_redacted(Command::new("sh").args(["-c", script]), Duration::from_secs(5), 64, Some(&r)).unwrap();
    assert!(out.stdout_truncated);
    assert!(out.stdout.ends_with("[redacted:TOKEN]"), "{}", out.stdout);
    assert_eq!(out.stderr, "[redacted:TOKEN]");
    // Exactly at the tail boundary: the redacted marker, not a fragment of the value.
    let script = "head -c 100 /dev/zero | tr '\\0' x; printf 'sentinel-0123456789'";
    let out = capture_redacted(Command::new("sh").args(["-c", script]), Duration::from_secs(5), 19, Some(&r)).unwrap();
    assert!(!out.stdout.contains("sentinel"), "{}", out.stdout);
    assert!(out.stdout.ends_with("ted:TOKEN]"), "{}", out.stdout);
}

#[test]
fn a_timed_out_capture_still_redacts_what_was_held_back() {
    let r = redactor(&[("TOKEN", "sentinel-0123456789")]);
    let out = capture_redacted(Command::new("sh").args(["-c", "printf 'x sentinel-0123456789'; sleep 20"]), Duration::from_millis(300), 1024, Some(&r)).unwrap();
    assert!(out.timed_out);
    assert_eq!(out.stdout, "x [redacted:TOKEN]");
    let out = capture_redacted(Command::new("sh").args(["-c", "printf 'x sentinel-01234'; sleep 20"]), Duration::from_millis(300), 1024, Some(&r)).unwrap();
    assert_eq!(out.stdout, "x sentinel-01234", "a partial value is released at the end");
}

/// `text` streamed in pieces of `size` through `r` into a tail of `limit`, as a captured
/// stream is.
fn sanitized(r: &Redactor, text: &[u8], size: usize, limit: usize) -> String {
    let mut sink = Sink::new(limit, Some(r));
    for chunk in text.chunks(size.max(1)) {
        sink.append(chunk);
    }
    sink.finish().text()
}

#[test]
fn a_marker_never_spells_out_the_value_it_replaces() {
    // The marker word itself: no marker can be written without it, so nothing is released.
    let r = redactor(&[("TOKEN", "redacted")]);
    assert_eq!(r.conflicts(), ["TOKEN"]);
    assert_eq!(r.redact("redacted"), "");
    assert_eq!(r.redact("anything else"), "");
    // A value equal to its key: the key is not shown.
    let r = redactor(&[("SECRETKEY", "SECRETKEY")]);
    assert!(r.conflicts().is_empty());
    assert_eq!(r.redact("x SECRETKEY y"), "x [redacted] y");
    // Values the labeled marker (or text around it) would spell out: the key is hidden.
    for value in ["[redacted:K]x", "redacted:K", "d:K]tail", "x[redacted:K"] {
        let r = redactor(&[("K", value)]);
        assert!(r.conflicts().is_empty(), "{value}");
        assert_eq!(r.redact(&format!("<{value}>")), "<[redacted]>", "{value}");
    }
    // Values any marker would spell out, with whatever the command writes around it.
    for value in ["]-starts-with-a-close", "ends-with-an-open[", "ends-in-[reda", "redacted"] {
        assert_eq!(redactor(&[("K", value)]).conflicts(), ["K"], "{value}");
    }
}

#[test]
fn a_key_naming_another_value_is_not_shown() {
    // OTHER's value is DEPLOY_KEY's name.
    let r = redactor(&[("DEPLOY_KEY", "deploy-value-123"), ("OTHER", "DEPLOY_KEY")]);
    assert!(r.conflicts().is_empty());
    assert_eq!(r.redact("deploy-value-123 DEPLOY_KEY"), "[redacted] [redacted:OTHER]");
    // A dependency fnox reports under a name that contains a granted value.
    let r = redactor(&[("DEPLOY_KEY", "LEAKVALUE9"), ("DEP_LEAKVALUE9_X", "dependency-value-9")]);
    assert_eq!(r.redact("LEAKVALUE9 dependency-value-9"), "[redacted:DEPLOY_KEY] [redacted]");
    // Names that are not variable names are never echoed into output.
    let long = "K".repeat(129);
    for key in ["dep key", "lower_case", "NEW\nLINE", "Ä", "", long.as_str()] {
        assert_eq!(redactor(&[(key, "some-long-value")]).redact("<some-long-value>"), "<[redacted]>", "{key:?}");
    }
    assert_eq!(redactor(&[(&"K".repeat(128), "some-long-value")]).redact("some-long-value"), format!("[redacted:{}]", "K".repeat(128)));
}

#[test]
fn replacing_one_value_never_writes_another_across_the_marker() {
    // B's value would be read across A's labeled marker and the text after it.
    let r = redactor(&[("A", "value-of-a-1"), ("B", "d:A]tail-xyz")]);
    assert!(r.conflicts().is_empty());
    for size in 1..=20 {
        assert_eq!(String::from_utf8(streamed(&r, b"value-of-a-1tail-xyz", size)).unwrap(), "[redacted]tail-xyz", "chunks of {size}");
    }
    // Identical values under two keys, and overlapping ones whose markers are both hidden.
    let r = redactor(&[("A", "same-value-1"), ("B", "same-value-1")]);
    assert_eq!(r.redact("<same-value-1>"), "<[redacted:A][redacted:B]>");
    let r = redactor(&[("dep a", "abcdefgh"), ("dep b", "efghijkl")]);
    assert_eq!(r.redact("<abcdefghijkl>"), "<[redacted]>");
    // The restriction is narrow: brackets, the word, and ellipses elsewhere are fine.
    for value in ["notredacted123", "[redacted]", "a]b[c-long", "pass[word]x", "tail…ends…", "[]{}()<>"] {
        assert!(redactor(&[("K", value)]).conflicts().is_empty(), "{value}");
    }
}

#[test]
fn the_truncation_notice_and_lossy_decoding_never_spell_out_a_value() {
    for value in ["truncated]…rest", "…[truncated]…x", "[truncated]", "…starts-with-an-ellipsis", "pass\u{FFFD}word"] {
        assert_eq!(redactor(&[("K", value)]).conflicts(), ["K"], "{value}");
    }
    // What those values guard against: inserted text completing what the command wrote.
    let r = redactor(&[("K", "value-long-enough")]);
    assert_eq!(sanitized(&r, b"xxxxtruncated]\xe2\x80\xa6rest", 4, 17), "…[truncated]…truncated]…rest");
    assert_eq!(sanitized(&r, b"pass\xffword", 3, 1024), "pass\u{FFFD}word");
}

#[test]
fn no_value_survives_any_split_or_bound() {
    // Value sets around markers, keys, the notice and invalid bytes; inputs are random
    // sequences of values, their pieces, and the text stack inserts.
    let sets: &[&[(&str, &str)]] = &[
        &[("A", "value-of-a-1"), ("B", "d:A]tail-xyz")],
        &[("SECRETKEY", "SECRETKEY"), ("OTHER", "SECRETKEY-2")],
        &[("DEPLOY_KEY", "deploy-value-123"), ("OTHER", "DEPLOY_KEY")],
        &[("A", "same-value-1"), ("B", "same-value-1"), ("C", "value-1same")],
        &[("R", "aaaaaaaa"), ("IN", "xyz12345"), ("OUT", "--xyz12345--")],
        &[("dep a", "abcdefgh"), ("dep b", "efghijkl"), ("K", "hijk[]{}")],
        &[("K", "pässwörd✓"), ("L", "mid…ellipsis…")],
    ];
    let mut seed: u64 = 0x5eed;
    let mut next = |n: usize| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) as usize % n
    };
    let mut checked = 0;
    for set in sets {
        let r = redactor(set);
        assert!(r.conflicts().is_empty(), "{set:?}");
        let mut pieces: Vec<Vec<u8>> = vec![b"x".to_vec(), b"\xff".to_vec(), b"\xe2".to_vec(), TRUNCATED.into(), REDACTED.into(), b"]".to_vec(), b"[".to_vec()];
        for (key, value) in *set {
            let marker = format!("[redacted:{key}]");
            for text in [value.as_bytes(), marker.as_bytes()] {
                pieces.push(text.to_vec());
                pieces.push(text[..text.len() / 2].to_vec());
                pieces.push(text[text.len() / 2..].to_vec());
            }
        }
        for _ in 0..400 {
            let input: Vec<u8> = (0..1 + next(6)).flat_map(|_| pieces[next(pieces.len())].clone()).collect();
            for (size, limit) in [(1, 1 << 20), (3, 7), (5, 13), (64, 24), (2, 40), (input.len(), 1 << 20)] {
                let out = sanitized(&r, &input, size, limit);
                for (_, value) in *set {
                    assert!(!out.contains(value), "{set:?} {:?} chunks of {size}, limit {limit}: {out:?}", String::from_utf8_lossy(&input));
                }
                checked += 1;
            }
        }
    }
    assert_eq!(checked, sets.len() * 400 * 6);
}

#[test]
fn a_redactor_with_conflicts_runs_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let ran = dir.path().join("ran");
    let r = redactor(&[("SAFE", "safe-value-1"), ("TOKEN", "redacted")]);
    assert_eq!(r.conflicts(), ["TOKEN"]);
    let e = capture_redacted(Command::new("touch").arg(&ran), Duration::from_secs(5), 1024, Some(&r)).err().unwrap();
    assert!(!e.to_string().contains("safe-value-1") && !e.to_string().contains("redacted\""), "{e}");
    assert!(!ran.exists(), "the command ran");
}

#[test]
fn the_bound_applies_to_the_sanitized_stream() {
    let r = redactor(&[("A", "value-of-a-1"), ("B", "d:A]tail-xyz")]);
    // Each value is shorter than its replacement: 1000 of them still fit the bound.
    let script = "i=0; while [ $i -lt 1000 ]; do printf 'value-of-a-1tail-xyz'; printf 'value-of-a-1tail-xyz' >&2; i=$((i+1)); done";
    let out = capture_redacted(Command::new("sh").args(["-c", script]), Duration::from_secs(10), 100, Some(&r)).unwrap();
    assert!(out.stdout_truncated);
    for stream in [&out.stdout, &out.stderr] {
        assert_eq!(stream.len(), TRUNCATED.len() + 100, "{stream}");
        assert!(stream.ends_with("[redacted]tail-xyz") && !stream.contains("d:A]tail-xyz") && !stream.contains("value-of-a-1"), "{stream}");
    }
    // Every cut of the tail, including inside a marker.
    for limit in 1..=40 {
        let out = capture_redacted(Command::new("sh").args(["-c", "printf 'xx value-of-a-1tail-xyz' | tee /dev/stderr"]), Duration::from_secs(5), limit, Some(&r)).unwrap();
        for stream in [&out.stdout, &out.stderr] {
            let body = stream.strip_prefix(TRUNCATED).unwrap_or(stream);
            assert!(body.len() <= limit && !stream.contains("d:A]tail-xyz") && !stream.contains("value-of-a-1"), "{limit}: {stream}");
        }
    }
    // A timed-out capture releases what it held back the same way.
    let out = capture_redacted(Command::new("sh").args(["-c", "printf 'value-of-a-1tail-xyz'; sleep 20"]), Duration::from_millis(300), 1024, Some(&r)).unwrap();
    assert!(out.timed_out);
    assert_eq!(out.stdout, "[redacted]tail-xyz");
}

#[test]
fn a_wait_for_a_child_ends_when_it_exits_and_leaves_it_to_be_reaped() {
    let mut child = Command::new("sh").args(["-c", "sleep 0.2"]).spawn().unwrap();
    let mut watch = ExitWatch::new(child.id());
    let start = Instant::now();
    // Far longer than the child runs: only its exit can end this in time.
    watch.wait(Duration::from_secs(60));
    assert!(start.elapsed() < Duration::from_secs(30), "waited {:?}", start.elapsed());
    assert!(exited(&child).unwrap());
    assert!(child.wait().unwrap().success());
    // Nothing is left to wake a later wait, which is then the plain sleep it replaces.
    let start = Instant::now();
    watch.wait(Duration::from_millis(50));
    assert!(start.elapsed() >= Duration::from_millis(50));
}

#[test]
fn a_live_log_releases_decided_lines_and_holds_multiline_secret_prefixes() {
    let r = redactor(&[("A", "a_long_value_split\nacross_a_newline"), ("B", "second-value")]);
    let mut s = r.stream();
    assert_eq!(s.push(b"on\n"), b"on\n");
    assert_eq!(s.push(b"more: a_long_value_split\n"), b"more: ");
    assert_eq!(s.push(b"across_a_newline and second-value\n"), b"[redacted:A] and [redacted:B]\n");
    let input = b"hello a_long_value_split\n".as_slice().chain(b"across_a_newline.".as_slice());
    let mut out = String::new();
    r.reader(input).read_to_string(&mut out).unwrap();
    assert_eq!(out, "hello [redacted:A].");
}
