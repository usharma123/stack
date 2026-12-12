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

/// Only the refusal immediately before spawning a session leader. A system ETIMEDOUT,
/// including one wrapped in a WaitError after launch, must not be reported as "nothing ran".
#[derive(Debug)]
pub(crate) struct LaunchExpired;

impl std::fmt::Display for LaunchExpired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the deadline passed before the command could start")
    }
}

impl std::error::Error for LaunchExpired {}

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Teardown {
    Active,
    /// The handle is still ours, but another teardown could kill an intentionally surviving group.
    ReapOnly,
    Done,
}

struct OwnedChild {
    pid: u32,
    child: Option<Child>,
    teardown: Teardown,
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
    #[cfg(target_os = "macos")]
    helper: Option<SessionHelper>,
}

impl OwnedChild {
    fn new(child: Child) -> Self {
        Self {
            pid: child.id(),
            child: Some(child),
            teardown: Teardown::Active,
            status: None,
            session: false,
            waitable: true,
            cleanup: Cleanup::Confirmed,
            cleanup_ran: false,
            reap_error: None,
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
            teardown: Teardown::Active,
            status: None,
            session: true,
            waitable: true,
            cleanup: Cleanup::Confirmed,
            cleanup_ran: false,
            reap_error: None,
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
        if self.teardown != Teardown::Active {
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
        if self.teardown != Teardown::Active || self.confirm_waitable() != Waitability::Waitable {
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
        if self.teardown != Teardown::Active || !self.session {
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
        if self.teardown == Teardown::Done {
            return true;
        }
        if !self.waitable {
            self.teardown = Teardown::Done;
            return true;
        }
        let Some(child) = self.child.as_mut() else {
            self.teardown = Teardown::Done;
            return true;
        };
        match wait(child) {
            Ok(Some(status)) => {
                self.status = Some(status);
                self.reap_error = None;
                self.teardown = Teardown::Done;
                true
            }
            Ok(None) => false,
            Err(e) => {
                self.record_reap_error(&e);
                if !self.waitable {
                    self.teardown = Teardown::Done;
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
        if self.teardown != Teardown::Active || !self.waitable {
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

    /// Start the receiver before taking the handle. A failed handoff leaves a reap to
    /// retry, never a reason to signal the group or repeat a session sweep.
    fn handoff_reaper(&mut self, reaper: io::Result<std::sync::mpsc::Sender<Child>>) {
        if self.teardown == Teardown::Done {
            return;
        }
        if self.cleanup.confirmed() {
            self.cleanup_ran = true;
            self.cleanup = Cleanup::StillRunning {
                pids: vec![self.pid],
                reason: "leader process was last observed running when teardown wait expired".into(),
            };
        }
        self.teardown = Teardown::ReapOnly;
        match reaper {
            Err(e) => self.reap_error = Some(format!("cannot start background reaper ({e})")),
            Ok(send) => {
                let child = self.child.take().expect("an unreaped leader");
                if let Err(e) = send.send(child) {
                    self.child = Some(e.0);
                    self.reap_error = Some("background reaper disconnected".into());
                } else {
                    self.teardown = Teardown::Done;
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
        self.handoff_reaper(start_reaper());
    }

    /// Kill the child's process group, then reap the child. Callers observe exit with
    /// `exited`, which does not reap: until this `wait`, the child's PID (and so its group
    /// and session ID) cannot be reused, and the group signal cannot reach an unrelated process.
    fn terminate(&mut self) {
        if self.teardown != Teardown::Active {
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
/// command stack may have to cut short. A process group is left with one `setpgid`, as some
/// task runners do for each task, and a group signal then misses the task; a session is left only
/// with `setsid`, which a command calls to outlive what started it. So the session is what the
/// command still runs in, and [`end_session`] ends it. Not combined with `process_group`: a
/// group leader cannot start a session.
///
/// On macOS, also prepares an in-session helper process (double-forked before `exec`, reparented
/// to PID 1, in its own process group) so secondary process groups in the session can be ended
/// using the kernel's same-session `setpgid` check without ever sending a numeric group signal
/// to a potentially recycled PGID.
#[cfg(target_os = "macos")]
fn own_session(command: &mut Command, stop_with_parent: bool, mask: Option<libc::sigset_t>) -> io::Result<PendingSessionHelper> {
    PendingSessionHelper::prepare(command, stop_with_parent, mask)
}

#[cfg(all(unix, not(target_os = "macos")))]
struct PendingSessionHelper;

#[cfg(all(unix, not(target_os = "macos")))]
fn own_session(command: &mut Command, stop_with_parent: bool, mask: Option<libc::sigset_t>) -> io::Result<PendingSessionHelper> {
    use std::os::unix::process::CommandExt;
    let parent = std::process::id() as libc::pid_t;
    // SAFETY: only raw syscalls in the child before exec.
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            if stop_with_parent {
                #[cfg(target_os = "linux")]
                if libc::prctl(
                    libc::PR_SET_PDEATHSIG,
                    libc::SIGKILL as libc::c_ulong,
                    0 as libc::c_ulong,
                    0 as libc::c_ulong,
                    0 as libc::c_ulong,
                ) != 0 {
                    return Err(io::Error::last_os_error());
                }
                // The parent may already have died before we armed the signal.
                if libc::getppid() != parent {
                    return Err(io::Error::from_raw_os_error(libc::EINTR));
                }
            }
            restore_child_mask(mask.as_ref())
        });
    }
    Ok(PendingSessionHelper)
}

#[cfg(unix)]
fn restore_child_mask(mask: Option<&libc::sigset_t>) -> io::Result<()> {
    if let Some(mask) = mask {
        // SAFETY: the mask is valid and sigprocmask is async-signal-safe.
        os_check(unsafe { libc::sigprocmask(libc::SIG_SETMASK, mask, std::ptr::null_mut()) })?;
    }
    Ok(())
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

/// Join and signal a group on macOS from a process that can die with it (a
/// disposable child, or the probe's session helper just before it exits).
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

#[cfg(target_os = "macos")]
mod macos_pipe;

/// Pipes created before spawning a session-leading command on macOS. Dropped after `spawn()`
/// returns (closing the parent's copies of the child's pipe ends) via [`finish`](Self::finish).
#[cfg(target_os = "macos")]
struct PendingSessionHelper {
    // Command retains its pre_exec closures across failed and repeated launches.
    _armed: std::sync::Arc<()>,
    _req_r: std::os::fd::OwnedFd,
    req_w: std::os::fd::OwnedFd,
    ack_r: std::os::fd::OwnedFd,
    _ack_w: std::os::fd::OwnedFd,
}

#[cfg(target_os = "macos")]
impl PendingSessionHelper {
    fn prepare(command: &mut Command, stop_with_parent: bool, mask: Option<libc::sigset_t>) -> io::Result<Self> {
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;
        let (req_r, req_w) = macos_pipe::make()?;
        let (ack_r, ack_w) = macos_pipe::make()?;
        nonblocking(&ack_r)?;
        // SAFETY: prevent SIGPIPE if the helper exits before Stack writes a request.
        os_check(unsafe { libc::fcntl(req_w.as_raw_fd(), libc::F_SETNOSIGPIPE, 1) })?;
        let req_r_raw = req_r.as_raw_fd();
        let ack_w_raw = ack_w.as_raw_fd();
        let armed = std::sync::Arc::new(());
        let active = std::sync::Arc::downgrade(&armed);
        // SAFETY: pre_exec calls only raw syscalls (setsid, fork, waitpid, setpgid, getsid,
        // getpgrp, signal, sigprocmask, proc_pidinfo, close, read, write, kill, _exit) with no
        // heap allocation. The weak count check is just an atomic load. A later use of
        // the same Command must not send stale descriptor numbers to a new helper.
        unsafe {
            command.pre_exec(move || {
                if active.strong_count() == 0 {
                    return Ok(());
                }
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                spawn_session_helper(req_r_raw, ack_w_raw, stop_with_parent);
                restore_child_mask(mask.as_ref())
            });
        }
        Ok(Self { _armed: armed, _req_r: req_r, req_w, ack_r, _ack_w: ack_w })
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
        let Self { _req_r, req_w, ack_r, _ack_w, .. } = self;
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
    // Darwin poll does not reliably report EOF on a FIFO. No data is expected
    // between the hello and the first request. Only EAGAIN proves an open writer.
    let mut byte = 0u8;
    // SAFETY: this pipe end is nonblocking and byte is valid for one byte.
    let n = unsafe { libc::read(fd, std::ptr::addr_of_mut!(byte).cast(), 1) };
    n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock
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
unsafe fn spawn_session_helper(req_r: libc::c_int, ack_w: libc::c_int, stop_with_parent: bool) {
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
    run_session_helper(req_r, ack_w, stop_with_parent);
}

#[cfg(target_os = "macos")]
unsafe fn run_session_helper(req_r: libc::c_int, ack_w: libc::c_int, stop_with_parent: bool) -> ! {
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
    let connected = write_all_raw(ack_w, &hello);
    let mut req = [0u8; std::mem::size_of::<libc::pid_t>()];
    while connected && read_exact_raw(req_r, &mut req) {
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
    // A direct probe has no intervening Stack helper to notice its parent's
    // death. Losing the control pipe is our last chance to stop it. Normally
    // the leader has already been reaped. Never signal a numeric group here:
    // join it and recheck that it is still in our session before signalling.
    // This helper is itself disposable now, so no more forks are needed.
    if stop_with_parent {
        disposable_join_and_kill(
            my_sid, my_pid, my_pid, my_sid,
            real_getsid, real_setpgid, real_getpgrp, real_kill_self_group,
        );
    }
    libc::_exit(if connected { 0 } else { 1 });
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
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("timed out waiting for in-session helper".into());
        }
        // SAFETY: reads into the unfilled rest of buf. The descriptor is nonblocking.
        let n = unsafe { libc::read(fd, buf[filled..].as_mut_ptr().cast(), buf.len() - filled) };
        if n > 0 {
            filled += n as usize;
            continue;
        }
        if n == 0 {
            return Ok(false);
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => {}
            _ => return Err(format!("read from in-session helper failed ({err})")),
        }
        // poll wakes on data, but can miss FIFO EOF on Darwin. Check read again
        // periodically so a closed writer does not cost the whole timeout.
        let millis = remaining.as_millis().clamp(1, 10) as libc::c_int;
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        // SAFETY: pfd points to a valid local pollfd.
        if unsafe { libc::poll(&mut pfd, 1, millis) } < 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(format!("poll on in-session helper failed ({err})"));
            }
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
/// end of the first refused pass. A member listed by a scan may finish exiting before the kill
/// (on macOS the group then refuses it with `EPERM`), and one still in the kernel's exiting state
/// can be listed by several fast scans in a row under load, so this is a time rather than a pass count.
#[cfg(unix)]
const REFUSED_RESCAN_GRACE: Duration = Duration::from_millis(250);

/// The first retryable primary-group refusal and the PIDs retained across scans. The
/// refusal matters immediately, but its grace starts only when that first pass finishes.
#[cfg(unix)]
struct Refusal {
    group: u32,
    reason: String,
    pids: Vec<u32>,
    grace_until: Option<Instant>,
}

/// Keep the current scan's order, followed by any IDs it could not account for.
#[cfg(unix)]
fn merge_pids(mut pids: Vec<u32>, extra: &[u32]) -> Vec<u32> {
    pids.extend_from_slice(extra);
    if pids.len() > 1 {
        let mut seen = std::collections::HashSet::with_capacity(pids.len());
        pids.retain(|pid| seen.insert(*pid));
    }
    pids
}

/// Every exit from the sweep comes here. An unresolved refusal makes survival
/// unverifiable, even when the last scan saw live processes at the deadline.
#[cfg(unix)]
fn settle_session_sweep(outcome: Cleanup, refused: Option<Refusal>) -> Cleanup {
    let Some(r) = refused else { return outcome };
    let (reason, pids) = match outcome {
        Cleanup::Confirmed => {
            // Two complete empty scans always clear the refusal. Fail closed if that changes.
            return Cleanup::Unverifiable { reason: r.reason, pids: r.pids };
        }
        Cleanup::Unverifiable { reason, pids } | Cleanup::StillRunning { reason, pids } => (reason, pids),
    };
    let reason = if reason == r.reason { reason } else { format!("{}; {reason}", r.reason) };
    Cleanup::Unverifiable { reason, pids: merge_pids(pids, &r.pids) }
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
    let mut refused: Option<Refusal> = None;
    let mut scan_deadline = deadline;

    let outcome = 'sweep: loop {
        match waitable() {
            Waitability::Waitable => {}
            Waitability::Lost => {
                break Cleanup::Unverifiable {
                    reason: "leader process is no longer waitable; numeric group and session signalling skipped".into(),
                    pids: Vec::new(),
                };
            }
            Waitability::InspectionFailed(why) => {
                break Cleanup::Unverifiable {
                    reason: format!("cannot inspect leader waitability ({why}); numeric group and session signalling skipped"),
                    pids: Vec::new(),
                };
            }
        }
        if now() >= deadline {
            break Cleanup::Unverifiable {
                reason: format!("cleanup budget elapsed ({}s) before session cleanup could be confirmed", budget.as_secs()),
                pids: Vec::new(),
            };
        }
        let scan = match list(scan_deadline) {
            Ok(scan) => scan,
            Err(reason) => break Cleanup::Unverifiable { reason, pids: Vec::new() },
        };
        scan_deadline = deadline;
        // Exclude ONLY the verified helper process itself (matching both PID and start time).
        // Never exclude by numeric PID alone (protects against PID reuse if the helper exited)
        // and never exclude other members that joined the helper's process group.
        let members: Vec<_> = scan
            .members
            .into_iter()
            .filter(|m| !helper.is_some_and(|h| h.same(m)))
            .collect();

        // A complete scan supersedes the previous PID list even when the budget
        // expires before the next signal. A partial scan cannot establish absence.
        if let (Some(r), None) = (&mut refused, &scan.incomplete) {
            if members.iter().any(|m| m.group == r.group) {
                r.pids.clear();
                r.pids.extend(members.iter().map(|m| m.pid));
            } else {
                refused = None;
            }
        }
        if members.is_empty() {
            if let Some(reason) = scan.incomplete {
                break Cleanup::Unverifiable { reason, pids: scan.unreadable_pids };
            }
            if now() >= deadline {
                break Cleanup::Unverifiable {
                    reason: "cleanup budget elapsed before an empty session scan could be confirmed".into(),
                    pids: Vec::new(),
                };
            }
            empty_passes += 1;
            if empty_passes >= 2 {
                break Cleanup::Confirmed;
            }
            std::thread::sleep(Duration::from_millis(1));
            continue;
        }

        empty_passes = 0;
        let combined_pids = |gone: &[u32]| {
            let mut pids = merge_pids(members.iter().map(|m| m.pid).collect(), &scan.unreadable_pids);
            pids.retain(|pid| !gone.contains(pid));
            pids
        };
        let last_seen = || format!("processes were last observed running in the command's session after {}s", budget.as_secs());
        let budget_exit = |gone: &[u32], progress: bool, reason: String| {
            let pids = combined_pids(gone);
            if let Some(reason) = &scan.incomplete {
                Cleanup::Unverifiable { reason: reason.clone(), pids }
            } else if progress {
                Cleanup::Unverifiable {
                    reason: format!(
                        "cleanup budget elapsed ({}s) after signalling; survival of previously observed processes could not be confirmed",
                        budget.as_secs()
                    ),
                    pids,
                }
            } else {
                Cleanup::StillRunning { pids, reason }
            }
        };

        if now() >= deadline {
            break budget_exit(&[], false, last_seen());
        }

        let mut progress = false;
        let mut gone_pids: Vec<u32> = Vec::new();
        let mut unbound_reason: Option<String> = None;
        let mut primary_unbound = false;
        let mut refused_this_pass = false;

        for member in &members {
            let Some(remaining) = deadline.checked_duration_since(now()).filter(|r| !r.is_zero()) else {
                let reason = format!("cleanup budget elapsed while signalling session ({}s); processes were last observed running", budget.as_secs());
                break 'sweep budget_exit(&gone_pids, progress, reason);
            };
            match waitable() {
                Waitability::Waitable => {}
                Waitability::Lost => {
                    break 'sweep Cleanup::Unverifiable {
                        reason: "leader process lost waitability during session cleanup".into(),
                        pids: combined_pids(&gone_pids),
                    };
                }
                Waitability::InspectionFailed(why) => {
                    break 'sweep Cleanup::Unverifiable {
                        reason: format!("cannot inspect leader waitability during session cleanup ({why}); numeric group and session signalling skipped"),
                        pids: combined_pids(&gone_pids),
                    };
                }
            }
            match signal(member, remaining) {
                crate::stopping::SessionSignal::Delivered => progress = true,
                crate::stopping::SessionSignal::Gone => {
                    progress = true;
                    gone_pids.push(member.pid);
                    if let Some(r) = &mut refused {
                        r.pids.retain(|&pid| pid != member.pid);
                    }
                }
                crate::stopping::SessionSignal::Unbound(reason) => {
                    primary_unbound |= refused.as_ref().is_some_and(|r| member.group == r.group);
                    unbound_reason.get_or_insert(reason);
                }
                crate::stopping::SessionSignal::RefusedRetryable(reason) => {
                    // This pass can still stop before the next signal. Every such
                    // exit already carries the current scan's PIDs.
                    refused_this_pass = true;
                    refused.get_or_insert(Refusal { group: member.group, reason, pids: Vec::new(), grace_until: None });
                }
            }
        }

        let at = now();
        // A hard failure with no progress always stops the sweep, even during the grace.
        if !progress {
            if let Some(reason) = unbound_reason {
                break Cleanup::Unverifiable { reason, pids: combined_pids(&gone_pids) };
            }
        }

        match &mut refused {
            Some(r) if refused_this_pass => {
                let pids = combined_pids(&gone_pids);
                r.pids = if scan.incomplete.is_some() { merge_pids(pids, &r.pids) } else { pids };
                // Progress elsewhere neither restarts the grace nor shortens the next
                // scan. Only a refusal-only pass caps enumeration at the grace deadline.
                let until = *r.grace_until.get_or_insert(at + REFUSED_RESCAN_GRACE);
                if !progress {
                    if at >= until {
                        let reason = scan.incomplete.unwrap_or_else(|| r.reason.clone());
                        break Cleanup::Unverifiable { reason, pids: Vec::new() };
                    }
                    scan_deadline = deadline.min(until);
                }
            }
            // Every retry in the primary group succeeded or found its member gone.
            // A hard failure in a different group has no bearing on that result.
            Some(_) if scan.incomplete.is_none() && !primary_unbound => refused = None,
            _ => {}
        }

        if now() >= deadline {
            break budget_exit(&gone_pids, progress, last_seen());
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    settle_session_sweep(outcome, refused)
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

#[cfg(test)]
thread_local! {
    static FAIL_REAPER_SPAWN: Cell<bool> = const { Cell::new(false) };
}

/// A new reaper consumes exactly one child. Dropping the sender without submitting one
/// (the child exited meanwhile) also ends the thread.
fn start_reaper() -> io::Result<std::sync::mpsc::Sender<Child>> {
    #[cfg(test)]
    if FAIL_REAPER_SPAWN.with(Cell::get) {
        return Err(io::Error::other("forced reaper spawn failure"));
    }
    let (send, receive) = std::sync::mpsc::channel::<Child>();
    std::thread::Builder::new().name("child-reaper".into()).spawn(move || {
        if let Ok(mut child) = receive.recv() {
            let _ = child.wait();
        }
    })?;
    Ok(send)
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        self.terminate();
        #[cfg(unix)]
        if self.teardown == Teardown::ReapOnly && !self.try_reap() {
            queue_for_reap(self.child.take().expect("still waitable"));
        }
    }
}

/// Only populated when a background reaper failed. Poll one owned child per turn, so a
/// stuck child cannot block signals or other reaps. This path never sends signals.
#[cfg(unix)]
static REAP_QUEUE: std::sync::Mutex<VecDeque<Child>> = std::sync::Mutex::new(VecDeque::new());

#[cfg(unix)]
fn queue_for_reap(mut child: Child) {
    // Match Child::wait: a reader must be able to see EOF before it exits.
    drop(child.stdin.take());
    REAP_QUEUE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push_back(child);
    // Supervised launches already have a dispatcher. It can reap without
    // starting another thread, even under sustained resource exhaustion.
    notify_shutdown_waiter();
}

#[cfg(unix)]
fn reap_one_pending() -> bool {
    let mut queue = match REAP_QUEUE.try_lock() {
        Ok(queue) => queue,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return true,
    };
    if let Some(child) = queue.pop_front() {
        // SAFETY: the queue owns this unreaped child exclusively. Use a single
        // nonblocking waitpid so EINTR also returns control to the dispatcher.
        let rc = unsafe { libc::waitpid(child.id() as libc::pid_t, std::ptr::null_mut(), libc::WNOHANG) };
        if rc == 0 || (rc < 0 && io::Error::last_os_error().raw_os_error() != Some(libc::ECHILD)) {
            queue.push_back(child);
        }
    }
    !queue.is_empty()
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
    capture_with(command, timeout, limit, None, Capture::Provider)
}

/// [`capture`] for a user's command (`exec --json`, `run --json`, MCP), with every value of
/// `redactor` replaced in both streams before they are bounded: `limit` applies to the
/// redacted text, and a value split across reads or across the start of the retained tail is
/// still replaced. `None` (or an empty redactor) redacts nothing. A redactor with
/// [conflicts](Redactor::conflicts) is refused before anything runs: its output could not be
/// shown without a value.
///
/// The timeout includes waiting for the process registry and starting the command.
/// A deadline already spent at launch returns a `TimedOut` I/O error. Only a command
/// that started can return a timed-out `Captured`.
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
    capture_with(command, timeout, limit, redactor, Capture::User)
}

/// [`capture_redacted`] with nothing to redact, for a command of stack's own that must leave
/// nothing running however it ends: its session is swept also when it exits on its own,
/// cleanly or not (a helper killed from outside, whose children run in groups of their own).
#[cfg(unix)]
pub fn capture_swept(command: &mut Command, timeout: Duration, limit: usize) -> io::Result<Captured> {
    capture_with(command, timeout, limit, None, Capture::Helper)
}

/// Like [`capture_swept`], for a version probe that must stop even if Stack itself
/// dies. On Linux the kernel signals the probe, on macOS its session helper
/// stops its group on loss of the control pipe. A build helper watches its own
/// parent so it can stop its children first, and must not use this mode.
#[cfg(unix)]
pub(crate) fn capture_probe(command: &mut Command, timeout: Duration, limit: usize) -> io::Result<Captured> {
    capture_with(command, timeout, limit, None, Capture::Probe)
}

#[cfg(unix)]
#[derive(Clone, Copy, PartialEq)]
enum Capture {
    Provider,
    User,
    Helper,
    Probe,
}

/// Every command's group is killed on completion. User commands and Stack's
/// helpers and probes receive signals without ending Stack. Their sessions are
/// swept on interruption, and for helpers and probes also on ordinary completion.
#[cfg(unix)]
fn capture_with(command: &mut Command, timeout: Duration, limit: usize, redactor: Option<&Redactor>, mode: Capture) -> io::Result<Captured> {
    use std::os::unix::process::CommandExt;
    // A session leader spends its budget on admission, spawn and helper startup too.
    let passing = mode != Capture::Provider;
    let at = if passing { Instant::now().checked_add(timeout) } else { None };
    forwarder()?;
    let held = forwarded_set();
    let caller_mask = set_mask(libc::SIG_BLOCK, &held)?;
    // A user's command leads a session, ended with it when it is cut short.
    // Session setup and the helper handshake run outside the registry lock.
    let spawned = if passing {
        spawn_named_session(piped(command), caller_mask, mode == Capture::Probe, at)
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
        let left = at.map_or(timeout, |at| at.saturating_duration_since(Instant::now()));
        collect(&mut child, bounded(left), limit, redactor, passed, |child, cut_short| {
            let _ = set_mask(libc::SIG_BLOCK, &held);
            retire(child, cut_short || matches!(mode, Capture::Helper | Capture::Probe) || cancelled(), true);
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
    piped(command.process_group(0)).spawn()
}

#[cfg(unix)]
fn piped(command: &mut Command) -> &mut Command {
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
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
/// ordinary thread. Admission, publication of the waitable child, forwarding and retirement
/// all take this lock. No numeric signal is sent before publication or after reaping.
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
    /// A macOS session launch has crossed admission but has no waitable child yet.
    /// Keep the first signal and the one that ends the grace, never a numeric target.
    #[cfg(target_os = "macos")]
    Launching { ticket: u64, pending: [libc::c_int; 2] },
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
            Phase::Reaped { until } => self.since < arrival && arrival <= until,
            _ => self.since < arrival,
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
/// skipped immediately rather than risking a blocking write on `STDERR_FILENO`.
#[cfg(unix)]
fn write_shutdown_diagnostics(bytes: &[u8], budget: Duration) {
    write_bounded_stderr(bytes, budget, None);
}

#[cfg(unix)]
fn write_bounded_stderr(bytes: &[u8], budget: Duration, slot: Option<BestEffortWriterSlot>) {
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
                    crate::out::write_stderr_direct(&payload);
                    let _ = done_tx.send(());
                })
        }
    };
    if spawned.is_ok() {
        #[cfg(test)]
        on_shutdown_diag_budget_start();
        let _ = done_rx.recv_timeout(budget);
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
    write_bounded_stderr(bytes, budget, Some(slot));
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
            #[cfg(target_os = "macos")]
            if matches!(c.phase, Phase::Launching { .. }) {
                return format!("{} (starting)", c.program);
            }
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
/// and terminate Stack with `signal` (non-returning).
#[cfg(unix)]
fn finalize_deferred_shutdown(
    signal: libc::c_int,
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
    write_shutdown_diagnostics(&buf, diag_budget);
    terminate_for_signal(signal);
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
        // A full pipe already has a wakeup pending. An interrupted write may
        // be the only notification of an otherwise idle reaper queue.
        loop {
            // SAFETY: single-byte nonblocking wakeup write to owned pipe fd.
            let rc = unsafe { libc::write(fd, std::ptr::addr_of!(byte).cast(), 1) };
            if rc >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
        }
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
/// `Admitted` after the admission boundary, before the spawn, `Registered` once it is named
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
                    // `(signal, wait_deadline, diag_budget)`.
                    let mut shutdown: Option<(libc::c_int, Instant, Duration)> = None;
                    loop {
                        if let Some((sig, wait_deadline, diag_budget)) = shutdown {
                            // Never block on `REGISTRY` past `wait_deadline` if another thread
                            // stalls while holding it.
                            let Some(mut reg) = try_lock_registry_until(wait_deadline) else {
                                finalize_deferred_shutdown(sig, diag_budget, Vec::new(), Vec::new(), true);
                            };
                            if Instant::now() >= wait_deadline {
                                let (diagnostics, unretired) = snapshot_shutdown_state(&mut reg, sig);
                                drop(reg);
                                finalize_deferred_shutdown(sig, diag_budget, diagnostics, unretired, false);
                            }
                            if !reg.commands.iter().any(|c| c.is_live_eligible(sig)) {
                                let diagnostics: Vec<String> = reg.shutdown_unconfirmed.drain(..).collect();
                                drop(reg);
                                finalize_deferred_shutdown(sig, diag_budget, diagnostics, Vec::new(), false);
                            }
                            drop(reg);
                        }

                        let mut pfds = [
                            libc::pollfd { fd: sig_read, events: libc::POLLIN, revents: 0 },
                            libc::pollfd { fd: wake_read, events: libc::POLLIN, revents: 0 },
                        ];
                        let reaping = reap_one_pending();
                        let timeout_ms = match shutdown {
                            None if reaping => 50,
                            None => -1,
                            Some((_, wait_deadline, _)) => {
                                let rem = wait_deadline.saturating_duration_since(Instant::now());
                                if rem.is_zero() {
                                    continue;
                                }
                                rem.as_millis().min(i32::MAX as u128).max(1) as libc::c_int
                            }
                        };
                        // SAFETY: polling owned pipe descriptors.
                        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, timeout_ms) };
                        if rc <= 0 {
                            continue;
                        }
                        if (pfds[1].revents & libc::POLLIN) != 0 {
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
                            Some((shutdown_sig, wait_deadline, diag_budget)) => match try_lock_registry_until(wait_deadline) {
                                Some(reg) => reg,
                                None => finalize_deferred_shutdown(shutdown_sig, diag_budget, Vec::new(), Vec::new(), true),
                            },
                            None => registry(),
                        };
                        let (targets, goes_on) = decide(&mut registry.commands, arrival, signal);
                        for (group, leader) in &targets {
                            forward_to_waitable(*group, *leader, signal);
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
                                let wait_deadline = Instant::now() + total.saturating_sub(diag_budget);
                                shutdown = Some((signal, wait_deadline, diag_budget));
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

/// The forwarded signals stay blocked while the helper is forked. On macOS reserve
/// admission before spawn, then publish the waitable leader after exec. In between,
/// independent launches and signal delivery to other commands must still make progress.
#[cfg(unix)]
fn spawn_named_session(
    command: &mut Command,
    caller_mask: libc::sigset_t,
    stop_with_parent: bool,
    at: Option<Instant>,
) -> io::Result<(Child, Passed, PendingSessionHelper)> {
    check_sigchld_waitable()?;
    let pending = own_session(command, stop_with_parent, Some(caller_mask))?;
    // Check after admission and helper preparation, immediately before spawning.
    // Both paths release the reservation on failure without registering a child.
    let spawn = |command: &mut Command| {
        if expired() || cancelled() || at.is_some_and(|at| Instant::now() >= at) {
            return Err(io::Error::new(io::ErrorKind::TimedOut, LaunchExpired));
        }
        command.spawn()
    };
    #[cfg(target_os = "macos")]
    let (child, passed) = spawn_macos_session(command, spawn)?;
    #[cfg(not(target_os = "macos"))]
    let (child, passed) = spawn_named(command, true, false, spawn)?;
    Ok((child, passed, pending))
}

#[cfg(target_os = "macos")]
fn spawn_macos_session(command: &mut Command, spawn: impl FnOnce(&mut Command) -> io::Result<Child>) -> io::Result<(Child, Passed)> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let ticket = NEXT.fetch_add(1, Ordering::Relaxed);
    let program = command.get_program().to_string_lossy().into_owned();
    let (mut reg, since) = admitted()?;
    reg.commands.push(Named {
        group: 0,
        program,
        passing: true,
        since,
        phase: Phase::Launching { ticket, pending: [0; 2] },
        leader: false,
        forwarded: 0,
        unconfirmed: None,
    });
    drop(reg);
    #[cfg(test)]
    stage(Stage::Admitted);
    let result = spawn(command);
    let mut reg = registry();
    let (index, pending) = reg
        .commands
        .iter()
        .enumerate()
        .find_map(|(index, c)| match c.phase {
            Phase::Launching { ticket: id, pending } if id == ticket => Some((index, pending)),
            _ => None,
        })
        .expect("live launch reservation");
    let child = match result {
        Ok(child) => child,
        Err(error) => {
            reg.commands.remove(index);
            drop(reg);
            notify_shutdown_waiter();
            return Err(error);
        }
    };
    let named = &mut reg.commands[index];
    let group = child.id() as i32;
    named.group = group;
    named.phase = Phase::Running;
    for signal in pending.into_iter().filter(|signal| *signal != 0) {
        forward_to_waitable(group, false, signal);
    }
    let passed = Passed {
        group,
        seen: PASSED_ON.load(Ordering::SeqCst),
        forwarded: named.forwarded,
        first: (named.forwarded > 0).then(Instant::now),
    };
    drop(reg);
    report_spawn(child.id());
    Ok((child, passed))
}

#[cfg(unix)]
fn forward_to_waitable(group: i32, leader: bool, signal: libc::c_int) {
    if group > 1 && inspect_waitable_pid(group as u32) == Waitability::Waitable {
        // SAFETY: the named leader is still waitable. All callers hold REGISTRY
        // through this check and the signal so it cannot be reaped between them.
        unsafe { libc::kill(if leader { group } else { -group }, signal) };
    }
}

#[cfg(unix)]
fn report_spawn(pid: u32) {
    #[cfg(test)]
    stage(Stage::Registered);
    if let Some(hook) = ON_SPAWN.with(|h| h.borrow_mut().take()) {
        hook(pid);
    }
}

/// For commands without a macOS session helper, spawn and publish under the same lock.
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
    report_spawn(child.id());
    Ok((child, passed))
}

/// The registry's lock, with every signal that arrived so far handled, and that arrival
/// number: one decision, so a signal is either already handled (and one that ends stack did
/// so) or arrives after it, for the command admitted under this lock. Handling takes the lock,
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
            // This entry stays in Sweeping and the PID remains pinned until handoff.
            drop(registry);
            let reaper = start_reaper();
            registry = self::registry();
            child.handoff_reaper(reaper);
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
        Phase::Reaped { until } => until > handled,
        _ => true,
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

/// Run a command on the caller's stdout and stderr until it exits or `timeout` elapses, then
/// kill its whole process group. The timeout includes waiting for the process registry and
/// starting the command. A deadline already spent at launch returns a `TimedOut` I/O error.
/// The command leads its own group and session, so
/// descendants are stopped too, and when it is cut short also those that moved to another group
/// of that session, as a task runner's task may (see [`end_session`]); it therefore cannot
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
    let at = Instant::now().checked_add(timeout).into_iter().chain(deadline()).min();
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
        let (child, mut passed, pending) = spawn_named_session(command, caller_mask, false, at)?;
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
    // Detached commands have no dispatcher fallback. Reserve the receiver before launch.
    let reaper = start_reaper()?;
    let mut child = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
    let mut watch = ExitWatch::new(child.id());
    let start = Instant::now();
    loop {
        let result = match child.try_wait() {
            Ok(Some(status)) => return Ok(Some(status)),
            Ok(None) if start.elapsed() >= wait || cancelled() => Ok(None),
            Ok(None) => {
                watch.wait(EXIT_CHECK_INTERVAL);
                continue;
            }
            Err(e) if e.raw_os_error() == Some(libc::ECHILD) => return Err(e),
            Err(e) => Err(e),
        };
        handoff_detached(reaper, child)?;
        return result;
    }
}

#[cfg(unix)]
fn handoff_detached(reaper: std::sync::mpsc::Sender<Child>, child: Child) -> io::Result<()> {
    let Err(disconnected) = reaper.send(child) else { return Ok(()) };
    // The reserved receiver normally waits for exactly this send. Retain
    // ownership even on unexpected disconnect. A detached-only caller need
    // not have a dispatcher and should not acquire signal handlers here.
    queue_for_reap(disconnected.0);
    if SHUTDOWN_WAKE.load(std::sync::atomic::Ordering::SeqCst) < 0 {
        std::thread::Builder::new().name("detached-reaper".into()).spawn(|| {
            while reap_one_pending() {
                std::thread::sleep(Duration::from_millis(50));
            }
        })?;
    }
    Err(io::Error::other("background reaper disconnected"))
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
mod tests;
