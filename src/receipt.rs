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
use crate::{init_tasks, process, procinfo};
use indexmap::IndexMap;
use serde_json::{json, Value};
use std::sync::mpsc::channel;
use std::time::{Duration, Instant, SystemTime};

pub(crate) use code::Code;

/// Longest wait for Git, and for the checks after the command.
const PATIENCE: Duration = Duration::from_secs(5);

/// What a planned task runs with, kept until its receipt is written.
pub struct Receipt {
    task: String,
    args: Vec<String>,
    /// The checkout as it was compiled for the command.
    report: Report,
    data: Option<String>,
    /// The services verified for the command.
    services: IndexMap<String, Option<Serving>>,
    pub(crate) code: Option<Code>,
}

impl Receipt {
    /// Describe `task`, planned from `report` with the services in `checks`.
    pub(crate) fn of(ctx: &Ctx, report: Report, checks: &[Check], task: &str, args: &[String]) -> Self {
        let state = supervisor::state_lossy(&supervisor::dir(&ctx.state, &ctx.root));
        let ready = || checks.iter().filter(|c| c.ready);
        let services = ready()
            .map(|c| (c.service.clone(), Serving::of(&state, &c.service).filter(|s| Some(s.process.pid) == c.pid)))
            .collect();
        let data_dirs = ready().map(|c| (&c.service, state.services.get(&c.service).and_then(|i| i.data_dir.as_deref())));
        let built = init_tasks::built_with(&ctx.state, &ctx.root, &report.stack, data_dirs);
        let data = built.map(|digests| prepared::key(&report, &digests));
        Self { task: task.into(), args: args.to_vec(), report, data, services, code: None }
    }

    /// Wait until the code is stamped, right before the command starts, but leave the command most
    /// of the time it has.
    pub(crate) fn begin(self) -> Started {
        let wait = process::remaining().map_or(PATIENCE, |left| PATIENCE.min(left / 4));
        let files = self.code.as_ref().and_then(|code| code.files.recv_timeout(wait).ok().flatten());
        Started { receipt: self, files }
    }
}

/// A receipt whose command may be running.
pub(crate) struct Started {
    receipt: Receipt,
    files: Option<Vec<code::Files>>,
}

impl Started {
    /// The receipt of a command that ended with `result`. Call before other commands may restart
    /// the services.
    pub(crate) fn finish(self, ctx: &Ctx, redactor: &process::Redactor, result: &Value) -> Value {
        let _grace = process::grace_scope(PATIENCE);
        let Self { receipt: Receipt { task, args, report, data, services, code: watched }, files } = self;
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
        let (services, code) = std::thread::scope(|scope| {
            let code = scope.spawn(|| files.and_then(code::changes));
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
        let configuration = now.recv_timeout(PATIENCE).ok().flatten().as_ref() != Some(&before);
        let edited = code.as_ref().is_some_and(|c| !c.is_empty());
        let outcome = if configuration || !services.is_empty() {
            Some("environment_changed")
        } else if edited {
            Some("code_changed")
        } else if watched.is_some() && code.is_none() {
            None
        } else if result["exit_code"] == 0 && result["timed_out"] != true {
            Some("passed")
        } else {
            Some("failed")
        };
        let code: Option<Vec<String>> = code.map(|names| names.iter().map(|name| redactor.redact(name)).collect());
        let tree = watched.filter(|_| code.is_some() && !edited).and_then(|code| code.tree.recv_timeout(PATIENCE).ok().flatten());
        json!({
            "outcome": outcome,
            "changed": { "services": services, "configuration": configuration, "code": code },
            "task": task,
            "run": redactor.redact(&report.stack.tasks[&task].value.run),
            "args": args.iter().map(|a| redactor.redact(a)).collect::<Vec<_>>(),
            "tree": tree,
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
