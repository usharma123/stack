//! Running a planned command with bounded output capture, and the errors and messages that
//! describe how it ended. `stack exec`, `stack run`, MCP tools and init tasks share it.

use crate::error::{Result, StackError};
use crate::process::Cleanup;
use crate::project::Ctx;
use crate::session;
use serde_json::{json, Value};
use std::time::Duration;

const OUTPUT_LIMIT: usize = 64 * 1024;

/// [`run_captured`], with the receipt `plan` asks for, then release `plan`'s execution, before the
/// result is returned and the next call can start the stack again or take the run slot: also when the command could not
/// be run at all.
pub fn run_and_finish(ctx: &Ctx, plan: &mut session::ExecPlan, timeout: Duration, raise: &str) -> Result<(Value, Cleanup)> {
    let receipt = plan.receipt.take().map(crate::receipt::Receipt::begin);
    let mut outcome = run_captured(ctx, plan, timeout, raise);
    if let (Some(receipt), Ok((result, _))) = (receipt, &mut outcome) {
        result["receipt"] = receipt.finish(ctx, &plan.redactor, result);
    }
    if let (Some(slot), Ok((result, _))) = (&plan.slot, &mut outcome) {
        result["waited_ms"] = json!(slot.waited.as_millis() as u64);
    }
    let released = plan.finish();
    plan.slot = None;
    reported(outcome, released)
}

/// A captured run's outcome as it is reported, with a release that could not be recorded
/// added to it: a warning beside the command's result and any warnings it has, or a detail
/// of the error that kept it from running, whose code and message stay as they are.
fn reported(outcome: Result<(Value, Cleanup)>, released: Result<()>) -> Result<(Value, Cleanup)> {
    let Err(e) = released else { return outcome };
    let warning = json!(session::unreleased(&e));
    match outcome {
        Ok((mut result, cleanup)) => {
            match result["warnings"].as_array_mut() {
                Some(warnings) => warnings.push(warning),
                None => result["warnings"] = json!([warning]),
            }
            Ok((result, cleanup))
        }
        Err(error) => Err(error.with_detail(json!({ "warnings": [warning] }))),
    }
}

/// What cleanup observations established. `after` completes "cleanup", and `running` says of
/// processes still there where or when they were seen.
fn cleanup_text(cleanup: &Cleanup, after: &str, running: &str) -> String {
    match cleanup {
        Cleanup::Confirmed => "session cleanup confirmed".into(),
        Cleanup::Unverifiable { reason, pids } if pids.is_empty() => {
            format!("cleanup{after} could not be confirmed ({reason})")
        }
        Cleanup::Unverifiable { reason, pids } => {
            format!("cleanup{after} could not be confirmed for pids {pids:?} ({reason})")
        }
        Cleanup::StillRunning { pids, reason } => {
            format!("processes last observed running {running}: {pids:?} ({reason})")
        }
    }
}

/// Human-readable summary for a command that hit its deadline, describing what cleanup observations
/// established.
pub fn timed_out_message(timeout: Duration, cleanup: &Cleanup) -> String {
    format!("command did not finish within {}s; {}", timeout.as_secs(), cleanup_text(cleanup, "", "in its session"))
}

/// Diagnostic when a command cut short by an interruption finished with unconfirmed cleanup.
pub fn unconfirmed_cleanup_message(cleanup: &Cleanup) -> String {
    cleanup_text(cleanup, " after interruption", "after interruption")
}

/// A command stack cut short at its deadline did not do its job: `timed_out`, with the captured
/// result (output so far, checks, cleanup status) as the error's only detail. Never claims the
/// command was killed when cleanup could not be confirmed.
pub fn timed_out(timeout: Duration, result: Value, cleanup: &Cleanup, raise: &str) -> StackError {
    let message = timed_out_message(timeout, cleanup);
    let hint = match cleanup {
        Cleanup::Confirmed => format!("{raise} if it needs longer; its output so far is in details"),
        Cleanup::Unverifiable { .. } => {
            format!("check whether processes from the command are still running before retrying; {raise} if it needs longer; its output so far is in details")
        }
        Cleanup::StillRunning { .. } => {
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

/// Run a planned command with bounded output capture: its result, and what is known of the
/// processes it left. MCP and `stack exec --json` call it
/// through [`run_and_finish`], which also releases the execution. `raise` says how the caller
/// gives a command more time, should it not start in time.
pub fn run_captured(ctx: &Ctx, plan: &session::ExecPlan, timeout: Duration, raise: &str) -> Result<(Value, Cleanup)> {
    let _recorded = plan.record_spawn();
    let output = plan
        .start(&ctx.root, Some(timeout), raise, |command, left| crate::process::capture_redacted(command, left.unwrap_or(timeout), OUTPUT_LIMIT, Some(&plan.redactor)))?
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
    if !plan.prepared.is_empty() {
        result["prepared"] = json!(plan.prepared);
    }
    if let Some(signal) = output.signal {
        result["signal"] = json!(signal);
    }
    if output.timed_out || !output.cleanup.confirmed() {
        result["cleanup"] = output.cleanup.json();
    }
    if let Some(reap_err) = &output.reap_error {
        result["reap_error"] = json!(reap_err);
    }
    if !plan.secrets.is_empty() {
        result["secrets"] = json!(plan.secrets);
    }
    if !plan.secrets.is_empty() || !plan.init_warnings.is_empty() {
        result["warnings"] = json!(plan.secret_warnings.iter().chain(&plan.init_warnings).collect::<Vec<_>>());
    }
    Ok((result, output.cleanup))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unrecorded_release_is_added_to_what_the_run_reports() {
        let unrecorded = || Err(StackError::new("io", "no record"));
        assert_eq!(reported(Ok((json!({ "exit_code": 0 }), Cleanup::Confirmed)), Ok(())).unwrap().0, json!({ "exit_code": 0 }));
        let run = json!({ "exit_code": 3, "warnings": ["a secret was not granted"] });
        let (result, _) = reported(Ok((run, Cleanup::Confirmed)), unrecorded()).unwrap();
        let warnings = result["warnings"].as_array().unwrap();
        assert_eq!(warnings[0], "a secret was not granted", "the command's own warnings are kept");
        assert!(warnings[1].as_str().unwrap().contains("still recorded as running"), "{result}");
        assert_eq!(result["exit_code"], 3);
        let error = reported(Err(StackError::new("exec_failed", "cannot execute x").with_detail(json!({ "kept": true }))), unrecorded()).unwrap_err();
        assert_eq!((error.code, error.message.as_str(), error.hint.as_deref()), ("exec_failed", "cannot execute x", None));
        assert_eq!(error.details[0], json!({ "kept": true }));
        assert!(error.details[1]["warnings"][0].as_str().unwrap().contains("stack down"), "{:?}", error.details);
    }

    #[test]
    fn timed_out_never_claims_killed_when_cleanup_is_unconfirmed() {
        let timeout = Duration::from_secs(5);
        let late = |cleanup: Cleanup| timed_out(timeout, json!({ "timed_out": true, "cleanup": cleanup.json() }), &cleanup, "raise --timeout");
        let confirmed = late(Cleanup::Confirmed);
        assert_eq!(confirmed.code, "timed_out");
        assert!(confirmed.message.contains("session cleanup confirmed"), "{}", confirmed.message);
        assert_eq!(confirmed.details[0]["cleanup"]["status"], "confirmed");

        let unverifiable = late(Cleanup::Unverifiable { reason: "pidfd_open refused (EPERM)".into(), pids: vec![4242] });
        assert_eq!(unverifiable.code, "timed_out");
        assert!(!unverifiable.message.contains("was killed"), "{}", unverifiable.message);
        assert!(unverifiable.message.contains("cleanup could not be confirmed"), "{}", unverifiable.message);
        assert!(unverifiable.message.contains("4242"), "{}", unverifiable.message);
        assert_eq!(unverifiable.details[0]["cleanup"]["status"], "unverifiable");
        assert_eq!(unverifiable.details[0]["cleanup"]["pids"], json!([4242]));

        let still_running = late(Cleanup::StillRunning {
            pids: vec![7777],
            reason: "processes remained in the command's session after 2s".into(),
        });
        assert_eq!(still_running.code, "timed_out");
        assert!(!still_running.message.contains("was killed"), "{}", still_running.message);
        assert!(still_running.message.contains("7777"), "{}", still_running.message);
        assert_eq!(still_running.details[0]["cleanup"]["status"], "still_running");
        assert_eq!(still_running.details[0]["cleanup"]["pids"], json!([7777]));

        let wait_io = std::io::Error::other(crate::process::WaitError {
            source: std::io::Error::other("wait failed"),
            cleanup: Some(Cleanup::Unverifiable {
                reason: "leader process is no longer waitable".into(),
                pids: vec![5555],
            }),
            exit_code: None,
            signal: Some(15),
            reap_error: Some("Invalid argument (os error 22)".into()),
        });
        let surfaced = exec_failed(std::path::Path::new("/bin/sh"), "start", wait_io);
        assert_eq!(surfaced.code, "exec_failed");
        assert!(surfaced.message.contains("failed after starting"), "{}", surfaced.message);
        assert!(!surfaced.message.contains("cannot start"), "{}", surfaced.message);
        assert!(surfaced.message.contains("cleanup could not be confirmed"), "{}", surfaced.message);
        assert_eq!(surfaced.details.len(), 1, "{:?}", surfaced.details);
        assert_eq!(surfaced.details[0]["cleanup"]["status"], "unverifiable");
        assert_eq!(surfaced.details[0]["cleanup"]["pids"], json!([5555]));
        assert_eq!(surfaced.details[0]["signal"], json!(15));
        assert_eq!(surfaced.details[0]["reap_error"], json!("Invalid argument (os error 22)"));

        let skipped_sweep_io = std::io::Error::other(crate::process::WaitError {
            source: std::io::Error::other("pipe read failed"),
            cleanup: None,
            exit_code: Some(0),
            signal: None,
            reap_error: None,
        });
        let skipped = exec_failed(std::path::Path::new("/bin/sh"), "execute", skipped_sweep_io);
        assert_eq!(skipped.code, "exec_failed");
        assert!(skipped.message.contains("failed after starting"), "{}", skipped.message);
        assert_eq!(skipped.details[0].get("cleanup"), None, "{:?}", skipped.details);
        assert_eq!(skipped.details[0]["exit_code"], json!(0));

        let launch_err = exec_failed(std::path::Path::new("/bin/missing"), "start", std::io::Error::from_raw_os_error(libc::ENOENT));
        assert_eq!(launch_err.code, "exec_failed");
        assert!(launch_err.message.starts_with("cannot start /bin/missing:"), "{}", launch_err.message);
        assert!(launch_err.details.is_empty());

        let bare_wait = std::io::Error::other(crate::process::WaitError {
            source: std::io::Error::other("waitid failed"),
            cleanup: None,
            exit_code: None,
            signal: None,
            reap_error: None,
        });
        let bare_err = exec_failed(std::path::Path::new("/bin/sh"), "start", bare_wait);
        assert_eq!(bare_err.code, "exec_failed");
        assert!(bare_err.message.contains("failed after starting"), "{}", bare_err.message);
        assert!(bare_err.details.is_empty(), "{:?}", bare_err.details);

        let still_running = Cleanup::StillRunning {
            pids: vec![7777],
            reason: "processes were last observed running in the command's session after 2s".into(),
        };
        let result = json!({ "timed_out": true, "cleanup": still_running.json(), "reap_error": "Invalid argument (os error 22)" });
        let timed_with_reap = timed_out(timeout, result, &still_running, "raise --timeout");
        assert_eq!(timed_with_reap.code, "timed_out");
        assert_eq!(timed_with_reap.details[0]["cleanup"]["status"], "still_running");
        assert_eq!(timed_with_reap.details[0]["reap_error"], json!("Invalid argument (os error 22)"));

        let plain_unverifiable = timed_out_message(
            timeout,
            &Cleanup::Unverifiable {
                reason: "/proc does not match this process's PID namespace".into(),
                pids: Vec::new(),
            },
        );
        assert!(!plain_unverifiable.contains("was killed"), "{plain_unverifiable}");
        assert!(plain_unverifiable.contains("cleanup could not be confirmed"), "{plain_unverifiable}");
    }
}
