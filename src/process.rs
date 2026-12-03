//! Bounded command capture with process-group cleanup on Unix, and operation deadlines.
//!
//! # Preconditions for callers on Unix
//!
//! Numeric primary-group signalling and session sweeping rely on keeping each spawned direct child
//! waitable (unreaped) until retirement finishes, which reserves its PID, primary PGID, and SID
//! from kernel reuse. Library callers must ensure:
//!
//! - **Exclusive wait ownership:** no external waiter (`wait`, `waitpid`, `waitid`, or a signal
//!   handler reaping children) reaps children spawned through this module.
//! - **Stable `SIGCHLD` disposition:** `SIGCHLD` is not set to `SIG_IGN` and does not carry
//!   `SA_NOCLDWAIT`, and is not changed to auto-reap while commands are running. The `stack`
//!   binary establishes this at startup via [`ensure_waitable_children`]; spawning fails closed if
//!   the current disposition auto-reaps or cannot be inspected.

use std::cell::Cell;
use std::collections::VecDeque;
use std::io::{self, Read};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

// ---- operation deadlines -----------------------------------------------------------------

thread_local! {
    static DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
    /// The [`Cancel`] of the call this thread works for, if it may be cancelled.
    static CALL: std::cell::RefCell<Option<Cancel>> = const { std::cell::RefCell::new(None) };
}

/// A request to stop a call early, shared between the threads doing its work and whoever may
/// cancel it (the MCP server, on `notifications/cancelled`). Once fired, work it is installed
/// for (see [`cancellation_scope`]) behaves exactly as if its deadline had passed at that
/// moment: subprocesses are killed with their process groups, waits on [`remaining`] end, and
/// what was launched is still recorded within a [`grace_scope`]. Cancelling is the deadline
/// path, not a separate one.
#[derive(Clone, Debug, Default)]
pub struct Cancel(std::sync::Arc<CancelState>);

#[derive(Debug, Default)]
struct CancelState {
    fired: std::sync::OnceLock<Instant>,
    /// Whether deferred signal shutdown took ownership of an unconfirmed cleanup report from a
    /// command in this call, so MCP cancellation suppresses its duplicate stderr warning.
    shutdown_owned_report: std::sync::atomic::AtomicBool,
}

impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fire it; the first call fixes when.
    pub fn cancel(&self) {
        let _ = self.0.fired.set(Instant::now());
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.fired.get().is_some()
    }

    fn fired_at(&self) -> Option<Instant> {
        self.0.fired.get().copied()
    }

    #[cfg(unix)]
    fn mark_shutdown_owned_report(&self) {
        self.0.shutdown_owned_report.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether deferred signal shutdown has taken ownership of this call's unconfirmed cleanup
    /// report (either directly during retirement or by draining its saved `Reaped` diagnostic).
    pub fn shutdown_owned_report(&self) -> bool {
        self.0.shutdown_owned_report.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[cfg(unix)]
fn current_call() -> Option<Cancel> {
    CALL.with(|c| c.borrow().clone())
}

/// Restores the enclosing deadline (and the call's [`Cancel`], where the scope replaced it)
/// when dropped.
#[must_use = "the deadline applies only while the scope is alive"]
pub struct DeadlineScope {
    previous: Option<Instant>,
    previous_call: Option<Option<Cancel>>,
}

impl Drop for DeadlineScope {
    fn drop(&mut self) {
        DEADLINE.with(|d| d.set(self.previous));
        if let Some(call) = self.previous_call.take() {
            CALL.with(|c| *c.borrow_mut() = call);
        }
    }
}

/// Bound the work this thread does until the scope is dropped. Every subprocess this module
/// runs ([`capture`], [`output`]) and every wait that consults [`remaining`] ends by `at`.
/// `None` lifts the bound. The thread's [`Cancel`], if any, stays in force. Threads do not
/// inherit either; carry them over with [`inherit`].
pub fn deadline_scope(at: Option<Instant>) -> DeadlineScope {
    DeadlineScope { previous: DEADLINE.with(|d| d.replace(at)), previous_call: None }
}

/// Install `cancel` on this thread until the scope is dropped: once it fires, the work ends as
/// at its deadline. `None` makes the work not cancellable.
pub fn cancellation_scope(cancel: Option<Cancel>) -> DeadlineScope {
    DeadlineScope { previous: DEADLINE.with(Cell::get), previous_call: Some(CALL.with(|c| c.replace(cancel))) }
}

/// A scope that leaves at least `grace` from now, for recording what timed-out (or cancelled)
/// work did. The call's [`Cancel`] is suspended inside it, so the record is still written.
pub fn grace_scope(grace: Duration) -> DeadlineScope {
    let at = deadline().map(|d| d.max(Instant::now() + grace));
    DeadlineScope { previous: DEADLINE.with(|d| d.replace(at)), previous_call: Some(CALL.with(|c| c.replace(None))) }
}

/// This thread's bound (its deadline and the call's [`Cancel`]), to carry into a thread it
/// spawns: `let bound = inherit();` before the spawn, `let _bound = bound.enter();` inside it.
/// A cancellation that fires later reaches that thread too.
#[derive(Clone, Debug)]
pub struct Inherited {
    at: Option<Instant>,
    call: Option<Cancel>,
}

pub fn inherit() -> Inherited {
    Inherited { at: DEADLINE.with(Cell::get), call: CALL.with(|c| c.borrow().clone()) }
}

impl Inherited {
    pub fn enter(&self) -> DeadlineScope {
        DeadlineScope { previous: DEADLINE.with(|d| d.replace(self.at)), previous_call: Some(CALL.with(|c| c.replace(self.call.clone()))) }
    }
}

/// This thread's deadline, if any: the moment the call's [`Cancel`] fired, when that is earlier.
pub fn deadline() -> Option<Instant> {
    let at = DEADLINE.with(Cell::get);
    match CALL.with(|c| c.borrow().as_ref().and_then(Cancel::fired_at)) {
        Some(fired) => Some(at.map_or(fired, |a| a.min(fired))),
        None => at,
    }
}

/// Work on this thread can be ended early, by a deadline or the call's [`Cancel`]: a wait must
/// poll rather than block indefinitely.
pub fn interruptible() -> bool {
    DEADLINE.with(Cell::get).is_some() || CALL.with(|c| c.borrow().is_some())
}

/// Time left before this thread's deadline; `None` when there is none.
pub fn remaining() -> Option<Duration> {
    deadline().map(|d| d.saturating_duration_since(Instant::now()))
}

/// This thread's deadline has passed.
pub fn expired() -> bool {
    remaining().is_some_and(|r| r.is_zero())
}

/// `limit`, cut short by this thread's deadline.
pub fn bounded(limit: Duration) -> Duration {
    remaining().map_or(limit, |r| r.min(limit))
}

thread_local! {
    static CANCEL: std::cell::RefCell<Option<std::sync::Arc<std::sync::atomic::AtomicBool>>> = const { std::cell::RefCell::new(None) };
}

/// Lifts this thread's cancellation flag when dropped.
#[must_use = "cancellation applies only while the scope is alive"]
pub struct CancelScope;

impl Drop for CancelScope {
    fn drop(&mut self) {
        CANCEL.with(|c| c.borrow_mut().take());
    }
}

/// Let another thread end the command this thread runs through [`output`]: once `flag` is set,
/// the command is ended as if its deadline had passed (its process group killed), and so is
/// every later one, until the scope is dropped.
pub fn cancel_scope(flag: std::sync::Arc<std::sync::atomic::AtomicBool>) -> CancelScope {
    CANCEL.with(|c| *c.borrow_mut() = Some(flag));
    CancelScope
}

/// This thread's cancellation flag is set, or the call it works for was cancelled.
pub fn cancelled() -> bool {
    CANCEL.with(|c| c.borrow().as_ref().is_some_and(|f| f.load(std::sync::atomic::Ordering::SeqCst)))
        || CALL.with(|c| c.borrow().as_ref().is_some_and(Cancel::is_cancelled))
}

fn cancellable() -> bool {
    CANCEL.with(|c| c.borrow().is_some()) || CALL.with(|c| c.borrow().is_some())
}

/// Whether everything a cut-short command started inside its session was confirmed stopped.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Cleanup {
    /// Every process in the command's session was confirmed gone (or no session sweep was needed).
    #[default]
    Confirmed,
    /// Session cleanup could not be read, verified, or bound (for example `/proc` does not match
    /// this PID namespace, leader waitability was lost, pidfd was denied by seccomp or kernel
    /// < 5.3, or the macOS in-session helper was unavailable).
    Unverifiable { reason: String, pids: Vec<u32> },
    /// Live processes remained in the command's session when the cleanup budget elapsed.
    StillRunning { pids: Vec<u32>, reason: String },
}

impl Cleanup {
    pub fn confirmed(&self) -> bool {
        matches!(self, Self::Confirmed)
    }

    /// Human-readable summary when cleanup could not be confirmed (`None` when confirmed).
    pub fn unconfirmed_summary(&self) -> Option<String> {
        match self {
            Self::Confirmed => None,
            Self::Unverifiable { reason, pids } => {
                if pids.is_empty() {
                    Some(format!("cleanup could not be confirmed ({reason})"))
                } else {
                    Some(format!("cleanup could not be confirmed for pids {pids:?} ({reason})"))
                }
            }
            Self::StillRunning { pids, reason } => {
                Some(format!("processes last observed running: {pids:?} ({reason})"))
            }
        }
    }

    /// Structured representation for command timeout / unconfirmed-cleanup details.
    pub fn json(&self) -> serde_json::Value {
        match self {
            Self::Confirmed => serde_json::json!({ "status": "confirmed" }),
            Self::Unverifiable { reason, pids } => serde_json::json!({
                "status": "unverifiable",
                "reason": reason,
                "pids": pids,
            }),
            Self::StillRunning { pids, reason } => serde_json::json!({
                "status": "still_running",
                "pids": pids,
                "reason": reason,
            }),
        }
    }
}

/// Outcome of [`run_with_deadline`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeadlineRun {
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub cleanup: Cleanup,
    pub reap_error: Option<String>,
}

/// Error returned when waiting on or draining a spawned command fails after spawn, preserving any
/// teardown [`Cleanup`] status (omitted when no session sweep ran), observed exit status, and reap
/// error alongside the underlying I/O error.
#[derive(Debug)]
pub struct WaitError {
    pub source: io::Error,
    pub cleanup: Option<Cleanup>,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub reap_error: Option<String>,
}

impl std::fmt::Display for WaitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.source)?;
        if let Some(summary) = self.cleanup.as_ref().and_then(Cleanup::unconfirmed_summary) {
            write!(f, "; {summary}")?;
        }
        if let Some(reap_err) = &self.reap_error {
            write!(f, "; child reap failed ({reap_err})")?;
        }
        Ok(())
    }
}

impl std::error::Error for WaitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Extract structured teardown context from a wait/drain [`io::Error`], when present.
pub fn wait_error_detail(err: &io::Error) -> Option<&WaitError> {
    err.get_ref()?.downcast_ref::<WaitError>()
}

#[cfg(unix)]
fn wrap_wait_error(err: io::Error, child: &OwnedChild) -> io::Error {
    use std::os::unix::process::ExitStatusExt;
    let exit_code = child.status.and_then(|s| s.code());
    let signal = child.status.and_then(|s| s.signal());
    let cleanup = (child.cleanup_ran || !child.cleanup.confirmed()).then(|| child.cleanup.clone());
    let reap_error = child.reap_error.clone();
    io::Error::new(
        err.kind(),
        WaitError {
            source: err,
            cleanup,
            exit_code,
            signal,
            reap_error,
        },
    )
}

#[cfg(unix)]
fn missing_exit_status_error(child: &OwnedChild) -> io::Error {
    if child.reap_error.is_some() {
        io::Error::other(format!("cannot reap child process {}", child.pid))
    } else {
        io::Error::other(format!("child process {} exited without a wait status", child.pid))
    }
}

pub struct Captured {
    pub exit_code: Option<i32>,
    /// The signal that ended the command, when one did and it was not cut short by the deadline.
    pub signal: Option<i32>,
    pub timed_out: bool,
    pub cleanup: Cleanup,
    pub reap_error: Option<String>,
    pub stdout: String,
    pub stderr: String,
    /// More than `limit` bytes were written; `stdout` holds only the tail.
    pub stdout_truncated: bool,
    /// Likewise for `stderr`.
    pub stderr_truncated: bool,
    /// Bytes written to each stream in all (after redaction), before any were dropped.
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
}

// ---- redaction -----------------------------------------------------------------------------

/// Prefixed to a captured stream that kept only its last `limit` bytes.
pub const TRUNCATED: &str = "…[truncated]…";

/// The marker for a value whose key cannot be shown in it.
pub const REDACTED: &str = "[redacted]";

/// What lossy decoding writes in place of bytes that are not UTF-8.
const REPLACEMENT: &str = "\u{FFFD}";

/// Longest key shown in a marker.
const MAX_LABEL: usize = 128;

/// Values that must not appear in captured output, each replaced by a marker:
/// `[redacted:<KEY>]`, or [`REDACTED`] when the key cannot be shown.
///
/// Matching is on bytes, before output is bounded, so a value is caught wherever it falls in
/// the stream. Overlapping occurrences (of one value or of several) are replaced as one run
/// naming every key it covered. Deliberately neither `Debug` nor `Serialize` beyond key names.
///
/// Replacing one value must never write another, or itself. Text stack inserts (markers, the
/// [`TRUNCATED`] notice, the replacement character of lossy decoding) is the only text in a
/// result the command did not write, and every value occurrence the command wrote is replaced,
/// so a value can only reappear across inserted text. Hence:
///
/// - a key is shown only if it is a variable name (`[A-Z_][A-Z0-9_]*`, at most 128 bytes) and
///   no value could be read across its marker; otherwise its marker is [`REDACTED`];
/// - a value that could still be read across a marker in use, the notice or the replacement
///   character is a [conflict](Self::conflicts). A redactor with conflicts fails closed: its
///   streams release nothing and [`capture_redacted`] refuses to run the command. Callers
///   refuse such grants before that.
#[derive(Clone, Default)]
pub struct Redactor {
    entries: Vec<Redacted>,
    longest: usize,
    /// Indexes of entries whose value could be read across inserted text.
    conflicts: Vec<usize>,
}

#[derive(Clone)]
struct Redacted {
    value: Vec<u8>,
    key: String,
    marker: String,
}

impl std::fmt::Debug for Redactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let keys: Vec<&str> = self.entries.iter().map(|e| e.key.as_str()).collect();
        f.debug_struct("Redactor").field("keys", &keys).finish()
    }
}

impl Redactor {
    /// Add `value` under `key`. Empty values match nothing and are ignored. Check
    /// [`conflicts`](Self::conflicts) afterwards: a value that cannot be replaced safely makes
    /// the redactor withhold everything.
    pub fn add(&mut self, key: &str, value: &[u8]) {
        if value.is_empty() || self.entries.iter().any(|e| e.value == value && e.key == key) {
            return;
        }
        self.longest = self.longest.max(value.len());
        self.entries.push(Redacted { value: value.to_vec(), key: key.to_string(), marker: String::new() });
        self.settle();
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Keys whose value could be read across text stack inserts, in the order added. Empty
    /// for a redactor that is safe to use.
    pub fn conflicts(&self) -> Vec<&str> {
        let mut keys: Vec<&str> = Vec::new();
        for &i in &self.conflicts {
            if !keys.contains(&self.entries[i].key.as_str()) {
                keys.push(&self.entries[i].key);
            }
        }
        keys
    }

    /// Choose every marker and find the conflicts, for the values added so far.
    fn settle(&mut self) {
        let values: Vec<&[u8]> = self.entries.iter().map(|e| e.value.as_slice()).collect();
        let markers: Vec<String> = self
            .entries
            .iter()
            .map(|e| {
                let labeled = format!("[redacted:{}]", e.key);
                if showable(&e.key) && !values.iter().any(|v| overlaps(v, labeled.as_bytes())) {
                    labeled
                } else {
                    REDACTED.to_string()
                }
            })
            .collect();
        let mut used: Vec<&str> = Vec::new();
        for marker in &markers {
            if !used.contains(&marker.as_str()) {
                used.push(marker);
            }
        }
        self.conflicts = values
            .iter()
            .enumerate()
            .filter(|(_, v)| {
                used.iter().any(|m| overlaps(v, m.as_bytes()))
                    || overlaps(v, REPLACEMENT.as_bytes())
                    || starts_inside(v, TRUNCATED.as_bytes())
            })
            .map(|(i, _)| i)
            .collect();
        for (entry, marker) in self.entries.iter_mut().zip(markers) {
            entry.marker = marker;
        }
    }

    /// Every value replaced in a complete text (an error message, a whole stream). Empty when
    /// the redactor has [conflicts](Self::conflicts).
    pub fn redact(&self, text: &str) -> String {
        let mut stream = self.stream();
        let mut out = stream.push(text.as_bytes());
        out.extend(stream.finish());
        String::from_utf8_lossy(&out).into_owned()
    }

    pub fn stream(&self) -> RedactStream<'_> {
        RedactStream { redactor: self, pending: Vec::new(), cover_end: 0, run: Vec::new(), offset: 0 }
    }
}

/// A key shown in its marker: a variable name of reasonable length. Anything else (a
/// dependency name fnox reported, say) is not echoed into output.
fn showable(key: &str) -> bool {
    let mut bytes = key.bytes();
    key.len() <= MAX_LABEL
        && bytes.next().is_some_and(|b| b.is_ascii_uppercase() || b == b'_')
        && bytes.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// The shorter of `a` and `b` is a prefix of the other.
fn agree(a: &[u8], b: &[u8]) -> bool {
    let n = a.len().min(b.len());
    a[..n] == b[..n]
}

/// `value` could be read starting inside `inserted`: within it, or running on past its end.
fn starts_inside(value: &[u8], inserted: &[u8]) -> bool {
    (0..inserted.len()).any(|s| agree(&inserted[s..], value))
}

/// `value` could be read across some byte of `inserted`, whatever text surrounds it: starting
/// inside it, or starting before it and reaching into (or past) it.
fn overlaps(value: &[u8], inserted: &[u8]) -> bool {
    starts_inside(value, inserted) || (1..value.len()).any(|j| value[j] == inserted[0] && agree(&value[j..], inserted))
}

/// A [`Redactor`] applied to one stream that arrives in pieces. Holds back at most the longest
/// value minus one byte (plus any run of matched bytes still open), so a value split across
/// reads is still caught. A redactor with conflicts releases nothing.
pub struct RedactStream<'a> {
    redactor: &'a Redactor,
    /// Bytes not yet decided, starting at absolute position `offset`.
    pending: Vec<u8>,
    /// Absolute end of the bytes covered by matches found so far.
    cover_end: usize,
    /// Entries of the covered run being skipped, in the order they matched.
    run: Vec<usize>,
    offset: usize,
}

impl RedactStream<'_> {
    /// Feed `bytes`; returns what can be released now.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<u8> {
        if !self.redactor.conflicts.is_empty() {
            return Vec::new();
        }
        self.pending.extend_from_slice(bytes);
        self.advance(false)
    }

    /// End of stream: release everything still held.
    pub fn finish(&mut self) -> Vec<u8> {
        if !self.redactor.conflicts.is_empty() {
            return Vec::new();
        }
        let mut out = self.advance(true);
        self.close_run(&mut out);
        out
    }

    /// One marker per distinct marker text of the run, in the order they matched.
    fn close_run(&mut self, out: &mut Vec<u8>) {
        let redactor = self.redactor;
        let mut written: Vec<&str> = Vec::new();
        for index in self.run.drain(..) {
            let marker = redactor.entries[index].marker.as_str();
            if !written.contains(&marker) {
                written.push(marker);
                out.extend_from_slice(marker.as_bytes());
            }
        }
    }

    fn advance(&mut self, end: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let longest = self.redactor.longest;
        let mut i = 0;
        while i < self.pending.len() {
            // Every match that starts here must be decidable: either the whole value fits in
            // what arrived, or the stream ended.
            if !end && self.pending.len() - i < longest {
                break;
            }
            let rest = &self.pending[i..];
            let position = self.offset + i;
            for (index, entry) in self.redactor.entries.iter().enumerate() {
                if rest.starts_with(&entry.value) {
                    self.cover_end = self.cover_end.max(position + entry.value.len());
                    if !self.run.contains(&index) {
                        self.run.push(index);
                    }
                }
            }
            if position >= self.cover_end {
                self.close_run(&mut out);
                out.push(self.pending[i]);
            }
            i += 1;
        }
        self.pending.drain(..i);
        self.offset += i;
        out
    }
}

/// Where a captured stream goes: through the redactor if there is one, then into its tail.
struct Sink<'a> {
    stream: Option<RedactStream<'a>>,
    tail: Tail,
}

impl<'a> Sink<'a> {
    fn new(limit: usize, redactor: Option<&'a Redactor>) -> Self {
        Self { stream: redactor.filter(|r| !r.is_empty()).map(Redactor::stream), tail: Tail::new(limit) }
    }

    fn append(&mut self, bytes: &[u8]) {
        match self.stream.as_mut() {
            Some(stream) => {
                let released = stream.push(bytes);
                self.tail.append(&released);
            }
            None => self.tail.append(bytes),
        }
    }

    fn finish(mut self) -> Tail {
        if let Some(mut stream) = self.stream.take() {
            let released = stream.finish();
            self.tail.append(&released);
        }
        self.tail
    }
}

struct Tail {
    bytes: VecDeque<u8>,
    limit: usize,
    truncated: bool,
    /// Every byte appended, kept or not.
    total: u64,
}

impl Tail {
    fn new(limit: usize) -> Self {
        Self {
            bytes: VecDeque::new(),
            limit,
            truncated: false,
            total: 0,
        }
    }

    fn append(&mut self, bytes: &[u8]) {
        self.total += bytes.len() as u64;
        for &byte in bytes {
            if self.bytes.len() == self.limit {
                self.bytes.pop_front();
                self.truncated = true;
            }
            if self.limit != 0 {
                self.bytes.push_back(byte);
            }
        }
    }

    fn into_bytes(self) -> Vec<u8> {
        self.bytes.into()
    }

    fn text(self) -> String {
        let bytes: Vec<u8> = self.bytes.into_iter().collect();
        let text = String::from_utf8_lossy(&bytes);
        if self.truncated {
            format!("{TRUNCATED}{text}")
        } else {
            text.into_owned()
        }
    }
}

/// Longest teardown waits outside `REGISTRY` for a killed direct child to exit before handing
/// it off to a detached reaper thread.
#[cfg(unix)]
const REAP_LIMIT: Duration = Duration::from_secs(1);

/// Longest startup waits outside `REGISTRY` for the macOS in-session helper handshake.
#[cfg(target_os = "macos")]
const HELPER_STARTUP_LIMIT: Duration = Duration::from_secs(2);

#[cfg(test)]
thread_local! {
    /// Makes `OwnedChild::handoff_reaper` on this thread fail as if its thread could not start.
    static FAIL_REAPER_SPAWN: Cell<bool> = const { Cell::new(false) };
}

struct OwnedChild {
    pid: u32,
    child: Option<Child>,
    terminated: bool,
    /// Set once the child has been reaped.
    status: Option<std::process::ExitStatus>,
    /// The child leads a session of its own (see [`own_session`]) and has not ended by itself:
    /// `terminate` ends that whole session, not only the child's group.
    session: bool,
    /// Whether the direct child is still waitable (its PID, primary PGID and SID are reserved
    /// from reuse). Cleared if `waitid` ever fails with `ECHILD`; once false, Stack sends no
    /// numeric group or session signals for this child.
    waitable: bool,
    /// Outcome of any session cleanup performed during retirement.
    cleanup: Cleanup,
    /// Whether a session sweep or teardown cleanup check actually ran (so a skipped sweep on
    /// ordinary completion is never misreported as `cleanup.status = "confirmed"`).
    cleanup_ran: bool,
    /// Error from reaping the direct child when exit status could not be observed.
    reap_error: Option<String>,
    /// Teardown is done but no background reaper could be started: `child` is kept only so a
    /// later [`try_reap`](Self::try_reap), or the drop, can still reap it.
    reap_pending: bool,
    #[cfg(target_os = "macos")]
    helper: Option<SessionHelper>,
}

impl OwnedChild {
    fn new(child: Child) -> Self {
        Self {
            pid: child.id(),
            child: Some(child),
            terminated: false,
            status: None,
            session: false,
            waitable: true,
            cleanup: Cleanup::Confirmed,
            cleanup_ran: false,
            reap_error: None,
            reap_pending: false,
            #[cfg(target_os = "macos")]
            helper: None,
        }
    }

    /// A child started by a command [`own_session`] prepared. Finishes the macOS helper
    /// handshake outside `REGISTRY`.
    #[cfg(unix)]
    fn leading_session(child: Child, pending: PendingSessionHelper) -> Self {
        let pid = child.id();
        #[cfg(target_os = "macos")]
        let helper = Some(pending.finish(pid));
        #[cfg(not(target_os = "macos"))]
        let _ = pending;
        Self {
            pid,
            child: Some(child),
            terminated: false,
            status: None,
            session: true,
            waitable: true,
            cleanup: Cleanup::Confirmed,
            cleanup_ran: false,
            reap_error: None,
            reap_pending: false,
            #[cfg(target_os = "macos")]
            helper,
        }
    }

    fn pid(&self) -> u32 {
        self.pid
    }

    fn shutdown_helper(&mut self) {
        #[cfg(target_os = "macos")]
        if let Some(helper) = self.helper.take() {
            #[cfg(test)]
            on_helper_shutdown();
            helper.shutdown();
        }
    }

    /// Check whether the direct child has exited without reaping it; clears `waitable` if the
    /// child can no longer be waited on (`ECHILD`).
    #[cfg(unix)]
    fn check_exited(&mut self) -> io::Result<bool> {
        let Some(child) = self.child.as_ref() else {
            self.waitable = false;
            return Ok(true);
        };
        match exited(child) {
            Ok(done) => Ok(done),
            Err(e) => {
                if e.raw_os_error() == Some(libc::ECHILD) {
                    self.waitable = false;
                }
                Err(e)
            }
        }
    }

    /// Confirm the direct child is still waitable right before numeric signalling. Only `ECHILD`
    /// (`Waitability::Lost`) clears `self.waitable`; an unrelated `waitid` failure
    /// (`Waitability::InspectionFailed`) skips numeric signalling without suppressing reaping.
    #[cfg(unix)]
    fn confirm_waitable(&mut self) -> Waitability {
        if !self.waitable || self.child.is_none() {
            return Waitability::Lost;
        }
        match inspect_waitable_pid(self.pid) {
            Waitability::Waitable => Waitability::Waitable,
            Waitability::Lost => {
                self.waitable = false;
                Waitability::Lost
            }
            Waitability::InspectionFailed(why) => Waitability::InspectionFailed(why),
        }
    }

    /// Record unconfirmed cleanup from a waitability check failure.
    #[cfg(unix)]
    fn record_waitability_failure(&mut self, waitability: Waitability) {
        self.cleanup_ran = true;
        self.cleanup = match waitability {
            Waitability::Waitable => return,
            Waitability::Lost => Cleanup::Unverifiable {
                reason: "leader process is no longer waitable; numeric group and session signalling skipped".into(),
                pids: Vec::new(),
            },
            Waitability::InspectionFailed(why) => Cleanup::Unverifiable {
                reason: format!("cannot inspect leader waitability ({why}); numeric group and session signalling skipped"),
                pids: vec![self.pid],
            },
        };
    }

    /// Send SIGKILL to the child's initial process group (pinned while the direct child is
    /// waitable) and to the child itself, without sweeping secondary groups or reaping.
    #[cfg(unix)]
    fn kill_primary_group(&mut self) {
        if self.terminated {
            return;
        }
        match self.confirm_waitable() {
            Waitability::Waitable => {}
            other => {
                self.record_waitability_failure(other);
                return;
            }
        }
        // SAFETY: the child was launched into its own process group and was just confirmed
        // waitable (unreaped), so its PID/PGID cannot have been reused.
        unsafe {
            libc::kill(-(self.pid as i32), libc::SIGKILL);
        }
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
        }
    }

    /// Send SIGKILL to the leader child alone (for a command sharing stack's own process group).
    #[cfg(unix)]
    fn kill_leader_only(&mut self) {
        if self.terminated || self.confirm_waitable() != Waitability::Waitable {
            return;
        }
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
        }
    }

    /// Run the bounded session sweep for secondary groups outside the registry lock while the
    /// direct child remains waitable (not yet reaped).
    #[cfg(unix)]
    fn sweep_session(&mut self) {
        if self.terminated || !self.session {
            return;
        }
        self.cleanup_ran = true;
        match self.confirm_waitable() {
            Waitability::Waitable => {}
            other => {
                self.record_waitability_failure(other);
                return;
            }
        }
        self.cleanup = end_session(
            self.pid,
            &mut self.waitable,
            #[cfg(target_os = "macos")]
            self.helper.as_mut(),
        );
    }

    /// Nonblocking reap under `REGISTRY`: returns `true` if the child is now reaped (or no
    /// longer waitable after `ECHILD`), `false` if it has not yet finished exiting or failed with
    /// a non-`ECHILD` error so the caller keeps the handle for bounded retry or reaper handoff.
    fn try_reap(&mut self) -> bool {
        #[cfg(all(unix, test))]
        if let Some(err) = take_test_reap_error() {
            return self.try_reap_with(|_| Err(err));
        }
        self.try_reap_with(Child::try_wait)
    }

    fn try_reap_with(&mut self, wait: impl FnOnce(&mut Child) -> io::Result<Option<std::process::ExitStatus>>) -> bool {
        if self.terminated && !self.reap_pending {
            return true;
        }
        if !self.waitable {
            self.terminated = true;
            self.reap_pending = false;
            return true;
        }
        let Some(child) = self.child.as_mut() else {
            self.terminated = true;
            self.reap_pending = false;
            return true;
        };
        match wait(child) {
            Ok(Some(status)) => {
                self.status = Some(status);
                self.reap_error = None;
                self.terminated = true;
                self.reap_pending = false;
                true
            }
            Ok(None) => false,
            Err(e) => {
                self.record_reap_error(&e);
                if !self.waitable {
                    self.terminated = true;
                    self.reap_pending = false;
                    true
                } else {
                    false
                }
            }
        }
    }

    /// Record a failed nonblocking reap, marking cleanup unverifiable when no prior unconfirmed
    /// status was already recorded so reap failures are never lost or misreported as confirmed.
    fn record_reap_error(&mut self, err: &io::Error) {
        #[cfg(unix)]
        let is_echild = err.raw_os_error() == Some(libc::ECHILD);
        #[cfg(not(unix))]
        let is_echild = false;
        if is_echild {
            self.waitable = false;
        }
        self.reap_error = Some(err.to_string());
        if self.cleanup.confirmed() {
            self.cleanup_ran = true;
            self.cleanup = Cleanup::Unverifiable {
                reason: format!("failed to reap leader process {} ({err})", self.pid),
                pids: if is_echild { Vec::new() } else { vec![self.pid] },
            };
        }
    }

    /// Wait outside `REGISTRY` (up to `limit`) for the child to exit while keeping it unreaped
    /// (`WNOWAIT`) so its PID stays reserved until the caller reacquires `REGISTRY` and calls
    /// [`try_reap`](Self::try_reap).
    #[cfg(unix)]
    fn wait_exited_unreaped(&mut self, limit: Duration) {
        if self.terminated || !self.waitable {
            return;
        }
        #[cfg(test)]
        on_reap_wait();
        let Some(child) = self.child.as_ref() else {
            return;
        };
        let deadline = Instant::now() + limit;
        let mut watch = ExitWatch::new(child.id());
        loop {
            match exited(child) {
                Ok(true) => return,
                Ok(false) => {}
                Err(e) => {
                    if e.raw_os_error() == Some(libc::ECHILD) {
                        self.waitable = false;
                    }
                    return;
                }
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()).filter(|r| !r.is_zero()) else {
                return;
            };
            watch.wait(EXIT_CHECK_INTERVAL.min(remaining));
        }
    }

    /// Hand an unstopped direct child off to a detached background reaper outside `REGISTRY` so
    /// a child stuck in a kernel wait or denied signal never blocks the registry or leaks a
    /// zombie, and never reports confirmed cleanup.
    fn handoff_reaper(&mut self) {
        if self.terminated && !self.reap_pending {
            return;
        }
        self.terminated = true;
        if self.child.is_some() {
            if self.cleanup.confirmed() {
                self.cleanup_ran = true;
                self.cleanup = Cleanup::StillRunning {
                    pids: vec![self.pid],
                    reason: "leader process was last observed running when teardown wait expired".into(),
                };
            }
            // The child leaves `self` only once the reaper's thread exists, so a failed spawn
            // leaves the handle here for a later `try_reap`, or the drop, to reap.
            let (send, receive) = std::sync::mpsc::channel::<Child>();
            #[cfg(test)]
            let spawned = if FAIL_REAPER_SPAWN.with(Cell::get) {
                Err(io::Error::other("forced reaper spawn failure"))
            } else {
                Ok(())
            };
            #[cfg(not(test))]
            let spawned = Ok(());
            let spawned = spawned.and_then(|()| {
                std::thread::Builder::new().name("child-reaper".into()).spawn(move || {
                    if let Ok(mut child) = receive.recv() {
                        let _ = child.wait();
                    }
                })
            });
            match spawned {
                Ok(_) => {
                    self.reap_pending = false;
                    if let Some(child) = self.child.take() {
                        let _ = send.send(child);
                    }
                }
                Err(e) => {
                    // Teardown stays done: only the reap is left, reported as unconfirmed.
                    self.reap_pending = true;
                    self.reap_error = Some(format!("cannot start background reaper ({e})"));
                }
            }
        }
    }

    /// Reap the child without blocking indefinitely: try nonblocking reap, wait boundedly while
    /// unreaped, try again, and hand off to a detached reaper if the leader still did not exit.
    fn finish_reap(&mut self) {
        if self.try_reap() {
            return;
        }
        #[cfg(unix)]
        {
            self.wait_exited_unreaped(REAP_LIMIT);
            if self.try_reap() {
                return;
            }
        }
        self.handoff_reaper();
    }

    /// Kill the child's process group, then reap the child. Callers observe exit with
    /// `exited`, which does not reap: until this `wait`, the child's PID (and so its group
    /// and session ID) cannot be reused, and the group signal cannot reach an unrelated process.
    fn terminate(&mut self) {
        if self.terminated {
            return;
        }
        #[cfg(unix)]
        {
            self.kill_primary_group();
            self.sweep_session();
        }
        #[cfg(not(unix))]
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
        }
        self.finish_reap();
        self.shutdown_helper();
    }
}

/// Start `command` as the leader of a new session (and so of a new process group), for a user's
/// command stack may have to cut short. A process group is left with one `setpgid`, as `mise
/// run` does for each task, and a group signal then misses the task; a session is left only
/// with `setsid`, which a command calls to outlive what started it. So the session is what the
/// command still runs in, and [`end_session`] ends it. Not combined with `process_group`: a
/// group leader cannot start a session.
///
/// On macOS, also prepares an in-session helper process (double-forked before `exec`, reparented
/// to PID 1, in its own process group) so secondary process groups in the session can be ended
/// using the kernel's same-session `setpgid` check without ever sending a numeric group signal
/// to a potentially recycled PGID.
#[cfg(target_os = "macos")]
fn own_session(command: &mut Command) -> io::Result<PendingSessionHelper> {
    PendingSessionHelper::prepare(command)
}

#[cfg(all(unix, not(target_os = "macos")))]
struct PendingSessionHelper;

#[cfg(all(unix, not(target_os = "macos")))]
fn own_session(command: &mut Command) -> io::Result<PendingSessionHelper> {
    use std::os::unix::process::CommandExt;
    // SAFETY: setsid is async-signal-safe, as pre_exec requires.
    unsafe {
        command.pre_exec(|| if libc::setsid() < 0 { Err(io::Error::last_os_error()) } else { Ok(()) });
    }
    Ok(PendingSessionHelper)
}

#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const HELPER_KILLED: u8 = 1;
#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const HELPER_NOT_IN_SESSION: u8 = 2;
#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const HELPER_UNBOUND: u8 = 3;

#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const DISPOSABLE_EXIT_INVALID_TARGET: i32 = 2;
#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const DISPOSABLE_EXIT_NOT_IN_SESSION: i32 = 3;
#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const DISPOSABLE_EXIT_KILL_FAILED: i32 = 4;
#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const DISPOSABLE_EXIT_UNBOUND: i32 = 5;
#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const DISPOSABLE_EXIT_RECYCLED_SESSION: i32 = 6;

/// Disposable-child sequence for joining and signalling a secondary process group on macOS.
///
/// XNU's `setpgid(0, pgid)` checks session membership, drops the group reference, and then calls
/// `enterpgrp`, which looks `pgid` up again without another session check. To prevent signalling
/// a group whose ID was recycled into another session across that gap, this verifies the
/// single-threaded child's own kernel-reported `getpgrp()` and `getsid(0)` after `setpgid`
/// succeeds (while the child itself pins the joined group) before sending `kill(0, SIGKILL)`.
#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
fn disposable_join_and_kill(
    pgid: libc::pid_t,
    my_pid: libc::pid_t,
    helper_pid: libc::pid_t,
    expected_sid: libc::pid_t,
    getsid: fn(libc::pid_t) -> libc::pid_t,
    setpgid: fn(libc::pid_t, libc::pid_t) -> Result<(), libc::c_int>,
    getpgrp: fn() -> libc::pid_t,
    kill_self_group: fn() -> libc::c_int,
) -> i32 {
    if pgid <= 1 || pgid == my_pid || pgid == helper_pid || expected_sid <= 1 {
        return DISPOSABLE_EXIT_INVALID_TARGET;
    }
    if getsid(0) != expected_sid {
        return DISPOSABLE_EXIT_UNBOUND;
    }
    if let Err(errno) = setpgid(0, pgid) {
        return if errno == libc::EPERM || errno == libc::ESRCH {
            DISPOSABLE_EXIT_NOT_IN_SESSION
        } else {
            DISPOSABLE_EXIT_UNBOUND
        };
    }
    if getpgrp() != pgid {
        return DISPOSABLE_EXIT_UNBOUND;
    }
    let joined_sid = getsid(0);
    if joined_sid < 0 {
        return DISPOSABLE_EXIT_UNBOUND;
    }
    if joined_sid != expected_sid {
        return DISPOSABLE_EXIT_RECYCLED_SESSION;
    }
    let _ = kill_self_group();
    DISPOSABLE_EXIT_KILL_FAILED
}

/// Map a disposable child's `waitpid` status to the helper's protocol reply byte based on the
/// evidence available.
#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn classify_disposable_status(status: libc::c_int) -> u8 {
    if libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGKILL {
        HELPER_KILLED
    } else if libc::WIFEXITED(status) {
        match libc::WEXITSTATUS(status) {
            DISPOSABLE_EXIT_NOT_IN_SESSION | DISPOSABLE_EXIT_RECYCLED_SESSION => HELPER_NOT_IN_SESSION,
            _ => HELPER_UNBOUND,
        }
    } else {
        HELPER_UNBOUND
    }
}

/// Validate the macOS helper startup handshake `[helper_pid, helper_sid]` against the command's
/// session leader PID.
#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn validate_helper_handshake(buf: &[u8; std::mem::size_of::<[libc::pid_t; 2]>()], leader_pid: u32) -> Option<u32> {
    let half = std::mem::size_of::<libc::pid_t>();
    let raw_pid = libc::pid_t::from_ne_bytes(buf[..half].try_into().ok()?);
    let raw_sid = libc::pid_t::from_ne_bytes(buf[half..].try_into().ok()?);
    let pid = u32::try_from(raw_pid).ok().filter(|p| *p > 1 && *p != leader_pid)?;
    let sid = u32::try_from(raw_sid).ok()?;
    (sid == leader_pid).then_some(pid)
}

/// Pipes created before spawning a session-leading command on macOS. Dropped after `spawn()`
/// returns (closing the parent's copies of the child's pipe ends) via [`finish`](Self::finish).
#[cfg(target_os = "macos")]
struct PendingSessionHelper {
    _req_r: std::os::fd::OwnedFd,
    req_w: std::os::fd::OwnedFd,
    ack_r: std::os::fd::OwnedFd,
    _ack_w: std::os::fd::OwnedFd,
}

#[cfg(target_os = "macos")]
impl PendingSessionHelper {
    fn prepare(command: &mut Command) -> io::Result<Self> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::process::CommandExt;
        let make_pipe = || -> io::Result<(OwnedFd, OwnedFd)> {
            let mut fds = [0 as libc::c_int; 2];
            // SAFETY: pipe writes two new descriptors into `fds`.
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: descriptors just returned by pipe are owned solely here.
            let r = unsafe { OwnedFd::from_raw_fd(fds[0]) };
            let w = unsafe { OwnedFd::from_raw_fd(fds[1]) };
            for fd in [r.as_raw_fd(), w.as_raw_fd()] {
                // SAFETY: plain fcntl on descriptors owned here.
                os_check(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) })?;
            }
            Ok((r, w))
        };
        let (req_r, req_w) = make_pipe()?;
        let (ack_r, ack_w) = make_pipe()?;
        // Prevent SIGPIPE if the helper exits before Stack writes a request (sys/fcntl.h).
        const F_SETNOSIGPIPE: libc::c_int = 73;
        // SAFETY: F_SETNOSIGPIPE is a standard macOS fcntl on a live pipe descriptor.
        os_check(unsafe { libc::fcntl(req_w.as_raw_fd(), F_SETNOSIGPIPE, 1) })?;
        let req_r_raw = req_r.as_raw_fd();
        let ack_w_raw = ack_w.as_raw_fd();
        // SAFETY: pre_exec calls only raw syscalls (setsid, fork, waitpid, setpgid, getsid,
        // getpgrp, signal, sigprocmask, proc_pidinfo, close, read, write, kill, _exit) with no
        // heap allocation.
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                spawn_session_helper(req_r_raw, ack_w_raw);
                Ok(())
            });
        }
        Ok(Self { _req_r: req_r, req_w, ack_r, _ack_w: ack_w })
    }

    /// Close the parent's copies of the helper's pipe ends, read `[helper_pid, helper_sid]`
    /// within [`HELPER_STARTUP_LIMIT`], and verify that the helper lives in `leader_pid`'s
    /// session with a verified `Process` identity (`pid` + `started`) bracketed while the helper
    /// still holds `ack_w` open so only that exact helper process is excluded from sweeps.
    ///
    /// Does not clamp the wait to `bounded(...)`: if the command's deadline or cancellation
    /// fired right after `spawn()`, the helper is still needed to sweep the session.
    fn finish(self, leader_pid: u32) -> SessionHelper {
        use std::os::fd::AsRawFd;
        let Self { _req_r, req_w, ack_r, _ack_w } = self;
        drop(_req_r);
        drop(_ack_w);
        let mut buf = [0u8; std::mem::size_of::<[libc::pid_t; 2]>()];
        let identity = match read_exact_timeout(ack_r.as_raw_fd(), &mut buf, HELPER_STARTUP_LIMIT) {
            Ok(true) => validate_helper_handshake(&buf, leader_pid).and_then(|pid| {
                let proc = crate::procinfo::process(pid)?;
                let matches = proc.pid == pid
                    && proc.group == pid
                    && crate::procinfo::session(pid) == Some(leader_pid)
                    && fd_still_open(ack_r.as_raw_fd());
                matches.then_some(proc)
            }),
            _ => None,
        };
        if identity.is_none() {
            drop(req_w);
            drop(ack_r);
            return SessionHelper { identity: None, req_w: None, ack_r: None };
        }
        SessionHelper { identity, req_w: Some(req_w), ack_r: Some(ack_r) }
    }
}

/// Whether `fd` (the parent read end of the helper's ack pipe) has not seen peer close/error.
/// Used to bracket the helper's `procinfo::process` read so a helper that died and had its PID
/// recycled cannot be accepted as the live helper's identity.
#[cfg(target_os = "macos")]
fn fd_still_open(fd: libc::c_int) -> bool {
    loop {
        let mut pfd = libc::pollfd { fd, events: 0, revents: 0 };
        // SAFETY: polling one live descriptor owned by the caller with timeout 0.
        let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
        if rc < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return false;
        }
        return (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) == 0;
    }
}

/// A lightweight helper process living inside a command's session on macOS (in its own process
/// group, reparented to PID 1). When Stack needs to end a secondary process group in that
/// session, this helper forks a disposable child that joins the target group with
/// `setpgid(0, pgid)`, verifies afterwards via its own kernel-reported `getpgrp()` and
/// `getsid(0)` that the now-pinned group still belongs to the command's session, and only then
/// calls `kill(0, SIGKILL)` on its own pinned group.
#[cfg(target_os = "macos")]
struct SessionHelper {
    identity: Option<crate::procinfo::Process>,
    req_w: Option<std::os::fd::OwnedFd>,
    ack_r: Option<std::os::fd::OwnedFd>,
}

#[cfg(target_os = "macos")]
impl SessionHelper {
    #[cfg(test)]
    fn pid(&self) -> Option<u32> {
        self.identity.as_ref().map(|p| p.pid)
    }

    fn identity(&self) -> Option<&crate::procinfo::Process> {
        self.identity.as_ref()
    }

    fn available(&self) -> bool {
        self.identity.is_some() && self.req_w.is_some() && self.ack_r.is_some()
    }

    fn invalidate(&mut self) {
        self.identity = None;
        self.req_w = None;
        self.ack_r = None;
    }

    fn kill_group(&mut self, pgid: u32, budget: Duration) -> crate::stopping::SessionSignal {
        use std::os::fd::AsRawFd;
        let (Some(helper_group), Some(req_w_fd), Some(ack_r_fd)) = (
            self.identity.as_ref().map(|p| p.group),
            self.req_w.as_ref().map(AsRawFd::as_raw_fd),
            self.ack_r.as_ref().map(AsRawFd::as_raw_fd),
        ) else {
            return crate::stopping::SessionSignal::Unbound("in-session helper is unavailable".into());
        };
        if pgid == helper_group {
            return crate::stopping::SessionSignal::Unbound("process shares the in-session helper's process group".into());
        }
        let Ok(raw_pgid) = libc::pid_t::try_from(pgid) else {
            return crate::stopping::SessionSignal::Gone;
        };
        let bytes = raw_pgid.to_ne_bytes();
        if !write_all_fd(req_w_fd, &bytes) {
            self.invalidate();
            return crate::stopping::SessionSignal::Unbound("in-session helper exited before signalling".into());
        }
        let mut reply = [0u8; 1];
        match read_exact_timeout(ack_r_fd, &mut reply, budget) {
            Ok(true) => match reply[0] {
                HELPER_KILLED => crate::stopping::SessionSignal::Delivered,
                HELPER_NOT_IN_SESSION => crate::stopping::SessionSignal::Gone,
                _ => crate::stopping::SessionSignal::Unbound("in-session helper could not bind secondary process group".into()),
            },
            Ok(false) => {
                self.invalidate();
                crate::stopping::SessionSignal::Unbound("in-session helper exited unexpectedly".into())
            }
            Err(reason) => {
                self.invalidate();
                crate::stopping::SessionSignal::Unbound(reason)
            }
        }
    }

    /// Close `req_w` so the helper exits on EOF, then wait briefly for `ack_r` EOF so the
    /// helper is gone before the command's call returns.
    fn shutdown(self) {
        use std::os::fd::AsRawFd;
        let Self { req_w, ack_r, .. } = self;
        drop(req_w);
        if let Some(ack_r) = ack_r {
            let mut buf = [0u8; 1];
            let _ = read_exact_timeout(ack_r.as_raw_fd(), &mut buf, Duration::from_millis(500));
            drop(ack_r);
        }
    }
}

#[cfg(target_os = "macos")]
unsafe fn spawn_session_helper(req_r: libc::c_int, ack_w: libc::c_int) {
    let mid = libc::fork();
    if mid < 0 {
        return;
    }
    if mid > 0 {
        // Reap the intermediate child before `exec` so the user command has no extra children.
        let mut status: libc::c_int = 0;
        while libc::waitpid(mid, &mut status, 0) < 0 {
            if *errno_location() != libc::EINTR {
                break;
            }
        }
        return;
    }
    // Intermediate process: fork the helper and exit at once so the helper is reparented to PID 1.
    let helper = libc::fork();
    if helper != 0 {
        libc::_exit(0);
    }
    run_session_helper(req_r, ack_w);
}

#[cfg(target_os = "macos")]
unsafe fn run_session_helper(req_r: libc::c_int, ack_w: libc::c_int) -> ! {
    // Own process group inside the command's session, so signals to the primary group miss us.
    if libc::setpgid(0, 0) != 0 {
        libc::_exit(1);
    }
    let my_pid = libc::getpid();
    let my_sid = libc::getsid(0);
    if my_pid <= 1 || my_sid <= 1 {
        libc::_exit(1);
    }
    for sig in [
        libc::SIGINT,
        libc::SIGTERM,
        libc::SIGHUP,
        libc::SIGPIPE,
        libc::SIGTSTP,
        libc::SIGTTIN,
        libc::SIGTTOU,
    ] {
        libc::signal(sig, libc::SIG_IGN);
    }
    libc::signal(libc::SIGCHLD, libc::SIG_DFL);
    let mut empty: libc::sigset_t = std::mem::zeroed();
    libc::sigemptyset(&mut empty);
    libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());

    // Close every inherited fd (including std's CLOEXEC exec-error pipe, stdout/stderr, locks).
    if !close_all_except(req_r, ack_w) {
        libc::_exit(1);
    }
    let mut hello = [0u8; std::mem::size_of::<[libc::pid_t; 2]>()];
    let half = std::mem::size_of::<libc::pid_t>();
    hello[..half].copy_from_slice(&my_pid.to_ne_bytes());
    hello[half..].copy_from_slice(&my_sid.to_ne_bytes());
    if !write_all_raw(ack_w, &hello) {
        libc::_exit(1);
    }
    let mut req = [0u8; std::mem::size_of::<libc::pid_t>()];
    while read_exact_raw(req_r, &mut req) {
        let pgid = libc::pid_t::from_ne_bytes(req);
        let reply = if pgid <= 1 || pgid == my_pid {
            HELPER_UNBOUND
        } else {
            kill_secondary_group_in_session(pgid, my_pid, my_sid)
        };
        if !write_all_raw(ack_w, &[reply]) {
            break;
        }
    }
    libc::_exit(0);
}

#[cfg(target_os = "macos")]
unsafe fn close_all_except(keep_a: libc::c_int, keep_b: libc::c_int) -> bool {
    let pid = libc::getpid();
    let mut buf = [std::mem::MaybeUninit::<libc::proc_fdinfo>::uninit(); 256];
    let buf_bytes = std::mem::size_of_val(&buf) as libc::c_int;
    for _ in 0..64 {
        let n = libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, buf.as_mut_ptr().cast(), buf_bytes);
        if n <= 0 {
            return false;
        }
        let count = (n as usize) / std::mem::size_of::<libc::proc_fdinfo>();
        let mut closed_any = false;
        for entry in &buf[..count] {
            let fd = entry.assume_init().proc_fd;
            if fd != keep_a && fd != keep_b {
                if libc::close(fd) == 0 {
                    closed_any = true;
                } else if *errno_location() != libc::EBADF {
                    return false;
                }
            }
        }
        if count < buf.len() {
            return true;
        }
        if !closed_any {
            return false;
        }
    }
    false
}

#[cfg(target_os = "macos")]
fn real_getsid(pid: libc::pid_t) -> libc::pid_t {
    // SAFETY: getsid only reads the session ID.
    unsafe { libc::getsid(pid) }
}

#[cfg(target_os = "macos")]
fn real_setpgid(pid: libc::pid_t, pgid: libc::pid_t) -> Result<(), libc::c_int> {
    // SAFETY: setpgid is async-signal-safe and updates process group membership.
    if unsafe { libc::setpgid(pid, pgid) } == 0 {
        Ok(())
    } else {
        // SAFETY: reads thread-local errno immediately after a failed syscall.
        Err(unsafe { *errno_location() })
    }
}

#[cfg(target_os = "macos")]
fn real_getpgrp() -> libc::pid_t {
    // SAFETY: getpgrp only reads the caller's process group ID.
    unsafe { libc::getpgrp() }
}

#[cfg(target_os = "macos")]
fn real_kill_self_group() -> libc::c_int {
    // SAFETY: kill(0, SIGKILL) addresses the caller's own verified, pinned process group.
    unsafe { libc::kill(0, libc::SIGKILL) }
}

#[cfg(target_os = "macos")]
unsafe fn kill_secondary_group_in_session(pgid: libc::pid_t, helper_pid: libc::pid_t, expected_sid: libc::pid_t) -> u8 {
    let child = libc::fork();
    if child < 0 {
        return HELPER_UNBOUND;
    }
    if child == 0 {
        let my_pid = libc::getpid();
        let code = disposable_join_and_kill(
            pgid,
            my_pid,
            helper_pid,
            expected_sid,
            real_getsid,
            real_setpgid,
            real_getpgrp,
            real_kill_self_group,
        );
        libc::_exit(code);
    }
    let mut status: libc::c_int = 0;
    while libc::waitpid(child, &mut status, 0) < 0 {
        if *errno_location() != libc::EINTR {
            return HELPER_UNBOUND;
        }
    }
    classify_disposable_status(status)
}

#[cfg(target_os = "macos")]
unsafe fn write_all_raw(fd: libc::c_int, mut buf: &[u8]) -> bool {
    while !buf.is_empty() {
        let n = libc::write(fd, buf.as_ptr().cast(), buf.len());
        if n > 0 {
            buf = &buf[n as usize..];
        } else if n < 0 && *errno_location() == libc::EINTR {
            continue;
        } else {
            return false;
        }
    }
    true
}

#[cfg(target_os = "macos")]
unsafe fn read_exact_raw(fd: libc::c_int, mut buf: &mut [u8]) -> bool {
    while !buf.is_empty() {
        let n = libc::read(fd, buf.as_mut_ptr().cast(), buf.len());
        if n > 0 {
            buf = &mut buf[n as usize..];
        } else if n < 0 && *errno_location() == libc::EINTR {
            continue;
        } else {
            return false;
        }
    }
    true
}

#[cfg(target_os = "macos")]
fn write_all_fd(fd: libc::c_int, buf: &[u8]) -> bool {
    // SAFETY: fd is a live pipe owned by SessionHelper.
    unsafe { write_all_raw(fd, buf) }
}

/// Read exactly `buf.len()` bytes from `fd` within `timeout`. Returns `Ok(true)` when filled,
/// `Ok(false)` on EOF, or `Err(reason)` on timeout or I/O error.
#[cfg(target_os = "macos")]
fn read_exact_timeout(fd: libc::c_int, buf: &mut [u8], timeout: Duration) -> Result<bool, String> {
    let deadline = Instant::now() + timeout;
    let mut filled = 0;
    while filled < buf.len() {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err("timed out waiting for in-session helper".into());
        };
        let millis = remaining.as_micros().div_ceil(1000).clamp(1, libc::c_int::MAX as u128) as libc::c_int;
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        // SAFETY: pfd points to a valid local pollfd.
        let rc = unsafe { libc::poll(&mut pfd, 1, millis) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("poll on in-session helper failed ({err})"));
        }
        if rc == 0 {
            return Err("timed out waiting for in-session helper".into());
        }
        // SAFETY: reads into the unfilled rest of `buf`.
        let n = unsafe { libc::read(fd, buf[filled..].as_mut_ptr().cast(), buf.len() - filled) };
        if n > 0 {
            filled += n as usize;
        } else if n == 0 {
            return Ok(false);
        } else {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("read from in-session helper failed ({err})"));
        }
    }
    Ok(true)
}

/// Pure check of a `sigaction(SIGCHLD, NULL, &old)` result: fails closed on syscall error as well
/// as on `SIG_IGN` or `SA_NOCLDWAIT`.
#[cfg(unix)]
fn sigchld_disposition_allows_wait(
    rc: libc::c_int,
    sa_sigaction: libc::sighandler_t,
    sa_flags: libc::c_int,
) -> Result<(), &'static str> {
    if rc != 0 {
        return Err("cannot inspect SIGCHLD disposition, so child waitability cannot be guaranteed");
    }
    if sa_sigaction == libc::SIG_IGN || (sa_flags & libc::SA_NOCLDWAIT) != 0 {
        return Err("SIGCHLD is set to SIG_IGN or SA_NOCLDWAIT, so child waitability cannot be guaranteed");
    }
    Ok(())
}

/// Ensure children spawned by this process stay waitable rather than being auto-reaped by the
/// kernel: if `SIGCHLD` was inherited as `SIG_IGN` or carries `SA_NOCLDWAIT`, reset it to
/// `SIG_DFL`. Called at binary startup before spawning any child; fails closed if `SIGCHLD`
/// cannot be inspected or reset.
#[cfg(unix)]
pub fn ensure_waitable_children() -> io::Result<()> {
    // SAFETY: inspecting and resetting SIGCHLD to SIG_DFL has no preconditions.
    unsafe {
        let mut old: libc::sigaction = std::mem::zeroed();
        os_check(libc::sigaction(libc::SIGCHLD, std::ptr::null(), &mut old))?;
        if old.sa_sigaction == libc::SIG_IGN || (old.sa_flags & libc::SA_NOCLDWAIT) != 0 {
            let mut dfl: libc::sigaction = std::mem::zeroed();
            dfl.sa_sigaction = libc::SIG_DFL;
            libc::sigemptyset(&mut dfl.sa_mask);
            os_check(libc::sigaction(libc::SIGCHLD, &dfl, std::ptr::null_mut()))?;
        }
    }
    check_sigchld_waitable()
}

#[cfg(not(unix))]
pub fn ensure_waitable_children() -> io::Result<()> {
    Ok(())
}

/// Verify the current `SIGCHLD` disposition does not let the kernel auto-reap exited children
/// (`SIG_IGN` or `SA_NOCLDWAIT`), failing closed if the disposition cannot be inspected.
#[cfg(unix)]
fn check_sigchld_waitable() -> io::Result<()> {
    // SAFETY: reading the current SIGCHLD disposition into zeroed memory.
    let (rc, old) = unsafe {
        let mut old: libc::sigaction = std::mem::zeroed();
        let rc = libc::sigaction(libc::SIGCHLD, std::ptr::null(), &mut old);
        (rc, old)
    };
    sigchld_disposition_allows_wait(rc, old.sa_sigaction, old.sa_flags).map_err(|msg| {
        if rc != 0 {
            let os = io::Error::last_os_error();
            io::Error::new(os.kind(), format!("{msg}: {os}"))
        } else {
            io::Error::other(msg)
        }
    })
}

/// Result of inspecting whether a direct child PID is still owned and waitable without reaping.
#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq)]
enum Waitability {
    /// `waitid(P_PID, pid, WEXITED | WNOHANG | WNOWAIT)` succeeded: direct child is owned and unreaped.
    Waitable,
    /// `waitid` returned `ECHILD`: this process no longer owns an unreaped direct child with `pid`.
    Lost,
    /// `waitid` failed with another errno: waitability could not be inspected, so numeric
    /// signalling must be skipped without concluding the child was already reaped.
    InspectionFailed(String),
}

#[cfg(unix)]
fn classify_waitid_error(err: &io::Error) -> Waitability {
    if err.raw_os_error() == Some(libc::ECHILD) {
        Waitability::Lost
    } else {
        Waitability::InspectionFailed(err.to_string())
    }
}

/// Inspect whether `pid` is still a waitable direct child of this process (running or unreaped
/// zombie), reserving its PID, primary PGID and SID from reuse.
#[cfg(unix)]
fn inspect_waitable_pid(pid: u32) -> Waitability {
    loop {
        // SAFETY: waitid only writes the zeroed siginfo; WNOWAIT leaves the child waitable.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if rc == 0 {
            return Waitability::Waitable;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return classify_waitid_error(&err);
        }
    }
}

#[cfg(all(unix, test))]
fn is_waitable_pid(pid: u32) -> bool {
    inspect_waitable_pid(pid) == Waitability::Waitable
}

/// Longest [`end_session`] keeps looking for processes that are still there.
#[cfg(unix)]
const SESSION_END_LIMIT: Duration = Duration::from_secs(2);

/// How long [`end_session`] keeps rescanning while the only outcome of each pass is a
/// [`crate::stopping::SessionSignal::RefusedRetryable`] primary-group kill, measured from the
/// first such pass. A member listed by a scan may finish exiting before the kill (on macOS the
/// group then refuses it with `EPERM`), and one still in the kernel's exiting state can be listed
/// by several fast scans in a row under load, so this is a time rather than a pass count.
#[cfg(unix)]
const REFUSED_RESCAN_GRACE: Duration = Duration::from_millis(250);

/// An unresolved retryable refusal of the primary group: when the first pass of the run that got
/// it ended, the first refusal's reason, the members the latest pass listed, and whether that
/// pass got nothing but the refusal (no signal delivered and no member found gone elsewhere).
/// Progress elsewhere in the session does not resolve it; only a pass that no longer gets it does.
#[cfg(unix)]
struct Refusal {
    since: Instant,
    reason: String,
    pids: Vec<u32>,
    only: bool,
}

/// `reason` prefixed with an unresolved refusal's reason, so neither is lost.
#[cfg(unix)]
fn after_refusal(refused: Option<&Refusal>, reason: String) -> String {
    match refused {
        Some(r) => format!("{}; {reason}", r.reason),
        None => reason,
    }
}

/// Core bounded session sweep loop, parameterized by clock, waitability, enumeration, and
/// signalling so every outcome ([`Cleanup::Confirmed`], [`Cleanup::Unverifiable`],
/// [`Cleanup::StillRunning`]), double-empty fork confirmation, incomplete-scan handling,
/// post-send budget expiry, and per-member budget enforcement can be tested deterministically.
#[cfg(unix)]
fn end_session_with_clock(
    helper: Option<&crate::procinfo::Process>,
    budget: Duration,
    mut now: impl FnMut() -> Instant,
    mut waitable: impl FnMut() -> Waitability,
    mut list: impl FnMut(Instant) -> Result<crate::procinfo::SessionScan, String>,
    mut signal: impl FnMut(&crate::procinfo::Process, Duration) -> crate::stopping::SessionSignal,
) -> Cleanup {
    let deadline = now() + budget;
    // Require two consecutive complete empty scans so a fork racing the initial kill or a prior
    // pass's kill is less likely to be mistaken for an empty session.
    let mut empty_passes: u8 = 0;
    // Set while every pass since a retryable refusal got it again, whatever else the pass did;
    // reset by a pass that did not get it (an empty scan, or the primary group signalled or gone).
    let mut refused: Option<Refusal> = None;

    loop {
        match waitable() {
            Waitability::Waitable => {}
            Waitability::Lost => {
                return Cleanup::Unverifiable {
                    reason: "leader process is no longer waitable; numeric group and session signalling skipped".into(),
                    pids: Vec::new(),
                };
            }
            Waitability::InspectionFailed(why) => {
                return Cleanup::Unverifiable {
                    reason: format!("cannot inspect leader waitability ({why}); numeric group and session signalling skipped"),
                    pids: Vec::new(),
                };
            }
        }
        if now() >= deadline {
            if let Some(Refusal { reason, pids, .. }) = refused {
                return Cleanup::Unverifiable { reason, pids };
            }
            return Cleanup::Unverifiable {
                reason: format!("cleanup budget elapsed ({}s) before session cleanup could be confirmed", budget.as_secs()),
                pids: Vec::new(),
            };
        }
        // A rescan after a pass that got nothing but the refusal is bounded by what is left of the
        // grace too, so it cannot overrun it.
        let scan_deadline = match &refused {
            Some(r) if r.only => deadline.min(r.since + REFUSED_RESCAN_GRACE),
            _ => deadline,
        };
        let mut scan = match list(scan_deadline) {
            Ok(scan) => scan,
            Err(reason) => {
                let pids = refused.as_ref().map(|r| r.pids.clone()).unwrap_or_default();
                return Cleanup::Unverifiable { reason: after_refusal(refused.as_ref(), reason), pids };
            }
        };
        // Exclude ONLY the verified helper process itself (matching both PID and start time).
        // Never exclude by numeric PID alone (protects against PID reuse if the helper exited)
        // and never exclude other members that joined the helper's process group.
        let members: Vec<_> = scan
            .members
            .into_iter()
            .filter(|m| !helper.is_some_and(|h| h.same(m)))
            .collect();

        if members.is_empty() {
            refused = None;
            if let Some(reason) = scan.incomplete {
                return Cleanup::Unverifiable { reason, pids: scan.unreadable_pids };
            }
            empty_passes += 1;
            if empty_passes >= 2 {
                if now() >= deadline {
                    return Cleanup::Unverifiable {
                        reason: "cleanup budget elapsed before an empty session scan could be confirmed".into(),
                        pids: Vec::new(),
                    };
                }
                return Cleanup::Confirmed;
            }
            if now() >= deadline {
                return Cleanup::Unverifiable {
                    reason: "cleanup budget elapsed before an empty session scan could be confirmed".into(),
                    pids: Vec::new(),
                };
            }
            std::thread::sleep(Duration::from_millis(1));
            continue;
        }

        empty_passes = 0;
        let combined_pids = |gone: &[u32], extra: &[u32]| {
            let mut pids: Vec<u32> = members
                .iter()
                .map(|m| m.pid)
                .filter(|pid| !gone.contains(pid))
                .collect();
            for &pid in extra {
                if !pids.contains(&pid) {
                    pids.push(pid);
                }
            }
            pids
        };

        if now() >= deadline {
            let pids = combined_pids(&[], &scan.unreadable_pids);
            return if let Some(reason) = scan.incomplete {
                Cleanup::Unverifiable { reason: after_refusal(refused.as_ref(), reason), pids }
            } else if let Some(Refusal { reason, .. }) = refused {
                Cleanup::Unverifiable { reason, pids }
            } else {
                Cleanup::StillRunning {
                    pids,
                    reason: format!("processes were last observed running in the command's session after {}s", budget.as_secs()),
                }
            };
        }

        let mut delivered_any = false;
        let mut gone_any = false;
        let mut gone_pids: Vec<u32> = Vec::new();
        let mut unbound_reason: Option<String> = None;
        let mut retryable_reason: Option<String> = None;

        for (idx, member) in members.iter().enumerate() {
            let Some(remaining) = deadline.checked_duration_since(now()).filter(|r| !r.is_zero()) else {
                let pids = combined_pids(&gone_pids, &scan.unreadable_pids);
                return if let Some(reason) = scan.incomplete {
                    Cleanup::Unverifiable { reason: after_refusal(refused.as_ref(), reason), pids }
                } else if let Some(reason) = refused.map(|r| r.reason).or(retryable_reason) {
                    Cleanup::Unverifiable { reason, pids }
                } else if idx > 0 && (delivered_any || gone_any) {
                    Cleanup::Unverifiable {
                        reason: format!(
                            "cleanup budget elapsed ({}s) after signalling; survival of previously observed processes could not be confirmed",
                            budget.as_secs()
                        ),
                        pids,
                    }
                } else {
                    Cleanup::StillRunning {
                        pids,
                        reason: format!("cleanup budget elapsed while signalling session ({}s); processes were last observed running", budget.as_secs()),
                    }
                };
            };
            match waitable() {
                Waitability::Waitable => {}
                Waitability::Lost => {
                    return Cleanup::Unverifiable {
                        reason: "leader process lost waitability during session cleanup".into(),
                        pids: combined_pids(&gone_pids, &scan.unreadable_pids),
                    };
                }
                Waitability::InspectionFailed(why) => {
                    return Cleanup::Unverifiable {
                        reason: format!("cannot inspect leader waitability during session cleanup ({why}); numeric group and session signalling skipped"),
                        pids: combined_pids(&gone_pids, &scan.unreadable_pids),
                    };
                }
            }
            match signal(member, remaining) {
                crate::stopping::SessionSignal::Delivered => delivered_any = true,
                crate::stopping::SessionSignal::Gone => {
                    gone_any = true;
                    gone_pids.push(member.pid);
                }
                crate::stopping::SessionSignal::Unbound(reason) => {
                    if unbound_reason.is_none() {
                        unbound_reason = Some(reason);
                    }
                }
                crate::stopping::SessionSignal::RefusedRetryable(reason) => {
                    if retryable_reason.is_none() {
                        retryable_reason = Some(reason);
                    }
                }
            }
        }

        // When every live member in this pass could not be signalled in a bound way (e.g. pidfd
        // denied by seccomp, kernel < 5.3, missing helper, helper-group member, or permission
        // denied on every member), stop at once and report unconfirmed cleanup instead of
        // spinning out the full budget.
        //
        // A retryable refusal of the primary group (a member the scan listed may have exited
        // before the kill) is neither. It stays unresolved until a pass no longer gets it, whatever
        // else that pass signalled, and every deadline exit reports it. Its grace runs from the
        // first refusal and is not restarted by progress elsewhere; while other members are still
        // being signalled the sweep goes on, and the first pass after the grace that gets nothing
        // but the refusal ends the sweep unconfirmed with its reason.
        let progress = delivered_any || gone_any;
        let at = now();
        refused = match retryable_reason {
            Some(reason) => {
                let (since, reason) = refused.take().map_or((at, reason), |r| (r.since, r.reason));
                let pids = combined_pids(&gone_pids, &scan.unreadable_pids);
                Some(Refusal { since, reason, pids, only: !progress && unbound_reason.is_none() })
            }
            None => None,
        };
        if !progress {
            if let Some(reason) = unbound_reason {
                return Cleanup::Unverifiable {
                    reason,
                    pids: combined_pids(&gone_pids, &scan.unreadable_pids),
                };
            }
            if let Some(r) = refused.take_if(|r| at.saturating_duration_since(r.since) >= REFUSED_RESCAN_GRACE) {
                return Cleanup::Unverifiable { reason: r.reason, pids: r.pids };
            }
            if refused.is_none() {
                if let Some(reason) = scan.incomplete.take() {
                    return Cleanup::Unverifiable {
                        reason,
                        pids: combined_pids(&gone_pids, &scan.unreadable_pids),
                    };
                }
            }
        }

        if now() >= deadline {
            let pids = combined_pids(&gone_pids, &scan.unreadable_pids);
            return if let Some(reason) = scan.incomplete {
                Cleanup::Unverifiable { reason: after_refusal(refused.as_ref(), reason), pids }
            } else if let Some(Refusal { reason, .. }) = refused {
                Cleanup::Unverifiable { reason, pids }
            } else if delivered_any || gone_any {
                Cleanup::Unverifiable {
                    reason: format!(
                        "cleanup budget elapsed ({}s) after signalling; survival of previously observed processes could not be confirmed",
                        budget.as_secs()
                    ),
                    pids,
                }
            } else {
                Cleanup::StillRunning {
                    pids,
                    reason: format!("processes were last observed running in the command's session after {}s", budget.as_secs()),
                }
            };
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(unix)]
fn end_session_with(
    helper: Option<&crate::procinfo::Process>,
    budget: Duration,
    waitable: impl FnMut() -> Waitability,
    list: impl FnMut(Instant) -> Result<crate::procinfo::SessionScan, String>,
    signal: impl FnMut(&crate::procinfo::Process, Duration) -> crate::stopping::SessionSignal,
) -> Cleanup {
    end_session_with_clock(helper, budget, Instant::now, waitable, list, signal)
}

/// Kill every process in the session `leader` leads, whatever group each moved to, until two
/// consecutive complete scans observe none left. For an unreaped child started by
/// [`own_session`]: until it is reaped its PID names no other session, and only processes forked
/// inside a session are in it, so everything found there descends from the command, and none of
/// it chose to leave. Each signal is bound to a process seen in the session (on Linux via pidfd;
/// on macOS via the in-session helper's verified `setpgid` + `kill(0, SIGKILL)`). Stops
/// immediately without signalling if the leader loses waitability, and bounds enumeration and
/// signalling by [`SESSION_END_LIMIT`].
#[cfg(unix)]
fn end_session(leader: u32, waitable: &mut bool, #[cfg(target_os = "macos")] helper: Option<&mut SessionHelper>) -> Cleanup {
    end_session_listed(
        leader,
        waitable,
        #[cfg(target_os = "macos")]
        helper,
        |deadline| crate::procinfo::in_session_before(leader, Some(deadline)),
    )
}

/// [`end_session`] with the session scan supplied by `list`, so a test can feed the real
/// signalling path a scan that is stale by the time its kill is sent.
#[cfg(unix)]
fn end_session_listed(
    leader: u32,
    waitable: &mut bool,
    #[cfg(target_os = "macos")] mut helper: Option<&mut SessionHelper>,
    mut list: impl FnMut(Instant) -> Result<crate::procinfo::SessionScan, String>,
) -> Cleanup {
    #[cfg(target_os = "macos")]
    let helper_identity = helper.as_deref().and_then(SessionHelper::identity).cloned();
    #[cfg(not(target_os = "macos"))]
    let helper_identity: Option<crate::procinfo::Process> = None;

    // Cache secondary-group kill outcomes within a single scan pass on macOS so multiple
    // members in the same secondary PGID trigger one helper call per scan.
    #[cfg(target_os = "macos")]
    let pass_cache: std::cell::RefCell<Vec<(u32, crate::stopping::SessionSignal)>> = std::cell::RefCell::new(Vec::new());

    end_session_with(
        helper_identity.as_ref(),
        SESSION_END_LIMIT,
        || {
            if !*waitable {
                return Waitability::Lost;
            }
            match inspect_waitable_pid(leader) {
                Waitability::Waitable => Waitability::Waitable,
                Waitability::Lost => {
                    *waitable = false;
                    Waitability::Lost
                }
                Waitability::InspectionFailed(why) => Waitability::InspectionFailed(why),
            }
        },
        |deadline| {
            #[cfg(target_os = "macos")]
            pass_cache.borrow_mut().clear();
            list(deadline)
        },
        |member, remaining| {
            #[cfg(target_os = "macos")]
            let has_group_helper = helper.as_deref().is_some_and(SessionHelper::available);
            #[cfg(not(target_os = "macos"))]
            let has_group_helper = false;
            match crate::stopping::choose_session_target(
                member,
                leader,
                true,
                cfg!(target_os = "linux"),
                has_group_helper,
            ) {
                crate::stopping::SessionTarget::PinnedPrimaryGroup(pgid) => {
                    // SAFETY: `leader` was just confirmed waitable, so its initial PGID is pinned.
                    if unsafe { libc::kill(-(pgid as libc::pid_t), libc::SIGKILL) } == 0 {
                        crate::stopping::SessionSignal::Delivered
                    } else {
                        // A member listed by the scan may have finished exiting before this kill;
                        // on macOS the group then refuses it with EPERM rather than ESRCH.
                        crate::stopping::classify_primary_group_kill_error(pgid, &io::Error::last_os_error(), cfg!(target_os = "macos"))
                    }
                }
                crate::stopping::SessionTarget::BoundProcess => {
                    let _ = remaining;
                    crate::stopping::kill_in_session(member, leader)
                }
                crate::stopping::SessionTarget::InSessionGroupHelper(pgid) => {
                    #[cfg(target_os = "macos")]
                    {
                        if let Some((_, cached)) = pass_cache.borrow().iter().find(|(g, _)| *g == pgid) {
                            return cached.clone();
                        }
                        let outcome = match helper.as_deref_mut() {
                            Some(h) => h.kill_group(pgid, remaining),
                            None => crate::stopping::SessionSignal::Unbound("in-session helper is unavailable".into()),
                        };
                        pass_cache.borrow_mut().push((pgid, outcome.clone()));
                        outcome
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        let _ = (pgid, remaining);
                        crate::stopping::SessionSignal::Unbound("in-session group helper is unavailable on this platform".into())
                    }
                }
                crate::stopping::SessionTarget::Unbound => {
                    let _ = remaining;
                    crate::stopping::SessionSignal::Unbound(
                        "secondary process group cannot be signalled safely without a kernel-bound target".into(),
                    )
                }
            }
        },
    )
}

/// Whether the child `pid` has exited, leaving it unreaped (`WNOWAIT`).
#[cfg(unix)]
fn exited_pid(pid: u32) -> io::Result<bool> {
    loop {
        // SAFETY: waitid only writes the zeroed siginfo; WNOWAIT leaves the child waitable.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if rc == 0 {
            // With WNOHANG and nothing to report, the zeroed siginfo is left unchanged.
            return Ok(info.si_signo != 0);
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// Whether the child has exited, leaving it unreaped (see `OwnedChild::terminate`).
#[cfg(unix)]
fn exited(child: &Child) -> io::Result<bool> {
    exited_pid(child.id())
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        // A reap left by a failed handoff is retried, never the teardown before it.
        if self.reap_pending && !self.try_reap() {
            self.handoff_reaper();
        }
        self.terminate();
    }
}

/// Ends a wait for a child the moment it exits, rather than at the next timer tick: a thread
/// blocks until the child can be waited for, leaving it unreaped (as [`exited`] does), and
/// then wakes [`ExitWatch::wait`].
///
/// A sleep between exit checks is only as prompt as the system's timers. For a process at
/// background priority, which is how agent harnesses and editors often run their commands,
/// macOS stretches a 10 ms sleep to about 100 ms, and every command paid that after it exited.
///
/// The watching thread is never joined. It ends when the child exits or is reaped; one that
/// was not yet waiting when the child was reaped finds no such child, or at worst waits,
/// without reaping, for a later child that got the same ID.
#[cfg(unix)]
struct ExitWatch {
    exit: std::sync::mpsc::Receiver<()>,
    /// The thread answered or ended: nothing more will wake a wait.
    spent: bool,
}

#[cfg(unix)]
impl ExitWatch {
    /// Watch `pid`. Called with the forwarded signals blocked, so the thread never takes one.
    fn new(pid: u32) -> Self {
        let (exited, exit) = std::sync::mpsc::channel();
        let pid = pid as libc::id_t;
        // Without the thread (it could not be started) every wait is a plain sleep.
        let spent = std::thread::Builder::new()
            .name("exit-watch".into())
            .spawn(move || loop {
                // SAFETY: waitid only writes the zeroed siginfo; WNOWAIT leaves the child waitable.
                let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
                let rc = unsafe { libc::waitid(libc::P_PID, pid, &mut info, libc::WEXITED | libc::WNOWAIT) };
                if rc == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                    let _ = exited.send(());
                    break;
                }
            })
            .is_err();
        Self { exit, spent }
    }

    /// Wait up to `limit`, or until the child exits. Whether it has is for [`exited`] to say.
    fn wait(&mut self, limit: Duration) {
        if self.spent {
            return std::thread::sleep(limit);
        }
        if !matches!(self.exit.recv_timeout(limit), Err(std::sync::mpsc::RecvTimeoutError::Timeout)) {
            self.spent = true;
        }
    }
}

#[cfg(unix)]
fn nonblocking(pipe: &impl std::os::fd::AsRawFd) -> io::Result<()> {
    let fd = pipe.as_raw_fd();
    // SAFETY: fd is a live pipe owned by the caller; fcntl only adjusts its flags.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Read what is available without blocking. Returns `false` once the pipe reached EOF.
fn drain(pipe: &mut impl Read, tail: &mut Sink<'_>) -> io::Result<bool> {
    let mut buffer = [0; 8192];
    // Yield to deadline checks even when a child writes continuously.
    for _ in 0..16 {
        match pipe.read(&mut buffer) {
            Ok(0) => return Ok(false),
            Ok(n) => tail.append(&buffer[..n]),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

/// Longest wait between exit checks while a pipe is still open. Descendants that inherited the
/// pipes keep them open after the command exits; this bounds how late that exit is noticed.
const EXIT_CHECK_INTERVAL: Duration = Duration::from_millis(10);

/// Block until a pipe in `fds` has data or EOF, or `wait` elapses. Signals end the wait early;
/// the caller re-checks state either way.
#[cfg(unix)]
fn wait_readable(fds: &[std::os::fd::RawFd], wait: Duration) -> io::Result<()> {
    let mut polled: Vec<libc::pollfd> = fds
        .iter()
        .map(|&fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    // Round up so a sub-millisecond remainder cannot become a busy loop.
    let millis = wait
        .as_micros()
        .div_ceil(1000)
        .clamp(1, libc::c_int::MAX as u128) as libc::c_int;
    // SAFETY: `polled` is a live, correctly sized array of pollfd for the duration of the call.
    let ready = unsafe { libc::poll(polled.as_mut_ptr(), polled.len() as libc::nfds_t, millis) };
    if ready < 0 {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
    Ok(())
}

/// Capture at most `limit` bytes per stream, draining pipes while the process runs.
/// Descendants in the command's group are stopped on completion or timeout. Nonblocking
/// reads also keep detached descendants from extending the response deadline.
///
/// Waiting is driven by pipe readiness: a command that exits (closing its pipes) is noticed
/// immediately rather than at the next fixed polling tick.
///
/// For stack's own provider commands. Interrupt, terminate and hangup signals stack receives
/// meanwhile are passed on to the command's group and then end stack, as for [`output`].
#[cfg(unix)]
pub fn capture(command: &mut Command, timeout: Duration, limit: usize) -> io::Result<Captured> {
    capture_with(command, timeout, limit, None, false, false)
}

/// [`capture`] for a user's command (`exec --json`, `run --json`, MCP), with every value of
/// `redactor` replaced in both streams before they are bounded: `limit` applies to the
/// redacted text, and a value split across reads or across the start of the retained tail is
/// still replaced. `None` (or an empty redactor) redacts nothing. A redactor with
/// [conflicts](Redactor::conflicts) is refused before anything runs: its output could not be
/// shown without a value.
///
/// Interrupt, terminate and hangup signals stack receives meanwhile are passed on to the
/// command's group, and stack waits for it (see [`CANCEL_GRACE`]) instead of ending at once and
/// leaving it running. Whatever is left in the group is killed once the command is done. The
/// command leads a session of its own: when it is cut short (the timeout, a cancellation, the
/// grace after a signal), everything still in that session is killed too, whatever group it
/// moved to (see [`end_session`]); what called `setsid` to leave is not.
#[cfg(unix)]
pub fn capture_redacted(command: &mut Command, timeout: Duration, limit: usize, redactor: Option<&Redactor>) -> io::Result<Captured> {
    if redactor.is_some_and(|r| !r.conflicts.is_empty()) {
        return Err(io::Error::other("a granted value could be reproduced by its redaction marker, so output cannot be captured safely"));
    }
    capture_with(command, timeout, limit, redactor, true, false)
}

/// [`capture_redacted`] with nothing to redact, for a command of stack's own that must leave
/// nothing running however it ends: its session is swept also when it exits on its own,
/// cleanly or not (a helper killed from outside, whose children run in groups of their own).
#[cfg(unix)]
pub fn capture_swept(command: &mut Command, timeout: Duration, limit: usize) -> io::Result<Captured> {
    capture_with(command, timeout, limit, None, true, true)
}

/// [`capture`], [`capture_redacted`] and [`capture_swept`]: the command is named for forwarding
/// (`passing` for a user's command, which a signal reaches without ending stack), and its group
/// is killed when it is done, timed out, or stopped after a passed-on signal; with `sweep`, its
/// session is swept then too, as for a command cut short.
#[cfg(unix)]
fn capture_with(command: &mut Command, timeout: Duration, limit: usize, redactor: Option<&Redactor>, passing: bool, sweep: bool) -> io::Result<Captured> {
    use std::os::unix::process::CommandExt;
    forwarder()?;
    let held = forwarded_set();
    let caller_mask = set_mask(libc::SIG_BLOCK, &held)?;
    // A user's command leads a session, ended with it when it is cut short. Prepare
    // `own_session` inside `spawn_named_session` while holding `REGISTRY` so no overlapping
    // spawn can inherit transient macOS helper pipe descriptors between `pipe` and `FD_CLOEXEC`,
    // then finish the helper handshake outside `REGISTRY`.
    let spawned = if passing {
        spawn_named_session(command, caller_mask, spawn_leading)
            .map(|(child, passed, pending)| (OwnedChild::leading_session(child, pending), Some(passed)))
    } else {
        // SAFETY: sigprocmask is async-signal-safe, as pre_exec requires.
        unsafe {
            command.pre_exec(move || os_check(libc::sigprocmask(libc::SIG_SETMASK, &caller_mask, std::ptr::null_mut())));
        }
        spawn_named(command, false, false, spawn_piped).map(|(child, _)| (OwnedChild::new(child), None))
    };
    let (mut child, passed) = match spawned {
        Ok(spawned) => spawned,
        Err(e) => {
            let _ = set_mask(libc::SIG_SETMASK, &caller_mask);
            return Err(e);
        }
    };
    let mut retired = false;
    let piped = set_mask(libc::SIG_SETMASK, &caller_mask).and_then(|_| {
        collect(&mut child, bounded(timeout), limit, redactor, passed, |child, cut_short| {
            let _ = set_mask(libc::SIG_BLOCK, &held);
            retire(child, cut_short || sweep || cancelled(), true);
            retired = true;
        })
    });
    let _ = set_mask(libc::SIG_BLOCK, &held);
    if !retired {
        retire(&mut child, true, true);
    }
    let _ = set_mask(libc::SIG_SETMASK, &caller_mask);
    let piped = piped.map_err(|e| wrap_wait_error(e, &child))?;
    if !piped.timed_out && child.status.is_none() {
        return Err(wrap_wait_error(missing_exit_status_error(&child), &child));
    }
    use std::os::unix::process::ExitStatusExt;
    Ok(Captured {
        exit_code: if piped.timed_out { None } else { child.status.and_then(|s| s.code()) },
        signal: if piped.timed_out { None } else { child.status.and_then(|s| s.signal()) },
        timed_out: piped.timed_out,
        cleanup: child.cleanup.clone(),
        reap_error: child.reap_error.clone(),
        stdout_truncated: piped.stdout.truncated,
        stderr_truncated: piped.stderr.truncated,
        stdout_bytes: piped.stdout.total,
        stderr_bytes: piped.stderr.total,
        stdout: piped.stdout.text(),
        stderr: piped.stderr.text(),
    })
}

/// Spawn in a new process group with piped output and empty input.
#[cfg(unix)]
fn spawn_piped(command: &mut Command) -> io::Result<Child> {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
    spawn_leading(command)
}

/// [`spawn_piped`] for a command [`own_session`] prepared, which leads its group already.
#[cfg(unix)]
fn spawn_leading(command: &mut Command) -> io::Result<Child> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
}

/// What a piped child wrote, and whether `timeout` passed first.
#[cfg(unix)]
struct Piped {
    timed_out: bool,
    stdout: Tail,
    stderr: Tail,
}

/// Drain a child's pipes until it exits or `timeout` elapses, then `finish` it (told whether
/// `timeout` passed) and keep what it wrote meanwhile. With `passed`, the child's group is
/// one signals are passed on to: once [`Passed::expired`], the wait ends too, and the child is
/// finished as a command cut short, though not reported as timed out.
#[cfg(unix)]
fn collect(
    child: &mut OwnedChild,
    timeout: Duration,
    limit: usize,
    redactor: Option<&Redactor>,
    mut passed: Option<Passed>,
    finish: impl FnOnce(&mut OwnedChild, bool),
) -> io::Result<Piped> {
    use std::os::fd::AsRawFd;
    let start = Instant::now();
    let mut stdout = child
        .child
        .as_mut()
        .and_then(|c| c.stdout.take())
        .ok_or_else(|| io::Error::other("missing stdout pipe"))?;
    let mut stderr = child
        .child
        .as_mut()
        .and_then(|c| c.stderr.take())
        .ok_or_else(|| io::Error::other("missing stderr pipe"))?;
    nonblocking(&stdout)?;
    nonblocking(&stderr)?;
    let mut out = Sink::new(limit, redactor);
    let mut err = Sink::new(limit, redactor);
    let (mut out_open, mut err_open) = (true, true);
    // After both pipes close the command is normally exiting; reap it with a short backoff.
    let mut reap_backoff = Duration::from_micros(250);
    let mut stopped = false;
    let timed_out = loop {
        if out_open {
            out_open = drain(&mut stdout, &mut out)?;
        }
        if err_open {
            err_open = drain(&mut stderr, &mut err)?;
        }
        if cancelled() {
            break true;
        }
        if child.check_exited()? {
            break cancelled();
        }
        if passed.as_mut().is_some_and(Passed::expired) {
            stopped = true;
            break false;
        }
        let Some(remaining) = timeout
            .checked_sub(start.elapsed())
            .filter(|r| !r.is_zero())
        else {
            break true;
        };
        let open: Vec<_> = [
            (out_open, stdout.as_raw_fd()),
            (err_open, stderr.as_raw_fd()),
        ]
        .into_iter()
        .filter_map(|(open, fd)| open.then_some(fd))
        .collect();
        if open.is_empty() {
            std::thread::sleep(reap_backoff.min(remaining));
            reap_backoff = (reap_backoff * 2).min(EXIT_CHECK_INTERVAL);
        } else {
            wait_readable(&open, EXIT_CHECK_INTERVAL.min(remaining))?;
        }
    };
    let timed_out = timed_out || cancelled();
    finish(child, timed_out || stopped);
    // These reads never wait for EOF. A detached child cannot keep the server blocked.
    if out_open {
        drain(&mut stdout, &mut out)?;
    }
    if err_open {
        drain(&mut stderr, &mut err)?;
    }
    Ok(Piped { timed_out, stdout: out.finish(), stderr: err.finish() })
}

/// Commands running with signals passed on to them: those of [`output`] (several threads may
/// each run one) and of `run_with_deadline`. The handler, installed once and kept, only
/// writes the signal to a pipe with its arrival number; [`forwarder`] does the rest in an
/// ordinary thread, holding this lock. Commands are spawned and named here, and leave it and
/// are reaped, under the same lock, so a group is signalled only between its command's spawn
/// and its reaping: never a group ID that is not yet named, or one already free for reuse.
#[cfg(unix)]
struct Registry {
    commands: Vec<Named>,
    /// Set once a non-passing signal triggers Stack's default termination action while live
    /// `passing` user commands are retiring. Closes admissions independently of `HANDLED`.
    shutting_down: Option<libc::c_int>,
    /// Unconfirmed cleanup diagnostics recorded by retiring user commands while deferred
    /// default-action shutdown is waiting, flushed to stderr before taking the default action.
    shutdown_unconfirmed: Vec<String>,
}

/// Lifecycle phase of a [`Named`] command in the process-wide signal registry.
#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Actively running: signals with `arrival > since` are forwarded to `group`.
    Running,
    /// Wait ended without an explicit cut-short; settling in-flight signals outside the lock
    /// while keeping the leader unreaped and eligible for new arrivals until the natural-exit
    /// or sweep decision closes under `REGISTRY`.
    Settling,
    /// Running the bounded session sweep outside the registry lock while the leader stays
    /// waitable. Signals arriving during the sweep still count as this command's (keeping a
    /// `passing` command from letting stack take the default action mid-sweep), without
    /// forwarding to the already-killed primary group.
    Sweeping,
    /// Child has been reaped (its PID/group may now be reused). Never forwarded to; kept only
    /// until `HANDLED >= until`.
    Reaped { until: u64 },
}

/// One command's process group; `passing` for a user's command, which a signal reaches without
/// ending stack. A signal is the command's when it arrived after `since` (the arrival number as
/// its spawn began) and, once its window closed, by `until`. A retired command still decides
/// what a signal that arrived for it does; it is forgotten once reaped and every such signal
/// was handled. Its group is signalled only in [`Phase::Running`] and [`Phase::Settling`], while
/// its leader is not yet reaped and owns the group ID (see [`retire`]); never after.
///
/// A `leader` command shares stack's own process group, as a terminal's foreground job does:
/// only its leader is signalled, and only with SIGTERM, which a terminal never sends (an
/// interrupt or hangup from the terminal already reached it). `forwarded` counts the signals
/// passed on to it.
#[cfg(unix)]
struct Named {
    group: i32,
    program: String,
    passing: bool,
    since: u64,
    phase: Phase,
    leader: bool,
    forwarded: u32,
    /// Unconfirmed cleanup diagnostic captured when a `passing` user command retires before
    /// deferred shutdown starts, kept on `Phase::Reaped { until }` until `HANDLED >= until`,
    /// paired with the owning call's [`Cancel`] so ownership transfer is tracked per command.
    unconfirmed: Option<(String, Option<Cancel>)>,
}

#[cfg(unix)]
impl Named {
    /// Whether `signal` applies to this command: an attached terminal foreground command (`leader`)
    /// receives `SIGINT` and `SIGHUP` directly from the terminal rather than through Stack, so
    /// Stack only owns `SIGTERM` for it.
    fn eligible_for_signal(&self, signal: libc::c_int) -> bool {
        !self.leader || signal == libc::SIGTERM
    }

    /// Whether this command is a live (unreaped) `passing` user command eligible for `signal`.
    fn is_live_eligible(&self, signal: libc::c_int) -> bool {
        self.passing && !matches!(self.phase, Phase::Reaped { .. }) && self.eligible_for_signal(signal)
    }

    fn received(&self, arrival: u64, signal: libc::c_int) -> bool {
        let in_window = match self.phase {
            Phase::Running | Phase::Settling | Phase::Sweeping => self.since < arrival,
            Phase::Reaped { until } => self.since < arrival && arrival <= until,
        };
        in_window && self.eligible_for_signal(signal)
    }

    fn forwards(&self) -> bool {
        matches!(self.phase, Phase::Running | Phase::Settling)
    }
}

/// How long a user's command may take to exit after stack passed it an interrupt, terminate or
/// hangup signal, before its whole process group is killed. A second such signal kills it at once.
pub const CANCEL_GRACE: Duration = Duration::from_secs(10);

#[cfg(all(unix, test))]
static CANCEL_GRACE_OVERRIDE: std::sync::Mutex<Option<Duration>> = std::sync::Mutex::new(None);

#[cfg(unix)]
fn cancel_grace() -> Duration {
    #[cfg(test)]
    if let Some(grace) = *CANCEL_GRACE_OVERRIDE.lock().unwrap_or_else(std::sync::PoisonError::into_inner) {
        return grace;
    }
    CANCEL_GRACE
}

/// Signals passed on to `passing` commands so far, so a waiting command looks itself up in the
/// registry only when one came.
#[cfg(unix)]
static PASSED_ON: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The first signal passed on to a `passing` command, 0 before one came.
#[cfg(unix)]
static TERMINATION: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// The first interrupt, terminate or hangup signal stack passed on to a user's command instead
/// of ending: once that command is done, stack should end too (exit 128 + the signal), as the
/// signal asked, whatever the command's own exit status, and start nothing more. `None` while
/// none came. Also set for a signal that came as the command was exiting, too late to reach it.
/// Every signal that arrived while a command ran is handled before its run returns (see
/// [`settle`]), so read once it returns, this already counts them.
#[cfg(unix)]
pub fn passed_on() -> Option<i32> {
    Some(TERMINATION.load(std::sync::atomic::Ordering::SeqCst)).filter(|s| *s != 0)
}

#[cfg(not(unix))]
pub fn passed_on() -> Option<i32> {
    None
}

/// Signals passed on to the command named with `group`, and whether to stop waiting for it.
/// Made by [`spawn_named`] as it names the command, under the registry's lock: every signal
/// passed on to the command after that, however soon, moves [`PASSED_ON`] past `seen`, so it is
/// noticed even when it was handled before the run began to watch.
#[cfg(unix)]
struct Passed {
    group: i32,
    seen: u64,
    forwarded: u32,
    first: Option<Instant>,
}

#[cfg(unix)]
impl Passed {
    /// Whether a signal was passed on to the command and it must now be killed: a second one
    /// came, or [`CANCEL_GRACE`] passed since the first. What becomes of a command that exited
    /// meanwhile is for [`retire`] to decide.
    fn expired(&mut self) -> bool {
        let now = PASSED_ON.load(std::sync::atomic::Ordering::SeqCst);
        if now != self.seen {
            self.seen = now;
            let registry = registry();
            if let Some(named) = registry.commands.iter().find(|c| c.group == self.group && c.phase == Phase::Running) {
                self.forwarded = named.forwarded;
            }
            if self.forwarded > 0 && self.first.is_none() {
                self.first = Some(Instant::now());
            }
        }
        self.forwarded >= 2 || self.first.is_some_and(|first| first.elapsed() >= cancel_grace())
    }
}

#[cfg(unix)]
static REGISTRY: std::sync::Mutex<Registry> = std::sync::Mutex::new(Registry {
    commands: Vec::new(),
    shutting_down: None,
    shutdown_unconfirmed: Vec::new(),
});

/// Longest deferred default-action shutdown waits for affected `passing` user commands to finish
/// retiring and sweeping their sessions (covering startup handshake, `CANCEL_GRACE`,
/// `SESSION_END_LIMIT`, `REAP_LIMIT`, and scheduling margin) before reporting unconfirmed cleanup
/// on stderr and terminating Stack with the received signal.
#[cfg(unix)]
const SHUTDOWN_WAIT_LIMIT: Duration = Duration::from_secs(17);

#[cfg(all(unix, test))]
static SHUTDOWN_LIMIT_OVERRIDE: std::sync::Mutex<Option<Duration>> = std::sync::Mutex::new(None);

/// Optional test hook invoked strictly outside `REGISTRY` right after deferred shutdown claims
/// `registry.shutting_down` and advances `HANDLED`, before the shutdown wait clock starts.
#[cfg(all(unix, test))]
#[allow(clippy::type_complexity)]
static SHUTDOWN_WAIT_HOOK: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>> = std::sync::Mutex::new(None);

#[cfg(all(unix, test))]
fn on_shutdown_wait_start() {
    let hook = SHUTDOWN_WAIT_HOOK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(hook) = hook {
        hook();
    }
}

/// Optional test diagnostic sink replacing direct `STDERR_FILENO` writes during deferred shutdown
/// so tests can prove `REGISTRY` is released and stalled sinks are bounded independently.
#[cfg(all(unix, test))]
#[allow(clippy::type_complexity)]
static SHUTDOWN_DIAGNOSTIC_SINK: std::sync::Mutex<Option<std::sync::Arc<dyn Fn(&[u8]) + Send + Sync>>> =
    std::sync::Mutex::new(None);

/// Optional test hook invoked in [`write_shutdown_diagnostics`] after spawning the writer thread
/// and before starting `done_rx.recv_timeout(budget)`, so tests can establish ordering before the
/// diagnostic budget clock begins.
#[cfg(all(unix, test))]
#[allow(clippy::type_complexity)]
static SHUTDOWN_DIAG_BUDGET_GATE: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>> = std::sync::Mutex::new(None);

#[cfg(all(unix, test))]
fn on_shutdown_diag_budget_start() {
    let hook = SHUTDOWN_DIAG_BUDGET_GATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(hook) = hook {
        hook();
    }
}

/// Optional test hook invoked in [`wait_for_deferred_shutdown`] right as a returning caller enters
/// the deferred-shutdown park, proving it actually reached the exit wait before a diagnostic sink
/// is released.
#[cfg(all(unix, test))]
#[allow(clippy::type_complexity)]
static SHUTDOWN_EXIT_WAIT_HOOK: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>> = std::sync::Mutex::new(None);

#[cfg(all(unix, test))]
fn on_enter_deferred_shutdown_wait() {
    let hook = SHUTDOWN_EXIT_WAIT_HOOK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(unix)]
fn shutdown_wait_limit() -> Duration {
    #[cfg(test)]
    if let Some(limit) = *SHUTDOWN_LIMIT_OVERRIDE.lock().unwrap_or_else(std::sync::PoisonError::into_inner) {
        return limit;
    }
    SHUTDOWN_WAIT_LIMIT
}

/// Portion of [`shutdown_wait_limit`] reserved for best-effort stderr diagnostic flushing so
/// `wait_deadline + diag_budget <= shutdown_wait_limit`.
#[cfg(unix)]
fn shutdown_diagnostic_budget(total: Duration) -> Duration {
    (total / 4)
        .min(Duration::from_millis(500))
        .max(Duration::from_millis(50).min(total))
}

/// Test-only seam forcing writer-thread spawn failure in `write_shutdown_diagnostics`.
#[cfg(all(unix, test))]
static FORCE_DIAG_SPAWN_FAIL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Test-only seam simulating a non-terminating `libc::raise(signal)` (such as Linux PID 1
/// where `SIG_DFL` is ignored by the kernel).
#[cfg(all(unix, test))]
static SIMULATE_NON_TERMINATING_RAISE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Restore `signal`'s default action, unblock it in the calling thread, and raise it to end Stack
/// with that signal's termination status. If raising returns without ending the process (for
/// example Linux PID 1, where `SIGNAL_UNKILLABLE` drops `SIG_DFL` signals), immediately exit with
/// `128 + signal` without flushing stdio or running exit handlers. Async-signal-safe so it can be
/// called from [`report_signal`] as well as the signal dispatcher.
#[cfg(unix)]
fn terminate_for_signal(signal: libc::c_int) -> ! {
    // SAFETY: signal, sigemptyset, sigaddset, pthread_sigmask, raise, and _exit are all
    // async-signal-safe POSIX functions.
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, signal);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
        #[cfg(test)]
        let skip_raise = SIMULATE_NON_TERMINATING_RAISE.load(std::sync::atomic::Ordering::SeqCst);
        #[cfg(not(test))]
        let skip_raise = false;
        if !skip_raise {
            libc::raise(signal);
        }
        libc::_exit(128 + signal);
    }
}

/// Write `bytes` directly to `STDERR_FILENO` without acquiring Rust's global `StderrLock` so a
/// blocked `eprintln!` on another thread cannot stall shutdown diagnostics.
#[cfg(unix)]
fn write_stderr_direct(mut bytes: &[u8]) {
    while !bytes.is_empty() {
        // SAFETY: writing from a valid byte slice to standard error.
        let n = unsafe { libc::write(libc::STDERR_FILENO, bytes.as_ptr().cast(), bytes.len()) };
        if n > 0 {
            bytes = &bytes[n as usize..];
        } else if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        } else {
            break;
        }
    }
}

/// Maximum concurrent best-effort stderr writer threads for explicit MCP cancellation warnings.
/// Kept at 1 so an unread stderr pipe cannot accumulate blocked threads across repeated
/// cancellations; additional warnings while that writer is occupied are dropped and counted.
#[cfg(unix)]
const MAX_BEST_EFFORT_STDERR_WRITERS: usize = 1;

#[cfg(unix)]
static BEST_EFFORT_STDERR_IN_FLIGHT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(unix)]
static BEST_EFFORT_STDERR_DROPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(unix)]
struct BestEffortWriterSlot;

#[cfg(unix)]
impl BestEffortWriterSlot {
    fn try_acquire() -> Option<Self> {
        use std::sync::atomic::Ordering::SeqCst;
        let mut current = BEST_EFFORT_STDERR_IN_FLIGHT.load(SeqCst);
        loop {
            if current >= MAX_BEST_EFFORT_STDERR_WRITERS {
                return None;
            }
            match BEST_EFFORT_STDERR_IN_FLIGHT.compare_exchange_weak(current, current + 1, SeqCst, SeqCst) {
                Ok(_) => return Some(Self),
                Err(next) => current = next,
            }
        }
    }
}

#[cfg(unix)]
impl Drop for BestEffortWriterSlot {
    fn drop(&mut self) {
        BEST_EFFORT_STDERR_IN_FLIGHT.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Number of best-effort cancellation stderr warnings dropped because the single bounded writer
/// slot was already occupied (or its thread could not be spawned).
#[cfg(unix)]
pub fn best_effort_stderr_dropped() -> u64 {
    BEST_EFFORT_STDERR_DROPPED.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(not(unix))]
pub fn best_effort_stderr_dropped() -> u64 {
    0
}

/// Best-effort diagnostic write bounded by `budget` independently of the sink (pipe, TTY, or test
/// hook). Never holds `REGISTRY`. If the bounded writer thread cannot be spawned, the write is
/// skipped immediately rather than risking a blocking write on `STDERR_FILENO`. Waits for the
/// write no later than `until`, however long starting it took.
#[cfg(unix)]
fn write_shutdown_diagnostics(bytes: &[u8], budget: Duration, until: Instant) {
    write_bounded_stderr(bytes, budget, None, Some(until));
}

#[cfg(unix)]
fn write_bounded_stderr(bytes: &[u8], budget: Duration, slot: Option<BestEffortWriterSlot>, until: Option<Instant>) {
    if bytes.is_empty() || budget.is_zero() {
        return;
    }
    #[cfg(test)]
    let test_sink = SHUTDOWN_DIAGNOSTIC_SINK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let payload = bytes.to_vec();
    let counted = slot.is_some();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let spawned = {
        #[cfg(test)]
        let force_fail = FORCE_DIAG_SPAWN_FAIL.load(std::sync::atomic::Ordering::SeqCst);
        #[cfg(not(test))]
        let force_fail = false;
        if force_fail {
            drop(slot);
            Err(io::Error::new(io::ErrorKind::WouldBlock, "injected thread spawn failure"))
        } else {
            std::thread::Builder::new()
                .name("stack-shutdown-stderr".into())
                .spawn(move || {
                    let _slot = slot;
                    #[cfg(test)]
                    if let Some(sink) = test_sink {
                        sink(&payload);
                        let _ = done_tx.send(());
                        return;
                    }
                    write_stderr_direct(&payload);
                    let _ = done_tx.send(());
                })
        }
    };
    if spawned.is_ok() {
        #[cfg(test)]
        on_shutdown_diag_budget_start();
        match until {
            Some(until) => {
                let now = Instant::now();
                let wait = until.saturating_duration_since(now);
                if !wait.is_zero() {
                    let _ = done_rx.recv_timeout(wait);
                }
                #[cfg(test)]
                on_shutdown_diag_waited(now, wait);
            }
            None => {
                let _ = done_rx.recv_timeout(budget);
            }
        }
    } else if counted {
        BEST_EFFORT_STDERR_DROPPED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Format an unconfirmed cleanup diagnostic associated with its user command (`program` and
/// leader PID) so stderr carries the same evidence even when `cleanup.pids` is empty.
#[cfg(unix)]
fn format_shutdown_diagnostic(program: &str, pid: i32, cleanup: &Cleanup, reap_error: Option<&str>) -> Option<String> {
    let summary = cleanup.unconfirmed_summary()?;
    let label = if program.is_empty() {
        format!("command (pid {pid})")
    } else {
        format!("command {program} (pid {pid})")
    };
    if let Some(reap_err) = reap_error.filter(|err| !summary.contains(err)) {
        Some(format!("{label}: {summary}; child reap failed ({reap_err})"))
    } else {
        Some(format!("{label}: {summary}"))
    }
}

/// Route CLI and MCP returns through the single deferred-shutdown owner when deferred shutdown
/// has claimed process termination, preventing `main` from exiting normally (e.g. code 143)
/// before shutdown diagnostics are flushed and Stack terminates with the original signal.
/// Bounds its wait with `shutdown_wait_limit() + 2s` and falls back to [`terminate_for_signal`]
/// so a failed dispatcher thread can never hang `main`.
#[cfg(unix)]
pub fn wait_for_deferred_shutdown() {
    use std::sync::atomic::Ordering::SeqCst;
    let park_for_shutdown = |signal: libc::c_int| -> ! {
        #[cfg(test)]
        on_enter_deferred_shutdown_wait();
        let deadline = Instant::now() + shutdown_wait_limit() + Duration::from_secs(2);
        loop {
            let Some(rem) = deadline.checked_duration_since(Instant::now()).filter(|r| !r.is_zero()) else {
                terminate_for_signal(signal);
            };
            std::thread::park_timeout(rem);
        }
    };
    let shutting_down = registry().shutting_down;
    if let Some(signal) = shutting_down {
        park_for_shutdown(signal);
    }
    let arrival = ARRIVALS.load(SeqCst);
    if arrival > HANDLED.load(SeqCst) {
        settle(arrival);
    }
    let shutting_down = registry().shutting_down;
    if let Some(signal) = shutting_down {
        park_for_shutdown(signal);
    }
}

#[cfg(not(unix))]
pub fn wait_for_deferred_shutdown() {}

#[cfg(all(unix, test))]
pub(crate) fn deferred_shutdown_claimed_for_test() -> bool {
    registry().shutting_down.is_some()
}

/// Write `bytes` best-effort to stderr within `budget`, without holding `REGISTRY` or Rust's
/// global `StderrLock`. At most [`MAX_BEST_EFFORT_STDERR_WRITERS`] (1) writer thread may be
/// outstanding at a time so an unread stderr pipe cannot accumulate blocked threads; additional
/// warnings while that slot is occupied (or if the writer thread cannot spawn) are dropped and
/// counted in [`best_effort_stderr_dropped`].
#[cfg(unix)]
pub fn write_best_effort_stderr(bytes: &[u8], budget: Duration) {
    if bytes.is_empty() || budget.is_zero() {
        return;
    }
    let Some(slot) = BestEffortWriterSlot::try_acquire() else {
        BEST_EFFORT_STDERR_DROPPED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        return;
    };
    write_bounded_stderr(bytes, budget, Some(slot), None);
}

#[cfg(not(unix))]
pub fn write_best_effort_stderr(bytes: &[u8], _budget: Duration) {
    let _ = io::Write::write_all(&mut io::stderr(), bytes);
}

/// Drain saved unconfirmed diagnostics and list any still-unretired eligible `passing` commands
/// under an already-held `REGISTRY` lock.
#[cfg(unix)]
fn snapshot_shutdown_state(reg: &mut Registry, signal: libc::c_int) -> (Vec<String>, Vec<String>) {
    let diagnostics: Vec<String> = reg.shutdown_unconfirmed.drain(..).collect();
    let unretired: Vec<String> = reg
        .commands
        .iter()
        .filter(|c| c.is_live_eligible(signal))
        .map(|c| {
            if c.program.is_empty() {
                format!("pid {}", c.group)
            } else {
                format!("{} (pid {})", c.program, c.group)
            }
        })
        .collect();
    (diagnostics, unretired)
}

/// Write snapshotted shutdown diagnostics with a bounded budget (strictly outside `REGISTRY`),
/// and terminate Stack with `signal` (non-returning). The write gets `diag_budget`, cut to what
/// is left until `deadline`, the end of the whole shutdown wait.
#[cfg(unix)]
fn finalize_deferred_shutdown(
    signal: libc::c_int,
    deadline: Instant,
    diag_budget: Duration,
    diagnostics: Vec<String>,
    unretired: Vec<String>,
    registry_busy: bool,
) -> ! {
    let mut buf = Vec::new();
    for msg in diagnostics {
        let _ = io::Write::write_fmt(&mut buf, format_args!("stack: {msg}\n"));
    }
    if !unretired.is_empty() {
        let _ = io::Write::write_fmt(
            &mut buf,
            format_args!(
                "stack: shutdown limit elapsed after signal {signal}; cleanup could not be confirmed for running command(s) {}\n",
                unretired.join(", ")
            ),
        );
    } else if registry_busy {
        let _ = io::Write::write_fmt(
            &mut buf,
            format_args!(
                "stack: shutdown limit elapsed after signal {signal}; cleanup could not be confirmed (process registry busy)\n"
            ),
        );
    }
    let now = Instant::now();
    let diag_budget = diag_budget.min(deadline.saturating_duration_since(now));
    write_shutdown_diagnostics(&buf, diag_budget, now + diag_budget);
    terminate_for_signal(signal);
}

/// Optional test hook invoked in [`write_shutdown_diagnostics`] once its wait for the writer is
/// over (or skipped), with when that wait started and how long it was.
#[cfg(all(unix, test))]
#[allow(clippy::type_complexity)]
static SHUTDOWN_DIAG_WAIT_HOOK: std::sync::Mutex<Option<Box<dyn FnOnce(Instant, Duration) + Send>>> = std::sync::Mutex::new(None);

#[cfg(all(unix, test))]
fn on_shutdown_diag_waited(started: Instant, wait: Duration) {
    let hook = SHUTDOWN_DIAG_WAIT_HOOK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(hook) = hook {
        hook(started, wait);
    }
}

/// Nonblocking write end of the wakeup pipe notified when a command retires during deferred
/// shutdown so [`forwarder`]'s poll loop re-evaluates shutdown completion immediately.
#[cfg(unix)]
static SHUTDOWN_WAKE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[cfg(unix)]
fn notify_shutdown_waiter() {
    let fd = SHUTDOWN_WAKE.load(std::sync::atomic::Ordering::SeqCst);
    if fd >= 0 {
        let byte = 1u8;
        // SAFETY: single-byte nonblocking wakeup write to owned pipe fd.
        let _ = unsafe { libc::write(fd, std::ptr::addr_of!(byte).cast(), 1) };
    }
}

#[cfg(unix)]
fn drain_nonblocking_pipe(fd: libc::c_int) {
    let mut scratch = [0u8; 64];
    loop {
        // SAFETY: draining owned nonblocking pipe into local buffer.
        let n = unsafe { libc::read(fd, scratch.as_mut_ptr().cast(), scratch.len()) };
        if n <= 0 {
            break;
        }
    }
}

#[cfg(unix)]
fn registry() -> std::sync::MutexGuard<'static, Registry> {
    REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(unix)]
fn try_lock_registry() -> Option<std::sync::MutexGuard<'static, Registry>> {
    match REGISTRY.try_lock() {
        Ok(guard) => Some(guard),
        Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}

#[cfg(unix)]
fn try_lock_registry_until(deadline: Instant) -> Option<std::sync::MutexGuard<'static, Registry>> {
    if let Some(guard) = try_lock_registry() {
        return Some(guard);
    }
    let mut step = Duration::from_millis(1);
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return try_lock_registry();
        }
        std::thread::sleep(step.min(rem));
        if let Some(guard) = try_lock_registry() {
            return Some(guard);
        }
        step = (step * 2).min(Duration::from_millis(10));
    }
}

/// Signals reported so far: each report carries its number, taken as the handler's first act.
#[cfg(unix)]
static ARRIVALS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Every report numbered up to this one was handled (passed on without ending stack: one that
/// ends stack leaves nothing to wait for).
#[cfg(unix)]
static HANDLED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Notified each time [`HANDLED`] moves, for [`settle`].
#[cfg(unix)]
static SETTLED: (std::sync::Mutex<()>, std::sync::Condvar) = (std::sync::Mutex::new(()), std::sync::Condvar::new());

/// Held by a test to keep reports read meanwhile from being handled, as a busy machine may
/// delay the thread that handles them.
#[cfg(all(unix, test))]
static READER_GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Where a command is in its admission (see [`spawn_named`]) or retirement (see [`retire`]),
/// for a test that delivers a signal there: `Deciding` before it takes the registry's lock,
/// `Admitted` holding it, its boundary checked, before the spawn, `Registered` once it is named
/// and the lock released, before its run watches it, and `Retiring` once its run is done
/// watching, before retirement takes the lock.
#[cfg(all(unix, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Deciding,
    Admitted,
    Registered,
    Retiring,
}

/// Run by a test at each [`Stage`], in the thread running the command.
#[cfg(all(unix, test))]
#[allow(clippy::type_complexity)]
static STAGE_HOOK: std::sync::Mutex<Option<Box<dyn FnMut(Stage) + Send>>> = std::sync::Mutex::new(None);

#[cfg(all(unix, test))]
fn stage(reached: Stage) {
    if let Some(hook) = STAGE_HOOK.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_mut() {
        hook(reached);
    }
}

/// One-shot hook invoked outside `REGISTRY` right after `settle(pending)` returns in
/// `retire`'s `Phase::Settling` loop and before reacquiring `REGISTRY`, so concurrency tests
/// can guarantee a second signal is dispatched while the entry is still in `Phase::Settling`.
#[cfg(all(unix, test))]
#[allow(clippy::type_complexity)]
static AFTER_SETTLE_HOOK: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>> = std::sync::Mutex::new(None);

#[cfg(all(unix, test))]
fn on_after_settle() {
    let hook = AFTER_SETTLE_HOOK.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    if let Some(hook) = hook {
        hook();
    }
}

/// One-shot hook invoked outside both `REGISTRY` and its own mutex just before a command runs
/// its bounded session sweep, so a concurrency test can hold the sweep while other threads
/// spawn commands and handle signals.
#[cfg(all(unix, test))]
#[allow(clippy::type_complexity)]
static SWEEP_HOOK: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>> = std::sync::Mutex::new(None);

#[cfg(all(unix, test))]
fn on_sweep() {
    let hook = SWEEP_HOOK.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    if let Some(hook) = hook {
        hook();
    }
}

/// Optional queue of synthetic reap errors injected into `OwnedChild::try_reap` by unit tests so
/// standalone consuming-wait failures and non-`ECHILD` ownership can be tested at the real
/// `capture_redacted`, `run_with_deadline`, and `run_attached` boundaries.
#[cfg(all(unix, test))]
pub(crate) static TEST_REAP_ERRORS: std::sync::Mutex<std::collections::VecDeque<libc::c_int>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());

#[cfg(all(unix, test))]
fn take_test_reap_error() -> Option<io::Error> {
    TEST_REAP_ERRORS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .pop_front()
        .map(io::Error::from_raw_os_error)
}

/// One-shot hook invoked outside `REGISTRY` when teardown waits boundedly for a child that did
/// not reap immediately, so concurrency tests can prove blocking waits never hold `REGISTRY`.
#[cfg(all(unix, test))]
#[allow(clippy::type_complexity)]
static REAP_WAIT_HOOK: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>> = std::sync::Mutex::new(None);

#[cfg(all(unix, test))]
fn on_reap_wait() {
    let hook = REAP_WAIT_HOOK.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    if let Some(hook) = hook {
        hook();
    }
}

/// One-shot hook invoked outside `REGISTRY` just before shutting down the macOS in-session
/// helper, so concurrency tests can prove helper shutdown never holds `REGISTRY`.
#[cfg(all(target_os = "macos", test))]
#[allow(clippy::type_complexity)]
static HELPER_SHUTDOWN_HOOK: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>> = std::sync::Mutex::new(None);

#[cfg(all(target_os = "macos", test))]
fn on_helper_shutdown() {
    let hook = HELPER_SHUTDOWN_HOOK.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    if let Some(hook) = hook {
        hook();
    }
}

/// Times [`settle`] had to wait, for a test that holds the reader back.
#[cfg(all(unix, test))]
static SETTLE_WAITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Wait until every report numbered up to `arrival` was handled: passed on, with what stack
/// owes it recorded (see [`passed_on`]), or ending stack. Reports are handled in
/// [`forwarder`]'s thread, which may run only after the command a signal was for is done, or
/// after a signal that came between commands; what ran it must not judge it, nor start the
/// next, before then. A report counted is already being written (see [`report_signal`]), so
/// this ends. Never called holding the registry's lock, which handling takes.
#[cfg(unix)]
fn settle(arrival: u64) {
    let (lock, moved) = &SETTLED;
    let mut guard = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    #[cfg(test)]
    if HANDLED.load(std::sync::atomic::Ordering::SeqCst) < arrival {
        SETTLE_WAITS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    while HANDLED.load(std::sync::atomic::Ordering::SeqCst) < arrival {
        guard = moved.wait(guard).unwrap_or_else(std::sync::PoisonError::into_inner);
    }
}

/// The write end of the pipe the handler reports signals through, once [`forwarder`] runs.
#[cfg(unix)]
static WAKE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// Bytes of one report: the signal, then its arrival number. Smaller than `PIPE_BUF`, so each
/// is written whole; the reader collects whole reports.
#[cfg(unix)]
const REPORT_SIZE: usize = 16;

/// Tell [`forwarder`] which signal came, and when. Only atomics, `write`, `signal` and
/// `raise`, which are async-signal-safe; errno is kept for the interrupted code. A report that
/// cannot be written (thousands queued) takes the default action at once, ending stack, so no
/// report is ever lost.
#[cfg(unix)]
extern "C" fn report_signal(signal: libc::c_int) {
    let arrival = ARRIVALS.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    let fd = WAKE.load(std::sync::atomic::Ordering::SeqCst);
    let mut record = [0u8; REPORT_SIZE];
    record[0] = signal as u8;
    record[8..].copy_from_slice(&arrival.to_ne_bytes());
    // SAFETY: errno is thread-local and saved around write. The raised signal is blocked while
    // this handler runs and is delivered, with the default action, once it returns.
    unsafe {
        let errno = *errno_location();
        let written = fd >= 0 && libc::write(fd, record.as_ptr().cast(), REPORT_SIZE) == REPORT_SIZE as isize;
        *errno_location() = errno;
        if !written {
            terminate_for_signal(signal);
        }
    }
}



#[cfg(target_os = "macos")]
unsafe fn errno_location() -> *mut libc::c_int {
    libc::__error()
}

#[cfg(all(unix, not(target_os = "macos")))]
unsafe fn errno_location() -> *mut libc::c_int {
    libc::__errno_location()
}

/// Start, once, the thread that handles reported signals, and install the handler for each
/// forwarded signal stack does not ignore (one ignored then stays ignored). A signal is passed
/// on to every command named before it arrived. When all of them are `run_with_deadline`'s,
/// stack goes on; otherwise, or when there were none, it takes the default action and ends
/// stack, as it would have without the handler (stack installs no handlers of its own
/// besides this one).
#[cfg(unix)]
fn forwarder() -> io::Result<()> {
    static STARTED: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
    STARTED
        .get_or_init(|| {
            let mut fds = [0; 2];
            // SAFETY: pipe writes two descriptors into the array.
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error().to_string());
            }
            let mut wake_fds = [0; 2];
            // SAFETY: pipe writes two descriptors into the array.
            if unsafe { libc::pipe(wake_fds.as_mut_ptr()) } != 0 {
                let err = io::Error::last_os_error().to_string();
                unsafe {
                    libc::close(fds[0]);
                    libc::close(fds[1]);
                }
                return Err(err);
            }
            for fd in [fds[0], fds[1], wake_fds[0], wake_fds[1]] {
                // SAFETY: plain fcntl on descriptors this function owns.
                unsafe {
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                    libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK);
                }
            }
            let sig_read = fds[0];
            let wake_read = wake_fds[0];
            std::thread::Builder::new()
                .name("stack-signals".into())
                .spawn(move || {
                    let mut record = [0u8; REPORT_SIZE];
                    let mut filled = 0;
                    // Reports handled beyond the contiguous boundary: they may be read out of
                    // order, as a handler can be paused between taking its number and writing.
                    let mut ahead = std::collections::BTreeSet::new();
                    // Active deferred default-action shutdown owned directly by this loop so
                    // signal dispatch stays active without requiring a second shutdown thread:
                    // `(signal, wait_deadline, diag_budget, deadline)`, where `deadline`, the end
                    // of the whole wait, is `wait_deadline + diag_budget`.
                    let mut shutdown: Option<(libc::c_int, Instant, Duration, Instant)> = None;
                    loop {
                        if let Some((sig, wait_deadline, diag_budget, deadline)) = shutdown {
                            // Never block on `REGISTRY` past `wait_deadline` if another thread
                            // stalls while holding it.
                            let Some(mut reg) = try_lock_registry_until(wait_deadline) else {
                                finalize_deferred_shutdown(sig, deadline, diag_budget, Vec::new(), Vec::new(), true);
                            };
                            if Instant::now() >= wait_deadline {
                                let (diagnostics, unretired) = snapshot_shutdown_state(&mut reg, sig);
                                drop(reg);
                                finalize_deferred_shutdown(sig, deadline, diag_budget, diagnostics, unretired, false);
                            }
                            if !reg.commands.iter().any(|c| c.is_live_eligible(sig)) {
                                let diagnostics: Vec<String> = reg.shutdown_unconfirmed.drain(..).collect();
                                drop(reg);
                                finalize_deferred_shutdown(sig, deadline, diag_budget, diagnostics, Vec::new(), false);
                            }
                            drop(reg);
                        }

                        let mut pfds = [
                            libc::pollfd { fd: sig_read, events: libc::POLLIN, revents: 0 },
                            libc::pollfd { fd: wake_read, events: libc::POLLIN, revents: 0 },
                        ];
                        let (nfds, timeout_ms) = match shutdown {
                            None => (1, -1),
                            Some((_, wait_deadline, _, _)) => {
                                let rem = wait_deadline.saturating_duration_since(Instant::now());
                                if rem.is_zero() {
                                    continue;
                                }
                                (2, rem.as_millis().min(i32::MAX as u128).max(1) as libc::c_int)
                            }
                        };
                        // SAFETY: polling owned pipe descriptors.
                        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), nfds, timeout_ms) };
                        if rc <= 0 {
                            continue;
                        }
                        if nfds == 2 && (pfds[1].revents & libc::POLLIN) != 0 {
                            drain_nonblocking_pipe(wake_read);
                        }
                        if (pfds[0].revents & libc::POLLIN) == 0 {
                            continue;
                        }

                        // SAFETY: reads into the unfilled rest of a local buffer from a nonblocking pipe.
                        let n = unsafe { libc::read(sig_read, record[filled..].as_mut_ptr().cast(), REPORT_SIZE - filled) };
                        if n <= 0 {
                            continue;
                        }
                        filled += n as usize;
                        if filled < REPORT_SIZE {
                            continue;
                        }
                        filled = 0;
                        #[cfg(test)]
                        drop(READER_GATE.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
                        let signal = libc::c_int::from(record[0]);
                        let arrival = u64::from_ne_bytes(record[8..].try_into().expect("eight bytes"));
                        let mut registry = match shutdown {
                            Some((shutdown_sig, wait_deadline, diag_budget, deadline)) => match try_lock_registry_until(wait_deadline) {
                                Some(reg) => reg,
                                None => finalize_deferred_shutdown(shutdown_sig, deadline, diag_budget, Vec::new(), Vec::new(), true),
                            },
                            None => registry(),
                        };
                        let (targets, goes_on) = decide(&mut registry.commands, arrival, signal);
                        for (group, leader) in &targets {
                            if u32::try_from(*group).is_ok_and(|pid| inspect_waitable_pid(pid) == Waitability::Waitable) {
                                // SAFETY: the group (or a leader's PID) is that of a command whose
                                // leader was just confirmed waitable and cannot be reaped while
                                // this lock is held.
                                unsafe { libc::kill(if *leader { *group } else { -group }, signal) };
                            }
                        }
                        // Stack still owes the signal its end once the command is done, also
                        // when the command was unnamed (it was exiting) before this was read:
                        // what runs it must not take the command's own exit as the outcome.
                        let already_shutting_down = registry.shutting_down.is_some();
                        let has_eligible_live_passing = registry
                            .commands
                            .iter()
                            .any(|c| c.is_live_eligible(signal) && c.received(arrival, signal));
                        // When this signal ends Stack (`!goes_on`), collect any unconfirmed
                        // cleanup reports saved on eligible `passing` commands still waiting in
                        // the registry (including `Phase::Reaped { until }` entries retiring ahead
                        // of dispatch, even if reports arrive out of order) before
                        // `forget_settled` can remove them or Stack terminates.
                        if !goes_on {
                            let mut pending_diags = Vec::new();
                            for command in registry.commands.iter_mut() {
                                if command.passing && command.eligible_for_signal(signal) {
                                    if let Some((diag, call)) = command.unconfirmed.take() {
                                        if let Some(call) = call {
                                            call.mark_shutdown_owned_report();
                                        }
                                        pending_diags.push(diag);
                                    }
                                }
                            }
                            registry.shutdown_unconfirmed.extend(pending_diags);
                        }
                        let has_pending_reports = !registry.shutdown_unconfirmed.is_empty();
                        let defer_default = !goes_on && (has_eligible_live_passing || already_shutting_down || has_pending_reports);
                        if goes_on || defer_default {
                            if goes_on || has_eligible_live_passing || has_pending_reports {
                                let _ = TERMINATION.compare_exchange(
                                    0,
                                    signal,
                                    std::sync::atomic::Ordering::SeqCst,
                                    std::sync::atomic::Ordering::SeqCst,
                                );
                                if !targets.is_empty() {
                                    PASSED_ON.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                }
                            }
                            let start_shutdown_waiter = defer_default && !already_shutting_down;
                            if start_shutdown_waiter {
                                // Close new command admissions independently of `HANDLED`, then
                                // advance `HANDLED` so retiring/settling commands make progress
                                // and subsequent signals (e.g. a second SIGTERM) are still read.
                                registry.shutting_down = Some(signal);
                            }
                            ahead.insert(arrival);
                            let mut boundary = HANDLED.load(std::sync::atomic::Ordering::SeqCst);
                            while ahead.remove(&(boundary + 1)) {
                                boundary += 1;
                            }
                            HANDLED.store(boundary, std::sync::atomic::Ordering::SeqCst);
                            forget_settled(&mut registry);
                            let _waiting = SETTLED.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                            SETTLED.1.notify_all();
                            drop(_waiting);
                            drop(registry);
                            if start_shutdown_waiter {
                                #[cfg(test)]
                                on_shutdown_wait_start();
                                let total = shutdown_wait_limit();
                                let diag_budget = shutdown_diagnostic_budget(total);
                                let deadline = Instant::now() + total;
                                let wait_deadline = deadline - diag_budget;
                                shutdown = Some((signal, wait_deadline, diag_budget, deadline));
                            }
                            continue;
                        }
                        drop(registry);
                        terminate_for_signal(signal);
                    }
                })
                .map_err(|e| e.to_string())?;
            WAKE.store(fds[1], std::sync::atomic::Ordering::SeqCst);
            SHUTDOWN_WAKE.store(wake_fds[1], std::sync::atomic::Ordering::SeqCst);
            install_forwarding(report_signal).map(|_| ()).map_err(|e| e.to_string())
        })
        .clone()
        .map_err(io::Error::other)
}

/// What `signal`, numbered `arrival`, does: the groups to pass it on to (its commands in
/// [`Phase::Running`] or [`Phase::Settling`], each with whether it is a `leader` signalled
/// alone), and whether stack goes on, which it does only when the signal had commands and all
/// of them were `passing`. Each command it is passed on to counts it.
#[cfg(unix)]
fn decide(commands: &mut [Named], arrival: u64, signal: libc::c_int) -> (Vec<(i32, bool)>, bool) {
    let mut targets = Vec::new();
    let (mut any, mut all_passing) = (false, true);
    for command in commands.iter_mut().filter(|c| c.received(arrival, signal)) {
        any = true;
        all_passing &= command.passing;
        if command.forwards() {
            command.forwarded += 1;
            targets.push((command.group, command.leader));
        }
    }
    (targets, any && all_passing)
}

/// What is told the PID of a spawned command (see [`on_next_spawn`]).
type SpawnReport = Box<dyn FnOnce(u32)>;

thread_local! {
    /// What the next command this thread spawns is reported to (see [`on_next_spawn`]).
    static ON_SPAWN: std::cell::RefCell<Option<SpawnReport>> = const { std::cell::RefCell::new(None) };
}

/// Report the PID of the next command this thread spawns through a function here to `hook`
/// (Stack records a command it starts for a checkout this way). Cleared when the returned guard
/// is dropped, whether or not anything was spawned.
pub fn on_next_spawn(hook: SpawnReport) -> SpawnHook {
    ON_SPAWN.with(|h| *h.borrow_mut() = Some(hook));
    SpawnHook(())
}

/// Clears what [`on_next_spawn`] set when dropped.
pub struct SpawnHook(());

impl Drop for SpawnHook {
    fn drop(&mut self) {
        ON_SPAWN.with(|h| h.borrow_mut().take());
    }
}

/// Spawn `command` and name its process group (see [`Registry`]), under the registry's lock.
/// A signal arriving from the moment the spawn begins is the command's too. A `leader` command
/// stays in stack's own group; its PID names it. Nothing is spawned while a signal that
/// already arrived is still to be handled (see [`settle`]): one that ends stack does so first.
/// Returns the command with what watches it for the signals passed on to it, which counts
/// from its naming, not from when its run gets to watching.
/// Spawn a session-leading user command under `REGISTRY`: prepares [`own_session`] (including
/// macOS helper pipes + `FD_CLOEXEC`) while `REGISTRY` is held so overlapping spawns cannot
/// inherit transient control descriptors, then releases `REGISTRY` before the caller finishes
/// the helper handshake.
#[cfg(unix)]
fn spawn_named_session(
    command: &mut Command,
    caller_mask: libc::sigset_t,
    spawn: impl FnOnce(&mut Command) -> io::Result<Child>,
) -> io::Result<(Child, Passed, PendingSessionHelper)> {
    use std::os::unix::process::CommandExt;
    check_sigchld_waitable()?;
    let (mut registry, since) = admitted()?;
    #[cfg(test)]
    stage(Stage::Admitted);
    let pending = own_session(command)?;
    // SAFETY: sigprocmask is async-signal-safe, as pre_exec requires; registered after
    // `own_session` so forwarded signals stay blocked while the helper is forked.
    unsafe {
        command.pre_exec(move || os_check(libc::sigprocmask(libc::SIG_SETMASK, &caller_mask, std::ptr::null_mut())));
    }
    let program = command.get_program().to_string_lossy().into_owned();
    let child = spawn(command)?;
    let group = child.id() as i32;
    registry.commands.push(Named {
        group,
        program,
        passing: true,
        since,
        phase: Phase::Running,
        leader: false,
        forwarded: 0,
        unconfirmed: None,
    });
    let passed = Passed { group, seen: PASSED_ON.load(std::sync::atomic::Ordering::SeqCst), forwarded: 0, first: None };
    drop(registry);
    #[cfg(test)]
    stage(Stage::Registered);
    if let Some(hook) = ON_SPAWN.with(|h| h.borrow_mut().take()) {
        hook(child.id());
    }
    Ok((child, passed, pending))
}

#[cfg(unix)]
fn spawn_named(command: &mut Command, passing: bool, leader: bool, spawn: impl FnOnce(&mut Command) -> io::Result<Child>) -> io::Result<(Child, Passed)> {
    check_sigchld_waitable()?;
    let (mut registry, since) = admitted()?;
    #[cfg(test)]
    stage(Stage::Admitted);
    let program = command.get_program().to_string_lossy().into_owned();
    let child = spawn(command)?;
    let group = child.id() as i32;
    registry.commands.push(Named {
        group,
        program,
        passing,
        since,
        phase: Phase::Running,
        leader,
        forwarded: 0,
        unconfirmed: None,
    });
    let passed = Passed { group, seen: PASSED_ON.load(std::sync::atomic::Ordering::SeqCst), forwarded: 0, first: None };
    drop(registry);
    #[cfg(test)]
    stage(Stage::Registered);
    if let Some(hook) = ON_SPAWN.with(|h| h.borrow_mut().take()) {
        hook(child.id());
    }
    Ok((child, passed))
}

/// The registry's lock, with every signal that arrived so far handled, and that arrival
/// number: one decision, so a signal is either already handled (and one that ends stack did
/// so) or arrives after it, for the command spawned under this lock. Handling takes the lock,
/// and [`HANDLED`] moves only under it, so until it is released no report handled meanwhile
/// can change the decision. Settling waits without the lock, then decides again.
#[cfg(unix)]
fn admitted() -> io::Result<(std::sync::MutexGuard<'static, Registry>, u64)> {
    loop {
        #[cfg(test)]
        stage(Stage::Deciding);
        let registry = registry();
        if let Some(signal) = registry.shutting_down {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                format!("process is shutting down after signal {signal}"),
            ));
        }
        let arrival = ARRIVALS.load(std::sync::atomic::Ordering::SeqCst);
        if HANDLED.load(std::sync::atomic::Ordering::SeqCst) >= arrival {
            return Ok((registry, arrival));
        }
        drop(registry);
        settle(arrival);
    }
}

/// Unname `child`'s group and end it, reaping it under the registry's lock so the group is
/// never signalled once its ID may be reused. A signal that arrived while it was named still
/// counts it (see [`Named`]), and is handled before this returns (see [`settle`]): what ran the
/// command then sees it in [`passed_on`].
///
/// - `cut_short`: the command was ended by a deadline, cancellation, signal grace expiry, or
///   wait error. If it leads a session (`child.session`), the whole session is swept outside
///   the registry lock while the leader stays waitable.
/// - `!cut_short`: the wrapper exited on its own. Arrivals up to retirement are settled first
///   (keeping the leader waitable in [`Phase::Settling`]); if any forwarded signal was this
///   command's (`named.forwarded > 0`), it counts as cut short too and its session is swept
///   outside the lock. Otherwise, secondary groups are left untouched; the primary group is
///   still killed when `kill_group` is set (captured/timed runs), or left running when false
///   (`run_attached` and `output_within`).
#[cfg(unix)]
fn retire(child: &mut OwnedChild, cut_short: bool, kill_group: bool) {
    #[cfg(test)]
    stage(Stage::Retiring);
    let group = child.pid() as i32;
    let mut cut_short = cut_short || cancelled();
    let mut registry = registry();
    let mut until = ARRIVALS.load(std::sync::atomic::Ordering::SeqCst);
    let mut leader = false;
    let mut already_forwarded = false;
    let mut needs_settle = false;
    if let Some(named) = registry.commands.iter_mut().find(|c| c.group == group && c.phase == Phase::Running) {
        leader = named.leader;
        already_forwarded = named.forwarded > 0;
        if cut_short || already_forwarded {
            named.phase = Phase::Sweeping;
        } else {
            named.phase = Phase::Settling;
            needs_settle = true;
        }
    }
    let mut was_signalled = already_forwarded;
    if needs_settle {
        // Keep the command eligible for new arrivals in `Phase::Settling` until either a
        // forwarded signal arrives for it, cancellation fires, or all in-flight arrivals have
        // been handled under `REGISTRY`, closing the natural-exit vs sweep decision atomically.
        loop {
            if cancelled() {
                cut_short = true;
                if let Some(named) = registry.commands.iter_mut().find(|c| c.group == group && c.phase == Phase::Settling) {
                    named.phase = Phase::Sweeping;
                }
                break;
            }
            let pending = ARRIVALS.load(std::sync::atomic::Ordering::SeqCst);
            if HANDLED.load(std::sync::atomic::Ordering::SeqCst) >= pending {
                until = pending;
                if let Some(named) = registry.commands.iter_mut().find(|c| c.group == group && c.phase == Phase::Settling) {
                    was_signalled = named.forwarded > 0;
                    named.phase = Phase::Sweeping;
                }
                break;
            }
            drop(registry);
            settle(pending);
            #[cfg(test)]
            on_after_settle();
            registry = self::registry();
            let Some(named) = registry.commands.iter_mut().find(|c| c.group == group && c.phase == Phase::Settling) else {
                break;
            };
            if named.forwarded > 0 {
                was_signalled = true;
                named.phase = Phase::Sweeping;
                break;
            }
        }
    }

    let sweep_session = child.session && !leader && (cut_short || was_signalled);
    let kill_primary = kill_group || cut_short || was_signalled;

    if sweep_session {
        // Kill the pinned primary group immediately, then drop the registry lock before running
        // the bounded session sweep so unrelated spawns and signal forwarding are never blocked.
        child.kill_primary_group();
        drop(registry);
        #[cfg(test)]
        on_sweep();
        child.sweep_session();
        registry = self::registry();
    } else {
        // Ordinary completion (or a command without a session sweep): keep secondary groups alive.
        child.session = false;
        if kill_primary {
            if leader {
                child.kill_leader_only();
            } else {
                child.kill_primary_group();
            }
        }
    }

    // Coordinate the lifecycle transition with a nonblocking reap under `REGISTRY`. If the
    // leader has not finished exiting yet (e.g. just signalled or stuck in a kernel wait), wait
    // boundedly outside `REGISTRY` while keeping it unreaped and in `Phase::Sweeping`, then hand
    // off to a detached reaper thread if it still has not exited.
    if !child.try_reap() {
        drop(registry);
        child.wait_exited_unreaped(REAP_LIMIT);
        registry = self::registry();
        if !child.try_reap() {
            child.handoff_reaper();
        }
        until = ARRIVALS.load(std::sync::atomic::Ordering::SeqCst);
    } else if sweep_session || cut_short || was_signalled || !child.cleanup.confirmed() {
        until = ARRIVALS.load(std::sync::atomic::Ordering::SeqCst);
    }

    let shutting_down = registry.shutting_down.is_some();
    let mut immediate_diagnostic = None;
    if let Some(named) = registry.commands.iter_mut().find(|c| c.group == group && c.phase == Phase::Sweeping) {
        if named.passing && !child.cleanup.confirmed() {
            if let Some(diag) = format_shutdown_diagnostic(&named.program, named.group, &child.cleanup, child.reap_error.as_deref()) {
                let call = current_call();
                if shutting_down {
                    if let Some(call) = call {
                        call.mark_shutdown_owned_report();
                    }
                    immediate_diagnostic = Some(diag);
                } else {
                    named.unconfirmed = Some((diag, call));
                }
            }
        }
        named.phase = Phase::Reaped { until };
    }
    if let Some(diag) = immediate_diagnostic {
        registry.shutdown_unconfirmed.push(diag);
    }
    let notify_shutdown = registry.shutting_down.is_some();
    forget_settled(&mut registry);
    drop(registry);
    if notify_shutdown {
        notify_shutdown_waiter();
    }
    // Shut down any macOS in-session helper strictly outside `REGISTRY`.
    child.shutdown_helper();
    settle(until);
}

/// Forget unnamed commands every signal they received was handled for, once reaped.
#[cfg(unix)]
fn forget_settled(registry: &mut Registry) {
    let handled = HANDLED.load(std::sync::atomic::Ordering::SeqCst);
    registry.commands.retain(|c| match c.phase {
        Phase::Running | Phase::Settling | Phase::Sweeping => true,
        Phase::Reaped { until } => until > handled,
    });
}

/// The signals `run_with_deadline` and `output` pass on to their command.
#[cfg(unix)]
const FORWARDED: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];


/// The forwarded signals, as a set to block.
#[cfg(unix)]
fn forwarded_set() -> libc::sigset_t {
    // SAFETY: building a signal set in local memory.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for signal in FORWARDED {
            libc::sigaddset(&mut set, signal);
        }
        set
    }
}

#[cfg(unix)]
fn os_check(rc: libc::c_int) -> io::Result<()> {
    if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Set this thread's signal mask, returning the previous one.
#[cfg(unix)]
fn set_mask(how: libc::c_int, set: &libc::sigset_t) -> io::Result<libc::sigset_t> {
    // SAFETY: plain pthread_sigmask call with valid pointers.
    unsafe {
        let mut old: libc::sigset_t = std::mem::zeroed();
        match libc::pthread_sigmask(how, set, &mut old) {
            0 => Ok(old),
            errno => Err(io::Error::from_raw_os_error(errno)),
        }
    }
}

/// Install the forwarding handler for each signal that is not ignored, returning the
/// dispositions to restore. On failure, whatever was installed is restored first.
#[cfg(unix)]
fn install_forwarding(handler: extern "C" fn(libc::c_int)) -> io::Result<Vec<(libc::c_int, libc::sigaction)>> {
    let mut previous = Vec::new();
    for signal in FORWARDED {
        // SAFETY: plain sigaction calls; the handler only reads an atomic and calls kill.
        let installed = unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            os_check(libc::sigaction(signal, std::ptr::null(), &mut old)).and_then(|()| {
                if old.sa_sigaction == libc::SIG_IGN {
                    return Ok(None);
                }
                let mut new: libc::sigaction = std::mem::zeroed();
                new.sa_sigaction = handler as *const () as libc::sighandler_t;
                libc::sigemptyset(&mut new.sa_mask);
                os_check(libc::sigaction(signal, &new, std::ptr::null_mut())).map(|()| Some(old))
            })
        };
        match installed {
            Ok(Some(old)) => previous.push((signal, old)),
            Ok(None) => {}
            Err(e) => {
                restore_dispositions(&previous);
                return Err(e);
            }
        }
    }
    Ok(previous)
}

#[cfg(unix)]
fn restore_dispositions(previous: &[(libc::c_int, libc::sigaction)]) {
    for (signal, old) in previous {
        // SAFETY: restores a disposition read by install_forwarding.
        unsafe {
            libc::sigaction(*signal, old, std::ptr::null_mut());
        }
    }
}

/// Run a command on the caller's stdout and stderr until it exits or `timeout` elapses, counted
/// from this call so that starting the command spends it too, then kill its whole process group. The command gets its own group, in a session of its own, so
/// descendants are stopped too, and when it is cut short also those that moved to another group
/// of that session, as each `mise run` task does (see [`end_session`]); it therefore cannot
/// read the terminal (stdin is empty). Interrupt, terminate and
/// hangup signals stack receives meanwhile are passed on to the group, unless ignored, and the
/// group is killed once [`CANCEL_GRACE`] passes or a second one comes.
///
/// Those signals stay blocked from before the spawn until forwarding targets the new group,
/// and again during teardown, so none can end stack while the command would be left running;
/// one arriving in between is delivered (and forwarded) once unblocked. The command starts
/// with the caller's signal mask. Returns the exit code (128 + the signal for a command a
/// signal ended) and whether the deadline passed.
#[cfg(unix)]
pub fn run_with_deadline(command: &mut Command, timeout: Duration) -> io::Result<DeadlineRun> {
    // Fixed before the spawn: session setup (and the Darwin helper) must not extend the budget.
    // One too far off to represent is no deadline.
    let at = Instant::now().checked_add(timeout);
    forwarder()?;
    let held = forwarded_set();
    let caller_mask = set_mask(libc::SIG_BLOCK, &held)?;
    let result = run_held(command, at, &held, caller_mask);
    let _ = set_mask(libc::SIG_SETMASK, &caller_mask);
    return result;

    fn run_held(
        command: &mut Command,
        at: Option<Instant>,
        held: &libc::sigset_t,
        caller_mask: libc::sigset_t,
    ) -> io::Result<DeadlineRun> {
        command.stdin(Stdio::null());
        let (child, mut passed, pending) = spawn_named_session(command, caller_mask, Command::spawn)?;
        let mut child = OwnedChild::leading_session(child, pending);
        let mut watch = ExitWatch::new(child.pid());
        // Returns Ok((timed_out, cut_short)).
        let waited = set_mask(libc::SIG_SETMASK, &caller_mask).and_then(|_| {
            loop {
                if child.check_exited()? {
                    break Ok((false, false));
                }
                if at.is_some_and(|at| Instant::now() >= at) {
                    break Ok((true, true));
                }
                // Stopped after a passed-on signal: killed below, not reported as timed out.
                if passed.expired() {
                    break Ok((false, true));
                }
                watch.wait(EXIT_CHECK_INTERVAL);
            }
        });
        let _ = set_mask(libc::SIG_BLOCK, held);
        let cut_short = !matches!(waited, Ok((false, false)));
        retire(&mut child, cut_short, true);
        let (timed_out, _) = waited.map_err(|e| wrap_wait_error(e, &child))?;
        if !timed_out && child.status.is_none() {
            return Err(wrap_wait_error(missing_exit_status_error(&child), &child));
        }
        // Like a shell: a command ended by a signal reports 128 + its number.
        let code = child.status.and_then(|status| {
            use std::os::unix::process::ExitStatusExt;
            status.code().or_else(|| status.signal().map(|s| 128 + s))
        });
        Ok(DeadlineRun {
            exit_code: if timed_out { None } else { code },
            timed_out,
            cleanup: child.cleanup.clone(),
            reap_error: child.reap_error.clone(),
        })
    }
}

/// Run a command on stack's own stdin, stdout and stderr until it exits, with no deadline, and
/// return how it ended. Interrupt, terminate and hangup signals stack receives meanwhile are
/// passed on, and stack waits for the command instead of ending and leaving it running; once
/// [`CANCEL_GRACE`] passes after the first, or a second comes, it is killed.
///
/// With no terminal on stdin, stdout or stderr (an agent or CI runner), the command gets its
/// own process group: each signal reaches the whole group, and whatever is still in it is
/// killed once the command is done after a signal was passed on, also one that came as it exited
/// and was handled only after (see `retire`). A command that ends on its own leaves what it
/// started running, as a shell would. On a terminal the command stays in stack's
/// group, the terminal's foreground job, so it can read the terminal and gets the terminal's own
/// interrupts directly; a SIGTERM sent to stack alone is passed on to the command itself.
#[cfg(unix)]
pub fn run_attached(command: &mut Command) -> io::Result<std::process::ExitStatus> {
    use std::os::unix::process::CommandExt;
    forwarder()?;
    // SAFETY: isatty only inspects the descriptor.
    let terminal = [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO].into_iter().any(|fd| unsafe { libc::isatty(fd) } == 1);
    let held = forwarded_set();
    let caller_mask = set_mask(libc::SIG_BLOCK, &held)?;
    if !terminal {
        command.process_group(0);
    }
    // SAFETY: sigprocmask is async-signal-safe, as pre_exec requires.
    unsafe {
        command.pre_exec(move || os_check(libc::sigprocmask(libc::SIG_SETMASK, &caller_mask, std::ptr::null_mut())));
    }
    let (mut child, mut passed) = match spawn_named(command, true, terminal, Command::spawn) {
        Ok((child, passed)) => (OwnedChild::new(child), passed),
        Err(e) => {
            let _ = set_mask(libc::SIG_SETMASK, &caller_mask);
            return Err(e);
        }
    };
    let mut watch = ExitWatch::new(child.pid());
    // Whether the command was stopped after a passed-on signal, rather than exiting.
    let waited = set_mask(libc::SIG_SETMASK, &caller_mask).and_then(|_| loop {
        if child.check_exited()? {
            break Ok(false);
        }
        if passed.expired() {
            break Ok(true);
        }
        watch.wait(EXIT_CHECK_INTERVAL);
    });
    let _ = set_mask(libc::SIG_BLOCK, &held);
    // One that exited keeps what it started unless a signal was its, which `retire` decides.
    retire(&mut child, !matches!(waited, Ok(false)), false);
    let _ = set_mask(libc::SIG_SETMASK, &caller_mask);
    let _ = waited.map_err(|e| wrap_wait_error(e, &child))?;
    child
        .status
        .ok_or_else(|| wrap_wait_error(missing_exit_status_error(&child), &child))
}

#[cfg(not(unix))]
pub fn run_attached(command: &mut Command) -> io::Result<std::process::ExitStatus> {
    command.status()
}

/// Most bytes [`output`] keeps of each stream under a deadline; provider output is far smaller.
const OUTPUT_LIMIT: usize = 16 * 1024 * 1024;

/// `Command::output` with empty input, bounded by this thread's deadline. Without one it is
/// exactly that. Within one (on Unix) the command gets its own process group, which is killed
/// with every descendant still in it when the deadline passes; the result is then that of a
/// killed process, with the output written until then. One that finishes in time leaves its
/// descendants alone, as `Command::output` does. A command that cannot start before the
/// deadline is not started (`ErrorKind::TimedOut`). Interrupt, terminate and hangup signals stack
/// receives meanwhile are passed on to the group and then end stack, as they would have reached
/// the command in stack's own group; ignored signals stay ignored.
pub fn output(command: &mut Command) -> io::Result<Output> {
    command.stdin(Stdio::null());
    if cancelled() {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled before it could start"));
    }
    #[cfg(unix)]
    if let Some(remaining) = remaining() {
        if remaining.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "the deadline passed before it could start"));
        }
        return output_within(command, remaining);
    }
    // Only a command in its own group can be ended for a cancellation (see [`cancel_scope`]).
    #[cfg(unix)]
    if cancellable() {
        return output_within(command, Duration::from_secs(u32::MAX.into()));
    }
    command.output()
}

#[cfg(unix)]
fn output_within(command: &mut Command, timeout: Duration) -> io::Result<Output> {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    forwarder()?;
    let held = forwarded_set();
    let caller_mask = set_mask(libc::SIG_BLOCK, &held)?;
    // This thread blocks those signals from before the spawn to after the reaping; the command
    // starts unblocked. Every command running at once is named (several threads may each run
    // one), so a signal reaches each before stack ends.
    // SAFETY: sigprocmask is async-signal-safe, as pre_exec requires.
    unsafe {
        command.pre_exec(move || os_check(libc::sigprocmask(libc::SIG_SETMASK, &caller_mask, std::ptr::null_mut())));
    }
    let mut child = match spawn_named(command, false, false, spawn_piped) {
        Ok((child, _)) => OwnedChild::new(child),
        Err(e) => {
            let _ = set_mask(libc::SIG_SETMASK, &caller_mask);
            return Err(e);
        }
    };
    let mut retired = false;
    let piped = set_mask(libc::SIG_SETMASK, &caller_mask).and_then(|_| {
        collect(&mut child, timeout, OUTPUT_LIMIT, None, None, |child, timed_out| {
            let _ = set_mask(libc::SIG_BLOCK, &held);
            // A command that finished may have started something meant to outlive it, as a
            // supervisor client starts the supervisor; only a command cut short loses its group,
            // or one a signal was passed on to, which then ends stack (see `retire`).
            retire(child, timed_out, false);
            retired = true;
        })
    });
    // `collect` may have failed before its teardown ran; then nothing it started is kept.
    let _ = set_mask(libc::SIG_BLOCK, &held);
    if !retired {
        retire(&mut child, true, false);
    }
    let _ = set_mask(libc::SIG_SETMASK, &caller_mask);
    let piped = piped.map_err(|e| wrap_wait_error(e, &child))?;
    if !piped.timed_out && child.status.is_none() {
        return Err(wrap_wait_error(missing_exit_status_error(&child), &child));
    }
    Ok(Output {
        // When timed out and handed off to a background reaper without an immediate exit status,
        // represent the cut-short provider as SIGKILLed.
        status: child.status.unwrap_or_else(|| std::process::ExitStatus::from_raw(libc::SIGKILL)),
        stdout: piped.stdout.into_bytes(),
        stderr: piped.stderr.into_bytes(),
    })
}

/// Start a command in a session of its own, with no input or output, and wait up to `wait` for
/// it to exit. A command still running then is left to finish on its own, never signalled: for
/// commands that may start a process outliving them which nothing here may stop. A cancellation
/// (see [`cancel_scope`]) also ends the wait. Returns its exit status, or `None` if it was left
/// running.
#[cfg(unix)]
pub fn run_detached(command: &mut Command, wait: Duration) -> io::Result<Option<std::process::ExitStatus>> {
    use std::os::unix::process::CommandExt;
    // SAFETY: setsid is async-signal-safe, as pre_exec requires.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
    let mut watch = ExitWatch::new(child.id());
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if start.elapsed() >= wait || cancelled() {
            // Reaped in the background so it never lingers as a zombie of a long-lived server.
            std::thread::spawn(move || child.wait());
            return Ok(None);
        }
        watch.wait(EXIT_CHECK_INTERVAL);
    }
}

#[cfg(not(unix))]
pub fn run_detached(command: &mut Command, wait: Duration) -> io::Result<Option<std::process::ExitStatus>> {
    let _ = (command, wait);
    Err(io::Error::new(io::ErrorKind::Unsupported, "detached commands currently require Unix"))
}

#[cfg(not(unix))]
pub fn run_with_deadline(_: &mut Command, _: Duration) -> io::Result<DeadlineRun> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "command deadlines currently require Unix"))
}

#[cfg(not(unix))]
pub fn capture(command: &mut Command, timeout: Duration, limit: usize) -> io::Result<Captured> {
    capture_redacted(command, timeout, limit, None)
}

#[cfg(not(unix))]
pub fn capture_swept(command: &mut Command, timeout: Duration, limit: usize) -> io::Result<Captured> {
    capture_redacted(command, timeout, limit, None)
}

#[cfg(not(unix))]
pub fn capture_redacted(_: &mut Command, _: Duration, _: usize, _: Option<&Redactor>) -> io::Result<Captured> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "bounded process capture currently requires Unix",
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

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
        let script = format!(r#"exec 9<>"$1.alive"; {WAITS} >/dev/null 2>&1 & echo $!"#);
        let out = output(Command::new("sh").args(["-c", &script, "sh"]).arg(&base)).unwrap();
        assert!(out.status.success());
        let started: i32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
        // As a supervisor client leaves the supervisor it started.
        assert!(gate.running(), "a command that finished lost {started}");
        gate.end();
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

    /// A process that waits up to `$secs` seconds for `$1.release` to exist, or `$1.alive` to be
    /// gone with the test's directory, then exits 0: what a fixture leaves running in place of
    /// `sleep`, so a test ends it without signalling its PID. Started with the [`Gate`]'s FIFO
    /// open as descriptor 9, it holds that open while it runs.
    macro_rules! waits {
        ($secs:literal) => {
            concat!(
                r#"perl -e 'my $d = time() + "#,
                $secs,
                r#"; select(undef, undef, undef, 0.02) until -e $ARGV[0] || ! -e $ARGV[1] || time() > $d' "$1.release" "$1.alive""#
            )
        };
    }

    /// Writes its PID to `$1` whole, then runs on: a command that would outlive stack. Until
    /// released, holding the [`Gate`] at `$1` (see [`waits!`]).
    const STARTS: &str = concat!(r#"exec 9<>"$1.alive"; echo $$ > "$1.tmp" && mv "$1.tmp" "$1" && exec "#, waits!(30));


    /// A [`waits!`] command for 60 seconds.
    const WAITS: &str = waits!(60);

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

        /// Release what runs and wait until it has ended.
        fn end(&self) {
            self.release();
            wait_for("the released command to end", || !self.running());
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
        assert!(alive(pid), "a running command is left");
        gate.release();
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

    /// Starts a background `sleep`, writes its PID to `$1` whole and waits for it, both ignoring
    /// SIGTERM: a user's command that keeps working after a cancellation.
    const IGNORES: &str = concat!(r#"exec 9<>"$1.alive"; trap '' TERM; "#, waits!(60), r#" & echo $! > "$1.tmp" && mv "$1.tmp" "$1"; wait"#);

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
    /// killed once [`CANCEL_GRACE`] passes: not at the run's own deadline, and not never.
    fn watched_after_a_signal(how: Watched) {
        use std::os::unix::process::ExitStatusExt;
        use std::sync::atomic::Ordering::SeqCst;
        let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
        forwarder().unwrap();
        let mut sentinel = Sentinel::start();
        let started = dir.join("started");
        let file = started.clone();
        at_stage(Stage::Registered, move || {
            wait_for("the command to start", || file.exists());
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
        assert!(!timed_out && took < Duration::from_secs(30), "the grace never started: ended after {took:?}, timed out {timed_out}");
        assert!(took >= CANCEL_GRACE, "killed after {took:?}, before the grace passed");
        assert_eq!(signal, Some(libc::SIGKILL), "the command was killed with its group");
        assert_eq!((ARRIVALS.load(SeqCst), passed_on()), (1, Some(libc::SIGTERM)), "one signal, owed");
        let child = pid_in(&started).unwrap();
        assert!(ends_soon(child as u32), "the group's sleep {child} survived");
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

    /// Starts a background `sleep` (ignoring SIGTERM when `ignoring`) and writes its PID to `$1`
    /// whole, sends stack (its parent) SIGTERM, waits for a line from the FIFO `$2`, then exits 0:
    /// a command that ends on its own just after it was cancelled.
    fn queues(ignoring: bool) -> String {
        let sleep = if ignoring { format!("(trap '' TERM; exec {WAITS})") } else { WAITS.to_string() };
        format!(r#"exec 9<>"$1.alive"; {sleep} & echo $! > "$1.tmp" && mv "$1.tmp" "$1"; kill -TERM $PPID && read go < "$2"; exit 0"#)
    }

    /// Starts a background `sleep` that ignores SIGTERM, writes its PID to `$1` whole, and exits
    /// 0 at once: a command that leaves something running, meant to outlive it.
    const LEAVES: &str = concat!(r#"exec 9<>"$1.alive"; (trap '' TERM; exec "#, waits!(60), r#") & echo $! > "$1.tmp" && mv "$1.tmp" "$1"; exit 0"#);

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
        // Only now may the command exit 0, its SIGTERM-ignoring sleep still running.
        std::fs::write(&go, "\n").unwrap();
        wait_for("the run to retire its command with the signal unhandled", || SETTLE_WAITS.load(SeqCst) > waits);
        assert!(rx.try_recv().is_err(), "the run returned before the signal it got was handled");
        drop(gate);
        let (status, passed) = rx.recv_timeout(Duration::from_secs(10)).expect("the run returns once the signal is handled");
        assert_eq!((status, passed), (Ok(Some(0)), Some(libc::SIGTERM)), "the command's own exit, and the signal owed");
        let child = pid_in(&started).unwrap();
        assert!(ends_soon(child as u32), "the cancelled command's sleep {child} was left running");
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
        assert!(ends_soon(child as u32), "the cancelled command's sleep {child} was left running");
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
        assert!(gate.running(), "the sleep {child} was killed though no signal came");
        assert!(registry().commands.is_empty(), "the command stayed named");
        gate.end();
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
        let script = concat!(r#"exec 9<>"$1.alive"; echo $$ > "$1.tmp" && mv "$1.tmp" "$1" && exec "#, waits!(20));
        let status = run_detached(Command::new("sh").args(["-c", script, "sh"]).arg(&pid_file), Duration::from_millis(300)).unwrap();
        assert!(status.is_none());
        wait_for("the command to write its PID", || pid_in(&pid_file).is_some());
        let pid = pid_in(&pid_file).unwrap();
        assert!(gate.running());
        // In a session of its own, so no group signal of stack's reaches it. Checked while it
        // still holds the gate, so `pid` is still its own.
        // SAFETY: getsid only reads.
        assert_eq!(unsafe { libc::getsid(pid) }, pid);
        assert!(gate.running());
        gate.end();
        let quick = run_detached(Command::new("sh").args(["-c", "exit 4"]), Duration::from_secs(10)).unwrap();
        assert_eq!(quick.and_then(|s| s.code()), Some(4));
    }

    /// Starts two gated workers (each polling `$1/release` with a 60s outer watchdog so survivors
    /// exit on gate release without PID-based teardown signals): one moved to a secondary process
    /// group of its own (as `mise run` moves a task) and ignoring SIGTERM, and one detached in a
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
        let run = run_with_deadline(&mut command, Duration::from_secs(4)).unwrap();
        let took = start.elapsed();
        assert!(run.timed_out && run.exit_code.is_none(), "{run:?}");
        // The deadline falls 1 s after the spawn returns; a clock started after the spawn would
        // wait at least 3 + 4 seconds. The gap leaves the helper handshake, sweep and reap 2.5 s.
        assert!(took >= Duration::from_secs(3) && took < Duration::from_millis(6500), "{took:?}");
    }

    #[test]
    fn a_users_command_cut_short_ends_what_moved_to_another_group_but_not_what_left_its_session() {
        struct ReleaseOnDrop(std::path::PathBuf);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, "go\n");
            }
        }
        let mut sentinel = Sentinel::start();
        for deadline_run in [false, true] {
            let start = Instant::now();
            let (dir, timed_out, moved, left) = scatter(deadline_run, "wait", Duration::from_secs(2));
            let _release = ReleaseOnDrop(dir.path().join("release"));
            assert!(timed_out && start.elapsed() < Duration::from_secs(8), "deadline_run={deadline_run}");
            assert!(ends_soon(moved), "deadline_run={deadline_run}: {moved} moved to another group and survived");
            let detached = alive(left as i32);
            let _ = std::fs::write(dir.path().join("release"), "go\n");
            assert!(detached, "deadline_run={deadline_run}: {left} left the session and was killed");
        }
        assert!(sentinel.alive(), "an unrelated process was signalled");
    }

    #[test]
    fn a_users_command_that_ends_in_time_leaves_what_moved_to_another_group() {
        struct ReleaseOnDrop(std::path::PathBuf);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, "go\n");
            }
        }
        for deadline_run in [false, true] {
            let (dir, timed_out, moved, left) = scatter(deadline_run, "exit 0", Duration::from_secs(30));
            let _release = ReleaseOnDrop(dir.path().join("release"));
            let kept = alive(moved as i32) && alive(left as i32);
            let _ = std::fs::write(dir.path().join("release"), "go\n");
            assert!(!timed_out && kept, "deadline_run={deadline_run}");
        }
    }

    /// On macOS, the in-session helper uses the kernel's same-session `setpgid` check before
    /// `kill(0, SIGKILL)`: asking it to target a live process group in another session (as if a
    /// secondary PGID were recycled) is refused by XNU without delivering any signal, while a
    /// secondary group inside the command's own session is killed, and shutting down the helper
    /// leaves no helper process behind.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_session_helper_refuses_other_session_group_and_kills_same_session_group() {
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
        let pending = own_session(&mut command).unwrap();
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
        let release_file = dir.join("release");
        struct ReleaseOnDrop(std::path::PathBuf);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, "go\n");
            }
        }
        let _release_guard = ReleaseOnDrop(release_file.clone());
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
        let _ = std::fs::write(&release_file, "go\n");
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
        struct ReleaseOnDrop(std::path::PathBuf);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, "go\n");
            }
        }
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
        struct ReleaseOnDrop(std::path::PathBuf);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, "go\n");
            }
        }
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
        struct ReleaseOnDrop(std::path::PathBuf);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, "go\n");
            }
        }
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
        struct ReleaseOnDrop(std::path::PathBuf);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, "go\n");
            }
        }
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
            HANDLED.load(SeqCst) >= 1 && !alive(provider_pid) && registry().shutting_down == Some(libc::SIGTERM)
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
        struct ReleaseOnDrop(std::path::PathBuf);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, "go\n");
            }
        }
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
            HANDLED.load(SeqCst) >= 1 && !alive(provider_pid) && registry().shutting_down == Some(libc::SIGTERM)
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

    /// B1 regression: deferred default-action shutdown closes new admissions immediately
    /// (independently of `HANDLED`) and, if a live user command does not retire within the
    /// shutdown wait limit, explicitly reports unconfirmed cleanup on stderr before terminating
    /// Stack with the received signal.
    #[test]
    fn deferred_shutdown_closes_admissions_and_reports_limit_overrun_on_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let release = dir.path().join("release");
        struct ReleaseOnDrop(std::path::PathBuf);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, "go\n");
            }
        }
        let _release_guard = ReleaseOnDrop(release);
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
    }

    /// B1 regression: a full, unread stderr pipe must never make deferred shutdown hang past its
    /// documented limit or deadlock `REGISTRY`.
    #[test]
    fn deferred_shutdown_bounds_full_stderr_pipe_without_blocking() {
        use std::os::fd::FromRawFd;
        use std::os::unix::process::ExitStatusExt;

        let dir = tempfile::tempdir().unwrap();
        let release = dir.path().join("release");
        struct ReleaseOnDrop(std::path::PathBuf);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, "go\n");
            }
        }
        let _release_guard = ReleaseOnDrop(release.clone());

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
    }

    #[test]
    #[ignore = "run by deferred_shutdown_bounds_full_stderr_pipe_without_blocking"]
    fn deferred_shutdown_stalled_stderr_child() {
        let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
        forwarder().unwrap();
        *SHUTDOWN_LIMIT_OVERRIDE.lock().unwrap() = Some(Duration::from_millis(400));
        let moved_file = dir.join("moved");
        let release_file = dir.join("release");
        let provider_file = dir.join("provider");
        let signal_sent = dir.join("signal_sent");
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
                my $deadline = time() + 30;
                while (!-e $ARGV[1] && time() < $deadline) { select(undef, undef, undef, 0.02); }
            ' "$1" "$2" >/dev/null 2>&1 &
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
        let release = dir.path().join("release");
        struct ReleaseOnDrop(std::path::PathBuf);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, "go\n");
            }
        }
        let _release_guard = ReleaseOnDrop(release);
        let run = run_alone("deferred_shutdown_stalled_sink_child", dir.path());
        let shown = format!("stdout:\n{}\nstderr:\n{}", run.stdout, run.stderr);
        assert_eq!((run.exit_code, run.signal), (None, Some(libc::SIGTERM)), "{shown}");
        assert!(
            dir.path().join("registry_unlocked_during_sink").exists(),
            "REGISTRY must be released before writing shutdown diagnostics\n{shown}"
        );
    }

    /// B1 regression: if spawning the bounded diagnostic writer thread fails, deferred shutdown
    /// must skip the emergency stderr write completely (never writing directly to the blocking
    /// descriptor) and take the signal's default action immediately.
    #[test]
    fn deferred_shutdown_skips_stderr_write_when_writer_thread_cannot_spawn() {
        let dir = tempfile::tempdir().unwrap();
        let release = dir.path().join("release");
        struct ReleaseOnDrop(std::path::PathBuf);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, "go\n");
            }
        }
        let _release_guard = ReleaseOnDrop(release);
        let run = run_alone("deferred_shutdown_spawn_fail_child", dir.path());
        let shown = format!("stdout:\n{}\nstderr:\n{}", run.stdout, run.stderr);
        assert_eq!((run.exit_code, run.signal), (None, Some(libc::SIGTERM)), "{shown}");
        assert!(
            !run.stderr.contains("shutdown limit elapsed"),
            "must skip stderr write when writer thread spawn fails instead of writing to blocking fd\n{shown}"
        );
    }

    #[test]
    #[ignore = "run by deferred_shutdown_skips_stderr_write_when_writer_thread_cannot_spawn"]
    fn deferred_shutdown_spawn_fail_child() {
        use std::sync::atomic::Ordering::SeqCst;
        let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
        forwarder().unwrap();
        FORCE_DIAG_SPAWN_FAIL.store(true, SeqCst);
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
            perl -e '
                setpgrp(0, 0);
                $SIG{TERM} = "IGNORE";
                open my $f, ">", "$ARGV[0].tmp" or die;
                print $f "$$\n";
                close $f;
                rename "$ARGV[0].tmp", $ARGV[0];
                my $deadline = time() + 30;
                while (!-e $ARGV[1] && time() < $deadline) { select(undef, undef, undef, 0.02); }
            ' "$1" "$2" >/dev/null 2>&1 &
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
        panic!("still running after shutdown limit elapsed with failed writer thread spawn");
    }

    /// When another thread holds `REGISTRY` past the shutdown wait, deferred shutdown reports the
    /// busy registry and still terminates Stack with the signal.
    #[test]
    fn deferred_shutdown_with_registry_held_reports_busy() {
        let dir = tempfile::tempdir().unwrap();
        let release = dir.path().join("release");
        struct ReleaseOnDrop(std::path::PathBuf);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, "go\n");
            }
        }
        let _release_guard = ReleaseOnDrop(release);
        let run = run_alone("deferred_shutdown_busy_registry_child", dir.path());
        let shown = format!("stdout:\n{}\nstderr:\n{}", run.stdout, run.stderr);
        assert_eq!((run.exit_code, run.signal), (None, Some(libc::SIGTERM)), "{shown}");
        let diagnostic = std::fs::read_to_string(dir.path().join("diagnostic")).unwrap_or_default();
        assert_eq!(
            diagnostic,
            format!(
                "stack: shutdown limit elapsed after signal {}; cleanup could not be confirmed (process registry busy)\n",
                libc::SIGTERM
            ),
            "{shown}"
        );
    }

    #[test]
    #[ignore = "run by deferred_shutdown_with_registry_held_reports_busy"]
    fn deferred_shutdown_busy_registry_child() {
        let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
        forwarder().unwrap();
        *SHUTDOWN_LIMIT_OVERRIDE.lock().unwrap() = Some(Duration::from_secs(2));
        let user_file = dir.join("user");
        let release_file = dir.join("release");
        let provider_file = dir.join("provider");
        // Once shutdown is claimed, and before its clock starts, take `REGISTRY` and never let go.
        *SHUTDOWN_WAIT_HOOK.lock().unwrap() = Some(Box::new(move || {
            let (held_tx, held_rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _held = registry();
                let _ = held_tx.send(());
                loop {
                    std::thread::park();
                }
            });
            held_rx.recv_timeout(Duration::from_secs(10)).expect("REGISTRY taken");
        }));
        // The diagnostic is recorded before the shutdown waits for it, however late the writer
        // thread runs.
        let diagnostic_file = dir.join("diagnostic");
        let (written_tx, written_rx) = std::sync::mpsc::channel();
        let written_tx = std::sync::Mutex::new(written_tx);
        *SHUTDOWN_DIAGNOSTIC_SINK.lock().unwrap() = Some(std::sync::Arc::new(move |bytes: &[u8]| {
            std::fs::write(&diagnostic_file, bytes).unwrap();
            let _ = written_tx.lock().unwrap().send(());
        }));
        *SHUTDOWN_DIAG_BUDGET_GATE.lock().unwrap() = Some(Box::new(move || {
            written_rx.recv_timeout(Duration::from_secs(20)).expect("diagnostic written");
        }));
        let user_arg = user_file.clone();
        let _user = std::thread::spawn(move || {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", STARTS, "sh"]).arg(&user_arg);
            capture_redacted(&mut cmd, Duration::from_secs(30), 1024, None)
        });
        wait_for("user command to start", || user_file.exists());

        let prov_arg = provider_file.clone();
        let prov_release = release_file.clone();
        let _provider = std::thread::spawn(move || {
            let _deadline = deadline_scope(Some(Instant::now() + Duration::from_secs(30)));
            let mut cmd = Command::new("sh");
            // Released also once its directory is gone.
            cmd.args([
                "-c",
                r#"echo $$ > "$1.tmp" && mv "$1.tmp" "$1"; i=0; while [ ! -e "$2" ] && [ -d "${2%/*}" ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done"#,
                "sh",
            ])
            .arg(&prov_arg)
            .arg(&prov_release);
            output(&mut cmd)
        });
        wait_for("provider command to start", || provider_file.exists());

        terminate_self(1);
        std::thread::sleep(Duration::from_secs(10));
        panic!("still running after shutdown limit elapsed with REGISTRY held");
    }

    /// The deferred-shutdown diagnostic wait ends at the shutdown deadline, not a budget later:
    /// with stderr stalled (`stalled`), when starting the writer used up the time (`slow_setup`:
    /// no wait), and when finalization comes after the deadline (`late`: no writer, no wait).
    #[test]
    fn deferred_shutdown_diagnostic_wait_ends_at_the_shutdown_deadline() {
        // `no_wait`: `None` where either is right (a loaded machine may start the writer late).
        for (mode, writer, ended, no_wait) in [
            ("stalled", true, Some("ended at the deadline"), None),
            ("slow_setup", true, Some("ended at the deadline"), Some(true)),
            ("late", false, None, Some(false)),
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("mode"), mode).unwrap();
            let run = run_alone("deferred_shutdown_diagnostic_wait_child", dir.path());
            let shown = format!("{mode}\nstdout:\n{}\nstderr:\n{}", run.stdout, run.stderr);
            assert_eq!((run.exit_code, run.signal), (None, Some(libc::SIGTERM)), "{shown}");
            assert_eq!(dir.path().join("writer_started").exists(), writer, "{shown}");
            assert_eq!(std::fs::read_to_string(dir.path().join("waited")).ok().as_deref(), ended, "{shown}");
            if let Some(no_wait) = no_wait {
                assert_eq!(dir.path().join("no_wait").exists(), no_wait, "{shown}");
            }
        }
    }

    #[test]
    #[ignore = "run by deferred_shutdown_diagnostic_wait_ends_at_the_shutdown_deadline"]
    fn deferred_shutdown_diagnostic_wait_child() {
        let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
        let mode = std::fs::read_to_string(dir.join("mode")).unwrap();
        // Stderr nobody reads: the write never finishes.
        *SHUTDOWN_DIAGNOSTIC_SINK.lock().unwrap() = Some(std::sync::Arc::new(|_: &[u8]| loop {
            std::thread::park();
        }));
        // A budget far beyond the deadline, so only the deadline can end the wait.
        let budget = Duration::from_secs(60);
        let deadline = Instant::now() + if mode == "late" { Duration::ZERO } else { Duration::from_millis(300) };
        let writer_started = dir.join("writer_started");
        let slow_setup = mode == "slow_setup";
        *SHUTDOWN_DIAG_BUDGET_GATE.lock().unwrap() = Some(Box::new(move || {
            std::fs::write(&writer_started, "").unwrap();
            // Stand in for starting the writer taking until the deadline.
            while slow_setup && Instant::now() < deadline {
                std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
            }
        }));
        let (waited, no_wait) = (dir.join("waited"), dir.join("no_wait"));
        *SHUTDOWN_DIAG_WAIT_HOOK.lock().unwrap() = Some(Box::new(move |started: Instant, wait: Duration| {
            let returned = Instant::now();
            // The wait must end at the deadline, or not happen once it has passed.
            let target = started.max(deadline);
            let ends = started + wait;
            let verdict = if ends == target && returned >= deadline {
                "ended at the deadline".to_string()
            } else if ends > target {
                format!("wait of {wait:?} ran {:?} past the deadline", ends - target)
            } else {
                format!("wait of {wait:?} ended {:?} before the deadline", target - ends)
            };
            if wait.is_zero() {
                std::fs::write(&no_wait, "").unwrap();
            }
            std::fs::write(&waited, verdict).unwrap();
        }));
        finalize_deferred_shutdown(libc::SIGTERM, deadline, budget, Vec::new(), Vec::new(), true);
    }

    /// B3 regression (all Unix): when raising the default signal returns without ending the
    /// process (as on Linux PID 1 where `SIG_DFL` is ignored), deferred finalization must exit
    /// with `128 + signal` and emit the warning exactly once instead of spinning.
    #[test]
    fn deferred_shutdown_exits_128_plus_signal_once_when_default_raise_returns() {
        use std::os::unix::process::ExitStatusExt;
        let dir = tempfile::tempdir().unwrap();
        let release = dir.path().join("release");
        struct ReleaseOnDrop(std::path::PathBuf);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, "go\n");
            }
        }
        let _release_guard = ReleaseOnDrop(release);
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
    }

    #[test]
    #[ignore = "run by deferred_shutdown_exits_128_plus_signal_once_when_default_raise_returns"]
    fn deferred_shutdown_non_terminating_raise_child() {
        use std::sync::atomic::Ordering::SeqCst;
        let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
        forwarder().unwrap();
        SIMULATE_NON_TERMINATING_RAISE.store(true, SeqCst);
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
            perl -e '
                setpgrp(0, 0);
                $SIG{TERM} = "IGNORE";
                open my $f, ">", "$ARGV[0].tmp" or die;
                print $f "$$\n";
                close $f;
                rename "$ARGV[0].tmp", $ARGV[0];
                my $deadline = time() + 30;
                while (!-e $ARGV[1] && time() < $deadline) { select(undef, undef, undef, 0.02); }
            ' "$1" "$2" >/dev/null 2>&1 &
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
        {
            use std::os::unix::process::ExitStatusExt;
            let dir = tempfile::tempdir().unwrap();
            let release = dir.path().join("release");
            struct ReleaseOnDrop(std::path::PathBuf);
            impl Drop for ReleaseOnDrop {
                fn drop(&mut self) {
                    let _ = std::fs::write(&self.0, "go\n");
                }
            }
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
        let moved_file = dir.join("moved");
        let release_file = dir.join("release");
        let provider_file = dir.join("provider");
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
            // held `REGISTRY` across `write_shutdown_diagnostics`, `try_lock()` would fail.
            let reg = REGISTRY
                .try_lock()
                .expect("REGISTRY must not be held while writing shutdown diagnostics");
            assert_eq!(reg.shutting_down, Some(libc::SIGTERM));
            drop(reg);
            std::fs::write(&unlocked_in_sink, "ok\n").unwrap();
            // Now stall far longer than `shutdown_wait_limit()` to prove the shutdown waiter
            // bounds the sink and still terminates Stack by SIGTERM.
            let _ = stall_rx.lock().unwrap().recv_timeout(Duration::from_secs(30));
        }));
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
                my $deadline = time() + 30;
                while (!-e $ARGV[1] && time() < $deadline) { select(undef, undef, undef, 0.02); }
            ' "$1" "$2" >/dev/null 2>&1 &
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
        struct ReleaseOnDrop(std::path::PathBuf);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, "go\n");
            }
        }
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
        struct ReleaseOnDrop(std::path::PathBuf);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, "go\n");
            }
        }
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

        // Hold both the diagnostic sink AND the start of its writer budget until the main thread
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
        wait_for("deferred shutdown to claim shutting_down", || registry().shutting_down == Some(libc::SIGTERM));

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
        struct ReleaseOnDrop(std::path::PathBuf);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, "go\n");
            }
        }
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

        // Pause the dispatcher right after it claims `registry.shutting_down` and drops `REGISTRY`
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
        wait_for("deferred shutdown to claim shutting_down", || registry().shutting_down == Some(libc::SIGTERM));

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

        // First call starts the single writer and returns after its short budget while writer #1
        // remains stalled in the sink.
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
                .expect("first writer did not enter sink before budget started");
        }));
        write_best_effort_stderr(b"first warning\n", Duration::from_millis(50));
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
        let moved_file = dir.join("moved");
        let release_file = dir.join("release");
        let provider_file = dir.join("provider");
        let rejected_file = dir.join("admission_rejected");
        // Gate the 300ms shutdown clock until the admission-rejection check has run and written
        // its proof file, eliminating any scheduling race on slow runners.
        let (start_clock_tx, start_clock_rx) = std::sync::mpsc::channel();
        *SHUTDOWN_WAIT_HOOK.lock().unwrap() = Some(Box::new(move || {
            start_clock_rx
                .recv_timeout(Duration::from_secs(30))
                .expect("SHUTDOWN_WAIT_HOOK watchdog expired before admission check completed");
        }));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        // Hold the sweep longer than the overridden 300ms shutdown limit so the limit expires.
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
                my $deadline = time() + 60;
                while (!-e $ARGV[1] && time() < $deadline) { select(undef, undef, undef, 0.02); }
            ' "$1" "$2" >/dev/null 2>&1 &
            until [ -s "$1" ]; do sleep 0.02; done
            exec sleep 60
        "#;
        let _sweeping = std::thread::spawn(move || {
            let _scope = cancellation_scope(Some(cancel_runner));
            let mut cmd = Command::new("sh");
            cmd.args(["-c", script, "sh"]).arg(&moved_arg).arg(&release_arg);
            capture_redacted(&mut cmd, Duration::from_secs(30), 1024, None)
        });
        wait_for("moved worker to start", || moved_file.exists());
        cancel.cancel();
        entered_rx.recv_timeout(Duration::from_secs(20)).expect("user command entered Sweeping");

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

        terminate_self(1);
        wait_for("forwarder to advance HANDLED during deferred shutdown", || HANDLED.load(SeqCst) >= 1);
        // Even though HANDLED advanced, admissions MUST be closed independently via shutting_down.
        let err = capture_redacted(&mut Command::new("true"), Duration::from_secs(5), 1024, None).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted, "unexpected error: {err}");
        std::fs::write(&rejected_file, "rejected\n").unwrap();
        start_clock_tx
            .send(())
            .expect("SHUTDOWN_WAIT_HOOK exited before test released shutdown clock");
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
        struct ReleaseOnDrop(std::path::PathBuf);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, "go\n");
            }
        }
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
        struct ReleaseOnDrop(std::path::PathBuf);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, "go\n");
            }
        }
        let _release_guard = ReleaseOnDrop(release.clone());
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
        let _ = std::fs::write(&release, "go\n");
        assert!(
            matches!(cleanup, Cleanup::StillRunning { ref pids, .. } if pids == &[child_pid]),
            "handoff_reaper must report StillRunning with leader PID, got {cleanup:?}"
        );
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
        struct ReleaseOnDrop(std::path::PathBuf);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, "go\n");
            }
        }
        let _release_guard = ReleaseOnDrop(release.clone());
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
        let _ = std::fs::write(&release, "go\n");
        assert!(survived, "forwarder sent numeric kill(-group, SIGTERM) after waitability was lost");
    }

    #[test]
    fn lost_waitability_skips_numeric_group_and_session_signalling() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("sleeper");
        let release = dir.path().join("release");
        struct ReleaseOnDrop(std::path::PathBuf);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, "go\n");
            }
        }
        let _release_guard = ReleaseOnDrop(release.clone());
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
        let pending = own_session(&mut command).unwrap();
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
        let _ = std::fs::write(&release, "go\n");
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
        assert_eq!(outcome, Cleanup::Unverifiable { reason: reason.clone(), pids: vec![201] });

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
        assert_eq!(outcome, Cleanup::Unverifiable { reason: reason.clone(), pids: vec![201, 202] });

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
        assert_eq!(outcome, Cleanup::Unverifiable { reason: reason.clone(), pids: vec![201] });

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
        assert_eq!(outcome, Cleanup::Unverifiable { reason: reason.clone(), pids: vec![201, 301] });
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
        assert_eq!(outcome, Cleanup::Unverifiable { reason: reason.clone(), pids: vec![201, 301] });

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

        //     A pass that no longer gets the refusal resolves it, even one that signalled something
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
        assert_eq!(
            outcome,
            Cleanup::Unverifiable { reason: format!("{reason}; cleanup budget elapsed during session enumeration"), pids: vec![201] }
        );

        // 4. A hard refusal in the same pass still fails fast, as before.
        let mut scans = 0u32;
        let outcome = end_session_with_clock(
            None,
            Duration::from_secs(2),
            Instant::now,
            || Waitability::Waitable,
            |_| {
                scans += 1;
                clean(vec![in_primary(201), in_secondary(301)])
            },
            |m, _| {
                if m.pid == 201 {
                    refused()
                } else {
                    SessionSignal::Unbound("secondary process group cannot be signalled safely".into())
                }
            },
        );
        assert_eq!(scans, 1);
        assert_eq!(
            outcome,
            Cleanup::Unverifiable { reason: "secondary process group cannot be signalled safely".into(), pids: vec![201, 301] }
        );

        // 5. A refused pass followed by an incomplete scan reports what could not be read.
        let mut scans = 0u32;
        let outcome = end_session_with_clock(
            None,
            Duration::from_secs(2),
            Instant::now,
            || Waitability::Waitable,
            |_| {
                scans += 1;
                if scans == 1 {
                    clean(vec![in_primary(201)])
                } else {
                    Ok(SessionScan { members: Vec::new(), incomplete: Some("process 555 could not be read".into()), unreadable_pids: vec![555] })
                }
            },
            |_, _| refused(),
        );
        assert_eq!(outcome, Cleanup::Unverifiable { reason: "process 555 could not be read".into(), pids: vec![555] });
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
        // Reaps the leader through its owned handle however the test ends, also when it fails
        // before the final wait (`kill` and `wait` do nothing once it is reaped).
        struct Reaped(std::process::Child);
        impl Drop for Reaped {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut child = Reaped(command.spawn().expect("spawn session leader"));
        let leader = child.0.id();
        // Block until the leader has exited, leaving it unreaped (WNOWAIT): no sleeping.
        loop {
            // SAFETY: waitid only writes the zeroed siginfo; WNOWAIT leaves the child waitable.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            if unsafe { libc::waitid(libc::P_PID, leader as libc::id_t, &mut info, libc::WEXITED | libc::WNOWAIT) } == 0 {
                break;
            }
            let err = io::Error::last_os_error();
            assert_eq!(err.kind(), io::ErrorKind::Interrupted, "waitid: {err}");
        }
        // SAFETY: the leader is our unreaped child, so its group number cannot be reused.
        let rc = unsafe { libc::kill(-(leader as libc::pid_t), libc::SIGKILL) };
        let raw = (rc, io::Error::last_os_error().raw_os_error());

        let mut scans = 0u32;
        let mut waitable = true;
        let outcome = end_session_listed(leader, &mut waitable, None, |deadline| {
            scans += 1;
            if scans == 1 {
                let stale = Process { pid: leader, parent: std::process::id(), group: leader, started: 0 };
                Ok(SessionScan { members: vec![stale], incomplete: None, unreadable_pids: Vec::new() })
            } else {
                crate::procinfo::in_session_before(leader, Some(deadline))
            }
        });
        let reaped = child.0.wait();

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
        assert!(!owned3.terminated, "non-ECHILD reap error must not mark child terminated");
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

    /// If the background reaper thread cannot start, `handoff_reaper` keeps the child handle,
    /// reports the reap as unconfirmed, signals nothing, and a later `try_reap` still reaps it.
    #[test]
    fn handoff_reaper_keeps_child_when_reaper_cannot_start() {
        use std::os::unix::process::CommandExt;
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                FAIL_REAPER_SPAWN.with(|f| f.set(false));
            }
        }
        // The child exits by itself once `gate` (its stdin) is closed.
        let mut child = Command::new("sh")
            .args(["-c", "read line; exit 0"])
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let gate = child.stdin.take().unwrap();
        let mut owned = OwnedChild::new(child);
        let _reset = Reset;
        FAIL_REAPER_SPAWN.with(|f| f.set(true));
        owned.handoff_reaper();
        assert!(owned.child.is_some(), "handle must stay owned when the reaper cannot start");
        assert!(owned.terminated && owned.reap_pending, "teardown stays done; only the reap is left");
        assert!(
            owned.reap_error.as_deref().is_some_and(|e| e.contains("cannot start background reaper")),
            "failure must be recorded: {:?}",
            owned.reap_error
        );
        assert!(matches!(owned.cleanup, Cleanup::StillRunning { ref pids, .. } if pids == &[owned.pid]));
        let err = wrap_wait_error(io::Error::other("wait failed"), &owned);
        assert!(err.to_string().contains("child reap failed (cannot start background reaper"), "{err}");
        assert!(!owned.try_reap(), "child is still running until released");
        drop(gate);
        let deadline = Instant::now() + Duration::from_secs(30);
        while !exited_pid(owned.pid).unwrap() {
            assert!(Instant::now() < deadline, "released child did not exit");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(owned.try_reap(), "retained handle must reap the child once it exits");
        assert!(owned.status.is_some_and(|s| s.success()), "exited by itself, unsignalled: {:?}", owned.status);
        assert!(!owned.reap_pending);
    }

    /// An attached command that ends on its own keeps what it started running, also when both
    /// reaps fail and no background reaper can start: dropping its owner then retries the reap,
    /// never the teardown that would kill its group.
    #[test]
    fn a_failed_reaper_handoff_leaves_what_an_attached_command_started_running() {
        let dir = tempfile::tempdir().unwrap();
        let run = run_alone("failed_reaper_handoff_attached", dir.path());
        assert!(run.exit_code == Some(0) && run.stdout.contains("1 passed"), "stdout:\n{}\nstderr:\n{}", run.stdout, run.stderr);
    }

    #[test]
    #[ignore = "run by a_failed_reaper_handoff_leaves_what_an_attached_command_started_running"]
    fn failed_reaper_handoff_attached() {
        use std::os::unix::fs::OpenOptionsExt;
        let Some(dir) = std::env::var_os(ALONE).map(std::path::PathBuf::from) else { return };
        forwarder().unwrap();
        let base = dir.join("background");
        let alive = dir.join("background.alive");
        fifo(&alive);
        // Holds the FIFO open while it runs; a read sees end of file once nothing does.
        let watch = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&alive).unwrap();
        let running = || match io::Read::read(&mut &watch, &mut [0u8; 1]) {
            Ok(0) => false,
            Ok(_) => true,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => true,
            Err(e) => panic!("cannot read {}: {e}", alive.display()),
        };
        // Starts a process in its group that exits by itself once released (or its FIFO is
        // gone), then exits 0.
        let script = r#"exec 9<>"$1.alive"; perl -e 'my $d = time() + 60; select(undef, undef, undef, 0.02) until -e $ARGV[0] || ! -e $ARGV[1] || time() > $d' "$1.release" "$1.alive" >/dev/null 2>&1 & exit 0"#;
        TEST_REAP_ERRORS.lock().unwrap().extend([libc::EINVAL, libc::EINVAL]);
        FAIL_REAPER_SPAWN.with(|f| f.set(true));
        let result = run_attached(Command::new("sh").args(["-c", script, "sh"]).arg(&base));
        FAIL_REAPER_SPAWN.with(|f| f.set(false));
        assert!(TEST_REAP_ERRORS.lock().unwrap().is_empty(), "both reaps were to fail");
        let err = result.expect_err("no exit status without a reap");
        let detail = wait_error_detail(&err).expect("WaitError");
        assert!(
            detail.reap_error.as_deref().is_some_and(|e| e.contains("cannot start background reaper")),
            "{detail:?}"
        );
        assert!(running(), "what the command started was killed when its owner was dropped");
        std::fs::write(dir.join("background.release"), "go\n").unwrap();
        wait_for("the released process to end", || !running());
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
        //    `reap_error` on `capture_redacted` and `run_with_deadline`.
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
        struct ReleaseOnDrop(std::path::PathBuf);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, "go\n");
            }
        }
        let _release_guard = ReleaseOnDrop(release.clone());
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
        let pending = own_session(&mut command).unwrap();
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
        let _ = std::fs::write(&release, "go\n");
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
        struct ReleaseOnDrop(std::path::PathBuf);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, "go\n");
            }
        }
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
}
