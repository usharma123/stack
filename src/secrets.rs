//! Per-service, task and command grants. The private store answers first. Only missing
//! keys go to the pinned fnox, via a bounded, non-interactive description and value query.
//! No provider output or parser diagnostic is forwarded. The whole grant is checked
//! against the planned environment before injection. A single redactor covers both
//! sources in captured command output and service logs.

pub mod dotenv;
mod placement;
pub mod store;

use crate::compose::Composed;
use crate::error::{Result, StackError};
use crate::manifest::Security;
use crate::process::{self, Captured, Redactor};
use crate::runtime::preset::{Preset, Secondary};
use crate::tool::ToolSpec;
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Optional fallback for keys the built-in store does not hold.
pub const FNOX: &str = "fnox";

/// Shortest value stack accepts when output is captured. Replacing every occurrence of a
/// shorter string would mangle output; leaving it would leak it. A usability threshold, not a
/// confidentiality property: a longer value is not safer, only legible to replace.
pub const MIN_CAPTURED_LEN: usize = 8;

/// Why a value whose replacement could spell it (or another value) out is refused.
const CONFLICT: &str = "text stack inserts into captured output (a redaction marker, the truncation notice or U+FFFD) could reproduce the value";

/// Each fnox call must answer within this or the caller's earlier deadline.
pub const RESOLVE_TIMEOUT: Duration = Duration::from_secs(30);

/// Most bytes of fnox's stdout stack reads; a larger answer is refused, not truncated.
pub const RESOLVE_OUTPUT_LIMIT: usize = 64 * 1024;

/// `[A-Z_][A-Z0-9_]*`.
pub fn valid_name(key: &str) -> bool {
    let mut chars = key.chars();
    chars.next().is_some_and(|c| c.is_ascii_uppercase() || c == '_')
        && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// Why a grant may not name `key`, given the composed stack. Every service counts, even if
/// the task does not require it. Planning also protects the command's actual environment.
pub fn protected(key: &str, stack: &Composed) -> Option<String> {
    if key == "PATH" {
        return Some("PATH is set by the stack".into());
    }
    for (prefix, owner) in [("STACK_", "stack"), ("PG", "libpq (service endpoints)")] {
        if key.starts_with(prefix) {
            return Some(format!("{prefix}* is reserved for {owner}"));
        }
    }
    if let Some(e) = stack.env.get(key) {
        return Some(format!("defined in [env] ({})", e.origin));
    }
    if stack.tools.contains_key("python") && ["UV_PYTHON", "UV_PYTHON_PREFERENCE"].contains(&key) {
        return Some("set by stack for the locked Python".into());
    }
    for (name, e) in &stack.services {
        if is_service_var(key, name, e.value.preset.as_deref()) {
            return Some(format!("an endpoint variable of service '{name}'"));
        }
    }
    None
}

fn is_service_var(key: &str, name: &str, preset: Option<&str>) -> bool {
    // Keep the service's own aliases reserved even when its preset exports different names.
    let folded = name.to_uppercase().replace('-', "_");
    if matches!(key.strip_prefix(&folded), Some("_HOST" | "_PORT" | "_URL")) {
        return true;
    }
    // Compile runs before port assignment. Only the values depend on the ports.
    preset.and_then(Preset::find).is_some_and(|p| {
        p.exports(0, &Secondary::new()).into_iter().any(|(var, _)| var == key)
    })
}

/// How a grant was given, for error details.
#[derive(Clone, Copy)]
pub enum Origin<'a> {
    Task(&'a str),
    Service(&'a str),
    Command,
}

/// Preserve useful name typos, but never repeat a pasted assignment, terminal
/// escape or unbounded argument in a grant diagnostic.
fn shown_typo(key: &str) -> &str {
    if key.len() <= 128 && key.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')) {
        key
    } else {
        "<not a variable name>"
    }
}

/// `invalid_secret` for names that are not environment variable names, before anything about
/// the stack is known, as [`validate`] reports them: what MCP checks against a tool's schema
/// before any planning gives the same error as `--secret` on the CLI.
pub fn malformed(keys: &[String]) -> Result<()> {
    let bad: Vec<&str> = keys.iter().filter(|k| !valid_name(k)).map(|k| shown_typo(k)).collect();
    let Some(first) = bad.first() else { return Ok(()) };
    Err(StackError::new("invalid_secret", format!("{} secret name(s) of this command cannot be granted; first: {first}", bad.len()))
        .hint("secret names are upper-case variable names that no service, [env] entry or Stack variable uses")
        .details(bad.iter().map(|k| json!({ "key": k, "operation": "declare", "reason": "not an environment variable name ([A-Z_][A-Z0-9_]*)" })).collect()))
}

/// Check one grant's names against the stack: format, duplicates, protected variables, and
/// an exact release if fnox is among the tools. `invalid_secret` lists every problem.
pub fn validate(keys: &[String], stack: &Composed, origin: Origin<'_>) -> Result<()> {
    validate_for(keys, stack, origin, Security::default())
}

/// Reject reserved endpoint names before consulting fnox, whether the
/// service is running, stopped or has never been started.
pub(crate) fn validate_for(keys: &[String], stack: &Composed, origin: Origin<'_>, security: Security) -> Result<()> {
    if keys.is_empty() {
        return Ok(());
    }
    let mut problems: Vec<Value> = Vec::new();
    let mut detail = |key: &str, reason: String| {
        let mut d = json!({ "key": key, "operation": "declare", "reason": reason });
        match origin {
            Origin::Task(task) => d["task"] = task.into(),
            Origin::Service(service) => d["service"] = service.into(),
            Origin::Command => {}
        }
        problems.push(d);
    };
    let mut seen = std::collections::BTreeSet::new();
    for key in keys {
        if !valid_name(key) {
            detail(shown_typo(key), "not an environment variable name ([A-Z_][A-Z0-9_]*)".into());
        } else if !seen.insert(key) {
            detail(key, "listed twice".into());
        } else if key == "PORT" && matches!(origin, Origin::Service(_)) {
            detail(key, "protected: the service's assigned port".into());
        } else if let Some(why) = protected(key, stack) {
            detail(key, format!("protected: {why}"));
        } else if security.owns(stack, key) {
            detail(key, "protected: managed endpoint variable".into());
        }
    }
    let fnox = stack.tools.get(FNOX);
    let where_ = match origin {
        Origin::Task(task) => format!("task '{task}'"),
        Origin::Service(service) => format!("service '{service}'"),
        Origin::Command => "this command".into(),
    };
    if !problems.is_empty() {
        let first = problems[0]["key"].as_str().unwrap_or_default().to_string();
        return Err(StackError::new(
            "invalid_secret",
            format!("{} secret name(s) of {where_} cannot be granted; first: {first}", problems.len()),
        )
        .hint("secret names are upper-case variable names that no service, [env] entry or Stack variable uses")
        .details(problems));
    }
    match fnox {
        None => Ok(()),
        Some(e) if crate::tool::unversioned(&e.value.version) => Err(StackError::new(
            "invalid_secret",
            format!("tools.fnox = \"{}\" ({}) names no release, so stack cannot bind secrets to a pinned fnox", e.value.version, e.origin),
        )
        .hint("pin fnox to a version, e.g. fnox = \"1.39.0\"")
        .details(keys.iter().map(|k| json!({ "key": k, "operation": "declare", "reason": "fnox is not pinned" })).collect())),
        Some(_) => Ok(()),
    }
}

/// Reject unsafe names in fetched bundles before expansion, display or publication, even
/// for definitions that a project might later override. Never repeat an untrusted token
/// (it might contain terminal escapes or a pasted assignment). Environment-dependent
/// restrictions, including other services' preset exports, are checked after composition.
pub(crate) fn validate_bundle_names(bundle: &crate::manifest::BundleManifest) -> Result<()> {
    let services = bundle.services.iter().map(|(name, service)| ("service", name, &service.secrets));
    let tasks = bundle.tasks.iter().map(|(name, task)| ("task", name, &task.secrets));
    for (kind, name, keys) in services.chain(tasks) {
        for (i, key) in keys.iter().enumerate() {
            let problem = if kind == "service" && key == "PORT" {
                Some("reserved for the service's assigned port")
            } else {
                dotenv::name_problem(key)
            };
            if let Some(why) = problem {
                let name = crate::error::shown_archive_text(name);
                let origin = crate::error::shown_archive_text(&bundle.bundle.name);
                return Err(StackError::new("invalid_secret", format!(
                    "bundle:{origin} {kind} '{name}' cannot grant secret #{}: {why}", i + 1,
                )).with_detail(json!({ (kind): name, "operation": "declare", "reason": why, "index": i })));
            }
        }
    }
    Ok(())
}

/// Check the final composed grants, including bundle definitions and project overrides.
pub fn validate_declarations(stack: &Composed, security: Security) -> Result<()> {
    for (name, e) in &stack.services {
        validate_for(&e.value.secrets, stack, Origin::Service(name), security)
            .map_err(|err| StackError { message: format!("{} ({})", err.message, e.origin), ..err })?;
    }
    for (name, e) in &stack.tasks {
        validate_for(&e.value.secrets, stack, Origin::Task(name), security)
            .map_err(|err| StackError { message: format!("{} ({})", err.message, e.origin), ..err })?;
    }
    Ok(())
}

/// What a command is granted, and whether its output is captured (which refuses short values).
#[derive(Debug, Clone, Default)]
pub struct Grant {
    pub keys: Vec<String>,
    pub captured: bool,
    /// Ad-hoc MCP execution may request fnox keys only.
    pub refuse_store: bool,
}

/// Resolved values for one command. Never serialized or printed as a whole.
pub struct Resolved {
    /// Granted names, in the order requested.
    pub keys: Vec<String>,
    /// Values to set, in the order requested.
    pub set: Vec<(String, String)>,
    /// Variables fnox asked to remove that stack may remove.
    pub remove: Vec<String>,
    /// Requests stack declined (protected variables fnox asked to remove).
    pub warnings: Vec<String>,
    pub redactor: Redactor,
}

/// Names only: values never reach a debug rendering.
impl std::fmt::Debug for Resolved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Resolved").field("keys", &self.keys).field("remove", &self.remove).field("warnings", &self.warnings).finish_non_exhaustive()
    }
}

/// Where and how fnox runs: the project, the cache for the provider query, the pinned release,
/// and the environment the command itself will get.
pub struct Request<'a> {
    pub root: &'a Path,
    pub cache: &'a Path,
    /// fnox at the exact release stack.lock pins, with its options.
    pub pin: ToolSpec,
    pub env: &'a IndexMap<String, String>,
    pub removed: &'a [String],
    pub clean_env: bool,
    /// The pinned fnox executable: the file in its verified store entry, run by that path.
    pub exe: PathBuf,
}

fn unavailable(message: impl Into<String>, detail: Value) -> StackError {
    StackError::new("secret_unavailable", message).with_detail(detail)
}

/// Resolve `grant`: each key from the built-in store when it holds it, the rest from the pinned
/// fnox (`fnox` gives its request, or `None` when the stack does not list fnox; it is not called
/// when the store holds every key). `protected` says whether stack controls a variable in this
/// command's environment (a superset of the compile-time check: everything the planned
/// environment sets or withholds). Values from both sources pass the same checks and one
/// redactor.
pub fn resolve<'a>(
    stored: Option<&store::Secrets>,
    grant: &Grant,
    fnox: impl FnOnce() -> Result<Option<Request<'a>>>,
    protected: impl Fn(&str) -> bool,
) -> Result<Resolved> {
    let held: Vec<&String> = grant.keys.iter().filter(|k| stored.is_some_and(|s| s.contains(k))).collect();
    if grant.refuse_store && !held.is_empty() {
        let names = held.iter().map(|k| k.as_str()).collect::<Vec<_>>().join(", ");
        return Err(StackError::new("secret_unsupported", format!("{names} would come from the built-in secret store, which an ad-hoc stack_exec cannot use"))
            .hint("declare a task with `secrets = [...]` under [tasks.<name>] in stack.toml and call stack_run")
            .details(held.iter().map(|k| json!({ "key": k, "reason": "held by the built-in secret store; use a declared task with stack_run" })).collect()));
    }
    let touched: Vec<Value> = held
        .iter()
        .filter(|k| protected(k))
        .map(|k| json!({ "key": k, "operation": "set", "reason": "protected: stack controls this variable" }))
        .collect();
    if !touched.is_empty() {
        return Err(StackError::new("invalid_secret", format!("the secret store supplies {}, which stack controls in this command; nothing was applied", key_list(&touched)))
            .hint("rename the secret so it does not shadow a service endpoint or stack variable")
            .details(touched));
    }
    let rest: Vec<String> = grant.keys.iter().filter(|k| !stored.is_some_and(|s| s.contains(k))).cloned().collect();
    let answer = if rest.is_empty() {
        FnoxAnswer::default()
    } else {
        match fnox()? {
            None => {
                return Err(StackError::new("secret_missing", format!("the secret store does not hold {}", rest.join(", ")))
                    .hint("store it with `stack secrets set <KEY>` (value on stdin) or `stack secrets import <file>`, or pin fnox in [tools] to resolve it there")
                    .details(rest.iter().map(|k| json!({ "key": k, "reason": "not in the secret store, and the stack lists no fnox" })).collect()));
            }
            Some(request) => {
                let exe = &request.exe;
                let described = run(&request, exe, &["env", "--json", "--describe"], "describe", &rest)?;
                check_described(&described, &rest)?;
                let joined = rest.join(",");
                let object = run(&request, exe, &["env", "--json", "--keys", &joined], "keys", &rest)?;
                interpret_fnox(object, &rest, &grant.keys, &protected)?
            }
        }
    };
    let values = grant
        .keys
        .iter()
        .map(|k| {
            let value = match stored.and_then(|s| s.get(k)) {
                Some(v) => v.to_string(),
                None => answer.set[k].clone(),
            };
            (k.clone(), value)
        })
        .collect();
    finish(grant, values, answer)
}

fn exit_text(code: Option<i32>) -> String {
    code.map_or("by signal".into(), |c| c.to_string())
}

/// Run fnox in the command's environment less managed credentials. Every
/// failure is reported without anything fnox printed.
fn run(request: &Request<'_>, exe: &Path, args: &[&str], step: &str, requested: &[String]) -> Result<serde_json::Map<String, Value>> {
    run_within(request, exe, args, step, requested, RESOLVE_TIMEOUT)
}

fn run_within(request: &Request<'_>, exe: &Path, args: &[&str], step: &str, requested: &[String], timeout: Duration) -> Result<serde_json::Map<String, Value>> {
    let mut command = Command::new(exe);
    crate::security::base(&mut command, request.clean_env);
    for var in request.removed {
        command.env_remove(var);
    }
    // The provider resolves a grant for the command. It does not need
    // the command's database credentials (including copies inside URLs).
    for (key, value) in request.env {
        if crate::security::auth::contains_password(value) {
            command.env_remove(key);
        } else {
            command.env(key, value);
        }
    }
    command
        .env("FNOX_NON_INTERACTIVE", "1")
        .env("NO_COLOR", "1")
        // fnox's resolution daemon detaches into a session of its own, so the process-group
        // kill at the deadline would not reach it, and it keeps resolved values cached in
        // memory for hours. Stack resolves in the foreground only.
        .args(["--non-interactive", "--no-daemon"])
        .args(args)
        .current_dir(request.root);
    let out = process::capture(&mut command, timeout, RESOLVE_OUTPUT_LIMIT).map_err(|e| {
        unavailable(format!("cannot run fnox: {}", e.kind()), json!({ "step": step, "kind": "spawn", "timed_out": false }))
    })?;
    protocol(out, step, requested, timeout)
}

/// fnox's answer as a protocol object, or the error it maps to.
fn protocol(out: Captured, step: &str, requested: &[String], timeout: Duration) -> Result<serde_json::Map<String, Value>> {
    let detail = |kind: &str| json!({ "step": step, "kind": kind, "exit_code": out.exit_code, "timed_out": out.timed_out });
    if out.timed_out {
        // The call's remaining budget after capture says nothing about how long fnox had.
        let limit = if process::expired() { "before the deadline".into() } else { format!("within {}s", timeout.as_secs_f64()) };
        let outcome = match out.cleanup {
            process::Cleanup::Confirmed => "was killed",
            process::Cleanup::StillRunning { .. } => "was still running when Stack last checked",
            process::Cleanup::Unverifiable { .. } => "Stack could not confirm that fnox stopped",
        };
        return Err(unavailable(format!("fnox env ({step}) did not answer {limit} and {outcome}"), detail("timed_out"))
            .hint("fnox must resolve without prompting; check its provider can answer non-interactively"));
    }
    if out.stdout_truncated {
        return Err(unavailable(format!("fnox env ({step}) printed more than {RESOLVE_OUTPUT_LIMIT} bytes"), detail("oversized")));
    }
    let violation = || {
        unavailable(format!("fnox env ({step}) did not answer with its JSON protocol (exit {})", exit_text(out.exit_code)), detail("protocol"))
            .hint("run `fnox env --json --describe` in the project yourself to see fnox's own message")
    };
    // serde's messages can quote the input, so none is kept.
    let Ok(Value::Object(object)) = serde_json::from_str::<Value>(out.stdout.trim()) else {
        return Err(violation());
    };
    if object.get("schema") != Some(&json!(1)) {
        return Err(violation());
    }
    if let Some(error) = object.get("error") {
        let kind = error["kind"].as_str().and_then(known_kind).unwrap_or("unknown");
        if kind == "invalid_keys" {
            let unknown: Vec<&String> = requested
                .iter()
                .filter(|k| error["unknown"].as_array().is_some_and(|u| u.iter().any(|v| v.as_str() == Some(k.as_str()))))
                .collect();
            let listed: Vec<&String> = if unknown.is_empty() { requested.iter().collect() } else { unknown };
            return Err(StackError::new(
                "secret_missing",
                format!("fnox does not know {}", listed.iter().map(|k| k.as_str()).collect::<Vec<_>>().join(", ")),
            )
            .hint("define the key in fnox.toml for the active profile (FNOX_PROFILE), or remove the grant")
            .details(listed.iter().map(|k| json!({ "key": k, "reason": "unknown" })).collect()));
        }
        let what = if kind == "unknown" { "an error stack does not recognise".to_string() } else { format!("a {kind} error") };
        return Err(unavailable(format!("fnox env ({step}) failed with {what} (exit {})", exit_text(out.exit_code)), detail(kind))
            .hint("run `fnox env --json --describe` in the project yourself to see fnox's own message; stack never shows it because it may quote secret values"));
    }
    if out.exit_code != Some(0) {
        return Err(violation());
    }
    Ok(object)
}

/// The fnox error kinds stack recognises: `invalid_keys` (unknown keys, `secret_missing`) and
/// `config` (a configuration error). Only these are echoed; any other value is reported as
/// `unknown`, since a kind is fnox's text and may carry a configured value.
const KNOWN_KINDS: &[&str] = &["config", "invalid_keys"];

fn known_kind(kind: &str) -> Option<&'static str> {
    KNOWN_KINDS.iter().find(|k| **k == kind).copied()
}

/// A value-free report for the secrets check in `stack doctor`.
pub struct DoctorReport {
    pub ok: bool,
    pub detail: String,
    /// What to do about a failure, when it is not fnox's own configuration.
    pub hint: Option<&'static str>,
}

/// All declarations, in order, without duplicates. Values never enter the manifest.
pub(crate) fn declared(stack: &Composed) -> indexmap::IndexSet<&str> {
    stack.tasks.values().flat_map(|e| &e.value.secrets)
        .chain(stack.services.values().flat_map(|e| &e.value.secrets))
        .map(String::as_str).collect()
}

/// Check the private store first. Never ask fnox for values, or even a description if the
/// store supplies every declaration. Preserve the fnox-only check when no keys are stored.
pub(crate) fn doctor(ctx: &crate::project::Ctx, r: &crate::project::Report, store: &crate::runtime::store::Store) -> Option<(&'static str, DoctorReport)> {
    let keys = declared(&r.stack);
    let mut missing = Vec::new();
    if !keys.is_empty() {
        let held = match store::list(&ctx.state, &ctx.root) {
            Ok(list) => list.keys,
            Err(err) => return Some(("secrets", DoctorReport {
                ok: false, detail: err.message,
                hint: Some("check the store permissions and location with `stack secrets list`"),
            })),
        };
        missing.extend(keys.iter().filter(|key| held.binary_search_by(|k| k.as_str().cmp(key)).is_err()).map(|k| k.to_string()));
        if missing.is_empty() || !r.stack.tools.contains_key(FNOX) {
            let mut detail = format!("{} of {} declared secret(s) in the built-in store", keys.len() - missing.len(), keys.len());
            if !missing.is_empty() {
                detail.push_str(&format!(", missing {}", missing.join(", ")));
            }
            return Some(("secrets", DoctorReport {
                ok: missing.is_empty(), detail,
                hint: (!missing.is_empty()).then_some("store each with `stack secrets set <KEY>` (value on stdin) or `stack secrets import <file>`"),
            }));
        }
    }
    let mut report = doctor_native(&ctx.root, &ctx.cache, &r.stack, r.native_lock.as_ref(), &r.host, store, &missing)?;
    if missing.len() < keys.len() {
        report.detail = format!("{} of {} declared secret(s) in the built-in store, {}", keys.len() - missing.len(), keys.len(), report.detail);
    }
    Some(("fnox", report))
}

/// The secrets check of `stack doctor`: the build stack.lock pins for this
/// machine is looked up in `store` and compared in full with its manifest (a changed file is a
/// failure, and nothing from the entry runs), its fnox found in its `bin` directories as a
/// command's secrets find it, and asked only for its value-free description. `lock` is the
/// version 4 lock the stack compiled against, `None` when there is none yet.
fn doctor_native(
    root: &Path,
    cache: &Path,
    stack: &Composed,
    lock: Option<&crate::runtime::lock::Lock>,
    host: &crate::runtime::platform::Host,
    store: &crate::runtime::store::Store,
    declared: &[String],
) -> Option<DoctorReport> {
    use crate::runtime::lock::Coverage;
    let entry = stack.tools.get(FNOX)?;
    let report = |ok: bool, detail: String, hint: Option<&'static str>| Some(DoctorReport { ok, detail, hint });
    let Some(pin) = lock.and_then(|l| l.tools.iter().find(|p| p.name == FNOX)) else {
        return report(true, format!("fnox {} ({}) is not locked yet; `stack compile` pins it", entry.value.version, entry.origin), None);
    };
    if pin.is_local() {
        return report(true, format!("fnox {} ({}) names no release Stack installs; nothing to check", entry.value.version, entry.origin), None);
    }
    let version = pin.resolved.as_str();
    if let Some(e) = crate::runtime::compile::undetermined_host(host, &[pin]) {
        return report(false, format!("fnox {version}: {}", e.message), None);
    }
    let key = crate::runtime::compile::host_key(pin, host);
    let target = match pin.coverage(&key) {
        Coverage::Locked(target) => target,
        Coverage::Missing => {
            return report(false, format!("fnox {version} (pinned by stack.lock) has no build for this machine ({key})"), Some("pin a fnox release that builds for this machine"));
        }
        Coverage::NotLocked => {
            return report(false, format!("stack.lock was not resolved for this machine ({key}), so it names no fnox {version} build here"), Some("run `stack compile` and commit stack.lock"));
        }
    };
    let installed = match store.verify(&crate::runtime::store::request_for(pin, target)) {
        Ok(Some(installed)) => installed,
        Ok(None) => return report(true, format!("fnox {version} is pinned but not installed; `stack install` installs it"), None),
        Err(e) => {
            return report(false, e.message, Some("remove the entry (it is read-only: make it writable first) and run `stack install`; if it changes again, find what writes to it"));
        }
    };
    let Some(found) = in_entry(&installed.bin) else {
        return report(false, format!("fnox {version} in Stack's store has no fnox executable in its bin directories"), Some("check the fnox pin's `bin` in stack.toml"));
    };
    // What runs is the verified file itself: an absolute path, inside the entry once links are
    // resolved, so neither the child's working directory nor a link can make it another.
    let Some(exe) = contained_exe(&installed.dir, &found) else {
        return report(false, format!("fnox {version}: {} is not a file inside its verified store entry {}; it was not run", found.display(), installed.dir.display()), Some("check the fnox pin's `bin` in stack.toml"));
    };
    let source = if stack.services.values().any(|s| !s.value.secrets.is_empty()) { "tasks or services" } else { "tasks" };
    Some(describe(root, cache, entry.value.at(version), &exe, declared, source))
}

/// The fnox executable in a store entry's `bin` directories (the first that has one), as a
/// command's secrets run it.
pub(crate) fn in_entry(bins: &[PathBuf]) -> Option<PathBuf> {
    bins.iter().map(|b| b.join(FNOX)).find(|p| p.is_file())
}

/// `exe` resolved, if it is an absolute path to a regular file that lies strictly inside the
/// entry at `dir` once links are resolved; `None` otherwise.
fn contained_exe(dir: &Path, exe: &Path) -> Option<PathBuf> {
    if !exe.is_absolute() || !dir.is_absolute() {
        return None;
    }
    let dir = dir.canonicalize().ok()?;
    let resolved = exe.canonicalize().ok()?;
    (resolved != dir && resolved.starts_with(&dir) && std::fs::metadata(&resolved).is_ok_and(|m| m.is_file())).then_some(resolved)
}

/// fnox at `exe` asked for its value-free description, checked against the declared keys.
fn describe(root: &Path, cache: &Path, pin: ToolSpec, exe: &Path, declared: &[String], source: &str) -> DoctorReport {
    let version = pin.version.clone();
    let env = IndexMap::new();
    let request = Request { root, cache, pin, env: &env, removed: &[], clean_env: false, exe: exe.to_path_buf() };
    let report = |ok: bool, detail: String| DoctorReport { ok, detail, hint: None };
    let described = match run(&request, exe, &["env", "--json", "--describe"], "describe", declared) {
        Ok(described) => described,
        Err(e) => return report(false, format!("fnox {version}: {}", e.message)),
    };
    let count = described.get("keys").and_then(Value::as_array).map_or(0, Vec::len);
    match check_described(&described, declared) {
        Ok(()) => report(true, format!("fnox {version} at {}; {count} key(s) described, {} declared by {source} and injectable", exe.display(), declared.len())),
        Err(e) => report(false, format!("fnox {version}: {}", e.message)),
    }
}

#[derive(Deserialize)]
struct Described {
    keys: Vec<DescribedKey>,
    #[serde(default)]
    dynamic_leases: Vec<Value>,
}

/// fnox 1.39.0 omits optional fields (`as_file`, `env`, `lease`) when they are not set.
#[derive(Deserialize)]
struct DescribedKey {
    key: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    lease: Option<Value>,
    #[serde(default)]
    as_file: bool,
    injectable: Injectable,
}

#[derive(Deserialize)]
struct Injectable {
    exec: bool,
}

/// Whether `value` names `key` anywhere (a lease is described by name, in some shape).
fn mentions(value: &Value, key: &str) -> bool {
    match value {
        Value::String(s) => s == key,
        Value::Array(items) => items.iter().any(|v| mentions(v, key)),
        Value::Object(map) => map.values().any(|v| mentions(v, key)),
        _ => false,
    }
}

/// Refuse, before any value is requested, keys fnox does not know or cannot inject into an
/// environment: file secrets, keys that are not exec-injectable, and leases.
fn check_described(object: &serde_json::Map<String, Value>, requested: &[String]) -> Result<()> {
    let described: Described = serde_json::from_value(Value::Object(object.clone())).map_err(|_| {
        unavailable("fnox env --describe did not answer with its JSON protocol", json!({ "step": "describe", "kind": "protocol", "timed_out": false }))
    })?;
    let mut missing = Vec::new();
    let mut unsupported = Vec::new();
    for key in requested {
        match described.keys.iter().find(|k| k.key == *key) {
            None => missing.push(json!({ "key": key, "reason": "unknown" })),
            Some(k) if k.kind.as_deref() == Some("lease") || k.lease.is_some() || described.dynamic_leases.iter().any(|l| mentions(l, key)) => {
                unsupported.push(json!({ "key": key, "reason": "supplied by a lease; use `stack exec -- fnox exec -- ...`" }));
            }
            Some(k) if k.as_file => unsupported.push(json!({ "key": key, "reason": "a file secret (as_file); use `stack exec -- fnox exec -- ...`" })),
            Some(k) if !k.injectable.exec => unsupported.push(json!({ "key": key, "reason": "not injectable into a command's environment (env = false or exec injection disabled)" })),
            Some(_) => {}
        }
    }
    if !missing.is_empty() {
        let names = key_list(&missing);
        return Err(StackError::new("secret_missing", format!("fnox does not know {names}"))
            .hint("define the key in fnox.toml for the active profile (FNOX_PROFILE), or remove the grant")
            .details(missing));
    }
    if !unsupported.is_empty() {
        let names = key_list(&unsupported);
        return Err(StackError::new("secret_unsupported", format!("stack cannot inject {names} into a command's environment"))
            .hint("`stack exec -- fnox exec -- <command>` supports file secrets and leases")
            .details(unsupported));
    }
    Ok(())
}

fn key_list(details: &[Value]) -> String {
    details.iter().filter_map(|d| d["key"].as_str()).collect::<Vec<_>>().join(", ")
}

#[derive(Deserialize)]
struct Answer {
    set: IndexMap<String, String>,
    #[serde(default)]
    files: serde_json::Map<String, Value>,
    #[serde(default)]
    remove: Vec<String>,
    #[serde(default)]
    missing: Vec<Value>,
    #[serde(default)]
    leases: Vec<Value>,
}

/// fnox's validated answer: everything it set (requested keys and dependencies), what stack may
/// remove, and what it declined to.
#[derive(Default)]
struct FnoxAnswer {
    set: IndexMap<String, String>,
    remove: Vec<String>,
    warnings: Vec<String>,
}

/// Validate fnox's whole answer for `requested`, then decide what to remove. `granted` is the
/// whole grant: fnox never removes a granted key, whichever source supplies it.
fn interpret_fnox(object: serde_json::Map<String, Value>, requested: &[String], granted: &[String], protected: &impl Fn(&str) -> bool) -> Result<FnoxAnswer> {
    let answer: Answer = serde_json::from_value(Value::Object(object)).map_err(|_| {
        unavailable("fnox env --keys did not answer with its JSON protocol", json!({ "step": "keys", "kind": "protocol", "timed_out": false }))
    })?;
    let named = |values: &[Value]| -> Vec<String> { requested.iter().filter(|k| values.iter().any(|v| mentions(v, k))).cloned().collect() };

    if !answer.leases.is_empty() || !answer.files.is_empty() {
        let mut keys = named(&answer.leases);
        let files: Vec<String> = requested.iter().filter(|k| answer.files.contains_key(k.as_str()) && !keys.contains(k)).cloned().collect();
        keys.extend(files);
        let details = if keys.is_empty() {
            vec![json!({ "key": null, "reason": "fnox returned files or leases stack cannot inject" })]
        } else {
            keys.iter().map(|k| json!({ "key": k, "reason": "returned as a file or lease" })).collect()
        };
        return Err(StackError::new("secret_unsupported", "fnox answered with files or leases, which stack cannot inject")
            .hint("`stack exec -- fnox exec -- <command>` supports file secrets and leases")
            .details(details));
    }
    let mut unresolved = named(&answer.missing);
    if !answer.missing.is_empty() && unresolved.is_empty() {
        unresolved = requested.to_vec();
    }
    for key in requested {
        if !answer.set.contains_key(key) && !unresolved.contains(key) {
            unresolved.push(key.clone());
        }
    }
    if !unresolved.is_empty() {
        return Err(StackError::new("secret_missing", format!("fnox could not resolve {}", unresolved.join(", ")))
            .hint("check the key's provider can answer non-interactively (`fnox get <KEY>` in the project)")
            .details(unresolved.iter().map(|k| json!({ "key": k, "reason": "unresolved" })).collect()));
    }
    let touched: Vec<Value> = answer
        .set
        .keys()
        .filter(|k| protected(k))
        .map(|k| json!({ "key": if valid_name(k) { k.as_str() } else { "<not a variable name>" }, "operation": "set", "reason": "protected: stack controls this variable" }))
        .collect();
    if !touched.is_empty() {
        return Err(StackError::new("invalid_secret", format!("fnox tried to set {}, which stack controls; nothing was applied", key_list(&touched)))
            .hint("rename the secret in fnox.toml so it does not shadow a service endpoint or stack variable")
            .details(touched));
    }
    let mut warnings = Vec::new();
    let mut remove = Vec::new();
    for name in &answer.remove {
        if name.is_empty() || name.contains(['=', '\0']) || granted.contains(name) {
            continue;
        }
        if protected(name) {
            if valid_name(name) {
                warnings.push(format!("fnox asked to remove {name}; kept"));
            }
        } else if !remove.contains(name) {
            remove.push(name.clone());
        }
    }
    Ok(FnoxAnswer { set: answer.set, remove, warnings })
}

/// The checks every granted value passes, whichever source gave it, and the one redactor for
/// all of them. `values` are the grant's keys in order; fnox's other answers are dependencies,
/// redacted where that is safe and never given to the command.
fn finish(grant: &Grant, values: Vec<(String, String)>, fnox: FnoxAnswer) -> Result<Resolved> {
    let mut refused = Vec::new();
    for (key, value) in &values {
        if value.contains('\0') {
            refused.push(json!({ "key": key, "reason": "the value contains a NUL byte" }));
        } else if grant.captured && value.len() < MIN_CAPTURED_LEN {
            refused.push(json!({ "key": key, "reason": format!("the value is shorter than {MIN_CAPTURED_LEN} bytes, too short to redact from captured output") }));
        }
    }
    if !refused.is_empty() {
        return Err(StackError::new("secret_unsupported", format!("stack cannot grant {} here", key_list(&refused)))
            .hint("use a longer value. For CLI tasks and commands only, running without --json leaves output uncaptured")
            .details(refused));
    }
    let mut redactor = Redactor::granted(&values);
    // A value that a marker (with its key or without), the truncation notice or lossy decoding
    // could spell out cannot be kept out of captured output, so it is not granted there.
    let conflicts = redactor.conflicts();
    if grant.captured && !conflicts.is_empty() {
        let refused: Vec<Value> = conflicts.iter().map(|k| json!({ "key": k, "reason": CONFLICT })).collect();
        return Err(StackError::new("secret_unsupported", format!("stack cannot grant {} here", key_list(&refused)))
            .hint("change the value. For CLI tasks and commands only, running without --json leaves output uncaptured")
            .details(refused));
    }
    // Dependencies fnox resolved along the way are never given to the command; they are
    // replaced too where that is safe (one that conflicts is left out, like a short one).
    for (key, value) in fnox.set.iter().filter(|(k, v)| !grant.keys.contains(k) && v.len() >= MIN_CAPTURED_LEN) {
        let mut with = redactor.clone();
        with.add(key, value.as_bytes());
        if with.conflicts().is_empty() {
            redactor = with;
        }
    }
    Ok(Resolved { keys: grant.keys.clone(), set: values, remove: fnox.remove, warnings: fnox.warnings, redactor })
}

/// Validate fnox's whole answer for the whole grant, then decide what to set and remove.
#[cfg(test)]
fn interpret(object: serde_json::Map<String, Value>, grant: &Grant, protected: &impl Fn(&str) -> bool) -> Result<Resolved> {
    let answer = interpret_fnox(object, &grant.keys, &grant.keys, protected)?;
    let values = grant.keys.iter().map(|k| (k.clone(), answer.set[k].clone())).collect();
    finish(grant, values, answer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compose::Entry;
    use crate::manifest::{Service, Task};

    fn stack() -> Composed {
        let mut stack = Composed::default();
        stack.tools.insert("fnox".into(), Entry { value: ToolSpec::new("1.39.0"), origin: "project".into() });
        stack.env.insert("APP_MODE".into(), Entry { value: "dev".into(), origin: "bundle:base".into() });
        let service = |preset: Option<&str>, run: Option<&str>| Service {
            preset: preset.map(Into::into),
            version: None,
            run: run.map(Into::into),
            ready_cmd: None,
            ready_port: None,
            port: None,
            identity: None,
            watch: vec![],
            depends_on: vec![],
            secrets: Vec::new(),
            setup: None,
            init: None,
        };
        stack.services.insert("db".into(), Entry { value: service(Some("postgres"), None), origin: "project".into() });
        stack.services.insert("cache".into(), Entry { value: service(Some("redis"), None), origin: "project".into() });
        stack.services.insert("search-api".into(), Entry { value: service(None, Some("x")), origin: "project".into() });
        stack
    }

    #[test]
    fn names_follow_the_variable_pattern() {
        for ok in ["A", "_X", "DEPLOY_KEY", "K2"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in ["", "lower", "2X", "A-B", "A B", "Ä", "A=B"] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn every_service_env_and_reserved_variable_is_protected() {
        let s = stack();
        for key in [
            "PATH", "STACK_SESSION", "STACK_IDENTITY_DB", "PGHOST", "PGPASSWORD", "DATABASE_URL",
            "REDIS_URL", "DB_URL", "DB_PORT", "CACHE_HOST", "SEARCH_API_HOST", "SEARCH_API_URL", "SEARCH_API_PORT", "APP_MODE",
        ] {
            assert!(protected(key, &s).is_some(), "{key}");
        }
        for key in ["DEPLOY_KEY", "SENTRY_DSN", "UV_PYTHON", "SEARCH_API_PORT_KEY", "NATS_URL", "CRDB_HTTP_PORT", "SPICEDB_PRESHARED_KEY"] {
            assert!(protected(key, &s).is_none(), "{key}");
        }
    }

    #[test]
    fn invalid_grants_fail_early_listing_every_problem() {
        let s = stack();
        let keys: Vec<String> = ["DEPLOY_KEY", "bad-name", "DATABASE_URL", "DEPLOY_KEY"].map(String::from).to_vec();
        let e = validate(&keys, &s, Origin::Task("deploy")).unwrap_err();
        assert_eq!(e.code, "invalid_secret");
        let reasons: Vec<(&str, &str)> = e.details.iter().map(|d| (d["key"].as_str().unwrap(), d["operation"].as_str().unwrap())).collect();
        assert_eq!(reasons, [("bad-name", "declare"), ("DATABASE_URL", "declare"), ("DEPLOY_KEY", "declare")]);
        assert_eq!(e.details[0]["task"], "deploy");
        validate(&["DEPLOY_KEY".into()], &s, Origin::Command).unwrap();
    }

    #[test]
    fn grants_allow_no_fnox_but_require_a_release_when_it_is_listed() {
        let mut s = stack();
        s.tools.shift_remove("fnox");
        validate(&["DEPLOY_KEY".into()], &s, Origin::Command).unwrap();
        s.tools.insert("fnox".into(), Entry { value: ToolSpec::new("system"), origin: "project".into() });
        assert_eq!(validate(&["DEPLOY_KEY".into()], &s, Origin::Command).unwrap_err().code, "invalid_secret");
        // No grant, no requirement.
        validate(&[], &s, Origin::Command).unwrap();
        s.tasks.insert("t".into(), Entry { value: Task { run: "x".into(), description: None, services: None, inputs: Vec::new(), secrets: vec!["K".into()] }, origin: "bundle:b".into() });
        let e = validate_declarations(&s, Security::default()).unwrap_err();
        assert!(e.message.ends_with("(bundle:b)"), "{}", e.message);
    }

    /// [`doctor_native`] for `stack()` against a lock holding `pin` (none: no lock), on `host`,
    /// with an empty store that must stay untouched.
    fn native_check(pin: Option<crate::runtime::lock::Pin>, host: &crate::runtime::platform::Host) -> DoctorReport {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::runtime::store::Store::open(dir.path().join("store"));
        let lock = pin.map(|p| crate::runtime::lock::Lock { tools: vec![p], ..Default::default() });
        let report = doctor_native(dir.path(), dir.path(), &stack(), lock.as_ref(), host, &store, &[]).expect("the stack lists fnox");
        assert!(!dir.path().join("store").exists(), "the store was touched");
        report
    }

    fn fnox_pin(platforms: &[&str]) -> crate::runtime::lock::Pin {
        crate::runtime::lock::Pin {
            name: FNOX.into(),
            kind: Some(crate::runtime::lock::Kind::Artifact),
            tool: None,
            spec: None,
            tag: None,
            path: None,
            requested: "1.39.0".into(),
            resolved: "1.39.0".into(),
            platforms: platforms.iter().map(|p| p.to_string()).collect(),
            targets: Vec::new(),
        }
    }

    #[test]
    fn the_native_fnox_check_names_each_reason_it_cannot_reach_the_store() {
        use crate::runtime::platform::{Host, Libc};
        let host = Host { os: "linux".into(), arch: "x64".into(), libc: Some(Libc::Gnu), avx2: true };

        let unlocked = native_check(None, &host);
        assert!(unlocked.ok && unlocked.detail.contains("is not locked yet"), "{}", unlocked.detail);

        let local = native_check(Some(crate::runtime::lock::Pin { kind: Some(crate::runtime::lock::Kind::System), requested: String::new(), resolved: String::new(), ..fnox_pin(&[]) }), &host);
        assert!(local.ok && local.detail.contains("names no release Stack installs"), "{}", local.detail);

        // The C library cannot be told, so no build can be named.
        let undetermined = Host { libc: Some(Libc::Undetected), ..host.clone() };
        let r = native_check(Some(fnox_pin(&["linux-x64"])), &undetermined);
        assert!(!r.ok && r.detail.starts_with("fnox 1.39.0: Stack cannot tell whether this linux-x64 machine uses glibc or musl"), "{}", r.detail);

        // Resolved for this machine, and the upstream has no build for it.
        let r = native_check(Some(fnox_pin(&["linux-x64"])), &host);
        assert!(!r.ok && r.detail == "fnox 1.39.0 (pinned by stack.lock) has no build for this machine (linux-x64)", "{}", r.detail);
        assert_eq!(r.hint, Some("pin a fnox release that builds for this machine"));

        // Not resolved for this machine at all: the lock is out of date for it.
        let r = native_check(Some(fnox_pin(&["macos-arm64"])), &host);
        assert!(!r.ok && r.detail == "stack.lock was not resolved for this machine (linux-x64), so it names no fnox 1.39.0 build here", "{}", r.detail);
        assert_eq!(r.hint, Some("run `stack compile` and commit stack.lock"));
    }

    fn captured(stdout: &str, exit_code: Option<i32>) -> Captured {
        Captured { exit_code, signal: None, timed_out: false, cleanup: crate::process::Cleanup::Confirmed, reap_error: None, stdout: stdout.into(), stderr: "SENTINEL-STDERR quoted line".into(), stdout_truncated: false, stderr_truncated: false, stdout_bytes: 0, stderr_bytes: 0 }
    }

    fn assert_clean(e: &StackError) {
        let text = serde_json::to_string(e).unwrap() + &e.to_string();
        for sentinel in ["SENTINEL", "quoted", "super-secret"] {
            assert!(!text.contains(sentinel), "{text}");
        }
    }

    #[test]
    fn protocol_errors_never_carry_what_fnox_printed() {
        let keys = vec!["DEPLOY_KEY".to_string()];
        let cases = [
            (r#"{"schema":1,"error":{"kind":"config","message":"SENTINEL super-secret = 1"}}"#, Some(1), "secret_unavailable"),
            (r#"{"schema":1,"error":{"kind":"SENTINEL Weird Kind","message":"x"}}"#, Some(1), "secret_unavailable"),
            (r#"{"schema":1,"error":{"kind":"invalid_keys","message":"SENTINEL","unknown":["DEPLOY_KEY","SENTINEL"]}}"#, Some(1), "secret_missing"),
            ("SENTINEL not json", Some(0), "secret_unavailable"),
            (r#"{"schema":2,"set":{}}"#, Some(0), "secret_unavailable"),
            (r#"{"schema":1,"set":{"DEPLOY_KEY":"super-secret-value"}}"#, Some(3), "secret_unavailable"),
            ("", None, "secret_unavailable"),
        ];
        for (stdout, code, expected) in cases {
            let e = protocol(captured(stdout, code), "keys", &keys, RESOLVE_TIMEOUT).unwrap_err();
            assert_eq!(e.code, expected, "{stdout}");
            assert_clean(&e);
        }
        let e = protocol(captured(r#"{"schema":1,"error":{"kind":"SENTINEL","message":"x"}}"#, Some(1)), "keys", &keys, RESOLVE_TIMEOUT).unwrap_err();
        assert_eq!(e.details[0]["kind"], "unknown");
        let e = protocol(captured(r#"{"schema":1,"error":{"kind":"invalid_keys","unknown":["DEPLOY_KEY"]}}"#, Some(1)), "keys", &keys, RESOLVE_TIMEOUT).unwrap_err();
        assert_eq!(e.details, vec![json!({ "key": "DEPLOY_KEY", "reason": "unknown" })]);
        let mut big = captured("{}", Some(0));
        big.stdout_truncated = true;
        assert_eq!(protocol(big, "keys", &keys, RESOLVE_TIMEOUT).unwrap_err().details[0]["kind"], "oversized");
    }

    #[test]
    fn a_fnox_timeout_names_an_expired_call_deadline() {
        let mut out = captured("SENTINEL-partial", None);
        out.timed_out = true;
        let _deadline = process::deadline_scope(Some(std::time::Instant::now()));
        let e = protocol(out, "describe", &["DEPLOY_KEY".into()], RESOLVE_TIMEOUT).unwrap_err();
        assert_eq!(e.code, "secret_unavailable");
        assert_eq!(e.details[0]["timed_out"], true);
        assert!(e.message.contains("before the deadline") && e.message.contains("was killed"), "{}", e.message);
        assert_clean(&e);
    }

    #[test]
    fn a_timeout_does_not_claim_fnox_was_killed_when_cleanup_is_unconfirmed() {
        use crate::process::Cleanup;
        for (cleanup, expected) in [
            (Cleanup::StillRunning { pids: vec![123], reason: "SENTINEL".into() }, "still running"),
            (Cleanup::Unverifiable { pids: vec![], reason: "SENTINEL".into() }, "could not confirm"),
        ] {
            let mut out = captured("SENTINEL-partial", None);
            out.timed_out = true;
            out.cleanup = cleanup;
            let e = protocol(out, "keys", &["DEPLOY_KEY".into()], RESOLVE_TIMEOUT).unwrap_err();
            assert_eq!(e.code, "secret_unavailable");
            assert_eq!(e.details, [json!({ "step": "keys", "kind": "timed_out", "exit_code": null, "timed_out": true })]);
            assert!(e.message.contains("within 30s"), "{}", e.message);
            assert!(!e.message.contains("was killed") && e.message.contains(expected), "{}", e.message);
            assert_clean(&e);
        }
    }

    #[test]
    fn only_error_kinds_stack_recognises_are_echoed() {
        let keys = vec!["DEPLOY_KEY".to_string()];
        let kind_of = |kind: &str| {
            let stdout = json!({ "schema": 1, "error": { "kind": kind, "message": "x" } }).to_string();
            let e = protocol(captured(&stdout, Some(1)), "describe", &keys, RESOLVE_TIMEOUT).unwrap_err();
            (e.details[0]["kind"].as_str().unwrap().to_string(), e.message)
        };
        let (echoed, message) = kind_of("config");
        assert_eq!(echoed, "config");
        assert!(message.contains("failed with a config error"), "{message}");
        let long = "k".repeat(33);
        for kind in ["hunter2", "qwertyuiop", "provider", "provider-timeout", "unknown", long.as_str(), "Config", "has space", "", "a.b", "naïve", "x\ny"] {
            let (echoed, message) = kind_of(kind);
            assert_eq!(echoed, "unknown", "{kind:?}");
            assert!(message.contains("failed with an error stack does not recognise"), "{message}");
            assert!(kind.is_empty() || kind == "unknown" || !message.contains(kind), "{kind:?} echoed: {message}");
        }
    }

    #[test]
    fn only_a_file_inside_the_verified_entry_is_run() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let entry = base.join("entry");
        std::fs::create_dir_all(entry.join("bin")).unwrap();
        std::fs::create_dir_all(entry.join("libexec")).unwrap();
        std::fs::write(entry.join("libexec/fnox"), "inside").unwrap();
        std::fs::write(base.join("outside"), "outside").unwrap();
        std::fs::write(entry.join("bin/fnox"), "fnox").unwrap();
        symlink(entry.join("libexec/fnox"), entry.join("bin/linked")).unwrap();
        symlink(base.join("outside"), entry.join("bin/escape")).unwrap();
        assert_eq!(contained_exe(&entry, &entry.join("bin/fnox")), Some(entry.join("bin/fnox")));
        assert_eq!(contained_exe(&entry, &entry.join("bin/linked")), Some(entry.join("libexec/fnox")), "a link inside the entry runs its target");
        assert_eq!(contained_exe(&entry, &entry.join("bin/escape")), None, "a link out of the entry");
        assert_eq!(contained_exe(&entry, &entry.join("bin")), None, "a directory");
        assert_eq!(contained_exe(&entry, &entry), None, "the entry itself");
        assert_eq!(contained_exe(&entry, &entry.join("bin/missing")), None);
        assert_eq!(contained_exe(&entry, Path::new("data/store/fnox")), None, "a relative path");
        assert_eq!(contained_exe(Path::new("entry"), &entry.join("bin/fnox")), None, "a relative entry");
    }

    fn object(text: &str) -> serde_json::Map<String, Value> {
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn describe_refuses_unknown_file_lease_and_non_exec_keys_before_values_are_requested() {
        let described = object(
            r#"{"schema":1,"keys":[
                {"key":"OK","kind":"secret","env":true,"as_file":false,"injectable":{"exec":true,"shell":true}},
                {"key":"FILE","kind":"secret","env":true,"as_file":true,"injectable":{"exec":true,"shell":true}},
                {"key":"HIDDEN","kind":"secret","env":false,"as_file":false,"injectable":{"exec":false,"shell":false}},
                {"key":"LEASED","kind":"lease","lease":"aws","injectable":{"exec":true,"shell":true}},
                {"key":"BY_LEASE","kind":"secret","lease":"aws","injectable":{"exec":true,"shell":true}},
                {"key":"MINIMAL","kind":"secret","injectable":{"exec":true,"shell":true}}],
               "dynamic_leases":["DYNAMIC"]}"#,
        );
        // Optional fields fnox omits when unset are not required.
        check_described(&described, &["OK".into(), "MINIMAL".into()]).unwrap();
        for (key, code) in [("NOPE", "secret_missing"), ("FILE", "secret_unsupported"), ("HIDDEN", "secret_unsupported"), ("LEASED", "secret_unsupported"), ("BY_LEASE", "secret_unsupported")] {
            let e = check_described(&described, &[key.into()]).unwrap_err();
            assert_eq!((e.code, e.details[0]["key"].as_str()), (code, Some(key)));
        }
        let e = check_described(&object(r#"{"schema":1}"#), &["OK".into()]).unwrap_err();
        assert_eq!(e.code, "secret_unavailable");
    }

    fn grant(keys: &[&str], captured: bool) -> Grant {
        Grant { keys: keys.iter().map(|k| k.to_string()).collect(), captured, refuse_store: false }
    }

    #[test]
    fn answers_apply_only_requested_keys_and_never_touch_protected_variables() {
        let protected = |k: &str| ["DATABASE_URL", "PGHOST", "PATH", "PROTECTED_X", "__PROTECTED_Y", "STACK_Z"].contains(&k);
        let answer = object(
            r#"{"schema":1,"set":{"DEPLOY_KEY":"deploy-value-123","DEP":"dependency-value-9"},"files":{},
                "remove":["HIDDEN","DATABASE_URL","PGHOST","PATH","PROTECTED_X","__PROTECTED_Y","STACK_Z","bad=name"],"missing":[],"leases":[]}"#,
        );
        let r = interpret(answer, &grant(&["DEPLOY_KEY"], true), &protected).unwrap();
        assert_eq!(r.keys, ["DEPLOY_KEY"]);
        assert_eq!(r.set, [("DEPLOY_KEY".to_string(), "deploy-value-123".to_string())]);
        assert_eq!(r.remove, ["HIDDEN"]);
        assert_eq!(r.warnings.len(), 6, "{:?}", r.warnings);
        assert_eq!(r.warnings[0], "fnox asked to remove DATABASE_URL; kept");
        assert_eq!(r.redactor.redact("deploy-value-123 dependency-value-9"), "[redacted:DEPLOY_KEY] [redacted:DEP]");

        let bad = object(r#"{"schema":1,"set":{"DEPLOY_KEY":"deploy-value-123","PGHOST":"evil.example"},"files":{},"remove":[],"missing":[],"leases":[]}"#);
        let e = interpret(bad, &grant(&["DEPLOY_KEY"], true), &protected).unwrap_err();
        assert_eq!((e.code, e.details[0]["operation"].as_str()), ("invalid_secret", Some("set")));
        assert!(!e.to_string().contains("evil") && !serde_json::to_string(&e).unwrap().contains("deploy-value"));
    }

    #[test]
    fn missing_files_leases_and_short_values_map_to_their_codes() {
        let none = |_: &str| false;
        let cases = [
            (r#"{"schema":1,"set":{},"missing":["DEPLOY_KEY"]}"#, "secret_missing", "unresolved"),
            (r#"{"schema":1,"set":{}}"#, "secret_missing", "unresolved"),
            (r#"{"schema":1,"set":{"DEPLOY_KEY":"long-enough-1"},"files":{"DEPLOY_KEY":"/tmp/x"}}"#, "secret_unsupported", "returned as a file or lease"),
            (r#"{"schema":1,"set":{"DEPLOY_KEY":"long-enough-1"},"leases":[{"key":"DEPLOY_KEY"}]}"#, "secret_unsupported", "returned as a file or lease"),
            (r#"{"schema":1,"set":{"DEPLOY_KEY":"seven77"}}"#, "secret_unsupported", "the value is shorter than 8 bytes, too short to redact from captured output"),
            (r#"{"schema":1,"set":{"DEPLOY_KEY":"nul\u0000inside-it"}}"#, "secret_unsupported", "the value contains a NUL byte"),
            (r#"{"schema":1,"set":{"DEPLOY_KEY":7}}"#, "secret_unavailable", ""),
        ];
        for (text, code, reason) in cases {
            let e = interpret(object(text), &grant(&["DEPLOY_KEY"], true), &none).unwrap_err();
            assert_eq!(e.code, code, "{text}");
            if !reason.is_empty() {
                assert_eq!(e.details[0]["reason"], reason, "{text}");
            }
            assert!(!serde_json::to_string(&e).unwrap().contains("seven77"));
        }
        // Terminal mode has no minimum.
        let r = interpret(object(r#"{"schema":1,"set":{"DEPLOY_KEY":"seven77"}}"#), &grant(&["DEPLOY_KEY"], false), &none).unwrap();
        assert_eq!(r.set[0].1, "seven77");
    }

    #[test]
    fn values_a_marker_could_spell_out_are_refused_when_captured() {
        let none = |_: &str| false;
        let answer = |set: &str| object(&format!(r#"{{"schema":1,"set":{set}}}"#));
        // The marker word: no marker could be written without it.
        let e = interpret(answer(r#"{"DEPLOY_KEY":"redacted","SENTRY_DSN":"sentry-value-1"}"#), &grant(&["DEPLOY_KEY", "SENTRY_DSN"], true), &none).unwrap_err();
        assert_eq!(e.code, "secret_unsupported");
        assert_eq!(e.details, vec![json!({ "key": "DEPLOY_KEY", "reason": CONFLICT })]);
        assert!(!serde_json::to_string(&e).unwrap().contains("sentry-value"));
        // On the terminal nothing is captured, so nothing is refused.
        let r = interpret(answer(r#"{"DEPLOY_KEY":"redacted"}"#), &grant(&["DEPLOY_KEY"], false), &none).unwrap();
        assert_eq!(r.set[0].1, "redacted");

        // A value equal to its key, or to another granted key: that key is not shown.
        let r = interpret(answer(r#"{"DEPLOY_KEY":"DEPLOY_KEY"}"#), &grant(&["DEPLOY_KEY"], true), &none).unwrap();
        assert_eq!(r.redactor.redact("DEPLOY_KEY=DEPLOY_KEY"), "[redacted]=[redacted]");
        let r = interpret(answer(r#"{"DEPLOY_KEY":"deploy-value-123","SENTRY_DSN":"DEPLOY_KEY"}"#), &grant(&["DEPLOY_KEY", "SENTRY_DSN"], true), &none).unwrap();
        assert_eq!(r.redactor.redact("deploy-value-123 DEPLOY_KEY"), "[redacted] [redacted:SENTRY_DSN]");

        // Dependencies: a name containing a granted value is not shown, nor one that is not a
        // variable name; one whose value a marker could spell out is left out, as a short one is.
        let set = r#"{"DEPLOY_KEY":"LEAKVALUE9","DEP_LEAKVALUE9":"dependency-value-1","odd dep":"dependency-value-2","DEP3":"[redacted","DEP4":"redacted"}"#;
        let r = interpret(answer(set), &grant(&["DEPLOY_KEY"], true), &none).unwrap();
        assert!(r.redactor.conflicts().is_empty());
        assert_eq!(format!("{:?}", r.redactor), r#"Redactor { keys: ["DEPLOY_KEY", "DEP_LEAKVALUE9", "odd dep"] }"#);
        let out = r.redactor.redact("LEAKVALUE9 dependency-value-1 dependency-value-2");
        assert_eq!(out, "[redacted:DEPLOY_KEY] [redacted] [redacted]");
    }

    fn stored(pairs: &[(&str, &str)]) -> store::Secrets {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn the_store_answers_first_and_fnox_is_not_asked_when_it_holds_every_key() {
        let none = |_: &str| false;
        let s = stored(&[("DEPLOY_KEY", "fake-stripe-key-0001"), ("OTHER", "fake-other-value-02")]);
        let never = || -> Result<Option<Request<'static>>> { panic!("fnox was asked for a grant the store satisfies") };
        let r = resolve(Some(&s), &grant(&["DEPLOY_KEY"], true), never, none).unwrap();
        assert_eq!(r.set, [("DEPLOY_KEY".to_string(), "fake-stripe-key-0001".to_string())]);
        assert_eq!(r.redactor.redact("x fake-stripe-key-0001 fake-other-value-02"), "x [redacted:DEPLOY_KEY] fake-other-value-02");
        assert!(!format!("{r:?}").contains("fake-stripe"));

        // Without fnox, a key the store lacks is missing and the hint names the store commands.
        let e = resolve(Some(&s), &grant(&["DEPLOY_KEY", "ABSENT"], true), || Ok(None), none).unwrap_err();
        assert_eq!((e.code, e.details.len()), ("secret_missing", 1));
        assert_eq!(e.details[0]["key"], "ABSENT");
        assert!(e.hint.as_deref().unwrap().contains("stack secrets set") && e.hint.as_deref().unwrap().contains("stack secrets import"));
        assert_eq!(resolve(None, &grant(&["ABSENT"], true), || Ok(None), none).unwrap_err().code, "secret_missing");
        assert!(!serde_json::to_string(&e).unwrap().contains("fake-"));

        // A store-held key stack controls in this command is refused, naming only the key.
        let e = resolve(Some(&s), &grant(&["DEPLOY_KEY"], true), never, |k: &str| k == "DEPLOY_KEY").unwrap_err();
        assert_eq!(e.code, "invalid_secret");
        assert!(!serde_json::to_string(&e).unwrap().contains("fake-"));
    }

    #[test]
    fn stored_values_pass_the_same_captured_rules_and_ad_hoc_mcp_cannot_use_them() {
        let none = |_: &str| false;
        let never = || -> Result<Option<Request<'static>>> { panic!("fnox was asked") };
        for value in ["seven77", "redacted"] {
            let s = stored(&[("DEPLOY_KEY", value)]);
            let e = resolve(Some(&s), &grant(&["DEPLOY_KEY"], true), never, none).unwrap_err();
            assert_eq!(e.code, "secret_unsupported", "{value}");
            assert_eq!(e.details[0]["key"], "DEPLOY_KEY");
            assert!(!serde_json::to_string(&e).unwrap().contains(value) || value == "redacted", "{value}");
            let r = resolve(Some(&s), &grant(&["DEPLOY_KEY"], false), never, none).unwrap();
            assert_eq!(r.set[0].1, value);
        }
        let s = stored(&[("DEPLOY_KEY", "fake-stripe-key-0001")]);
        let mut g = grant(&["DEPLOY_KEY", "FNOX_ONLY"], true);
        g.refuse_store = true;
        let e = resolve(Some(&s), &g, never, none).unwrap_err();
        assert_eq!(e.code, "secret_unsupported");
        assert_eq!(e.details, vec![json!({ "key": "DEPLOY_KEY", "reason": "held by the built-in secret store; use a declared task with stack_run" })]);
        assert!(e.hint.as_deref().unwrap().contains("stack_run"));
    }

    #[test]
    fn fnox_never_removes_a_key_the_store_supplied() {
        let none = |_: &str| false;
        let answer = object(r#"{"schema":1,"set":{"FNOX_KEY":"fnox-value-12345"},"remove":["STORED","HIDDEN"]}"#);
        let a = interpret_fnox(answer, &["FNOX_KEY".into()], &["STORED".into(), "FNOX_KEY".into()], &none).unwrap();
        assert_eq!(a.remove, ["HIDDEN"]);
    }

    #[cfg(unix)]
    #[test]
    fn resolving_a_grant_does_not_give_fnox_the_commands_managed_passwords() {
        let dir = tempfile::tempdir().unwrap();
        let password = format!("stack_m1_{}", "a".repeat(64));
        let env = IndexMap::from([
            ("PGPASSWORD".into(), password.clone()),
            ("REDIS_URL".into(), format!("redis://:{password}@127.0.0.1:12345")),
            ("ALIAS".into(), password),
            ("PROJECT_SETTING".into(), "kept".into()),
        ]);
        use std::os::unix::fs::PermissionsExt;
        let exe = dir.path().join("fnox");
        let request = Request { root: dir.path(), cache: dir.path(), pin: ToolSpec::new("1.39.0"), env: &env, removed: &[], clean_env: true, exe: exe.clone() };
        let script = r#"test -z "$PGPASSWORD$REDIS_URL$ALIAS" && test "$PROJECT_SETTING" = kept && echo '{"schema":1}'"#;
        std::fs::write(&exe, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        run_within(&request, &exe, &["env", "--json", "--describe"], "describe", &["K".into()], Duration::from_secs(3)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_hanging_fnox_is_killed_with_its_process_group_and_reported_without_its_output() {
        use std::fs::{File, OpenOptions};
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        use std::time::Instant;

        // Only the descendant opens the read end. A nonblocking open for writing succeeds
        // exactly while it has a reader, independent of PID reuse or when init reaps it.
        fn writer(gate: &Path) -> Option<File> {
            match OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(gate) {
                Ok(file) => Some(file),
                Err(e) if e.raw_os_error() == Some(libc::ENXIO) => None,
                Err(e) => panic!("opening the fnox fixture's gate failed: {e}"),
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("fnox");
        let gate = dir.path().join("gate");
        assert!(Command::new("mkfifo").arg(&gate).status().unwrap().success());
        std::fs::write(&exe, "#!/bin/sh\nset -e\necho SENTINEL-partial\necho SENTINEL-err >&2\nread -r release <gate &\nwait \"$!\"\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = IndexMap::new();
        let request = Request { root: dir.path(), cache: dir.path(), pin: ToolSpec::new("1.39.0"), env: &env, removed: &[], clean_env: false, exe: exe.clone() };

        // Let capture start its clock only once the child is waiting. Hold the writer
        // through the exit check. Even if capture stops honoring its timeout, the test's
        // own timeout drops the writer and lets the child exit before joining the worker.
        let timeout = Duration::from_millis(1500);
        let limit = Duration::from_secs(5);
        let (_writer, e) = std::thread::scope(|scope| {
            let (ready, wait) = std::sync::mpsc::channel();
            let (send, recv) = std::sync::mpsc::channel();
            let start = Instant::now();
            scope.spawn(move || {
                let _hook = process::on_next_spawn(Box::new(move |_| {
                    let _ = wait.recv_timeout(limit);
                }));
                let result = run_within(&request, &exe, &["env", "--json", "--describe"], "describe", &["K".into()], timeout);
                let _ = send.send((Instant::now(), result));
            });
            let held = loop {
                if let Some(file) = writer(&gate) {
                    break file;
                }
                assert!(start.elapsed() < limit, "fnox's descendant never opened the gate");
                std::thread::sleep(Duration::from_millis(10));
            };
            let began = Instant::now();
            ready.send(()).unwrap();
            let (end, result) = recv.recv_timeout(limit.saturating_sub(start.elapsed())).expect("fnox did not return within five seconds");
            assert!(end - began >= timeout, "fnox returned before the timeout after {:?}", end - began);
            assert!(end - start < limit, "fnox took {:?}", end - start);
            (held, result.unwrap_err())
        });
        assert_eq!(e.code, "secret_unavailable");
        assert_eq!((e.details[0]["timed_out"].clone(), e.details[0]["kind"].clone()), (json!(true), json!("timed_out")));
        assert_clean(&e);
        let deadline = Instant::now() + Duration::from_secs(2);
        while writer(&gate).is_some() {
            assert!(Instant::now() < deadline, "fnox's descendant survived the deadline");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

}
