//! Run slots: with `STACK_RUN_SLOTS=N`, at most N tasks run at once and the rest wait.
//!
//! A slot is a lock on a file in the user's state directory, so the kernel frees it however its
//! holder ends. A run that a task starts itself uses the slot of that task: its holder is among
//! the run's ancestors.

use crate::error::{io_error, Result, StackError};
use crate::state::FileLock;
use crate::{process, procinfo};
use serde_json::json;
use std::fs;
use std::path::Path;
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

const SETTING: &str = "STACK_RUN_SLOTS";
/// How often the first run in the queue looks for a free slot.
const PAUSE: Duration = Duration::from_millis(10);

/// Leave to run a task, until it is dropped.
pub struct Slot {
    pub waited: Duration,
    /// `None` when an ancestor holds the slot.
    _lock: Option<FileLock>,
}

/// How many tasks may run at once; `None` when there is no cap.
fn cap() -> Result<Option<u16>> {
    let set = std::env::var_os(SETTING).unwrap_or_default();
    if set.is_empty() {
        return Ok(None);
    }
    let cap: Option<u16> = set.to_str().and_then(|text| text.parse().ok());
    let cap = cap.ok_or_else(|| StackError::new("usage", format!("{SETTING} {set:?} must be a whole number up to {}, or 0 for no cap", u16::MAX)))?;
    Ok(Some(cap).filter(|cap| *cap > 0))
}

/// Wait at most `limit` for a slot; `None` when there is no cap. One run at a time looks for a free
/// slot while the kernel queues the others behind it. A run that gives up leaves its place in the
/// queue to a thread, which passes the turn on. `waiting` is called once if the run has to wait.
pub fn take(state: &Path, limit: Option<Duration>, waiting: impl FnOnce()) -> Result<Option<Slot>> {
    let Some(cap) = cap()? else { return Ok(None) };
    let (dir, since) = (state.join("slots"), Instant::now());
    let slots: Vec<_> = (0..cap).map(|n| dir.join(n.to_string())).collect();
    let ancestors: Vec<String> = procinfo::ancestors().iter().map(|p| p.pid.to_string()).collect();
    for slot in &slots {
        if fs::read_to_string(slot).is_ok_and(|holder| ancestors.contains(&holder)) && FileLock::try_acquire(slot)?.is_none() {
            return Ok(Some(Slot { waited: Duration::ZERO, _lock: None }));
        }
    }
    let (sender, queue) = channel();
    std::thread::spawn(move || sender.send(FileLock::acquire(&dir.join("queue"))));
    let (mut turn, mut waiting) = (None, Some(waiting));
    loop {
        let pause = process::bounded(limit.map_or(PAUSE, |limit| PAUSE.min(limit.saturating_sub(since.elapsed()))));
        match &turn {
            None => turn = queue.recv_timeout(pause).ok().transpose()?,
            Some(_) => std::thread::sleep(pause),
        }
        for slot in slots.iter().filter(|_| turn.is_some()) {
            if let Some(lock) = FileLock::try_acquire(slot)? {
                fs::write(slot, std::process::id().to_string()).map_err(|e| io_error(slot.display(), e))?;
                return Ok(Some(Slot { waited: since.elapsed(), _lock: Some(lock) }));
            }
        }
        let waited = since.elapsed();
        if process::expired() || limit.is_some_and(|limit| waited >= limit) {
            return Err(StackError::new("timed_out", format!("no run slot was free within {}s; nothing ran", waited.as_secs()))
                .hint(format!("{cap} tasks may run at once ({SETTING}); retry when one ends, or raise the timeout"))
                .details(vec![json!({ "waited_ms": waited.as_millis() as u64 })]));
        }
        waiting.take().into_iter().for_each(|waiting| waiting());
    }
}
