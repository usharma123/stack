//! Running a planned command with bounded output capture, and the errors and messages that
//! describe how it ended. `stack exec`, `stack run`, MCP tools and init tasks share it.

use crate::error::{Result, StackError};
use crate::session::{self, Ctx};
use serde_json::{json, Value};
use std::process::Command;
use std::time::Duration;

const OUTPUT_LIMIT: usize = 64 * 1024;

/// [`run_captured`], then release `plan`'s execution, before the result is returned and the
/// next call can start the stack again: also when the command could not be run at all.
pub fn run_and_finish(ctx: &Ctx, plan: &mut session::ExecPlan, timeout: Duration) -> Result<Value> {
    let outcome = run_captured(ctx, plan, timeout);
    reported(outcome, plan.finish())
}

/// A captured run's outcome as it is reported, with a release that could not be recorded
/// added to it: a warning beside the command's result and any warnings it has, or a detail
/// of the error that kept it from running, whose code and message stay as they are.
fn reported(outcome: Result<Value>, released: Result<()>) -> Result<Value> {
    let Err(e) = released else { return outcome };
    let warning = json!(session::unreleased(&e));
    match outcome {
        Ok(mut result) => {
            match result["warnings"].as_array_mut() {
                Some(warnings) => warnings.push(warning),
                None => result["warnings"] = json!([warning]),
            }
            Ok(result)
        }
        Err(error) => Err(error.with_detail(json!({ "warnings": [warning] }))),
    }
}

/// Human-readable summary for a command that hit its deadline, describing what cleanup
/// observations established rather than claiming the wrapper was killed.
pub fn timed_out_message(timeout: Duration, cleanup: &crate::process::Cleanup) -> String {
    match cleanup {
        crate::process::Cleanup::Confirmed => {
            format!("command did not finish within {}s; session cleanup confirmed", timeout.as_secs())
        }
        crate::process::Cleanup::Unverifiable { reason, pids } => {
            if pids.is_empty() {
                format!("command did not finish within {}s; cleanup could not be confirmed ({reason})", timeout.as_secs())
            } else {
                format!(
                    "command did not finish within {}s; cleanup could not be confirmed for pids {pids:?} ({reason})",
                    timeout.as_secs()
                )
            }
        }
        crate::process::Cleanup::StillRunning { pids, reason } => {
            format!(
                "command did not finish within {}s; processes last observed running in its session: {pids:?} ({reason})",
                timeout.as_secs()
            )
        }
    }
}

/// Diagnostic when a command cut short by an interruption finished with unconfirmed cleanup.
pub fn unconfirmed_cleanup_message(cleanup: &crate::process::Cleanup) -> String {
    match cleanup {
        crate::process::Cleanup::Confirmed => String::new(),
        crate::process::Cleanup::Unverifiable { reason, pids } => {
            if pids.is_empty() {
                format!("cleanup after interruption could not be confirmed ({reason})")
            } else {
                format!("cleanup after interruption could not be confirmed for pids {pids:?} ({reason})")
            }
        }
        crate::process::Cleanup::StillRunning { pids, reason } => {
            format!("processes last observed running after interruption: {pids:?} ({reason})")
        }
    }
}

/// A command stack cut short at its deadline did not do its job: `timed_out`, with the captured
/// result (output so far, checks, cleanup status) as the error's only detail. Never claims the
/// command was killed when cleanup could not be confirmed, and normalizes missing or unrecognized
/// cleanup status to `Unverifiable` in both the prose and structured detail (fail-closed).
pub fn timed_out(timeout: Duration, mut result: Value, raise: &str) -> StackError {
    let mut normalized = false;
    let cleanup = match result["cleanup"]["status"].as_str() {
        Some("confirmed") => crate::process::Cleanup::Confirmed,
        Some("unverifiable") => crate::process::Cleanup::Unverifiable {
            reason: result["cleanup"]["reason"].as_str().unwrap_or("cleanup could not be confirmed").into(),
            pids: result["cleanup"]["pids"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_u64().and_then(|n| u32::try_from(n).ok())).collect())
                .unwrap_or_default(),
        },
        Some("still_running") => crate::process::Cleanup::StillRunning {
            pids: result["cleanup"]["pids"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_u64().and_then(|n| u32::try_from(n).ok())).collect())
                .unwrap_or_default(),
            reason: result["cleanup"]["reason"].as_str().unwrap_or("processes were last observed running in its session").into(),
        },
        other => {
            normalized = true;
            crate::process::Cleanup::Unverifiable {
                reason: match other {
                    Some(status) => format!("unrecognized cleanup status `{status}`"),
                    None => "cleanup status was not reported".into(),
                },
                pids: Vec::new(),
            }
        }
    };
    if normalized {
        if let Some(obj) = result.as_object_mut() {
            obj.insert("cleanup".into(), cleanup.json());
        }
    }
    let message = timed_out_message(timeout, &cleanup);
    let hint = match cleanup {
        crate::process::Cleanup::Confirmed => format!("{raise} if it needs longer; its output so far is in details"),
        crate::process::Cleanup::Unverifiable { .. } => {
            format!("check whether processes from the command are still running before retrying; {raise} if it needs longer; its output so far is in details")
        }
        crate::process::Cleanup::StillRunning { .. } => {
            format!("check the last-observed PIDs in details[0].cleanup.pids before retrying; {raise} if it needs longer; its output so far is in details")
        }
    };
    StackError::new("timed_out", message).hint(hint).details(vec![result])
}

/// Format an `exec_failed` error from a process run, preserving any teardown cleanup status
/// (omitted when no session sweep ran), observed exit status, and reap error when a wait/drain
/// error occurred after spawn.
pub fn exec_failed(program: &std::path::Path, verb: &str, err: std::io::Error) -> StackError {
    if let Some(detail) = crate::process::wait_error_detail(&err) {
        let mut info = json!({});
        if let Some(cleanup) = &detail.cleanup {
            info["cleanup"] = cleanup.json();
        }
        if let Some(code) = detail.exit_code {
            info["exit_code"] = json!(code);
        }
        if let Some(signal) = detail.signal {
            info["signal"] = json!(signal);
        }
        if let Some(reap_err) = &detail.reap_error {
            info["reap_error"] = json!(reap_err);
        }
        let error = StackError::new("exec_failed", format!("command {} failed after starting: {err}", program.display()));
        if info.as_object().is_some_and(|m| !m.is_empty()) {
            error.details(vec![info])
        } else {
            error
        }
    } else {
        StackError::new("exec_failed", format!("cannot {verb} {}: {err}", program.display()))
    }
}

/// Run a planned command with bounded output capture; MCP and `stack exec --json` call it
/// through [`run_and_finish`], which also releases the execution.
pub fn run_captured(ctx: &Ctx, plan: &session::ExecPlan, timeout: Duration) -> Result<Value> {
    // Inherit the server's environment as raw bytes, like `stack exec`; `std::env::vars`
    // panics on values that are not Unicode.
    let mut command = Command::new(&plan.program);
    for var in &plan.removed {
        command.env_remove(var);
    }
    // Granted values are replaced as the output streams in, before it is bounded.
    let _recorded = plan.record_spawn();
    let output = crate::process::capture_redacted(
        command
            .args(&plan.args)
            .envs(&plan.env)
            .current_dir(plan.dir.as_deref().unwrap_or(&ctx.root)),
        timeout,
        OUTPUT_LIMIT,
        Some(&plan.redactor),
    )
    .map_err(|e| exec_failed(&plan.program, "execute", e))?;
    let mut result = json!({
        "exit_code": output.exit_code,
        "timed_out": output.timed_out,
        "stdout": output.stdout,
        "stderr": output.stderr,
        "stdout_truncated": output.stdout_truncated,
        "stderr_truncated": output.stderr_truncated,
        "stdout_bytes": output.stdout_bytes,
        "stderr_bytes": output.stderr_bytes,
        "unverified": plan.checks.iter().filter(|c| !c.ready).map(|c| &c.service).collect::<Vec<_>>(),
        "checks": plan.checks,
    });
    // Only when `up` (or `install`) ran first, so other results keep their shape.
    if !plan.prepared.is_empty() {
        result["prepared"] = json!(plan.prepared);
    }
    // Only for a command a signal ended, so other results keep their shape.
    if let Some(signal) = output.signal {
        result["signal"] = json!(signal);
    }
    // Only on timeout or when session cleanup could not be confirmed, so other results keep their shape.
    if output.timed_out || !output.cleanup.confirmed() {
        result["cleanup"] = output.cleanup.json();
    }
    if let Some(reap_err) = &output.reap_error {
        result["reap_error"] = json!(reap_err);
    }
    // Names only, and only for commands granted secrets, so other results keep their shape.
    if !plan.secrets.is_empty() {
        result["secrets"] = json!(plan.secrets);
        result["warnings"] = json!(plan.secret_warnings);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unrecorded_release_is_added_to_what_the_run_reports() {
        let unrecorded = || Err(StackError::new("io", "no record"));
        assert_eq!(reported(Ok(json!({ "exit_code": 0 })), Ok(())).unwrap(), json!({ "exit_code": 0 }));
        let result = reported(Ok(json!({ "exit_code": 3, "warnings": ["a secret was not granted"] })), unrecorded()).unwrap();
        let warnings = result["warnings"].as_array().unwrap();
        assert_eq!(warnings[0], "a secret was not granted", "the command's own warnings are kept");
        assert!(warnings[1].as_str().unwrap().contains("still recorded as running"), "{result}");
        assert_eq!(result["exit_code"], 3);
        let error = reported(Err(StackError::new("exec_failed", "cannot execute x").with_detail(json!({ "kept": true }))), unrecorded()).unwrap_err();
        assert_eq!((error.code, error.message.as_str(), error.hint.as_deref()), ("exec_failed", "cannot execute x", None));
        assert_eq!(error.details[0], json!({ "kept": true }));
        assert!(error.details[1]["warnings"][0].as_str().unwrap().contains("stack down"), "{:?}", error.details);
    }
}
