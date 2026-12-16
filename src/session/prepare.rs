//! Startup options and the lifecycle steps a command may request while planning.

use super::{
    install_for, native, startup_deadline, startup_timed_out, up_within, Check, Ctx, ExecPlan, Grant, LeaseOptions, Report, Require, Session, Target, Timings, UpReport,
    DEFAULT_PREPARED_TTL, DEFAULT_STARTUP_TIMEOUT,
};
#[cfg(test)]
use super::Lease;
use crate::error::{Result, StackError};
use crate::init_tasks::{self, InitState};
use crate::ports;
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{json, Value};
use std::ops::ControlFlow;
use std::time::Duration;

/// Options of `up` that are not about the lease.
#[derive(Debug, Clone, Default)]
pub struct UpOptions {
    /// Scoped MCP skips the machine-wide garbage collection pass.
    pub checkout_only: bool,
    /// Filter the caller environment during planning and execution.
    pub clean_env: bool,
    /// On `port_conflict` with a program Stack does not own, move this checkout's conflicting
    /// (unpinned) ports and continue.
    pub reassign_ports: bool,
    /// `--no-init`: run no init task (see [`crate::init_tasks`]).
    pub no_init: bool,
    /// `--reinit <service>`: run these services' init tasks again from the first.
    pub reinit: Vec<String>,
    /// `--from-snapshot <name>`: fill data directories that do not exist yet from this
    /// snapshot before the first start (see [`crate::snapshot`]).
    pub from_snapshot: Option<String>,
    /// Build or reuse a project snapshot for fresh data.
    pub prepared: bool,
    /// Also replace the covered databases when a covered init is stale.
    pub replace_stale: bool,
    /// `--label KEY=VALUE`: labels to record on the session, added to (or replacing keys of)
    /// those it already has; none given keeps them as they are (see [`crate::labels`]).
    pub labels: std::collections::BTreeMap<String, String>,
}

/// A port `up --reassign-ports` moved.
#[derive(Debug, Clone, Serialize)]
pub struct ReassignedPort {
    /// The reservation key, including the role for a preset's further port.
    pub service: String,
    pub old: u16,
    pub new: u16,
}

/// [`super::up`] with [`UpOptions`]: all within `timeout`.
pub fn up_with(ctx: &Ctx, lease: LeaseOptions, timeout: Duration, opts: UpOptions) -> Result<UpReport> {
    // An implicit up gets the remaining duration of exec or run. Keep its absolute
    // deadline too, in case we were descheduled after measuring that duration.
    let at = startup_deadline(timeout)?;
    let at = crate::process::deadline().map_or(at, |outer| outer.min(at));
    let _deadline = crate::process::deadline_scope(Some(at));
    up_reassigning(ctx, lease, opts).map_err(|e| startup_timed_out(e, "up", timeout))
}

/// `up`, and with `reassign_ports`, after a `port_conflict` at the `ports` step that names no
/// pinned port, move only the conflicting reservations and try `up` once more.
fn up_reassigning(ctx: &Ctx, lease: LeaseOptions, opts: UpOptions) -> Result<UpReport> {
    let first = up_within(ctx, lease.clone(), &opts);
    let error = match first {
        Err(e) if opts.reassign_ports && e.code == "port_conflict" && failed_step(&e) == Some("ports") => e,
        other => return other,
    };
    // Only ports Stack assigned can move; a pinned one keeps the error and its hint.
    let Some(services) = error.movable_ports() else { return Err(error) };
    let moved = {
        let _guard = crate::state::project_lock(&ctx.state, &ctx.root)?;
        crate::snapshot::prepared::require_idle(ctx)?;
        ports::reassign(&ctx.state, &ctx.root, &services)?
    };
    let mut report = up_within(ctx, lease, &opts)?;
    report.reassigned_ports = moved.into_iter().map(|(service, old, new)| ReassignedPort { service, old, new }).collect();
    Ok(report)
}

/// The step an `up` failure's progress record names as failed.
fn failed_step(error: &StackError) -> Option<&str> {
    error
        .details
        .iter()
        .rev()
        .find_map(|d| d.get("steps"))
        .and_then(|steps| steps.as_array()?.last()?.get("step")?.as_str())
}

/// What `exec` and `run` do before planning the command.
#[derive(Debug, Clone, Copy, Default)]
pub struct Prepare {
    /// Forward the MCP checkout restriction when preparation needs startup.
    pub checkout_only: bool,
    /// Filter the caller environment during planning and execution.
    pub clean_env: bool,
    /// `--up`: start the stack first when there is no session, or it is stale, expired,
    /// incomplete, unhealthy or still needs initialization.
    pub up: bool,
    /// Pass `--prepared` to implicit startup.
    pub prepared: bool,
    /// Discard local rows only when covered init is stale and preparation was explicitly requested.
    pub replace_stale: bool,
    /// `--ttl` with `--up`: the lease of a session `up` records. Without it a session that has
    /// no lease gets `[session] default_ttl`, else 30 minutes.
    pub ttl_secs: Option<u64>,
    /// `--install`: install pinned tools that are missing instead of failing.
    pub install: bool,
}

/// These changes need an exclusive lock of their own. Drop the plan first,
/// then start over with the new session and store contents.
pub(super) enum Step {
    Up(String),
    Install(Vec<String>),
}

/// Checks are valid only for this environment and the releases it leases.
pub(super) struct Environment<'a> {
    pub env: IndexMap<String, String>,
    pub checks: Vec<Check>,
    pub releases: native::Releases<'a>,
    pub init_warnings: Vec<String>,
}

impl Prepare {
    pub fn exec(self, ctx: &Ctx, cmd: &[String], require: &Require, grant: &Grant) -> Result<ExecPlan> {
        self.plan(ctx, Target::Command { cmd, require, grant, register: true })
    }

    pub fn task(self, ctx: &Ctx, name: &str, args: &[String], captured: bool) -> Result<ExecPlan> {
        self.plan(ctx, Target::Task { name, args, captured, init_services: None })
    }

    pub(crate) fn init_task(self, ctx: &Ctx, name: &str, services: &[String]) -> Result<ExecPlan> {
        self.plan(ctx, Target::Task { name, args: &[], captured: true, init_services: Some(services) })
    }

    pub(super) fn plan(mut self, ctx: &Ctx, target: Target<'_>) -> Result<ExecPlan> {
        let mut prepared = Vec::new();
        let mut started = false;
        loop {
            match super::plan_locked(ctx, target, self)? {
                ControlFlow::Continue(mut plan) => {
                    plan.prepared = prepared;
                    return Ok(plan);
                }
                ControlFlow::Break(Step::Up(reason)) => {
                    if started {
                        return Err(StackError::new("service_unavailable", format!("stack is not ready after startup: {reason}"))
                            .hint("run `stack status` to check the session before retrying"));
                    }
                    prepared.push(start(ctx, self, &reason)?);
                    // An edit after the replacement must be reported, never retried.
                    self.replace_stale = false;
                    started = true;
                }
                ControlFlow::Break(Step::Install(missing)) => {
                    let installed = install_for(ctx, self.clean_env)?;
                    prepared.push(json!({ "step": "install", "missing": missing, "warnings": installed.warnings }));
                    self.install = false;
                }
            }
        }
    }

    /// A ready session needs one verification pass under the planning lock. If
    /// startup or installation changes the environment, check it again before use.
    pub(super) fn environment<'a>(
        self,
        ctx: &'a Ctx,
        report: &'a Report,
        session: Option<&Session>,
        target: Target<'_>,
        required: &[&String],
        timings: &mut Timings,
    ) -> Result<ControlFlow<Step, Environment<'a>>> {
        if self.prepared {
            crate::snapshot::prepared::check(report)?;
        }
        if self.up {
            if let Some(reason) = session_needs_up(session, report) {
                return Ok(ControlFlow::Break(Step::Up(reason)));
            }
        }
        let mut releases = native::Releases::lookup(ctx, report, native::Trust::Lookup)?;
        if self.install {
            let missing = releases.missing();
            if !missing.is_empty() {
                return Ok(ControlFlow::Break(Step::Install(missing)));
            }
        }
        let command = matches!(target, Target::Command { .. });
        // A plain exec needs every pin now. With --up a failed service check
        // can instead lead to startup, which installs missing pins first.
        if command && !self.up {
            releases.require_command_tools()?;
        }
        loop {
            let (env, checks) = releases.check(session, timings)?;
            // Init itself plans commands. Don't check or warn about the very
            // markers those tasks are updating.
            let internal = matches!(target, Target::Task { init_services: Some(_), .. });
            let needed = checks.iter().filter(|c| !internal && (self.up || required.contains(&&c.service)));
            let mut init_warnings = Vec::new();
            for (service, state) in super::init_states(ctx, report, needed)? {
                match state {
                    InitState::Stale if self.prepared && self.replace_stale => {
                        return Ok(ControlFlow::Break(Step::Up(format!("initialization is stale for {service}"))));
                    }
                    InitState::Stale if self.prepared => return Err(init_tasks::stale_error(&service)),
                    InitState::Stale if required.contains(&&service) => init_warnings.push(init_tasks::stale_warning(&service)),
                    InitState::Pending | InitState::Failed if self.up => {
                        return Ok(ControlFlow::Break(Step::Up(format!("initialization is {state} for {service}"))));
                    }
                    _ => {}
                }
            }
            if self.up {
                if let Some(c) = checks.iter().find(|c| !c.ready) {
                    let why = c.reason.as_deref().unwrap_or("unknown");
                    return Ok(ControlFlow::Break(Step::Up(format!("{} is not verified: {why}", c.service))));
                }
                if command {
                    releases.require_command_tools()?;
                }
            }
            if let Some(e) = super::unavailable_error(&checks, required) {
                return Err(e);
            }
            // A task with unavailable requirements installs nothing. Under its
            // exclusive lock the first install fills every remaining row.
            if command || releases.install_missing(native::Trust::Lookup)?.is_empty() {
                return Ok(ControlFlow::Continue(Environment { env, checks, releases, init_warnings }));
            }
            timings.mark("install");
        }
    }
}

fn session_needs_up(session: Option<&Session>, report: &Report) -> Option<String> {
    let Some(session) = session else { return Some("no session for this checkout".into()) };
    if session.launching {
        return Some("the last start did not finish verifying".into());
    }
    if !super::same_config(session, report) {
        return Some("the configuration changed since the services started".into());
    }
    session.lease.as_ref()?.expired(super::now())
}

/// The lease `--up` asks `up` for: `ttl_secs` when given, else preserve the session's current
/// lease read under the startup lock (a TTL, or an owner still alive). A session that has
/// neither gets the project's `[session] default_ttl`, else [`DEFAULT_PREPARED_TTL`], never a
/// lease that lives until `stack down`.
fn prepared_lease(ttl_secs: Option<u64>) -> LeaseOptions {
    match ttl_secs {
        Some(ttl) => LeaseOptions { ttl_secs: Some(ttl), owner_pid: None, fallback_ttl_secs: None, keep_existing_lease: false },
        None => LeaseOptions {
            ttl_secs: None,
            owner_pid: None,
            fallback_ttl_secs: Some(DEFAULT_PREPARED_TTL),
            keep_existing_lease: true,
        },
    }
}

/// Startup uses the time left on the command's deadline, at most the default.
fn start(ctx: &Ctx, prepare: Prepare, reason: &str) -> Result<Value> {
    let lease = prepared_lease(prepare.ttl_secs);
    let timeout = crate::process::remaining().map_or(DEFAULT_STARTUP_TIMEOUT, |r| r.min(DEFAULT_STARTUP_TIMEOUT));
    if timeout.is_zero() {
        return Err(StackError::new("timed_out", "no time is left to start the stack"));
    }
    let started = up_with(ctx, lease, timeout, UpOptions {
        checkout_only: prepare.checkout_only, clean_env: prepare.clean_env, prepared: prepare.prepared,
        replace_stale: prepare.replace_stale, ..UpOptions::default()
    })?;
    let mut detail = json!({
        "step": "up",
        "reason": reason,
        "session": started.session.id,
        "lease": crate::lease::LeaseSummary::of(started.session.lease.as_ref()),
        "warnings": started.warnings,
    });
    if let Some(prepared) = started.prepared() {
        detail["prepared"] = prepared.clone();
    }
    Ok(detail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn implicit_up_keeps_the_commands_absolute_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let ctx = Ctx { root: root.join("app"), state: root.join("state"), cache: root.join("cache"), data: root.join("data") };
        std::fs::create_dir(&ctx.root).unwrap();
        std::fs::write(ctx.root.join("stack.toml"), "").unwrap();
        ctx.compile(crate::source::Mode::UseLock, false).unwrap();
        let at = std::time::Instant::now() + Duration::from_secs(30);
        let _deadline = crate::process::deadline_scope(Some(at));
        let (tx, rx) = std::sync::mpsc::channel();
        let _observer = crate::progress::scope(Some(std::sync::Arc::new(move |step, phase| {
            if (step, phase) == ("compile", "started") {
                tx.send(crate::process::deadline()).unwrap();
            }
        })));
        start(&ctx, Prepare { up: true, checkout_only: true, ..Prepare::default() }, "no session").unwrap();
        assert_eq!(rx.try_recv().unwrap(), Some(at));
        assert_eq!(crate::process::deadline(), Some(at));
    }

    #[test]
    fn exec_up_keeps_a_sessions_lease_and_gives_one_without_a_default_ttl() {
        let lease = |ttl_secs, owner_pid| Lease { ttl_secs, owner_pid, owner: None, renewed_at: 0 };
        let resolved = |ttl: Option<u64>, previous: Option<&Lease>, project: Option<u64>| {
            prepared_lease(ttl).resolve_with_previous(project, previous, |pid| pid == 7)
        };
        // No session, or one without a lease: the project's default, else 30 minutes, never a
        // session that outlives the call forever.
        assert_eq!(resolved(None, None, None), (Some(DEFAULT_PREPARED_TTL), None));
        assert_eq!(DEFAULT_PREPARED_TTL, 1800);
        assert_eq!(resolved(None, None, Some(600)), (Some(600), None));
        // An owner that exited leaves no lease to keep.
        assert_eq!(resolved(None, Some(&lease(None, Some(8))), None), (Some(1800), None));
        // A session's lease is kept, over the project's default.
        assert_eq!(resolved(None, Some(&lease(Some(300), None)), Some(600)), (Some(300), None));
        assert_eq!(resolved(None, Some(&lease(None, Some(7))), Some(600)), (None, Some(7)));
        assert_eq!(resolved(None, Some(&lease(Some(300), Some(7))), None), (Some(300), Some(7)));
        // --ttl replaces whatever the session had.
        assert_eq!(resolved(Some(90), Some(&lease(Some(300), Some(7))), Some(600)), (Some(90), None));
        assert_eq!(resolved(Some(90), None, None), (Some(90), None));
    }
}
