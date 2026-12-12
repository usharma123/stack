//! The signal dispatcher owns forwarding and deferred termination. It must be
//! able to finish even when a launcher, an exiting caller or a writer stalls.

use super::*;
use std::collections::BTreeSet;
use std::io::Write;
use std::os::fd::{AsRawFd, IntoRawFd, OwnedFd};
use std::sync::atomic::Ordering::SeqCst;
use std::sync::MutexGuard;

/// Keep the write ends for the lifetime of the signal handlers. Prepare both
/// pipes before starting the thread and never install a blocking handler.
pub(super) fn forwarder() -> io::Result<()> {
    static STARTED: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
    STARTED.get_or_init(|| start().map_err(|e| e.to_string())).clone().map_err(io::Error::other)
}

fn start() -> io::Result<()> {
    let (signals, report) = pipe()?;
    let (wakeups, wake) = pipe()?;
    std::thread::Builder::new().name("stack-signals".into()).spawn(move || run(signals, wakeups))?;
    WAKE.store(report.into_raw_fd(), SeqCst);
    SHUTDOWN_WAKE.store(wake.into_raw_fd(), SeqCst);
    install_forwarding(report_signal)?;
    Ok(())
}

fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    #[cfg(target_os = "macos")]
    let (read, write) = macos_pipe::make()?;
    #[cfg(not(target_os = "macos"))]
    let (read, write) = {
        use std::os::fd::FromRawFd;
        let mut fds = [-1; 2];
        // SAFETY: pipe2 initializes both descriptors on success.
        unsafe {
            os_check(libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC))?;
            (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))
        }
    };
    nonblocking(&read)?;
    nonblocking(&write)?;
    Ok((read, write))
}

fn run(signals: OwnedFd, wakeups: OwnedFd) -> ! {
    let mut record = [0u8; REPORT_SIZE];
    let mut filled = 0;
    // A handler can be paused between taking its number and writing its report.
    let mut ahead = BTreeSet::new();
    let mut shutdown: Option<Shutdown> = None;
    loop {
        if let Some(active) = shutdown {
            active.check_retirement();
        }
        let mut pfds = [
            libc::pollfd { fd: signals.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: wakeups.as_raw_fd(), events: libc::POLLIN, revents: 0 },
        ];
        let reaping = reap_one_pending();
        let timeout_ms = match shutdown {
            None if reaping => 50,
            None => -1,
            Some(active) => {
                let left = active.budget.wait_until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    continue;
                }
                left.min(SHUTDOWN_SLICE).as_millis().max(1) as i32
            }
        };
        // SAFETY: polling two owned pipe descriptors.
        if unsafe { libc::poll(pfds.as_mut_ptr(), 2, timeout_ms) } <= 0 {
            continue;
        }
        if pfds[1].revents & libc::POLLIN != 0 {
            // One nonblocking read. A continuous stream of retirements cannot
            // starve the signal pipe or the next deadline check.
            let mut scratch = [0u8; 256];
            // SAFETY: scratch is writable for its entire length.
            unsafe { libc::read(wakeups.as_raw_fd(), scratch.as_mut_ptr().cast(), scratch.len()) };
        }
        if pfds[0].revents & libc::POLLIN == 0 {
            continue;
        }
        // SAFETY: read only into the unfilled part of the local buffer.
        let n = unsafe { libc::read(signals.as_raw_fd(), record[filled..].as_mut_ptr().cast(), REPORT_SIZE - filled) };
        if n <= 0 {
            continue;
        }
        filled += n as usize;
        if filled < REPORT_SIZE {
            continue;
        }
        filled = 0;
        let signal = libc::c_int::from(record[0]);
        let arrival = u64::from_ne_bytes(record[8..].try_into().expect("eight bytes"));
        let owner = shutdown.unwrap_or_else(|| Shutdown { signal, budget: shutdown_budget(), action: Action::Default });
        #[cfg(test)]
        drop(READER_GATE.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
        shutdown = owner.dispatch(signal, arrival, &mut ahead);
    }
}

#[derive(Clone, Copy)]
struct Shutdown {
    signal: libc::c_int,
    budget: ShutdownBudget,
    action: Action,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    /// Terminate by signal as soon as eligible user commands retire.
    Default,
    /// MCP with only user commands. Let the server return normally if it can
    /// finish its replies. Otherwise exit without flushing blocked streams.
    DrainReplies,
}

type Guard = MutexGuard<'static, Registry>;

impl Shutdown {
    /// The first registry acquisition is subject to the same limit as every
    /// subsequent one. An unavailable registry cannot safely name any targets.
    fn registry(self) -> Guard {
        let Some(reg) = try_lock_registry_until(self.budget.wait_until) else {
            self.finish(None);
        };
        if Instant::now() >= self.budget.wait_until {
            self.finish(Some(reg));
        }
        reg
    }

    fn check_retirement(self) {
        if self.action == Action::DrainReplies && Instant::now() < self.budget.wait_until {
            return;
        }
        let reg = self.registry();
        for command in &reg.commands {
            if command.is_live_eligible(self.signal) {
                return;
            }
            if Instant::now() >= self.budget.wait_until {
                break;
            }
        }
        self.finish(Some(reg));
    }

    fn dispatch(self, signal: libc::c_int, arrival: u64, ahead: &mut BTreeSet<u64>) -> Option<Self> {
        let until = self.budget.wait_until;
        let mut reg = self.registry();
        let Some(decision) = decide(&mut reg.commands, arrival, signal, until) else {
            self.finish(Some(reg));
        };
        for &(group, leader) in &decision.targets {
            if Instant::now() >= until {
                self.finish(Some(reg));
            }
            forward_to_waitable(group, leader, signal, until);
        }
        // Preserve eligible reports even when a command reaped ahead of a
        // delayed or out-of-order report. Transfer each call's ownership once.
        if !decision.goes_on {
            let Registry { commands, shutdown_unconfirmed } = &mut *reg;
            for command in commands {
                if Instant::now() >= until {
                    self.finish(Some(reg));
                }
                if command.passing && command.eligible_for_signal(signal) {
                    if let Some((diag, call)) = command.unconfirmed.take() {
                        if let Some(call) = call {
                            call.mark_shutdown_owned_report();
                        }
                        shutdown_unconfirmed.push(diag);
                    }
                }
            }
        }
        let deferred = deferred_signal().is_some();
        let owes_user = decision.goes_on || decision.live_user || !reg.shutdown_unconfirmed.is_empty();
        if !owes_user && !deferred {
            drop(reg);
            self.terminate();
        }
        if owes_user {
            let _ = TERMINATION.compare_exchange(0, signal, SeqCst, SeqCst);
            if !decision.targets.is_empty() {
                PASSED_ON.fetch_add(1, SeqCst);
            }
        }
        let claim = !decision.goes_on && !deferred;
        if claim {
            // Close admissions before publishing HANDLED. Retiring commands can
            // now settle while the dispatcher keeps reading subsequent signals.
            DEFAULT_SIGNAL.store(signal, SeqCst);
        }
        ahead.insert(arrival);
        let mut boundary = HANDLED.load(SeqCst);
        while ahead.remove(&(boundary + 1)) {
            if Instant::now() >= until {
                self.finish(Some(reg));
            }
            boundary += 1;
        }
        HANDLED.store(boundary, SeqCst);
        forget_settled(&mut reg, Some(until));
        drop(reg);
        #[cfg(test)]
        if claim {
            on_shutdown_wait_start();
        }
        if claim {
            Some(Self { signal, action: Action::Default, ..self })
        } else if deferred {
            Some(self)
        } else if MCP_SERVER.load(SeqCst) {
            Some(Self { action: Action::DrainReplies, ..self })
        } else {
            None
        }
    }

    fn terminate(self) -> ! {
        match self.action {
            Action::Default => terminate_for_signal(self.signal),
            // SAFETY: the normal return path may be stuck in stdio. _exit
            // performs no flushing or locking, and retains the first signal.
            Action::DrainReplies => unsafe { libc::_exit(128 + self.signal) },
        }
    }

    /// Snapshot while holding the registry, then format and write outside it.
    /// Formatting, writer setup and completion all spend the remaining time.
    fn finish(self, reg: Option<Guard>) -> ! {
        let signal = self.signal;
        let cutoff = self.budget.cutoff.min(Instant::now() + self.budget.diagnostic);
        let busy = reg.is_none();
        let mut reports = Vec::new();
        let mut running = Vec::new();
        if let Some(mut reg) = reg {
            reports = std::mem::take(&mut reg.shutdown_unconfirmed);
            for c in &reg.commands {
                if Instant::now() >= cutoff {
                    break;
                }
                if !c.is_live_eligible(signal) {
                    continue;
                }
                #[cfg(target_os = "macos")]
                if matches!(c.phase, Phase::Launching { .. }) {
                    running.push(format!("{} (starting)", c.program));
                    continue;
                }
                running.push(if c.program.is_empty() {
                    format!("pid {}", c.group)
                } else {
                    format!("{} (pid {})", c.program, c.group)
                });
            }
        }
        let mut buf = Vec::new();
        for msg in &reports {
            if Instant::now() >= cutoff {
                break;
            }
            let _ = writeln!(buf, "stack: {msg}");
        }
        if Instant::now() < cutoff {
            if busy {
                let _ = writeln!(buf, "stack: shutdown limit elapsed after signal {signal}; cleanup could not be confirmed (process registry busy)");
            } else if !running.is_empty() {
                let _ = writeln!(buf, "stack: shutdown limit elapsed after signal {signal}; cleanup could not be confirmed for running command(s) {}", running.join(", "));
            } else if self.action == Action::DrainReplies {
                let _ = writeln!(
                    buf,
                    "stack: shutdown limit elapsed after signal {signal}; abandoning pending MCP work or replies"
                );
            }
            write_bounded_stderr(&buf, cutoff, None);
        }
        self.terminate();
    }
}

pub(super) struct Decision {
    pub(super) targets: Vec<(i32, bool)>,
    pub(super) goes_on: bool,
    live_user: bool,
}

/// Account for every command in the signal's arrival window, including commands
/// already sweeping or reaped. Only a waitable leader can be a forwarding target.
pub(super) fn decide(commands: &mut [Named], arrival: u64, signal: libc::c_int, until: Instant) -> Option<Decision> {
    let mut targets = Vec::new();
    let (mut any, mut all_passing, mut live_user) = (false, true, false);
    for command in commands {
        if Instant::now() >= until {
            return None;
        }
        if !command.received(arrival, signal) {
            continue;
        }
        any = true;
        all_passing &= command.passing;
        live_user |= command.is_live_eligible(signal);
        #[cfg(target_os = "macos")]
        if let Phase::Launching { pending, .. } = &mut command.phase {
            if let Some(next) = pending.get_mut(command.forwarded as usize) {
                *next = signal;
                command.forwarded += 1;
            }
        }
        if command.forwards() {
            command.forwarded += 1;
            targets.push((command.group, command.leader));
        }
    }
    Some(Decision { targets, goes_on: any && all_passing, live_user })
}
