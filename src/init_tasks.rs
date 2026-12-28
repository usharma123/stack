//! Init tasks: `[services.<name>] init = ["migrate", "seed"]`.
//!
//! A service's `setup` (see [`crate::session`]) runs before every start of the service, so it must
//! be safe to repeat. Init tasks are its counterpart for work that must happen once: `up` runs a
//! service's init tasks, in order, after every service verifies, and only when no completed-init
//! marker matches the service's current data directory. The marker lives in machine state (never
//! inside the data directory), keyed by checkout and service, and records where the data directory
//! resolved and which directory it is, as [`crate::datadirs`] records them, and a digest of the
//! init list, task definitions and declared inputs. So:
//!
//! - a data directory deleted and recreated runs init again, even if its inode is reused;
//! - `up` on an initialised database never runs it again;
//! - a changed init list, task definition or input is reported as `stale` and nothing runs until
//!   `up --reinit <service>`;
//! - a failed task is recorded; the next `up` resumes from it, skipping the tasks before it
//!   whose definitions have not changed.
//!
//! A service without a data directory (a plain command) is keyed by checkout and service only:
//! its init runs once per checkout, until `--reinit`. A directory recreated at a checkout's path is
//! another checkout.
//!
//! Data restored from a snapshot (see [`crate::snapshot`]) replays exactly what its source would
//! have: the snapshot records the marker's state when it was saved, and the restore writes a
//! marker naming the restored directory with that state: `done` for the digest it completed (no
//! task runs; `stale` when the definitions changed since), `failed` with the tasks it completed
//! (the next `up` resumes from the failed one), or no marker when init had not completed a task
//! (the next `up` runs the whole list against the restored data). The markers of every restored
//! service are written in one write once every service's data is in place, never before, and
//! a restore that fails or is undone leaves them as they were.

mod inputs;

use crate::compose::{Composed, Entry};
use crate::error::{Result, StackError};
use crate::hash::sha256_hex;
use crate::manifest::Service;
use crate::project::Ctx;
use crate::session::{self, UpOptions};
use crate::state::{now, project_key, read_json, write_json, FileLock};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Split one layer's service tables into definitions and init lists. A table that sets only
/// `init` contributes no definition.
pub fn split(services: &IndexMap<String, Service>) -> (IndexMap<String, Service>, IndexMap<String, Vec<String>>) {
    let mut definitions = IndexMap::new();
    let mut init = IndexMap::new();
    for (name, service) in services {
        if let Some(list) = &service.init {
            init.insert(name.clone(), list.clone());
        }
        if !service.init_only() {
            definitions.insert(name.clone(), Service { init: None, ..service.clone() });
        }
    }
    (definitions, init)
}

fn invalid(message: String, hint: &str, detail: Value) -> StackError {
    StackError::new("init_invalid", message).hint(hint).with_detail(detail)
}

/// Compile-time checks of the composed init lists.
pub fn validate(stack: &Composed) -> Result<()> {
    for (task, def) in &stack.tasks {
        inputs::validate(task, &def.value.inputs)?;
    }
    for (service, entry) in &stack.init {
        let origin = &entry.origin;
        if !stack.services.contains_key(service) {
            return Err(invalid(
                format!("services.{service}.init ({origin}) names a service no layer defines"),
                "a table with only `init` adds init tasks to a service a bundle or the project defines; check the service name",
                json!({ "service": service, "origin": origin }),
            ));
        }
        let mut seen: Vec<&String> = Vec::new();
        for task in &entry.value {
            let detail = json!({ "service": service, "task": task, "origin": origin });
            if seen.contains(&task) {
                return Err(invalid(
                    format!("services.{service}.init ({origin}) lists task '{task}' twice"),
                    "list each init task once; they run in order",
                    detail,
                ));
            }
            seen.push(task);
            let Some(def) = stack.tasks.get(task) else {
                let known: Vec<&str> = stack.tasks.keys().map(String::as_str).collect();
                return Err(invalid(
                    format!("services.{service}.init ({origin}) names task '{task}', which no layer defines"),
                    &if known.is_empty() {
                        "define it under [tasks.<name>] in stack.toml".to_string()
                    } else {
                        format!("define [tasks.{task}], or use one of: {}", known.join(", "))
                    },
                    detail,
                ));
            };
            if def.value.services.as_ref().is_some_and(|services| !services.contains(service)) {
                return Err(invalid(
                    format!(
                        "task '{task}' ({}) is an init task of service '{service}' but its `services` list does not include it",
                        def.origin
                    ),
                    &format!("add \"{service}\" to [tasks.{task}] services, or remove '{task}' from services.{service}.init"),
                    detail,
                ));
            }
        }
    }
    Ok(())
}

/// Explicit compile checks every pattern before writing the lock. Lifecycle
/// commands read just the inputs whose init state they need.
pub(crate) fn check_inputs(root: &Path, stack: &Composed) -> Result<()> {
    for (task, def) in &stack.tasks {
        if !def.value.inputs.is_empty() {
            inputs::read(root, task, &def.value.inputs, true)?;
        }
    }
    Ok(())
}

/// A single reading of the inputs. A marker and its completed prefix must
/// describe the same files, including when an init task itself edits them.
#[derive(Default)]
pub(crate) struct Digests {
    tasks: IndexMap<String, String>,
    pub(crate) lists: IndexMap<String, String>,
    files: IndexMap<String, inputs::Files>,
}

impl Digests {
    /// Project tasks and `[override.tasks]` both come from `stack.toml`. Check
    /// the files this init task actually hashed, including glob matches.
    pub(crate) fn covers_task(&self, caller: &str, task: &str) -> bool {
        self.tasks.contains_key(task)
            || self.files.get(caller).is_some_and(|files| files.contains_key(Path::new(crate::manifest::PROJECT_FILE)))
    }

    pub(crate) fn read<'a>(root: &Path, stack: &Composed, services: impl IntoIterator<Item = &'a String>) -> Result<Self> {
        let mut digests = Self::default();
        for service in services {
            let Some(list) = declared(stack, service) else { continue };
            for task in list {
                if !digests.tasks.contains_key(task) {
                    let def = &stack.tasks[task].value;
                    let mut entry = json!({ "task": task, "definition": def });
                    if !def.inputs.is_empty() {
                        if let Some(body) = stack.templates.tasks.get(task) {
                            entry["definition"]["run"] = json!(body);
                        }
                        let files = inputs::read(root, task, &def.inputs, true)?;
                        entry["inputs"] = json!(inputs::digest(&files));
                        digests.files.insert(task.clone(), files);
                    }
                    let digest = sha256_hex(entry.to_string().as_bytes());
                    let n = if def.inputs.is_empty() { 16 } else { digest.len() };
                    digests.tasks.insert(task.clone(), digest[..n].into());
                }
            }
            let parts: Vec<_> = list.iter().map(|task| (task, &digests.tasks[task])).collect();
            let mut digest = sha256_hex(json!(parts).to_string().as_bytes());
            if list.iter().all(|task| stack.tasks[task].value.inputs.is_empty()) {
                digest.truncate(16);
            }
            digests.lists.insert(service.clone(), digest);
        }
        Ok(digests)
    }

    /// Only a task whose inputs agree on both sides of execution can enter
    /// the resumable prefix. If it fails as well, keep its captured result.
    fn checked_task(&self, root: &Path, stack: &Composed, task: &str, prepared: bool, run: impl FnOnce() -> TaskResult) -> TaskResult {
        let Some(before) = self.files.get(task) else { return run() };
        let check = || {
            let current = inputs::read(root, task, &stack.tasks[task].value.inputs, false)?;
            if let Some(changes) = inputs::changes(before, &current) {
                let code = if prepared { "snapshot_failed" } else { "init_failed" };
                return Err(StackError::new(code, format!("inputs changed during init of '{task}' ({changes})"))
                    .hint(format!("check the inputs and retry startup to rerun '{task}'"))
                    .with_detail(json!({ "input_changes": changes })));
            }
            Ok(())
        };
        check().map_err(|e| Box::new((e, None)))?;
        let outcome = run();
        if outcome.is_err() && crate::process::expired() {
            return outcome;
        }
        if let Err(error) = check() {
            return Err(Box::new(match outcome {
                Ok(result) => (error, Some(result)),
                Err(failed) => {
                    let (cause, result) = *failed;
                    (error.with_detail(json!({ "cause": cause })), result)
                }
            }));
        }
        outcome
    }

    /// Keep the original failure when the filesystem cannot be read. These
    /// names come from the original patterns, never the contents of a file.
    pub(crate) fn explain_changes(&self, root: &Path, stack: &Composed, mut error: StackError) -> StackError {
        if self.files.is_empty() || crate::process::expired() || error.details.iter().any(|d| d["input_changes"].is_string()) {
            return error;
        }
        let mut original = inputs::Files::new();
        let mut current = inputs::Files::new();
        for (task, before) in &self.files {
            let Ok(files) = inputs::read(root, task, &stack.tasks[task].value.inputs, false) else { return error };
            original.extend(before.clone());
            current.extend(files);
        }
        if let Some(changes) = inputs::changes(&original, &current) {
            if error.code == "init_invalid" {
                error.code = "snapshot_failed";
            }
            error.message.push_str(&format!(" (init inputs: {changes})"));
        }
        error
    }
}

/// The service's non-empty init list.
pub fn declared<'a>(stack: &'a Composed, service: &str) -> Option<&'a Vec<String>> {
    stack.init.get(service).map(|e: &Entry<Vec<String>>| &e.value).filter(|l| !l.is_empty())
}

/// Which data directory a marker describes, as [`crate::datadirs`] records one: where it
/// resolved, with every link resolved, and which directory it is. A directory recreated at the
/// same path can reuse the same device and inode. Compare birth times where both are known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirIdentity {
    pub location: PathBuf,
    pub identity: [u64; 2],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<std::time::SystemTime>,
}

impl DirIdentity {
    /// `None` when the directory does not exist (or is not a directory).
    pub fn of(path: &Path) -> Option<Self> {
        match crate::datadirs::locate(path) {
            (Some(location), Some(identity)) => Some(Self { created: session::dir_created(&location), location, identity }),
            _ => None,
        }
    }

    fn matches(&self, other: &Self) -> bool {
        self.location == other.location && self.identity == other.identity && self.created.zip(other.created).is_none_or(|(a, b)| a == b)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompletedTask {
    pub task: String,
    pub digest: String,
}

/// What Stack recorded about one service's init in this checkout.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Marker {
    /// The data directory it describes; `None` for a service without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_dir: Option<DirIdentity>,
    /// Without one, the checkout directory it was recorded in, where that has a birth time. Older
    /// records name none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout: Option<DirIdentity>,
    /// `done` or `failed`.
    pub status: String,
    /// Digest of the init list and task definitions this data satisfies (when `done`).
    pub digest: String,
    #[serde(default)]
    pub completed: Vec<CompletedTask>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_task: Option<String>,
    /// `up`, `snapshot:<name>` for data restored from a snapshot, or `prepared:<key>` for data
    /// that a prepared build made or that was restored from one.
    pub source: String,
    pub at: u64,
}

impl Marker {
    /// Whether it was recorded in another checkout directory than `dir`. One whose birth time is now
    /// earlier is the same: restoring its timestamps does that, recreating it never.
    fn of_another(&self, dir: &Path) -> bool {
        self.checkout.as_ref().is_some_and(|at| {
            let created = at.created.zip(session::dir_created(dir)).map(|(was, now)| was.min(now));
            session::dir_replaced(Some(at.identity.into()), created, dir)
        })
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Markers {
    #[serde(default)]
    services: IndexMap<String, Marker>,
}

fn markers_file(state: &Path, root: &Path) -> PathBuf {
    state.join("init").join(format!("{}.json", project_key(root)))
}

/// Held for a short read-modify-write of the markers, never while taking another lock.
fn markers_lock(state: &Path, root: &Path) -> Result<FileLock> {
    FileLock::acquire(&state.join("init").join(format!("{}.markers.lock", project_key(root))))
}

/// Serializes init runs (and snapshot operations) of one checkout. Taken before the project
/// lock, never while holding it.
pub fn run_lock(state: &Path, root: &Path) -> Result<FileLock> {
    FileLock::acquire(&state.join("init").join(format!("{}.lock", project_key(root))))
}

/// The markers of the checkout at `root`, without those an earlier one at its path left.
pub fn read_markers(state: &Path, root: &Path) -> Result<IndexMap<String, Marker>> {
    let mut services = recorded_markers(state, root)?;
    services.retain(|_, marker| !marker.of_another(root));
    Ok(services)
}

/// All markers recorded for the path `root`.
pub fn recorded_markers(state: &Path, root: &Path) -> Result<IndexMap<String, Marker>> {
    Ok(read_json::<Markers>(&markers_file(state, root))?.services)
}

/// Before a preset bootstraps a missing or empty directory, invalidate the old database's progress
/// even for `--no-init`.
pub(crate) fn forget_reset(state: &Path, root: &Path, service: &str, location: &Path) -> Result<()> {
    let path = markers_file(state, root);
    if !path.try_exists().map_err(|e| crate::error::io_error(path.display(), e))? {
        return Ok(());
    }
    let _guard = markers_lock(state, root)?;
    let mut all: Markers = read_json(&path)?;
    if all.services.get(service).and_then(|m| m.data_dir.as_ref()).is_some_and(|dir| dir.location == location) {
        all.services.shift_remove(service);
        write_json(&path, &all)?;
    }
    Ok(())
}

/// Replace (or with `None` remove) one service's marker.
pub fn set_marker(state: &Path, root: &Path, service: &str, marker: Option<Marker>) -> Result<()> {
    set_markers(state, root, &IndexMap::from([(service.to_string(), marker)]))
}

/// Replace (or remove, for `None`) several services' markers in one write: a restore records
/// every restored service's init state at once, or none of it.
pub fn set_markers(state: &Path, root: &Path, markers: &IndexMap<String, Option<Marker>>) -> Result<()> {
    let _guard = markers_lock(state, root)?;
    let path = markers_file(state, root);
    let mut all: Markers = read_json(&path)?;
    for (service, marker) in markers {
        match marker {
            Some(m) => {
                let checkout = DirIdentity::of(root).filter(|at| m.data_dir.is_none() && at.created.is_some());
                all.services.insert(service.clone(), Marker { checkout, ..m.clone() });
            }
            None => {
                all.services.shift_remove(service);
            }
        }
    }
    write_json(&path, &all)
}

/// Forget a checkout's markers, except those of the services in `kept` (whose data stays):
/// `down --purge` removed the rest of its data, so their init runs again on the next `up`.
pub fn forget(state: &Path, root: &Path, kept: &[String]) -> Result<()> {
    let _guard = markers_lock(state, root)?;
    let mut services = read_markers(state, root)?;
    services.retain(|service, _| kept.contains(service));
    replace_markers(state, root, services)
}

/// Make `services` all the markers of the checkout at `root`: no file when there are none.
pub fn replace_markers(state: &Path, root: &Path, services: IndexMap<String, Marker>) -> Result<()> {
    let path = markers_file(state, root);
    if services.is_empty() {
        return crate::session::remove_if_exists(&path);
    }
    write_json(&path, &Markers { services })
}

/// A checkout moved from `old` to `new` (`stack mv`): its markers, when it has any (an earlier
/// checkout may have left some at `old`), replace those at `new`, and a marker whose data directory
/// was moved (`moved` lists where each was and where it is now) names the new place. A rename keeps
/// the directory's identity, so its init still counts as done. A marker at `new` that describes data
/// there stays when `old` has none for the service, or one whose data is not found. The markers of
/// `old` stay until the caller removes them.
pub fn rekey(state: &Path, old: &Path, new: &Path, moved: &[(PathBuf, PathBuf)]) -> Result<()> {
    let mut services = recorded_markers(state, old)?;
    services.retain(|_, marker| !marker.of_another(new));
    if services.is_empty() {
        return Ok(());
    }
    for marker in services.values_mut() {
        if let Some(dir) = marker.data_dir.as_mut() {
            if let Some((_, now)) = moved.iter().find(|(was, _)| *was == dir.location) {
                dir.location = crate::datadirs::locate(now).0.unwrap_or_else(|| now.clone());
            }
        }
    }
    let describes = |m: &Marker| m.data_dir.as_ref().is_some_and(|dir| DirIdentity::of(&dir.location).is_some_and(|now| now.matches(dir)));
    for (service, marker) in read_markers(state, new)? {
        if describes(&marker) && !services.get(&service).is_some_and(|m| m.data_dir.is_none() || describes(m)) {
            services.insert(service, marker);
        }
    }
    replace_markers(state, new, services)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InitState {
    /// Every init task ran against this data directory, from the current definitions.
    Done,
    /// Init has not completed against this data directory (or it is not known yet).
    Pending,
    /// A task failed; the next `up` resumes from it.
    Failed,
    /// Init completed, but the list, a task definition or an input changed since.
    Stale,
    /// The service declares no init tasks.
    None,
}

impl std::fmt::Display for InitState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            InitState::Done => "done",
            InitState::Pending => "pending",
            InitState::Failed => "failed",
            InitState::Stale => "stale",
            InitState::None => "none",
        };
        f.write_str(s)
    }
}

pub(crate) fn stale_warning(service: &str) -> String {
    format!("init: {service}: init is stale; run `stack up --reinit {service}` to run it again")
}

pub(crate) fn stale_error(service: &str) -> StackError {
    StackError::new("init_stale", format!("init is stale for '{service}': the init list, a task or its inputs changed"))
        .hint(format!("run `stack up --reinit {service}` to keep the data and rerun init, or add `--replace-stale` to the prepared command to discard local rows in all prepared databases of this checkout"))
        .with_detail(json!({ "service": service, "init": "stale" }))
}

/// The marker that applies to the service's current data directory, if any. `data_dir` is
/// what the supervisor reports for it; `None` for a service without one.
pub(crate) fn applicable<'a>(marker: Option<&'a Marker>, data_dir: Option<&str>) -> Option<&'a Marker> {
    let marker = marker?;
    match (data_dir, &marker.data_dir) {
        (None, None) => Some(marker),
        (Some(dir), Some(recorded)) => DirIdentity::of(Path::new(dir)).filter(|now| now.matches(recorded)).map(|_| marker),
        _ => None,
    }
}

impl Digests {
    pub(crate) fn classify(&self, service: &str, marker: Option<&Marker>, data_dir: Option<&str>) -> InitState {
        let Some(digest) = self.lists.get(service) else { return InitState::None };
        match applicable(marker, data_dir) {
            None => InitState::Pending,
            Some(m) if m.status == "failed" => InitState::Failed,
            Some(m) if m.digest == *digest => InitState::Done,
            Some(_) => InitState::Stale,
        }
    }
}

/// Per-service init state, given the data directory the supervisor reports for each service.
/// Empty when no service declares init tasks.
pub fn statuses(state: &Path, root: &Path, stack: &Composed, data_dirs: &IndexMap<String, Option<String>>) -> Result<IndexMap<String, InitState>> {
    if !stack.init.values().any(|e| !e.value.is_empty()) {
        return Ok(IndexMap::new());
    }
    let digests = Digests::read(root, stack, data_dirs.keys())?;
    let markers = read_markers(state, root).unwrap_or_default();
    Ok(data_dirs.keys().map(|service| {
        let dir = data_dirs.get(service).and_then(Option::as_deref);
        (service.clone(), digests.classify(service, markers.get(service), dir))
    }).collect())
}

/// What `up` did about one service's init tasks.
#[derive(Debug, Clone, Serialize)]
pub struct Outcome {
    pub status: InitState,
    /// Tasks this call ran, in order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ran: Vec<String>,
    /// Tasks skipped because an earlier, failed `up` already completed them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub resumed_after: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Check `--reinit` names against the compiled stack before anything starts.
pub fn check_options(stack: &Composed, options: &UpOptions) -> Result<()> {
    for service in &options.reinit {
        if !stack.services.contains_key(service) {
            let known: Vec<&str> = stack.services.keys().map(String::as_str).collect();
            return Err(StackError::new("unknown_service", format!("no service named '{service}'"))
                .hint(format!("{}services: {}", crate::error::did_you_mean(service, &known), known.join(", "))));
        }
        if declared(stack, service).is_none() {
            return Err(StackError::new("init_invalid", format!("service '{service}' declares no init tasks"))
                .hint(format!("add `init = [\"<task>\", ...]` under [services.{service}] in stack.toml, or drop --reinit {service}")));
        }
    }
    Ok(())
}

/// Run every pending init task after `up` verified the stack. Steps are appended to
/// `report.steps` and outcomes to `report.init`. A failing task fails with `init_failed`,
/// leaving services running and the failure recorded for the next `up` to resume from.
pub(crate) fn run(
    ctx: &Ctx, report: &mut session::UpReport, stack: &Composed, options: &UpOptions,
    digests: &Digests, marker_state: &Path, build: Option<&crate::snapshot::prepared::Build>,
) -> Result<()> {
    let services: Vec<String> = digests.lists.keys().cloned().collect();
    if services.is_empty() {
        return Ok(());
    }
    let _run = (!options.prepared && !options.no_init).then(|| run_lock(&ctx.state, &ctx.root)).transpose()
        .map_err(|e| progress(report, "init", e, None))?;
    let has_inputs = !digests.files.is_empty();
    let after_setup;
    let digests = if has_inputs {
        after_setup = Digests::read(&ctx.root, stack, &services).map_err(|e| progress(report, "init", e, None))?;
        &after_setup
    } else {
        digests
    };
    let data_dir = |service: &str| report.session.services.get(service).and_then(|r| r.data_dir.clone());
    if options.no_init {
        let markers = read_markers(marker_state, &ctx.root).map_err(|e| progress(report, "init", e, None))?;
        for service in &services {
            let status = digests.classify(service, markers.get(service), data_dir(service).as_deref());
            report.init.insert(service.clone(), Outcome { status, ran: Vec::new(), resumed_after: Vec::new(), note: Some("skipped: --no-init".into()) });
        }
        report.steps.push(json!({ "step": "init", "status": "skipped", "detail": { "reason": "--no-init" } }));
        return Ok(());
    }
    let verified: Vec<_> = report.checks.iter().map(|c| c.service.clone()).collect();
    let init = Invocation { stack, services: &verified, build };
    for service in &services {
        let dir = data_dir(service);
        let list = declared(stack, service).cloned().unwrap_or_default();
        let digest = &digests.lists[service];
        let markers = read_markers(marker_state, &ctx.root).map_err(|e| progress(report, "init", e, None))?;
        let marker = applicable(markers.get(service.as_str()), dir.as_deref());
        let forced = options.reinit.contains(service);
        let state = digests.classify(service, markers.get(service.as_str()), dir.as_deref());
        let mut outcome = Outcome { status: state, ran: Vec::new(), resumed_after: Vec::new(), note: None };
        match state {
            InitState::Done if !forced => {
                report.init.insert(service.clone(), outcome);
                continue;
            }
            InitState::Stale if !forced => {
                if options.prepared {
                    return Err(progress(report, "init", stale_error(service), Some(service)));
                }
                outcome.note = Some(format!("the init list, a task or its inputs changed since it ran; `stack up --reinit {service}` runs it again"));
                report.warnings.push(stale_warning(service));
                report.init.insert(service.clone(), outcome);
                continue;
            }
            _ => {}
        }
        let mut completed: Vec<CompletedTask> = Vec::new();
        if let (false, Some(m)) = (forced, marker.filter(|m| m.status == "failed")) {
            for (task, done) in list.iter().zip(&m.completed) {
                if done.task == *task && done.digest == digests.tasks[task] {
                    completed.push(done.clone());
                } else {
                    break;
                }
            }
        }
        outcome.resumed_after = completed.iter().map(|c| c.task.clone()).collect();
        let identity = dir.as_deref().map(Path::new).and_then(DirIdentity::of);
        if dir.is_some() && identity.is_none() {
            let e = StackError::new("init_failed", format!("service '{service}' reports data directory {} but it does not exist", dir.clone().unwrap_or_default()))
                .hint("run `stack status`; the service may have been reset while `up` ran");
            return Err(progress(report, "init", e, None));
        }
        if forced && marker.is_some() {
            set_marker(marker_state, &ctx.root, service, None).map_err(|e| progress(report, "init", e, None))?;
        }
        for task in list.iter().skip(completed.len()) {
            let started = Instant::now();
            match digests.checked_task(&ctx.root, stack, task, options.prepared, || run_task(ctx, task, options.clean_env, init)) {
                Ok(result) => {
                    completed.push(CompletedTask { task: task.clone(), digest: digests.tasks[task].clone() });
                    outcome.ran.push(task.clone());
                    let marker = Marker { data_dir: identity.clone(), checkout: None, status: "failed".into(), digest: digest.clone(), completed: completed.clone(), failed_task: None, source: "up".into(), at: now() };
                    if completed.len() < list.len() {
                        set_marker(marker_state, &ctx.root, service, Some(marker)).map_err(|e| progress(report, "init", e, None))?;
                    }
                    report.steps.push(json!({ "step": "init", "status": "ok", "detail": {
                        "service": service, "task": task, "exit_code": result["exit_code"], "secs": started.elapsed().as_secs()
                    } }));
                }
                Err(failure) => {
                    let (e, result) = *failure;
                    let marker = Marker { data_dir: identity.clone(), checkout: None, status: "failed".into(), digest: digest.clone(), completed: completed.clone(), failed_task: Some(task.clone()), source: "up".into(), at: now() };
                    let recorded = set_marker(marker_state, &ctx.root, service, Some(marker));
                    outcome.status = InitState::Failed;
                    report.init.insert(service.clone(), outcome);
                    let mut e = e.with_detail(json!({ "service": service, "task": task, "completed": completed.iter().map(|c| &c.task).collect::<Vec<_>>() }));
                    if let Some(result) = result {
                        e = e.with_detail(json!({ "exit_code": result["exit_code"], "stdout": tail(&result["stdout"]), "stderr": tail(&result["stderr"]) }));
                    }
                    if let Err(r) = recorded {
                        e = e.with_detail(json!({ "marker_error": r.to_string() }));
                    }
                    let step = if e.code == "snapshot_failed" { "prepared" } else { "init" };
                    return Err(progress(report, step, e, Some(service)));
                }
            }
        }
        let marker = Marker { data_dir: identity, checkout: None, status: "done".into(), digest: digest.clone(), completed, failed_task: None, source: "up".into(), at: now() };
        set_marker(marker_state, &ctx.root, service, Some(marker)).map_err(|e| progress(report, "init", e, None))?;
        outcome.status = InitState::Done;
        report.init.insert(service.clone(), outcome);
    }
    if has_inputs {
        let current = Digests::read(&ctx.root, stack, &services).map_err(|e| progress(report, "init", e, None))?;
        for (service, outcome) in &mut report.init {
            if outcome.status == InitState::Done && current.lists[service] != digests.lists[service] {
                outcome.status = InitState::Stale;
                report.warnings.push(format!("init: {service}: inputs changed during startup; check them before running `stack up --reinit {service}`"));
            }
        }
    }
    Ok(())
}

/// The last 4 KiB of a captured stream.
fn tail(v: &Value) -> Value {
    let s = v.as_str().unwrap_or_default();
    let mut start = s.len().saturating_sub(4096);
    while !s.is_char_boundary(start) {
        start += 1;
    }
    json!(&s[start..])
}

type TaskResult = std::result::Result<Value, Box<(StackError, Option<Value>)>>;

/// The compile whose definitions the marker records, and the services startup verified.
#[derive(Clone, Copy)]
pub(crate) struct Invocation<'a> {
    stack: &'a Composed,
    pub(crate) services: &'a [String],
    pub(crate) build: Option<&'a crate::snapshot::prepared::Build>,
}

impl Invocation<'_> {
    /// Compare the very compile that supplies the command, requirements and grants.
    pub(crate) fn check(&self, task: &str, planned: &Composed) -> Result<()> {
        if self.stack.tasks[task].value != planned.tasks[task].value
            || self.stack.templates.tasks.get(task) != planned.templates.tasks.get(task) {
            return Err(StackError::new("init_failed", "the task definition changed during startup. Stack left the task incomplete"));
        }
        Ok(())
    }
}

/// One init task, exactly as `stack run <task>` runs it (captured, with its declared secrets),
/// within what is left of `up`'s deadline. On failure, the error and the captured result.
fn run_task(ctx: &Ctx, task: &str, clean_env: bool, init: Invocation<'_>) -> TaskResult {
    let remaining = crate::process::deadline().map_or(session::DEFAULT_STARTUP_TIMEOUT, |d| d.saturating_duration_since(Instant::now()));
    if remaining.is_zero() {
        return Err(Box::new((StackError::new("timed_out", format!("no time left to run init task '{task}'")), None)));
    }
    let failed = |e: StackError| {
        let message = format!("init task '{task}' could not start: {}", e.message);
        Box::new((StackError::new("init_failed", message).hint(retry_hint(task)).with_detail(json!({ "cause": e })), None))
    };
    let mut plan = session::Prepare { clean_env, ..Default::default() }.init_task(ctx, task, init).map_err(failed)?;
    let (result, _) = crate::run::run_and_finish(ctx, &mut plan, remaining.max(Duration::from_secs(1)), "raise `stack up --timeout`").map_err(failed)?;
    if result["timed_out"] == true {
        return Err(Box::new((StackError::new("timed_out", format!("init task '{task}' did not finish before `up`'s deadline")), Some(result))));
    }
    if result["exit_code"] != 0 {
        let code = result["exit_code"].clone();
        return Err(Box::new((StackError::new("init_failed", format!("init task '{task}' exited with {code}")).hint(retry_hint(task)), Some(result))));
    }
    Ok(result)
}

fn retry_hint(task: &str) -> String {
    format!("services are still running; fix the task, then `stack up` resumes from '{task}' (`stack run {task}` runs it by hand, `stack up --no-init` skips init)")
}

/// `err` with `up`'s progress record attached, as `up` reports every failure after its
/// steps begin: services verified and stay running.
fn progress(report: &session::UpReport, step: &str, err: StackError, service: Option<&String>) -> StackError {
    let mut steps = report.steps.clone();
    let mut failed = json!({ "step": step, "status": "failed", "code": err.code });
    if let Some(service) = service {
        failed["service"] = json!(service);
    }
    steps.push(failed);
    err.with_detail(json!({ "steps": steps, "retry_safe": true, "changed": true }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marker(data_dir: Option<DirIdentity>) -> Marker {
        Marker { data_dir, checkout: None, status: "done".into(), digest: "d".into(), completed: Vec::new(), failed_task: None, source: "up".into(), at: 0 }
    }

    #[test]
    fn task_and_list_without_inputs_keep_their_original_digests() {
        let project = toml::from_str("[services.db]\nrun='db'\ninit=['migrate']\n[tasks.migrate]\nrun='go'\nservices=['db']").unwrap();
        let stack = crate::compose::compose(&[], &project).unwrap();
        let digests = Digests::read(Path::new("/unused"), &stack, stack.services.keys()).unwrap();
        assert_eq!(digests.tasks["migrate"], "e853d2ef0ba220cd");
        assert_eq!(digests.lists["db"], "64e5f54092d9a877");
    }

    #[test]
    fn markers_follow_a_moved_checkout_and_its_moved_data() {
        let state = tempfile::tempdir().unwrap();
        let (old, new) = (Path::new("/work/old"), Path::new("/work/new"));
        let dir = |path: &str| DirIdentity { location: path.into(), identity: [1, 2], created: None };
        set_marker(state.path(), old, "db", Some(marker(Some(dir("/data/old/db"))))).unwrap();
        set_marker(state.path(), old, "worker", Some(marker(None))).unwrap();
        set_marker(state.path(), new, "worker", Some(marker(DirIdentity::of(state.path())))).unwrap();
        rekey(state.path(), old, new, &[(PathBuf::from("/data/old/db"), PathBuf::from("/data/new/db"))]).unwrap();
        assert_eq!(read_markers(state.path(), old).unwrap()["db"].data_dir, Some(dir("/data/old/db")), "kept until the move is complete");
        let moved = read_markers(state.path(), new).unwrap();
        assert_eq!(moved["db"].data_dir, Some(dir("/data/new/db")));
        assert_eq!(moved["worker"].data_dir, None, "an earlier checkout's data is not that of a service without any");
        forget(state.path(), new, &["db".to_string()]).unwrap();
        assert_eq!(read_markers(state.path(), new).unwrap().keys().collect::<Vec<_>>(), ["db"]);
        forget(state.path(), new, &[]).unwrap();
        assert!(read_markers(state.path(), new).unwrap().is_empty());
        forget(state.path(), new, &[]).unwrap();
    }

    #[test]
    fn identities_tell_a_recreated_directory_apart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data");
        std::fs::create_dir(&path).unwrap();
        let first = DirIdentity::of(&path).unwrap();
        assert_eq!(first, DirIdentity::of(&path).unwrap());
        std::fs::rename(&path, dir.path().join("keep")).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert_ne!(first, DirIdentity::of(&path).unwrap());
        assert!(DirIdentity::of(&dir.path().join("missing")).is_none());
    }

    #[test]
    fn birth_time_distinguishes_a_reused_inode_and_legacy_markers_still_apply() {
        let legacy: DirIdentity = serde_json::from_value(json!({ "location": "/db", "identity": [1, 2] })).unwrap();
        let first = DirIdentity { created: Some(std::time::UNIX_EPOCH), ..legacy.clone() };
        let replacement = DirIdentity { created: Some(std::time::UNIX_EPOCH + Duration::from_nanos(1)), ..legacy.clone() };
        assert!(!first.matches(&replacement));
        assert!(legacy.matches(&first));
        assert!(first.matches(&legacy));
        assert!(!legacy.matches(&DirIdentity { identity: [1, 3], ..legacy.clone() }));
    }

    #[test]
    fn markers_apply_only_to_the_directory_they_describe() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data");
        std::fs::create_dir(&path).unwrap();
        let p = path.to_str().unwrap();
        let recorded = marker(DirIdentity::of(&path));
        assert!(applicable(Some(&recorded), Some(p)).is_some());
        assert!(applicable(Some(&recorded), None).is_none());
        assert!(applicable(Some(&recorded), Some(dir.path().to_str().unwrap())).is_none());
        let checkout = marker(None);
        assert!(applicable(Some(&checkout), None).is_some());
        assert!(applicable(Some(&checkout), Some(p)).is_none());
    }

    #[test]
    fn a_marker_without_data_is_dropped_only_for_a_directory_shown_to_be_another() {
        let (state, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        set_marker(state.path(), root.path(), "web", Some(marker(None))).unwrap();
        let recorded = read_markers(state.path(), root.path()).unwrap()["web"].clone();
        let Some(at) = recorded.checkout.clone() else { return };
        let ([dev, ino], born) = (at.identity, at.created.unwrap());
        let another = |identity, created| Marker { checkout: Some(DirIdentity { identity, created, ..at.clone() }), ..recorded.clone() }.of_another(root.path());
        assert!(!another([dev + 1, ino], Some(born)), "renumbered");
        assert!(!another([dev, ino], Some(born + Duration::from_secs(9))), "its timestamps were restored");
        assert!(!marker(None).of_another(root.path()), "an older record");
        assert!(another([dev, ino + 1], Some(born)), "another inode");
        assert!(another([dev, ino], Some(born - Duration::from_secs(9))), "recreated with the same inode");
    }
}
