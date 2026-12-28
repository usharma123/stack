//! Run receipts: what produced the result of `stack run --json` or `stack_run`, and whether it
//! stayed the same while the command ran. A record of what Stack saw, not proof: whoever can run
//! the command can also imitate one.
//!
//! [`code`] says what counts as code and how a change of it is seen.

mod code;

use crate::project::{Ctx, Report};
use crate::session::{self, Check};
use crate::snapshot::prepared;
use crate::supervisor::{self, Proc};
use crate::{process, procinfo};
use indexmap::IndexMap;
use serde_json::{json, Value};
use std::sync::{mpsc::channel, Arc};
use std::time::{Duration, Instant, SystemTime};

pub(crate) use code::Code;

/// Longest wait for Git, and for the checks after the command.
const PATIENCE: Duration = Duration::from_secs(5);

/// What a planned task runs with, kept until its receipt is written.
pub struct Receipt {
    task: String,
    args: Vec<String>,
    /// The checkout as it was compiled for the command.
    report: Arc<Report>,
    /// The key of a prepared build, and the services whose data came from it.
    data: Option<Value>,
    /// The services verified for the command.
    services: IndexMap<String, Option<Serving>>,
    /// `None` outside Git.
    code: Option<Code>,
}

impl Receipt {
    /// Describe `task`, planned from `report` with the services in `checks`. Call before the
    /// command is recorded: a signal while this reads leaves nothing behind.
    pub(crate) fn of(ctx: &Ctx, report: Arc<Report>, checks: &[Check], task: &str, args: &[String], code: Option<Code>) -> Self {
        let state = supervisor::state_lossy(&supervisor::dir(&ctx.state, &ctx.root));
        let ready = || checks.iter().filter(|c| c.ready);
        let services = ready()
            .map(|c| (c.service.clone(), Serving::of(&state, &c.service).filter(|s| Some(s.process.pid) == c.pid)))
            .collect();
        let data_dirs = ready().filter_map(|c| Some((&c.service, state.services.get(&c.service)?.data_dir.as_deref()?)));
        let data = prepared::filled(ctx, &report, data_dirs).map(|(key, services)| json!({ "key": key, "services": services }));
        Self { task: task.into(), args: args.to_vec(), report, data, services, code }
    }

    /// The receipt of a command that ended with `result`. Call before other commands may restart
    /// the services.
    pub(crate) fn finish(self, ctx: &Ctx, redactor: &process::Redactor, result: &Value) -> Value {
        let _grace = process::deadline_scope(process::deadline().map(|at| at.max(Instant::now() + PATIENCE)));
        let Self { task, args, report, data, services, code } = self;
        let (watched, bound) = (code.is_some(), process::inherit());
        let before = inputs(&report, &task);
        let (sender, now) = channel();
        std::thread::spawn({
            let (ctx, task, clean_env) = (ctx.clone(), task.clone(), report.clean_env);
            move || {
                let _bound = process::deadline_scope(Some(Instant::now() + PATIENCE));
                let _ = sender.send(ctx.compile_locked(false).ok().map(|mut now| {
                    now.clean_env |= clean_env;
                    inputs(&now, &task)
                }));
            }
        });
        let (services, ended) = std::thread::scope(|scope| {
            let code = scope.spawn(move || {
                let _bound = bound.enter();
                code.and_then(Code::ended)
            });
            let checks = {
                let _whole = process::deadline_scope(None);
                session::checks_now(ctx, &report).unwrap_or_default()
            };
            let state = supervisor::state_lossy(&supervisor::dir(&ctx.state, &ctx.root));
            let verified = |name: &str| checks.iter().any(|c| c.service == name && c.ready);
            let changed = |(name, before): &(&String, &Option<Serving>)| before.is_none() || **before != Serving::of(&state, name) || !verified(name);
            let services: Vec<&String> = services.iter().filter(changed).map(|(name, _)| name).collect();
            (services, code.join().unwrap_or_default())
        });
        let (tree, code) = ended.unzip();
        let configuration = now.recv_timeout(PATIENCE).ok().flatten().as_ref() != Some(&before);
        let edited = code.as_ref().is_some_and(|c| !c.is_empty());
        let outcome = if configuration || !services.is_empty() {
            Some("environment_changed")
        } else if edited {
            Some("code_changed")
        } else if watched && code.is_none() {
            None
        } else if result["exit_code"] == 0 && result["timed_out"] != true {
            Some("passed")
        } else {
            Some("failed")
        };
        let code: Option<Vec<String>> = code.map(|names| names.iter().map(|name| redactor.redact(name)).collect());
        json!({
            "outcome": outcome,
            "changed": { "services": services, "configuration": configuration, "code": code },
            "task": task,
            "run": redactor.redact(&report.stack.tasks[&task].value.run),
            "args": args.iter().map(|a| redactor.redact(a)).collect::<Vec<_>>(),
            "tree": tree.flatten(),
            "environment": before.0,
            "data": data,
        })
    }
}

/// The environment key, and the declaration of `task`.
fn inputs(report: &Report, task: &str) -> (String, Value) {
    (prepared::key(report, &Default::default()), json!(report.stack.tasks.get(task)))
}

/// One run of a service: its process, and when a Postgres server last came up, which it writes to
/// `postmaster.pid` again after recovering from a crash without changing its process.
#[derive(PartialEq)]
struct Serving {
    process: Proc,
    up_since: Option<SystemTime>,
}

impl Serving {
    /// `None` unless the service runs.
    fn of(state: &supervisor::State, service: &str) -> Option<Self> {
        let instance = state.services.get(service).filter(|i| i.status == "running")?;
        let process = instance.live().filter(|p| procinfo::liveness(p.pid) == procinfo::Liveness::Running)?;
        let up_since = instance.data_dir.as_ref().and_then(|dir| std::fs::metadata(dir.join("postmaster.pid")).ok()?.modified().ok());
        Some(Self { process, up_since })
    }
}
