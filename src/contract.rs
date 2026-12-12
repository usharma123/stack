//! The output contract shared by `--json` and `stack mcp`: the envelope every call returns.

use crate::error::StackError;
use serde_json::{Map, Value};
use std::path::PathBuf;
use std::time::Instant;

/// Version of the envelope and result shapes. Raised on an incompatible change.
pub const SCHEMA: u32 = 1;

/// Exit codes of the CLI. A command run by `exec`/`run` can exit with any of these numbers
/// too, so with `--json` the envelope is the unambiguous channel.
pub mod exit {
    pub const SUCCESS: u8 = 0;
    /// The call worked but what it checked is not in the wanted state (`status`).
    pub const UNHEALTHY: u8 = 1;
    /// Argument errors (clap's convention).
    pub const USAGE: u8 = 2;
    /// Any other Stack error (`ok: false`), like sysexits' EX_SOFTWARE.
    pub const ERROR: u8 = 70;
    /// Stack's own deadline passed (`timed_out`), like `timeout(1)`.
    pub const TIMED_OUT: u8 = 124;
    /// Added to the number of the signal that ended a command, or that cancelled Stack.
    pub const SIGNAL_BASE: u8 = 128;
}

/// The exit code a CLI error gets: 2 for `usage`, 124 for `timed_out`, 70 otherwise.
pub fn error_exit(e: &StackError) -> u8 {
    match e.code {
        "timed_out" => exit::TIMED_OUT,
        "usage" => exit::USAGE,
        _ => exit::ERROR,
    }
}

/// A command's own exit code, or 128 + the signal that ended it, as a shell reports it.
pub fn child_exit(code: Option<i64>, signal: Option<i64>) -> u8 {
    match (code, signal) {
        (Some(code), _) => code.clamp(0, 255) as u8,
        (None, Some(signal)) => (i64::from(exit::SIGNAL_BASE) + signal).clamp(0, 255) as u8,
        (None, None) => exit::ERROR,
    }
}

/// One call being answered: what it was, where, and since when.
#[derive(Debug, Clone)]
pub struct Call {
    /// The operation: a CLI subcommand, or an MCP tool's name without `stack_`.
    pub command: String,
    /// The resolved checkout, shared by the response and its suggested next steps.
    pub dir: Option<PathBuf>,
    pub started: Instant,
}

impl Call {
    pub fn new(command: impl Into<String>) -> Self {
        Self { command: command.into(), dir: None, started: Instant::now() }
    }

    fn head(&self, ok: bool, passed: bool) -> Map<String, Value> {
        let mut head = Map::new();
        head.insert("ok".into(), ok.into());
        head.insert("passed".into(), passed.into());
        head.insert("command".into(), self.command.clone().into());
        head.insert("stack_version".into(), env!("CARGO_PKG_VERSION").into());
        head.insert("schema".into(), SCHEMA.into());
        head.insert("duration_ms".into(), (self.started.elapsed().as_millis() as u64).into());
        if let Some(dir) = &self.dir {
            head.insert("project".into(), dir.display().to_string().into());
        }
        head
    }

    /// A completed operation, including the result of the command it ran.
    pub fn success(&self, data: Value) -> Value {
        let mut envelope = self.head(true, passed(&self.command, &data));
        envelope.insert("data".into(), data);
        Value::Object(envelope)
    }

    /// A failed operation, with `error.next` filled in for the resolved checkout.
    pub fn failure(&self, e: &StackError) -> Value {
        let mut error = serde_json::to_value(e).expect("errors serialize");
        let next = e.next(self.dir.as_deref());
        if !next.is_empty() {
            error["next"] = Value::Array(next);
        }
        let mut envelope = self.head(false, false);
        envelope.insert("error".into(), error);
        Value::Object(envelope)
    }

    pub fn outcome(&self, result: crate::error::Result<Value>) -> Value {
        match result {
            Ok(data) => self.success(data),
            Err(e) => self.failure(&e),
        }
    }
}

/// Whether what was asked for is in the wanted state: a command that ran exited 0, a check
/// found everything healthy or nothing started (`started: false`, a checkout never started or
/// stopped by a confirmed `down`). Everything else that succeeded passed. Matches the CLI's exit
/// code: 0 exactly when this is true.
pub fn passed(command: &str, data: &Value) -> bool {
    match command {
        "exec" | "run" => data["exit_code"] == 0,
        // A fleet status (`--project`, `--all`, `--label`) says whether it passed.
        "status" if data["passed"].is_boolean() => data["passed"] == true,
        "status" => data["healthy"] == true || data["started"] == false,
        // A fleet down counts the checkouts that failed; one checkout's down fails as an error.
        "down" => data["failed"].as_u64().is_none_or(|failed| failed == 0),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn exit_codes_keep_stacks_own_outcomes_apart() {
        assert_eq!(child_exit(Some(7), None), 7);
        assert_eq!(child_exit(None, Some(9)), 137);
        assert_eq!(child_exit(None, Some(15)), 143);
        assert_eq!(child_exit(Some(300), None), 255);
        assert_eq!(error_exit(&StackError::new("timed_out", "")), 124);
        assert_eq!(error_exit(&StackError::new("usage", "")), 2);
        assert_eq!(error_exit(&StackError::new("no_session", "")), 70);
    }

    #[test]
    fn every_envelope_describes_itself_and_says_whether_it_passed() {
        let call = Call::new("status");
        let ok = call.success(json!({ "healthy": false, "stale": false, "checks": [], "session": null }));
        assert_eq!((ok["ok"].as_bool(), ok["passed"].as_bool()), (Some(true), Some(false)));
        assert_eq!(ok["command"], "status");
        assert_eq!(ok["schema"], SCHEMA);
        assert_eq!(ok["stack_version"], env!("CARGO_PKG_VERSION"));
        assert!(ok["duration_ms"].is_u64());
        assert_eq!(ok["data"]["checks"], json!([]), "the result is kept whole");
        let mut call = Call::new("exec");
        assert_eq!(call.success(json!({ "exit_code": 0 }))["passed"], true);
        assert_eq!(call.success(json!({ "exit_code": 7 }))["passed"], false);
        assert_eq!(call.success(json!({ "exit_code": null, "signal": 9 }))["passed"], false);
        call.dir = Some(PathBuf::from("/p"));
        let failed = call.failure(&StackError::new("no_session", "none"));
        assert_eq!((failed["ok"].as_bool(), failed["passed"].as_bool()), (Some(false), Some(false)));
        assert_eq!(failed["error"]["code"], "no_session");
        assert_eq!(failed["error"]["next"][0]["command"], json!(["stack", "-C", "/p", "up"]));
        assert_eq!(failed["error"]["retryable"], false);
        assert_eq!(Call::new("down").success(json!({}))["passed"], true);
    }

    #[test]
    fn a_status_of_nothing_started_passes_and_one_started_and_unhealthy_does_not() {
        let call = Call::new("status");
        assert_eq!(call.success(json!({ "healthy": false, "started": false }))["passed"], true);
        assert_eq!(call.success(json!({ "healthy": false, "started": true }))["passed"], false);
        assert_eq!(call.success(json!({ "healthy": true, "started": true }))["passed"], true);
    }

    #[test]
    fn a_fleet_status_or_down_passes_only_when_every_checkout_did() {
        let status = Call::new("status");
        assert_eq!(status.success(json!({ "checkouts": [], "total": 2, "running": 2, "healthy": 1, "passed": false }))["passed"], false);
        assert_eq!(status.success(json!({ "checkouts": [], "total": 2, "running": 1, "healthy": 1, "passed": true }))["passed"], true);
        let down = Call::new("down");
        assert_eq!(down.success(json!({ "checkouts": [], "confirmed": 1, "failed": 1 }))["passed"], false);
        assert_eq!(down.success(json!({ "checkouts": [], "confirmed": 2, "failed": 0 }))["passed"], true);
        assert_eq!(down.success(json!({ "stopped": [], "confirmed": true }))["passed"], true, "one checkout's down is unchanged");
    }
}
