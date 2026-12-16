//! MCP server over stdio. Tools return the same `{ok, data | error}` envelope as `--json`.

use crate::discover::Discovery;
use crate::duration::parse_duration;
use crate::error::{with_usage_hint, Result, StackError};
use crate::run::{run_and_finish, timed_out};
use crate::project::Ctx;
use crate::secrets::Grant;
use crate::session::{self, LeaseOptions, Require};
use crate::source::Mode;
use serde::Serialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

mod schema;
mod scope;
mod server;

#[cfg(all(test, unix))]
pub(crate) use server::serve as serve_for_test;

use schema::{definition, tools_for, validate};

/// Newest first; the first is offered when the client asks for one not listed.
const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const DEFAULT_EXEC_TIMEOUT: u64 = 600;

/// What the server tells a client about using its tools, once, at initialization. The
/// envelope's meaning lives here and in `stack://guide`, not in every tool's `outputSchema`.
const INSTRUCTIONS: &str = "Pass the absolute checkout path as `dir`. Omit it only for a single client root or a machine-wide call. \
    Stack searches upward for stack.toml up to the Git worktree root. Check `project` in the result. \
    Use stack_up for services, stack_run for tasks, stack_exec for other commands, stack_status to diagnose and stack_down to finish. \
    Unverified service endpoints are withheld. A `watch` list only makes stack_status, stack_exec and stack_run report changed files. \
    Nothing reloads automatically. Use stack_restart with `changed: true` to restart affected services. \
    Use `project: true` or `labels` on stack_status, stack_logs and stack_down to select multiple checkouts. \
    Results match --json. Check `ok` for tool success and `passed` for command exit or service health. \
    Errors include `code`, `message`, `hint`, `retryable` (can retry unchanged), `next` (fixes) and `details`. See stack://guide.";

/// Which tools a server offers: `full` (every tool, the default) or `core`, the daily loop
/// only, for clients that pay for every tool definition in their context.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Profile {
    #[default]
    Full,
    Core,
}

/// The tools `--profile core` offers.
const CORE: &[&str] = &["stack_up", "stack_status", "stack_run", "stack_exec", "stack_restart", "stack_logs", "stack_down", "stack_ps"];

impl Profile {
    fn offers(self, tool: &str) -> bool {
        self == Profile::Full || CORE.contains(&tool)
    }

    fn instructions(self, policy: &Policy) -> String {
        let extra = match self {
            Profile::Full => "stack_init writes stack.toml in exactly `dir`. Tools can ship agent skills. Find them under `skills` in `stack_inspect` and read one with `stack_skill`.",
            Profile::Core => "This server uses `--profile core`. Use `stack mcp --profile full` for setup and maintenance tools.",
        };
        if let Some(scope) = &policy.scope {
            return format!("This server limits checkout selection to --scope {}. Pass an absolute `dir` inside it. \
                With no `dir`, use the single client root or, without roots, the scope directory. \
                Discovery stops at the Git or scope boundary. Fleet and shared snapshot operations are disabled. \
                Commands retain the user's OS privileges. Use stack_up for services, stack_run for tasks, \
                stack_exec for other commands and stack_down to finish. Check `ok` and `passed`. See stack://guide. {extra}", scope.root.display());
        }
        format!("{INSTRUCTIONS} {extra}")
    }
}

/// What a server lets its client do beyond its tools' own checks.
#[derive(Clone, Debug, Default)]
pub struct Policy {
    /// `stack_down` may purge checkouts selected machine-wide (by `labels`, without `project`):
    /// `stack mcp --allow-host-purge`. Off by default in every profile.
    pub host_purge: bool,
    scope: Option<std::sync::Arc<scope::Scope>>,
}

/// Serve the tools of `profile` over stdio until the client closes stdin. Requests run
/// concurrently (see [`server`]); every response and notification is written as one line.
pub fn serve(profile: Profile, policy: Policy) -> std::io::Result<()> {
    crate::commands::serving_mcp();
    server::serve(std::io::BufReader::new(std::io::stdin()), std::io::stdout(), profile, policy)
}

/// Refuse a call `policy` does not allow, before anything runs: a purge of checkouts selected
/// machine-wide. A client's roots are where it works, not a sandbox, so a selection by labels
/// reaches every checkout on the machine; deleting their data takes the server's consent.
/// Purging one checkout, or `dir`'s project (`project: true`), is not affected.
fn permitted(policy: &Policy, name: &str, args: &Value) -> Result<()> {
    if name == "stack_down" && args["purge"] == true && machine_wide(name, args) && !policy.host_purge {
        return Err(StackError::new(
            "host_purge_disabled",
            "stack_down: purge with a `labels` selection would delete the service data of matching checkouts anywhere on this machine",
        ));
    }
    Ok(())
}

fn negotiate(requested: Option<&str>) -> &'static str {
    PROTOCOL_VERSIONS
        .iter()
        .find(|v| Some(**v) == requested)
        .copied()
        .unwrap_or(PROTOCOL_VERSIONS[0])
}

/// Tools that act machine-wide: they need no checkout.
const MACHINE_WIDE: &[&str] = &["stack_gc", "stack_ps", "stack_mv", "stack_errors"];

/// Tools that act on one checkout, or on several given `project`, `all` or `labels`.
const FLEET: &[&str] = &["stack_status", "stack_logs", "stack_down"];

/// Whether a call needs no checkout: a machine-wide tool (except `stack_ps` when scoped to a
/// project or repository's worktrees), or a fleet call that selects checkouts by `all` or
/// `labels` without `project` (which is `dir`'s project).
fn machine_wide(name: &str, args: &Value) -> bool {
    if name == "stack_ps" {
        return args["project"] != true && args["worktrees"] != true;
    }
    MACHINE_WIDE.contains(&name)
        || (FLEET.contains(&name)
            && args["project"] != true
            && (args["all"] == true || args["labels"].as_object().is_some_and(|m| !m.is_empty())))
}

type Target = Result<Option<Discovery>>;

/// Resolve once, before the call joins its checkout's queue. A bad call keeps
/// its error and can be answered without waiting for a checkout.
fn resolve_call(profile: Profile, policy: &Policy, params: &Value, roots: Option<&[PathBuf]>) -> Target {
    let name = params["name"].as_str().unwrap_or_default();
    let args = &params["arguments"];
    policy.check_call(name, args)?;
    offered(profile, name)?;
    validate(name, args)?;
    permitted(policy, name, args)?;
    let target = locate(name, args, roots, policy.scope.as_deref())?;
    if let (Some(scope), Some(found)) = (&policy.scope, &target) {
        scope.check(found)?;
    }
    Ok(target)
}

fn call_at(profile: Profile, policy: &Policy, params: &Value, target: Target) -> Value {
    let name = params["name"].as_str().unwrap_or_default();
    let mut call = crate::contract::Call::new(name.strip_prefix("stack_").unwrap_or(name));
    let mut resolved = None;
    let outcome = target
        .and_then(|found| {
            if let (Some(scope), Some(d)) = (&policy.scope, &found) {
                scope.check(d)?;
            }
            resolved = found.as_ref().map(|d| d.root.clone());
            let here = found.as_ref().filter(|d| d.from != d.root).map(|d| d.from.clone());
            dispatch(name, &params["arguments"], &ctx(resolved.as_deref()), here, policy.scope.is_some()).map_err(|e| match &found {
                Some(d) => explain(profile, d, e),
                None => e,
            })
        })
        .map_err(|e| with_usage_hint(e, "see this tool's inputSchema in tools/list"));
    call.dir = resolved;
    let mut envelope = call.outcome(outcome);
    if profile == Profile::Core || policy.scope.is_some() {
        if let Some(steps) = envelope.get_mut("error").and_then(|e| e.get_mut("next")).and_then(Value::as_array_mut) {
            for step in steps {
                if step.get("tool").and_then(Value::as_str).is_some_and(|t| !profile.offers(t) || !policy.allows(t)) {
                    step["tool"] = Value::Null;
                }
            }
        }
    }
    // Both representations are part of the MCP contract. Move large results
    // directly into the reply instead of serializing them through json! again.
    let mut reply = json!({
        "content": [{ "type": "text" }],
        "structuredContent": null,
        "isError": envelope["ok"] == false,
    });
    reply["content"][0]["text"] = Value::String(envelope.to_string());
    reply["structuredContent"] = envelope;
    reply
}

/// A tool `profile` leaves out is unknown to this server, with a hint saying where it is.
fn offered(profile: Profile, name: &str) -> Result<()> {
    // A name no profile has is left to `validate`, which names it unknown as a full server does.
    if profile.offers(name) || definition(name).is_none() {
        return Ok(());
    }
    Err(StackError::new("unknown_tool", format!("no tool named '{name}' in this server's --profile core"))
        .hint(format!("{name} is available under the default `--profile full`: register the server as `stack mcp` without `--profile core`")))
}

/// Say where an upward search for `stack.toml` looked, on a `manifest_missing` error.
fn explain(profile: Profile, found: &Discovery, mut e: StackError) -> StackError {
    if found.found || e.code != "manifest_missing" || found.from == found.stop {
        return e;
    }
    e.message = format!("no stack.toml in {} or any directory above it up to {}", found.from.display(), found.stop.display());
    e.hint = Some(if profile.offers("stack_init") {
        "call stack_init with this `dir` to create one, or pass the `dir` of the checkout that holds stack.toml".into()
    } else {
        "run `stack init` in this directory to create one, or pass the `dir` of the checkout that holds stack.toml".into()
    });
    e
}

/// The checkout a call acts on: its `dir`, which must be absolute, else the client's only root,
/// then the nearest `stack.toml` at or above it up to the Git worktree root, as the CLI finds
/// one from its working directory. Never the server's working directory: one server is shared
/// by agents in many checkouts, so that directory says nothing about which one a call means.
/// `stack_init` (which writes `stack.toml` in exactly `dir`) and machine-wide tools search
/// nothing. `root` is the directory itself when no `stack.toml` was found, so the tool reports
/// `manifest_missing` as usual. `None` for a machine-wide tool given neither.
fn locate(name: &str, args: &Value, roots: Option<&[PathBuf]>, scope: Option<&scope::Scope>) -> Result<Option<Discovery>> {
    let dir = match args["dir"].as_str() {
        Some(dir) => {
            let dir = Path::new(dir);
            if !dir.is_absolute() {
                return Err(StackError::new("usage", format!("{name}: `dir` must be an absolute path, not {:?}", dir.display().to_string()))
                    .hint("pass `dir` as the absolute path of your checkout, e.g. the output of `pwd` there"));
            }
            dir.to_path_buf()
        }
        None => match roots {
            Some([only]) => only.clone(),
            _ if machine_wide(name, args) => return Ok(None),
            Some(several) if several.len() > 1 => {
                if let Some(scope) = scope {
                    for root in several {
                        scope.resolve(root)?;
                    }
                }
                let shown: Vec<String> = several.iter().map(|r| r.display().to_string()).collect();
                return Err(StackError::new("usage", format!("{name}: `dir` is required: the client exposes {} roots, so none can be chosen", several.len()))
                    .hint("pass `dir` as the absolute path of the checkout to act on")
                    .with_detail(json!({ "roots": shown })));
            }
            _ => scope.map(|s| s.root.clone()).ok_or_else(|| {
                StackError::new("usage", format!("{name}: `dir` is required"))
                    .hint("pass `dir` as the absolute path of your checkout; this server is shared and never acts on its own working directory")
            })?,
        },
    };
    let start = match scope {
        Some(scope) => scope.resolve(&dir)?,
        None => dir.canonicalize()
            .map_err(|e| StackError::new("dir_not_found", format!("{}: {e}", dir.display())).hint("pass `dir` as the absolute path of an existing checkout"))?,
    };
    if !start.is_dir() {
        return Err(StackError::new("usage", format!("{name}: `dir` must be a directory, not {}", dir.display()))
            .hint("pass `dir` as the absolute path of a checkout directory"));
    }
    if name == "stack_init" || (MACHINE_WIDE.contains(&name) && machine_wide(name, args)) {
        let found = start.join(crate::manifest::PROJECT_FILE).is_file();
        return Ok(Some(Discovery { root: start.clone(), found, from: start.clone(), stop: start }));
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).and_then(|h| h.canonicalize().ok());
    let boundary = match scope {
        Some(scope) => Some(scope.root.as_path()),
        None => home.as_deref(),
    };
    Ok(Some(crate::discover::find(&start, boundary)))
}

/// Whether a call needs the client's roots to find its checkout: it is offered by `profile`,
/// names no `dir`, and acts on one checkout (or a project-scoped fleet/ps call). Unoffered
/// tools or arguments that fail validation need nothing; the call reports them immediately.
fn needs_roots(profile: Profile, policy: &Policy, params: &Value) -> bool {
    let name = params["name"].as_str().unwrap_or_default();
    let args = &params["arguments"];
    profile.offers(name) && args["dir"].is_null() && !machine_wide(name, args)
        && policy.check_call(name, args).is_ok() && validate(name, args).is_ok()
}

fn ctx(project: Option<&Path>) -> Ctx {
    // A machine-wide tool given no checkout reads only the state directory.
    Ctx::new(project.map(Path::to_path_buf).unwrap_or_default())
}

fn to_value<T: Serialize>(v: T) -> Value {
    serde_json::to_value(v).expect("report serializes")
}

/// `here` is the directory a call named below its checkout's root, where `stack_exec` runs its
/// command, as the CLI's `exec` runs where it was called from.
fn dispatch(name: &str, args: &Value, ctx: &Ctx, here: Option<PathBuf>, checkout_only: bool) -> Result<Value> {
    match name {
        "stack_inspect" => ctx.inspect(args["all_skills"] == true).map(to_value),
        "stack_skill" => skill(args, ctx).map(to_value),
        "stack_init" => {
            let strings = |key: &str| -> Vec<String> { args[key].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)).collect() };
            crate::init::init(&ctx.root, &strings("tools"), &strings("services"), args["detect"] == true).map(to_value)
        }
        "stack_compile" => ctx
            .compile(Mode::for_compile(args["update"] == true, args["locked"] == true), args["reassign_ports"] == true)
            .map(to_value),
        "stack_up" => {
            let ttl_secs = args["ttl"].as_str().map(parse_duration).transpose()?;
            // Validated before any lifecycle work; null means omitted.
            let owner_pid = match &args["owner_pid"] {
                Value::Null => None,
                v => Some(
                    v.as_u64()
                        .ok_or_else(|| {
                            StackError::new("usage", format!("owner_pid {v} is not a process ID"))
                        })
                        .and_then(session::owner_pid)?,
                ),
            };
            let owner_pid = match args["owner_ancestor"].as_str() {
                Some(name) => Some(crate::lease::Owner::ancestor(name)?.resolve()?),
                None => owner_pid,
            };
            let timeout = startup_timeout(args)?;
            session::up_with(
                ctx,
                LeaseOptions {
                    ttl_secs,
                    owner_pid,
                    ..LeaseOptions::default()
                },
                timeout,
                session::UpOptions {
                    checkout_only,
                    clean_env: false,
                    reassign_ports: args["reassign_ports"] == true,
                    no_init: args["no_init"] == true,
                    reinit: strings(args, "reinit")?,
                    from_snapshot: args["from_snapshot"].as_str().map(String::from),
                    prepared: args["prepared"] == true,
                    replace_stale: args["replace_stale"] == true,
                    labels: crate::labels::from_json(&args["labels"])?,
                },
            )
            .map(to_value)
        }
        "stack_install" => session::install(ctx).map(to_value),
        "stack_snapshot_save" => {
            let name = args["name"].as_str().unwrap_or_default();
            let save = if args["packed"] == true { crate::snapshot::save_packed } else { crate::snapshot::save };
            save(ctx, name, &strings(args, "services")?, args["force"] == true).map(to_value)
        }
        "stack_snapshot_restore" => crate::snapshot::restore(ctx, args["name"].as_str().unwrap_or_default()).map(to_value),
        "stack_snapshot_list" => crate::snapshot::list(ctx).map(to_value),
        "stack_snapshot_rm" => crate::snapshot::rm(ctx, args["name"].as_str().unwrap_or_default()),
        "stack_logs" => {
            let tail = match &args["tail"] {
                Value::Null => 100,
                v => v.as_u64().filter(|n| (1..=10_000).contains(n)).ok_or_else(|| StackError::new("usage", format!("tail {v} must be 1 to 10000")))? as usize,
            };
            let q = crate::logs::Query {
                services: args["service"].as_str().map(String::from).into_iter().collect(),
                tail,
                since_start: args["since_start"] == true,
                since_secs: args["since"].as_str().map(parse_duration).transpose()?,
                grep: args["grep"].as_str().map(String::from),
                ignore_case: args["ignore_case"] == true,
                cursor: match &args["cursor"] {
                    Value::Null => None,
                    Value::String(c) => Some(crate::logs::Cursor::parse(c)?),
                    v => return Err(StackError::new("usage", format!("cursor {v} must be a string a previous stack_logs result gave"))),
                },
            };
            let fleet = fleet_filter(args, ctx)?;
            if fleet.active() && q.cursor.is_some() {
                return Err(StackError::new("usage", "cursor reads one checkout's logs").hint("drop `cursor`, or drop project/labels/all"));
            }
            if fleet.active() {
                return crate::fleet::logs(ctx, &fleet, &q).map(to_value);
            }
            crate::logs::fetch(ctx, &q).map(to_value)
        }
        "stack_restart" => {
            // Omitted or empty means every service; anything malformed must not widen to that.
            let services: Vec<String> = match &args["services"] {
                Value::Null => Vec::new(),
                Value::Array(items) => items
                    .iter()
                    .map(|v| v.as_str().map(String::from).ok_or_else(|| StackError::new("usage", format!("service name {v} is not a string"))))
                    .collect::<Result<_>>()?,
                v => return Err(StackError::new("usage", format!("services must be an array of service names, not {v}"))),
            };
            let timeout = startup_timeout(args)?;
            if args["changed"] == true {
                session::restart_changed(ctx, timeout).map(to_value)
            } else {
                session::restart(ctx, &services, timeout).map(to_value)
            }
        }
        "stack_status" => match fleet_filter(args, ctx)? {
            fleet if fleet.active() => crate::fleet::status(ctx, &fleet).map(to_value),
            _ => session::status(ctx).map(to_value),
        },
        "stack_env" => crate::shell::plan(ctx).map(to_value),
        "stack_renew" => {
            let ttl_secs = args["ttl"].as_str().map(parse_duration).transpose()?;
            session::renew_with(ctx, ttl_secs).map(to_value)
        }
        "stack_down" => match fleet_filter(args, ctx)? {
            fleet if fleet.active() => crate::fleet::down(ctx, &fleet, args["stop_supervisor"] != false, args["purge"] == true).map(to_value),
            _ => session::down_forgetting(ctx, args["stop_supervisor"] != false, args["purge"] == true, args["forget_unrecorded"] == true).map(to_value),
        },
        "stack_gc" if args["dry_run"] == true => session::gc_plan_in(&ctx.state, &ctx.data, args["reclaim_data"] == true).map(to_value),
        "stack_gc" => session::gc_checked_in(&ctx.state, &ctx.data, args["reclaim_data"] == true, args["stop_orphans"] == true).map(to_value),
        "stack_ps" => {
            let given = (!ctx.root.as_os_str().is_empty()).then(|| ctx.root.clone());
            let project = match (args["project"] == true, &given) {
                (false, _) => None,
                (true, Some(root)) => Some(root.clone()),
                (true, None) => return Err(StackError::new("usage", "stack_ps: `project` needs `dir`").hint("pass `dir` as the absolute path of a checkout of the project")),
            };
            let opts = crate::fleet::PsOptions {
                project,
                state: args["state"].as_str().map(String::from),
                labels: crate::labels::from_json(&args["labels"])?,
                worktrees: args["worktrees"] == true,
                cwd: given,
            };
            crate::fleet::ps_with(&ctx.state, args["no_size"] != true, &opts).map(to_value)
        }
        "stack_mv" => {
            // Never resolved against the server's working directory, like `dir`.
            let path = |key: &str| {
                args[key]
                    .as_str()
                    .map(Path::new)
                    .filter(|p| p.is_absolute() || !ctx.root.as_os_str().is_empty())
                    .ok_or_else(|| StackError::new("usage", format!("stack_mv: `{key}` must be an absolute path unless `dir` is given")))
            };
            crate::fleet::mv(&ctx.state, &ctx.root, path("from")?, path("to")?).map(to_value)
        }
        "stack_doctor" => crate::doctor::run(ctx).map(to_value),
        "stack_errors" => Ok(crate::error::registry_json()),
        "stack_exec" => exec(args, ctx, here, checkout_only),
        "stack_run" => run(args, ctx, checkout_only),
        _ => Err(StackError::new(
            "unknown_tool",
            format!("no tool named '{name}'"),
        )),
    }
}

/// The fleet selection a `stack_status`, `stack_logs` or `stack_down` call makes: none (one
/// checkout, as before) unless it gives `project`, `all` or `labels`.
fn fleet_filter(args: &Value, ctx: &Ctx) -> Result<crate::fleet::FleetFilter> {
    let project = match args["project"] == true {
        false => None,
        true if ctx.root.as_os_str().is_empty() => {
            return Err(StackError::new("usage", "`project` needs `dir`").hint("pass `dir` as the absolute path of a checkout of the project"))
        }
        true => Some(ctx.root.clone()),
    };
    Ok(crate::fleet::FleetFilter { project, labels: crate::labels::from_json(&args["labels"])?, all: args["all"] == true })
}

/// One skill's text, from the same discovery `stack_inspect` runs, never a provider's.
fn skill(args: &Value, ctx: &Ctx) -> Result<crate::skills::SkillText> {
    let tool = args["tool"].as_str().filter(|s| !s.is_empty()).ok_or_else(|| StackError::new("usage", "tool is required"))?;
    let name = match &args["name"] {
        Value::Null => None,
        v => Some(v.as_str().filter(|s| !s.is_empty()).ok_or_else(|| StackError::new("usage", "name must not be empty"))?),
    };
    crate::skills::pinned(ctx, tool, name)
}

/// `timeout_secs` (whole seconds, at least 1) or `timeout` (a duration string, at least 1s) of
/// `stack_up` and `stack_restart`. Omitted (or null) means the default. Checked before any
/// lifecycle work.
fn startup_timeout(args: &Value) -> Result<Duration> {
    timeout_arg(args, session::DEFAULT_STARTUP_TIMEOUT)
}

/// The call's bound from `timeout_secs` or `timeout`, which [`validate`] refuses together;
/// `default` when neither is given.
fn timeout_arg(args: &Value, default: Duration) -> Result<Duration> {
    match (&args["timeout_secs"], &args["timeout"]) {
        (Value::Null, Value::Null) => Ok(default),
        (Value::Null, Value::String(text)) => match parse_duration(text)? {
            0 => Err(StackError::new("usage", format!("timeout {text:?} must be at least 1s"))),
            secs => Ok(Duration::from_secs(secs)),
        },
        (Value::Null, v) => Err(StackError::new("usage", format!("timeout {v} must be a duration string such as \"90s\" or \"5m\""))),
        (v, Value::Null) => v
            .as_u64()
            .filter(|secs| *secs >= 1)
            .map(Duration::from_secs)
            .ok_or_else(|| StackError::new("usage", format!("timeout_secs {v} must be a whole number of seconds, at least 1"))),
        _ => Err(StackError::new("usage", "`timeout` and `timeout_secs` cannot be given together")),
    }
}

fn exec(args: &Value, ctx: &Ctx, here: Option<PathBuf>, checkout_only: bool) -> Result<Value> {
    let command = strings(args, "command")?;
    let secrets = strings(args, "secrets")?;
    let require = if args["require_all"] == true { Require::All } else { Require::Only(strings(args, "require")?) };
    let prepare = prepare(args, args["install"] == true, checkout_only)?;
    captured(args, ctx, || {
        prepare.exec(ctx, &command, &require, &Grant { keys: secrets, captured: true, refuse_store: true }).map(|mut plan| {
            plan.dir = here;
            plan
        })
    })
}

/// `up`, `ttl` and (`stack_exec` only) `install`, checked before anything runs.
fn prepare(args: &Value, install: bool, checkout_only: bool) -> Result<session::Prepare> {
    let ttl_secs = args["ttl"].as_str().map(parse_duration).transpose()?;
    Ok(session::Prepare {
        up: args["up"] == true, prepared: args["prepared"] == true, replace_stale: args["replace_stale"] == true,
        ttl_secs, install, checkout_only, clean_env: args["clean_env"] == true,
    })
}

/// An array-of-strings argument: omitted (or `null`) is empty, and anything else is refused
/// rather than read as less than it says. [`validate`] has already checked it.
fn strings(args: &Value, key: &str) -> Result<Vec<String>> {
    match &args[key] {
        Value::Null => Ok(Vec::new()),
        Value::Array(items) => items
            .iter()
            .map(|v| v.as_str().map(String::from).ok_or_else(|| StackError::new("usage", format!("`{key}` item {v} is not a string"))))
            .collect(),
        v => Err(StackError::new("usage", format!("`{key}` must be an array of strings, not {v}"))),
    }
}

fn run(args: &Value, ctx: &Ctx, checkout_only: bool) -> Result<Value> {
    let task = args["task"].as_str().ok_or_else(|| StackError::new("usage", "task is required"))?;
    let extra = strings(args, "args")?;
    let prepare = prepare(args, false, checkout_only)?;
    captured(args, ctx, || prepare.task(ctx, task, &extra, true))
}

/// Planning (including a task's install of missing pins) and the command share `timeout_secs`
/// or `timeout`. Admission and checkout discovery have already finished.
fn captured(args: &Value, ctx: &Ctx, plan: impl FnOnce() -> Result<session::ExecPlan>) -> Result<Value> {
    let timeout = timeout_arg(args, Duration::from_secs(DEFAULT_EXEC_TIMEOUT))?;
    let (plan, _deadline) = session::plan_within(Some(timeout), "raise timeout_secs", plan)?;
    let mut plan = plan;
    let result = run_and_finish(ctx, &mut plan, timeout, "raise timeout_secs")?;
    if result["timed_out"] == true {
        return Err(timed_out(timeout, result, "raise timeout_secs"));
    }
    Ok(result)
}

fn is_unconfirmed_cleanup(container: &Value) -> bool {
    container
        .get("cleanup")
        .and_then(|c| c.get("status"))
        .and_then(Value::as_str)
        .is_some_and(|status| status != "confirmed")
}

/// Locate the detail object carrying an unconfirmed `cleanup` record inside an error envelope,
/// checking non-first details and nested `cause` / `start_error` / `restart_error` wrappers
/// (for example when `plan_within` or `startup_timed_out` wraps a cancelled service setup).
fn find_unconfirmed_cleanup(error: &Value, depth: usize) -> Option<&Value> {
    if depth == 0 {
        return None;
    }
    let details = error.get("details").and_then(Value::as_array)?;
    if let Some(found) = details.iter().find(|detail| is_unconfirmed_cleanup(detail)) {
        return Some(found);
    }
    for detail in details {
        for key in ["cause", "start_error", "restart_error"] {
            if let Some(nested) = detail.get(key) {
                if let Some(found) = find_unconfirmed_cleanup(nested, depth - 1) {
                    return Some(found);
                }
            }
        }
    }
    None
}

/// Extract a stderr warning from an MCP tool result whose session cleanup was not confirmed
/// (`unverifiable` or `still_running`), used before an explicit `notifications/cancelled`
/// discards the reply so the client/operator does not lose the only survivor notice.
pub(super) fn cancelled_unconfirmed_warning(tool: &str, result: &Value) -> Option<String> {
    let envelope = result.get("structuredContent").unwrap_or(result);
    let container = envelope
        .get("error")
        .and_then(|e| find_unconfirmed_cleanup(e, 8))
        .or_else(|| envelope.get("data").filter(|data| is_unconfirmed_cleanup(data)))?;
    let cleanup = container.get("cleanup")?;
    let status = cleanup.get("status").and_then(Value::as_str)?;
    if status == "confirmed" {
        return None;
    }
    let reason = cleanup.get("reason").and_then(Value::as_str).unwrap_or("cleanup could not be confirmed");
    let pids: Vec<u32> = cleanup
        .get("pids")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_u64().and_then(|n| u32::try_from(n).ok())).collect())
        .unwrap_or_default();
    let mut msg = match status {
        "still_running" => format!("cancelled {tool}: processes last observed running in its session: {pids:?} ({reason})"),
        _ => {
            if pids.is_empty() {
                format!("cancelled {tool}: cleanup could not be confirmed ({reason})")
            } else {
                format!("cancelled {tool}: cleanup could not be confirmed for pids {pids:?} ({reason})")
            }
        }
    };
    if let Some(reap_err) = container.get("reap_error").and_then(Value::as_str) {
        if !msg.contains(reap_err) {
            msg.push_str(&format!("; child reap failed ({reap_err})"));
        }
    }
    Some(msg)
}

#[cfg(test)]
mod tests;
