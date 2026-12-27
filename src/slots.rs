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
use std::time::{Duration, Instant};

const SETTING: &str = "STACK_RUN_SLOTS";
/// The MCP servers whose `stack_exec` this command descends from. None of their tasks started it.
const EXEC_OF: &str = "STACK_EXEC_OF";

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

/// What a slot's file says of its holder; a later process with the same PID has another.
fn identity(pid: u32) -> Option<String> {
    procinfo::process(pid).map(|process| format!("{pid} {}", process.started))
}

/// The variable that tells a run started by this server's `stack_exec` from one that a task of
/// this server started; `None` when there is no cap.
pub fn exec_mark() -> Option<(String, String)> {
    let outer = std::env::var(EXEC_OF).unwrap_or_default();
    cap().ok().flatten().map(|_| (EXEC_OF.into(), format!("{outer} {}", std::process::id()).trim_start().into()))
}

/// Give `run` a slot, waiting at most `limit` for it, or `None` when there is no cap. `waiting` is
/// called once if it has to wait. A `timed_out` error says how long it did.
pub fn within<T>(state: &Path, limit: Option<Duration>, waiting: impl FnOnce(), run: impl FnOnce(Option<Slot>) -> Result<T>) -> Result<T> {
    let slot = take(state, limit, waiting)?;
    let waited = slot.as_ref().map(|slot| slot.waited);
    run(slot).map_err(|error| told(error, waited))
}

/// `error` with the wait for a slot in its first detail, if it is a timeout.
fn told(mut error: StackError, waited: Option<Duration>) -> StackError {
    if let Some(waited) = waited.filter(|_| error.code == "timed_out") {
        if error.details.is_empty() {
            error.details.push(json!({}));
        }
        error.details[0]["waited_ms"] = json!(waited.as_millis() as u64);
    }
    error
}

/// Every waiting run looks for a free slot itself, so none that is stopped or hangs holds up the
/// others. To look costs time for each slot, so with more slots it looks less often.
fn take(state: &Path, limit: Option<Duration>, waiting: impl FnOnce()) -> Result<Option<Slot>> {
    let Some(cap) = cap()? else { return Ok(None) };
    let (since, pause) = (Instant::now(), Duration::from_millis(u64::from(cap).clamp(5, 100) * 2));
    let slots: Vec<_> = (0..cap).map(|n| state.join("slots").join(n.to_string())).collect();
    let servers = std::env::var(EXEC_OF).unwrap_or_default();
    let servers: Vec<u32> = servers.split(' ').filter_map(|pid| pid.parse().ok()).collect();
    let ancestors: Vec<_> = procinfo::ancestors().iter().filter(|p| !servers.contains(&p.pid)).filter_map(|p| identity(p.pid)).collect();
    for slot in &slots {
        if fs::read_to_string(slot).is_ok_and(|holder| ancestors.contains(&holder)) && FileLock::try_acquire(slot)?.is_none() {
            return Ok(Some(Slot { waited: Duration::ZERO, _lock: None }));
        }
    }
    let mut waiting = Some(waiting);
    loop {
        let free = slots.iter().find_map(|slot| FileLock::try_acquire(slot).map(|lock| Some((slot, lock?))).transpose()).transpose()?;
        let waited = since.elapsed();
        if process::expired() || limit.is_some_and(|limit| waited >= limit) {
            return Err(StackError::new("timed_out", format!("no run slot was free within {}s; nothing ran", waited.as_secs()))
                .hint(format!("{cap} tasks may run at once ({SETTING}); retry when one ends, or raise the timeout"))
                .details(vec![json!({ "waited_ms": waited.as_millis() as u64 })]));
        }
        if let Some((slot, lock)) = free {
            fs::write(slot, identity(std::process::id()).unwrap_or_default()).map_err(|e| io_error(slot.display(), e))?;
            return Ok(Some(Slot { waited, _lock: Some(lock) }));
        }
        waiting.take().into_iter().for_each(|waiting| waiting());
        std::thread::sleep(process::bounded(limit.map_or(pause, |limit| pause.min(limit.saturating_sub(since.elapsed())))));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_timeout_tells_the_wait_beside_what_else_it_says() {
        let waited = Some(Duration::from_millis(7));
        let late = || StackError::new("timed_out", "late");
        assert_eq!(told(late(), waited).details, [json!({ "waited_ms": 7 })]);
        assert_eq!(told(late().with_detail(json!({ "cause": 1 })), waited).details, [json!({ "cause": 1, "waited_ms": 7 })]);
        assert!(told(late(), None).details.is_empty() && told(StackError::new("usage", "bad"), waited).details.is_empty());
    }
}
