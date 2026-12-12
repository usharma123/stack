//! The session commands on Stack's own runtime: `stack.lock` version 4, the store and an
//! environment composed in process (see [`crate::runtime`]); nothing here starts a provider.
//!
//! - **Targets.** Every tool and preset service the lock pins, except `system` and `path:`
//!   ones, is one store entry on this machine: its lock target for this machine's key. A
//!   machine whose C library cannot be told names no key and is `lock_outdated`; a recorded
//!   miss (the upstream has no build here) is `artifact_unlocked`, with no unverified download.
//! - **Leases.** A command leases every entry it uses ([`Store::lease`]) and keeps the leases
//!   in its plan, so `stack gc` leaves those entries alone while it runs.
//! - **One environment per pass.** A command composes its environment once from the entries it
//!   leased and verifies services against that environment once. A task whose tools are not
//!   all installed composes and verifies first from the entries that are, refuses there when a
//!   required service is down (before any download), installs what is missing, then composes
//!   and verifies again; only that second pass is used.

use super::{observed, unavailable_error, verify_session, Check, Ctx, Session};
use crate::error::{io_error, Result, StackError};
use crate::project::Report;
use crate::runtime::env::{self, Located};
use crate::runtime::lock::{Coverage, Lock, Pin, Target};
use crate::runtime::store::{self, Entry, Lease, Store};
pub(super) use crate::runtime::store::Check as Trust;
use crate::timing::Timings;
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The store this checkout's commands use.
pub(crate) fn store(ctx: &Ctx) -> Store {
    let store = Store::open(ctx.data.join("store"));
    match test_origin() {
        // Plain HTTP to loopback, and no redirect followed: nothing leaves this machine.
        Some(origin) => store.with_download_origin(origin),
        None => store,
    }
}

/// Debug builds only: `STACK_TEST_ARTIFACT_ORIGIN` (an `http://` loopback origin) serves every
/// artifact in place of the origin its lock names, over plain HTTP, so integration tests
/// download from a local fixture. Only downloads go there: store keys keep the lock's URLs.
/// Release builds never read it.
#[cfg(debug_assertions)]
fn test_origin() -> Option<url::Url> {
    let url = url::Url::parse(&std::env::var("STACK_TEST_ARTIFACT_ORIGIN").ok()?).ok()?;
    let loopback = matches!(url.host(), Some(url::Host::Ipv4(ip)) if ip.is_loopback()) || url.host_str() == Some("localhost");
    (url.scheme() == "http" && loopback).then_some(url)
}

#[cfg(not(debug_assertions))]
fn test_origin() -> Option<url::Url> {
    None
}

/// One tool or preset release selected for this host.
struct Release<'a> {
    name: &'a str,
    service: bool,
    request: store::Request,
    target: &'a Target,
    entry: Option<Entry>,
}

impl Release<'_> {
    fn label(&self) -> String {
        format!("{}@{}", self.request.tool, self.request.version)
    }

    fn json(&self) -> Value {
        json!({ "tool": self.request.tool, "version": self.request.version })
    }
}

/// The lock a native compile checked.
fn lock(report: &Report) -> Result<&Lock> {
    report.native_lock.as_ref().ok_or_else(|| StackError::new("lock_outdated", "stack.lock does not exist").hint("run `stack compile` and commit stack.lock"))
}

/// Every store entry the stack uses on this machine (see the module documentation), in the
/// lock's order: tools, then preset services.
fn needed(report: &Report) -> Result<Vec<Release<'_>>> {
    let lock = lock(report)?;
    let host = &report.host;
    let pins: Vec<(&Pin, bool)> = lock
        .tools
        .iter()
        .filter(|p| report.stack.tools.contains_key(&p.name))
        .map(|p| (p, false))
        .chain(lock.services.iter().filter(|p| report.stack.services.contains_key(&p.name)).map(|p| (p, true)))
        .filter(|(p, _)| !p.is_local())
        .collect();
    if pins.is_empty() {
        return Ok(Vec::new());
    }
    if let Some(e) = crate::runtime::compile::undetermined_host(host, &pins.iter().map(|(p, _)| *p).collect::<Vec<_>>()) {
        return Err(e);
    }
    let mut out = Vec::new();
    let mut misses = Vec::new();
    let mut unresolved = Vec::new();
    for (pin, service) in pins {
        let key = crate::runtime::compile::host_key(pin, host);
        match pin.coverage(&key) {
            Coverage::Locked(target) => out.push(Release { name: &pin.name, service, request: store::request_for(pin, target), target, entry: None }),
            Coverage::Missing => misses.push(json!({ "name": pin.name, "version": pin.resolved, "platform": key, "state": "missing" })),
            Coverage::NotLocked => unresolved.push(json!({ "name": pin.name, "platforms": [key] })),
        }
    }
    if !unresolved.is_empty() {
        return Err(StackError::new("lock_outdated", format!("stack.lock was not resolved for every platform {} pin(s) need", unresolved.len()))
            .hint("run `stack compile` and commit stack.lock")
            .details(unresolved));
    }
    if !misses.is_empty() {
        return Err(StackError::new("artifact_unlocked", format!("{} pinned release(s) have no build for this machine, and Stack installs only verified builds", misses.len()))
            .hint("pin a release that builds for this machine, or use `system` or `path:` for that tool in stack.toml")
            .details(misses));
    }
    Ok(out)
}

/// The releases a command selected and leased. A task can check its service
/// requirements before filling the missing rows. Service launches need every row.
pub(super) struct Releases<'a> {
    ctx: &'a Ctx,
    report: &'a Report,
    store: Store,
    rows: Vec<Release<'a>>,
    leases: Vec<Lease>,
}

impl<'a> Releases<'a> {
    pub(super) fn lookup(ctx: &'a Ctx, report: &'a Report, trust: Trust) -> Result<Self> {
        let mut rows = needed(report)?;
        let store = store(ctx);
        let mut leases = Vec::with_capacity(rows.len());
        for row in &mut rows {
            if let Some((entry, lease)) = store.lease(&row.request, trust)? {
                row.entry = Some(entry);
                leases.push(lease);
            }
        }
        Ok(Self { ctx, report, store, rows, leases })
    }

    fn require_installed(&self, hint: &str) -> Result<()> {
        let missing: Vec<_> = self.rows.iter().filter(|r| r.entry.is_none()).collect();
        if missing.is_empty() {
            return Ok(());
        }
        let names: Vec<String> = missing.iter().map(|r| r.label()).collect();
        Err(StackError::new("tools_not_installed", format!("pinned release(s) not installed: {}", names.join(", ")))
            .hint(hint)
            .details(missing.iter().map(|r| r.json()).collect()))
    }

    fn install_missing(&mut self, trust: Trust) -> Result<Vec<String>> {
        let mut installed = Vec::new();
        for row in self.rows.iter_mut().filter(|r| r.entry.is_none()) {
            self.store.install(&row.request, trust)?;
            let (entry, lease) = self.store.lease(&row.request, Trust::Lookup)?.ok_or_else(|| {
                StackError::new("store_failed", format!("{} was installed into Stack's store and is gone again", row.label())).hint("run `stack install` again")
            })?;
            row.entry = Some(entry);
            self.leases.push(lease);
            installed.push(row.label());
        }
        Ok(installed)
    }

    /// A missing row contributes no paths or variables during a task's initial checks.
    fn compose(&self) -> Result<IndexMap<String, String>> {
        let (ctx, report) = (self.ctx, self.report);
        let mut tools = BTreeMap::new();
        let mut services = BTreeMap::new();
        for row in &self.rows {
            let located = match &row.entry {
                Some(entry) => Located::new(entry, row.target),
                None => Located { dir: PathBuf::new(), bin: Vec::new(), env: BTreeMap::new() },
            };
            let entries = if row.service { &mut services } else { &mut tools };
            entries.insert(row.name.to_string(), located);
        }
        let caller = caller_path();
        env::compose_env(&env::Input {
            root: &ctx.root,
            state: &ctx.state,
            stack: &report.stack,
            lock: lock(report)?,
            tools: &tools,
            services: &services,
            ports: &report.ports,
            secondary_ports: &report.secondary_ports,
            identities: &report.identities,
            caller_path: caller.as_deref(),
        })
    }

    pub(super) fn service_env(&self) -> Result<ServiceEnv<'_>> {
        self.require_installed("run `stack install` in this checkout, then retry")?;
        let env = self.compose()?;
        let slots = self.rows.iter().filter_map(|row| {
            let entry = row.entry.as_ref()?;
            Some(Slot {
                name: row.name.to_owned(),
                service: row.service,
                located: Located::new(entry, row.target),
                target: self.store.lease_target(entry),
            })
        }).collect();
        let local = lock(self.report)?.tools.iter()
            .filter(|p| self.report.stack.tools.contains_key(&p.name) && p.kind == Some(crate::runtime::lock::Kind::Path))
            .filter_map(|p| {
                let dir = self.ctx.root.join(p.path.as_deref()?);
                let bin = dir.join("bin");
                Some((p.name.clone(), if bin.is_dir() { bin } else { dir }))
            }).collect();
        Ok(ServiceEnv { releases: self, env, slots, local })
    }
}

/// The caller's `PATH`, keeping only entries that are UTF-8 text: one that is not cannot be
/// written into the command's environment, and is left out rather than failing the command.
/// An empty entry (the current directory) is left out too, and `None` when nothing is left:
/// the command's `PATH` then has no caller component at all.
fn caller_path() -> Option<OsString> {
    let path = std::env::var_os("PATH")?;
    let kept: Vec<PathBuf> = std::env::split_paths(&path).filter(|p| p.to_str().is_some_and(|s| !s.is_empty())).collect();
    if kept.is_empty() {
        return None;
    }
    std::env::join_paths(kept).ok()
}

/// A read-only operation such as status can report on a partially installed checkout.
pub(super) fn environment(ctx: &Ctx, report: &Report) -> Result<IndexMap<String, String>> {
    Releases::lookup(ctx, report, Trust::Lookup)?.compose()
}

/// One store entry a service environment put on `PATH`: whose it is and where it is.
struct Slot {
    /// The tool's name, or the preset service's.
    name: String,
    service: bool,
    located: Located,
    target: store::LeaseTarget,
}

/// The environment `up`, `restart` and `install` give the supervisor's services: [`environment`]
/// with the entries it was composed from, leased until this is dropped, so a service's own
/// release can be put first on its `PATH` ([`ServiceEnv::preset_path`]) and the entries left on
/// its `PATH` named for the supervisor to lease ([`ServiceEnv::leases_on`]). The caller holds it
/// until the supervisor holds its own leases.
pub(super) struct ServiceEnv<'a> {
    releases: &'a Releases<'a>,
    pub env: IndexMap<String, String>,
    slots: Vec<Slot>,
    /// A `path:` tool's directory on `PATH`, by tool name.
    local: Vec<(String, PathBuf)>,
}

impl ServiceEnv<'_> {
    /// A setup or a dependency may have created a local bin directory. The
    /// immutable releases stay leased across every wave.
    pub(super) fn refresh_local(&mut self) -> Result<()> {
        if !self.local.is_empty() {
            *self = self.releases.service_env()?;
        }
        Ok(())
    }

    /// `path` (preset service `service`'s `PATH`) with its own release's `bin` directories first
    /// and no other release of its tool anywhere: not the stack's `[tools]` entry of that tool
    /// (a `path:` one included), not another service's (see [`env::service_path`]).
    /// `tools_not_installed` when its release is not installed.
    pub(super) fn preset_path(&self, service: &str, path: &str) -> Result<String> {
        let own = self.slots.iter().find(|s| s.service && s.name == service).ok_or_else(|| {
            StackError::new("tools_not_installed", format!("the release services.{service} runs is not installed in Stack's store")).hint("run `stack install`, then `stack up`")
        })?;
        let local: Vec<Located> = self
            .local
            .iter()
            .filter(|(name, _)| *name == own.target.tool)
            .map(|(_, dir)| Located { dir: dir.clone(), bin: vec![dir.clone()], env: BTreeMap::new() })
            .collect();
        let others: Vec<&Located> = self.slots.iter().filter(|s| s.target.tool == own.target.tool && s.located.dir != own.located.dir).map(|s| &s.located).chain(&local).collect();
        env::service_path(std::ffi::OsStr::new(path), &own.located, &others)
    }

    /// The first `bin` directory of the store entry preset service `service` runs, which its
    /// programs are run from ([`crate::supervisor::BIN_ARG`]).
    pub(super) fn own_bin(&self, service: &str) -> Option<PathBuf> {
        self.slots.iter().find(|s| s.service && s.name == service)?.located.bin.first().map(|b| b.components().collect())
    }

    /// The store entries with a `bin` directory on `path` (a service's final `PATH`), each once:
    /// what the supervisor leases while that service runs.
    pub(super) fn leases_on(&self, path: &str) -> Vec<store::LeaseTarget> {
        let on: BTreeSet<PathBuf> = std::env::split_paths(path).map(|p| p.components().collect()).collect();
        let targets: BTreeSet<store::LeaseTarget> =
            self.slots.iter().filter(|s| s.located.bin.iter().any(|b| on.contains(&b.components().collect::<PathBuf>()))).map(|s| s.target.clone()).collect();
        targets.into_iter().collect()
    }
}

/// What [`provide`] gives a planned command.
pub(super) struct Provided {
    pub env: IndexMap<String, String>,
    pub checks: Vec<Check>,
    /// Held while the command runs.
    pub leases: Vec<Lease>,
    /// Each leased entry's `bin` directories, by tool.
    pub bins: BTreeMap<String, Vec<PathBuf>>,
}

/// A command's (`task` false) or task's environment and service checks (see the module
/// documentation for the order). A command with missing entries is `tools_not_installed`.
pub(super) fn provide(ctx: &Ctx, report: &Report, task: bool, required: &[&String], session: Option<&Session>, timings: &mut Timings) -> Result<Provided> {
    let mut releases = Releases::lookup(ctx, report, Trust::Lookup)?;
    if !task {
        releases.require_installed("run `stack install`, or repeat with `stack exec --install` (MCP `install: true`); exec does not fall back to another release on PATH")?;
    }
    let observe = !report.stack.services.is_empty();
    let pass = |releases: &Releases<'_>, timings: &mut Timings| -> Result<(IndexMap<String, String>, Vec<Check>)> {
        let env = releases.compose()?;
        timings.mark("env");
        let checks = if observe {
            let statuses = observed(ctx, report, session);
            let checks = verify_session(ctx, report, &env, &statuses, session, timings);
            timings.mark("verify");
            checks
        } else {
            Vec::new()
        };
        if let Some(e) = unavailable_error(&checks, required) {
            return Err(e);
        }
        Ok((env, checks))
    };
    // Before anything is downloaded: a task refused for a required service that is down
    // installs nothing.
    let (mut env, mut checks) = pass(&releases, timings)?;
    if task && !releases.install_missing(Trust::Lookup)?.is_empty() {
        timings.mark("install");
        (env, checks) = pass(&releases, timings)?;
    }
    let bins = releases.rows.into_iter().filter_map(|r| Some((r.request.tool, r.entry?.bin))).collect();
    Ok(Provided { env, checks, leases: releases.leases, bins })
}

/// Whether any entry the stack uses is not installed (`exec --install`).
pub(super) fn any_missing(ctx: &Ctx, report: &Report) -> Result<Vec<String>> {
    let needed = needed(report)?;
    let store = store(ctx);
    let mut missing = Vec::new();
    for n in &needed {
        if store.lookup(&n.request)?.is_none() {
            missing.push(n.label());
        }
    }
    Ok(missing)
}

/// What `stack install` says it did on the native runtime: every download is checked, and an
/// entry already there as `trust` says.
fn boundary(trust: Trust) -> &'static str {
    match trust {
        Trust::Verify => "every artifact is checked against the size and SHA-256 stack.lock records before it is unpacked; an entry already in Stack's store is checked against its manifest",
        Trust::Lookup => "every artifact is checked against the size and SHA-256 stack.lock records before it is unpacked; an entry already in Stack's store is used as sealed (`stack install` checks it against its manifest)",
    }
}

/// The install step of `stack install` (`trust` [`Trust::Verify`]: an entry already there is
/// checked against its manifest) and of `up` ([`Trust::Lookup`]: used as sealed). Every
/// missing entry is installed, and each is leased once (its lease file touched) whichever it
/// was.
/// The entries' leases are returned, for the caller to hold until what it starts from them
/// holds its own (the supervisor, a Postgres template build).
pub(super) fn install<'a>(ctx: &'a Ctx, report: &'a Report, trust: Trust) -> Result<(Value, Releases<'a>)> {
    let mut releases = Releases::lookup(ctx, report, trust)?;
    let cached: Vec<String> = releases.rows.iter().filter(|r| r.entry.is_some()).map(Release::label).collect();
    let installed = releases.install_missing(trust)?;
    let lock = lock(report)?;
    let local: Vec<&String> = lock.tools.iter().filter(|p| p.is_local()).map(|p| &p.name).collect();
    let detail = json!({
        "runtime": "native",
        "installed": installed,
        "cached": cached,
        "local": local,
        "artifacts": report.artifact_policy.artifacts,
        "boundary": boundary(trust),
    });
    Ok((detail, releases))
}

// ---- gc ----

/// What `stack gc` did with Stack's store, or would do (`dry_run`).
#[derive(Debug, Serialize)]
pub struct StoreGc {
    pub dry_run: bool,
    /// Entries removed; in a dry run, those a pass would remove if no command held them.
    pub removed: Vec<String>,
    /// How many entries were kept.
    pub kept: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub held_back: Option<String>,
    /// Dead stages and trash swept.
    #[serde(skip_serializing_if = "super::is_zero")]
    pub swept: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Every checkout Stack knows on this machine: its session records, port reservations and
/// data records.
fn known_checkouts(state: &Path) -> (BTreeMap<PathBuf, crate::checkout::Recorded>, Vec<String>) {
    let mut out: BTreeMap<PathBuf, crate::checkout::Recorded> = BTreeMap::new();
    let mut unavailable = Vec::new();
    let indexes = session_indexes(state).unwrap_or_else(|why| {
        unavailable.push(format!("session records: {why}"));
        Vec::new()
    });
    for index in indexes {
        match super::gc_pass::readable_session(state, &index) {
            Ok(Ok(Some(session))) => match super::checkout_state(&session) {
                super::CheckoutState::Present => {
                    out.entry(session.project.clone()).or_default();
                }
                super::CheckoutState::Gone(_) => {}
                super::CheckoutState::Unavailable(why) => unavailable.push(format!("{}: {why}", session.project.display())),
            },
            Ok(Ok(None)) => {}
            Ok(Err((checkout, e))) => unavailable.push(format!("{}: {}", checkout.display(), e.message)),
            Err(e) => unavailable.push(format!("{}: {}", index.display(), e.message)),
        }
    }
    match crate::ports::all(state) {
        Ok(reservations) => {
            for r in reservations {
                out.entry(r.project.clone()).or_insert(r.project_at.clone());
            }
        }
        Err(e) => unavailable.push(format!("port reservations: {}", e.message)),
    }
    match crate::datadirs::entries(state) {
        Ok(entries) => {
            for e in entries {
                out.entry(e.project.clone()).or_insert(e.project_at.clone());
            }
        }
        Err(e) => unavailable.push(format!("data records: {}", e.message)),
    }
    (out, unavailable)
}

/// The store entries `root`'s lock references, on every platform it pins: none when the
/// checkout has no lock, or a valid version 1 to 3 lock (neither can name a store entry). A
/// lock that cannot be read, or is not a valid version 1 to 4 lock, is an error: what it
/// references is not known.
fn referenced_by(store: &Store, root: &Path, into: &mut BTreeSet<store::EntryName>) -> std::result::Result<(), String> {
    let path = root.join(crate::lock::LOCK_FILE);
    let text = match std::fs::read(&path) {
        Ok(bytes) => String::from_utf8(bytes).map_err(|_| format!("{} is not UTF-8 text", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(io_error(path.display(), e).message),
    };
    let table: toml::Table = toml::from_str(&text).map_err(|e| format!("{}: {}", path.display(), e.message()))?;
    match table.get("version").and_then(toml::Value::as_integer) {
        Some(v) if v == i64::from(crate::runtime::lock::VERSION) => {}
        Some(1..=3) => return crate::lock::parse(&text).map(drop).map_err(|e| format!("{}: {}", path.display(), e.message)),
        _ => return Err(format!("{} is not a stack.lock of version 1 to {}", path.display(), crate::runtime::lock::VERSION)),
    }
    let lock = crate::runtime::lock::from_table(table).map_err(|e| format!("{}: {e}", path.display()))?;
    for pin in lock.tools.iter().chain(&lock.services).filter(|p| !p.is_local()) {
        for target in &pin.targets {
            into.insert(store.name(&store::request_for(pin, target)).map_err(|e| e.message)?);
        }
    }
    Ok(())
}

/// The session index files under `state`: none when there is no `sessions` directory, an error
/// when it (or an entry of it) cannot be read.
fn session_indexes(state: &Path) -> std::result::Result<Vec<PathBuf>, String> {
    let dir = state.join("sessions");
    let listed = match std::fs::read_dir(&dir) {
        Ok(listed) => listed,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io_error(dir.display(), e).message),
    };
    let mut paths = Vec::new();
    for entry in listed {
        let path = entry.map_err(|e| io_error(dir.display(), e).message)?.path();
        if path.extension().and_then(|e| e.to_str()) == Some("json") {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
}

/// `stack gc` of Stack's store: the entries no known checkout's lock references, unused for
/// [`store::UNUSED`] and held by no command, removed; none at all while some known checkout
/// cannot be reached or its lock read.
pub(super) fn collect(state: &Path, data: &Path, dry_run: bool) -> Result<StoreGc> {
    let store = store(&Ctx { root: PathBuf::new(), cache: PathBuf::new(), state: state.to_path_buf(), data: data.to_path_buf() });
    let (checkouts, mut unavailable) = known_checkouts(state);
    let mut referenced = BTreeSet::new();
    for (root, recorded) in &checkouts {
        match crate::checkout::presence(root, recorded) {
            crate::checkout::Presence::Absent => {}
            crate::checkout::Presence::Unknown(why) => unavailable.push(format!("{}: {why}", root.display())),
            crate::checkout::Presence::Present => {
                if let Err(why) = referenced_by(&store, root, &mut referenced) {
                    unavailable.push(why);
                }
            }
        }
    }
    let collection = store.collect(&store::Collect { referenced: &referenced, unavailable, dry_run })?;
    let name = |l: &store::Listed| format!("{}/{}/{}", l.tool, l.version, l.name);
    Ok(StoreGc {
        dry_run,
        removed: collection.removed.iter().map(name).collect(),
        kept: collection.kept.len(),
        held_back: collection.held_back,
        swept: collection.swept,
        warnings: collection.sweep_failed,
    })
}
