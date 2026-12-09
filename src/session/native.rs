//! The session commands on Stack's own runtime: `stack.lock` version 4, the store and an
//! environment composed in process (see [`crate::runtime`]). Selected per process
//! ([`crate::runtime::Mode`]) and carried by [`Ctx::runtime`]; nothing here starts a provider.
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
use crate::runtime::platform::Host;
use crate::runtime::store::{self, Entry, Lease, Store};
pub(super) use crate::runtime::store::Check as Trust;
use crate::timing::Timings;
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The locked compile of a session command (`mode` frozen), checked by `preflight` before
/// anything is written. The caller holds the project lock when `write` is set.
pub(super) fn compile(ctx: &Ctx, write: bool, preflight: crate::runtime::compile::Preflight) -> Result<Report> {
    let live = crate::runtime::resolve::Live::default();
    let native = crate::runtime::compile::Native { fetch: &live, host: Host::current(), data: ctx.data.clone() };
    crate::runtime::compile::compile_checked(&ctx.options(write), &native, preflight)
}

/// The store this checkout's commands use.
pub(super) fn store(ctx: &Ctx) -> Store {
    let store = Store::open(ctx.data.join("store"));
    match test_origin() {
        // Plain HTTP to loopback, and no redirect followed: nothing leaves this machine.
        Some(_) => store.with_download_config(crate::runtime::fetch::config(store::DOWNLOAD_TIMEOUT).https_only(false).proxy(None).max_redirects(0).build()),
        None => store,
    }
}

/// Debug builds only: `STACK_TEST_ARTIFACT_ORIGIN` (an `http://` loopback origin) serves every
/// artifact in place of the origin its lock names, over plain HTTP, so integration tests
/// download from a local fixture. Release builds never read it.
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

/// The store request for `pin` (a tool, or a service's tool) built for `target`.
fn request(pin: &Pin, target: &Target) -> store::Request {
    let origin = test_origin();
    store::Request {
        tool: pin.tool.clone().unwrap_or_else(|| pin.name.clone()),
        version: pin.resolved.clone(),
        platform: target.platform.clone(),
        bin: target.bin.clone(),
        artifacts: target
            .artifacts
            .iter()
            .map(|a| {
                let mut artifact = a.store();
                if let Some(origin) = &origin {
                    if let Ok(mut url) = url::Url::parse(&artifact.url) {
                        let _ = url.set_scheme(origin.scheme());
                        let _ = url.set_host(origin.host_str());
                        let _ = url.set_port(origin.port());
                        artifact.url = url.to_string();
                    }
                }
                artifact
            })
            .collect(),
    }
}

/// One store entry a command in this checkout uses on this machine.
pub(super) struct Needed {
    /// The tool's name, or the preset service's.
    pub name: String,
    pub service: bool,
    pub request: store::Request,
    pub target: Target,
}

impl Needed {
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
pub(super) fn needed(report: &Report) -> Result<Vec<Needed>> {
    let lock = lock(report)?;
    let host = report.host.clone().unwrap_or_else(Host::current);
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
    if let Some(e) = crate::runtime::compile::undetermined_host(&host, &pins.iter().map(|(p, _)| *p).collect::<Vec<_>>()) {
        return Err(e);
    }
    let mut out = Vec::new();
    let mut misses = Vec::new();
    let mut unresolved = Vec::new();
    for (pin, service) in pins {
        let key = crate::runtime::compile::host_key(pin, &host);
        match pin.coverage(&key) {
            Coverage::Locked(target) => out.push(Needed { name: pin.name.clone(), service, request: request(pin, target), target: target.clone() }),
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

/// What a command leased: each entry it found, by its index in [`needed`], and the leases.
#[derive(Default)]
pub(super) struct Leased {
    pub entries: BTreeMap<usize, Entry>,
    pub leases: Vec<Lease>,
}

impl Leased {
    fn missing<'a>(&self, needed: &'a [Needed]) -> Vec<&'a Needed> {
        needed.iter().enumerate().filter(|(i, _)| !self.entries.contains_key(i)).map(|(_, n)| n).collect()
    }
}

/// Leases every entry of `needed` that is installed, checked as `trust` says.
fn lease_present(store: &Store, needed: &[Needed], trust: Trust) -> Result<Leased> {
    let mut leased = Leased::default();
    for (i, n) in needed.iter().enumerate() {
        if let Some((entry, lease)) = store.lease(&n.request, trust)? {
            leased.entries.insert(i, entry);
            leased.leases.push(lease);
        }
    }
    Ok(leased)
}

/// Installs entry `i` of `needed`, then leases it.
fn install_one(store: &Store, needed: &[Needed], i: usize, trust: Trust, leased: &mut Leased) -> Result<()> {
    let n = &needed[i];
    store.install(&n.request, trust)?;
    let (entry, lease) = store.lease(&n.request, Trust::Lookup)?.ok_or_else(|| {
        StackError::new("store_failed", format!("{} was installed into Stack's store and is gone again", n.label())).hint("run `stack install` again")
    })?;
    leased.entries.insert(i, entry);
    leased.leases.push(lease);
    Ok(())
}

/// `tools_not_installed` naming `missing`. Nothing is installed here.
pub(super) fn not_installed(missing: &[&Needed]) -> StackError {
    let names: Vec<String> = missing.iter().map(|n| n.label()).collect();
    StackError::new("tools_not_installed", format!("pinned release(s) not installed: {}", names.join(", ")))
        .hint("run `stack install`, or repeat with `stack exec --install` (MCP `install: true`); exec does not fall back to another release on PATH")
        .details(missing.iter().map(|n| n.json()).collect())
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

/// The command environment from what `leased` holds; an entry not leased puts nothing on
/// `PATH` and sets nothing.
fn compose(ctx: &Ctx, report: &Report, needed: &[Needed], leased: &Leased) -> Result<IndexMap<String, String>> {
    let mut tools = BTreeMap::new();
    let mut services = BTreeMap::new();
    for (i, n) in needed.iter().enumerate() {
        let located = match leased.entries.get(&i) {
            Some(entry) => Located::new(entry, &n.target),
            None => Located { dir: PathBuf::new(), bin: Vec::new(), env: BTreeMap::new() },
        };
        if n.service { services.insert(n.name.clone(), located) } else { tools.insert(n.name.clone(), located) };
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

/// The environment of this checkout's services and commands now, for what reads it without
/// running a command (`up` once it installed everything, `status`), from the entries that are
/// installed; nothing is kept leased.
pub(super) fn environment(ctx: &Ctx, report: &Report) -> Result<IndexMap<String, String>> {
    let needed = needed(report)?;
    let leased = lease_present(&store(ctx), &needed, Trust::Lookup)?;
    compose(ctx, report, &needed, &leased)
}

/// One store entry a service environment put on `PATH`: whose it is and where it is.
struct Slot {
    /// The tool's name, or the preset service's.
    name: String,
    service: bool,
    /// The catalog tool the entry is a release of.
    tool: String,
    located: Located,
    target: store::LeaseTarget,
}

/// The environment `up`, `restart` and `install` give the supervisor's services: [`environment`]
/// with the entries it was composed from, leased until this is dropped, so a service's own
/// release can be put first on its `PATH` ([`ServiceEnv::preset_path`]) and the entries left on
/// its `PATH` named for the supervisor to lease ([`ServiceEnv::leases_on`]). The caller holds it
/// until the supervisor holds its own leases.
pub(super) struct ServiceEnv {
    pub env: IndexMap<String, String>,
    slots: Vec<Slot>,
    /// A `path:` tool's directory on `PATH`, by tool name.
    local: Vec<(String, PathBuf)>,
    _leases: Vec<Lease>,
}

/// [`ServiceEnv`] from the entries that are installed now.
pub(super) fn service_environment(ctx: &Ctx, report: &Report) -> Result<ServiceEnv> {
    let needed = needed(report)?;
    let store = store(ctx);
    let leased = lease_present(&store, &needed, Trust::Lookup)?;
    let env = compose(ctx, report, &needed, &leased)?;
    let slots = needed
        .iter()
        .enumerate()
        .filter_map(|(i, n)| {
            let entry = leased.entries.get(&i)?;
            Some(Slot { name: n.name.clone(), service: n.service, tool: n.request.tool.clone(), located: Located::new(entry, &n.target), target: store.lease_target(entry) })
        })
        .collect();
    let local = lock(report)?
        .tools
        .iter()
        .filter(|p| report.stack.tools.contains_key(&p.name) && p.kind == Some(crate::runtime::lock::Kind::Path))
        .filter_map(|p| {
            let dir = ctx.root.join(p.path.as_deref()?);
            let bin = dir.join("bin");
            Some((p.name.clone(), if bin.is_dir() { bin } else { dir }))
        })
        .collect();
    Ok(ServiceEnv { env, slots, local, _leases: leased.leases })
}

impl ServiceEnv {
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
            .filter(|(name, _)| *name == own.tool)
            .map(|(_, dir)| Located { dir: dir.clone(), bin: vec![dir.clone()], env: BTreeMap::new() })
            .collect();
        let others: Vec<&Located> = self.slots.iter().filter(|s| s.tool == own.tool && s.located.dir != own.located.dir).map(|s| &s.located).chain(&local).collect();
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
    let needed = needed(report)?;
    let store = store(ctx);
    let mut leased = lease_present(&store, &needed, Trust::Lookup)?;
    let missing: Vec<usize> = (0..needed.len()).filter(|i| !leased.entries.contains_key(i)).collect();
    if !task && !missing.is_empty() {
        return Err(not_installed(&leased.missing(&needed)));
    }
    let observe = !report.stack.services.is_empty();
    let pass = |leased: &Leased, timings: &mut Timings| -> Result<(IndexMap<String, String>, Vec<Check>)> {
        let env = compose(ctx, report, &needed, leased)?;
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
    let (mut env, mut checks) = pass(&leased, timings)?;
    if !missing.is_empty() {
        for i in missing {
            install_one(&store, &needed, i, Trust::Lookup, &mut leased)?;
        }
        timings.mark("install");
        (env, checks) = pass(&leased, timings)?;
    }
    let bins = needed.iter().enumerate().filter_map(|(i, n)| Some((n.request.tool.clone(), leased.entries.get(&i)?.bin.clone()))).collect();
    Ok(Provided { env, checks, leases: leased.leases, bins })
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
pub(super) fn install(ctx: &Ctx, report: &Report, trust: Trust) -> Result<(Value, Vec<Lease>)> {
    let needed = needed(report)?;
    let store = store(ctx);
    let mut leased = lease_present(&store, &needed, trust)?;
    let cached: Vec<String> = leased.entries.keys().map(|i| needed[*i].label()).collect();
    let mut installed = Vec::new();
    for i in 0..needed.len() {
        if !leased.entries.contains_key(&i) {
            install_one(&store, &needed, i, trust, &mut leased)?;
            installed.push(needed[i].label());
        }
    }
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
    Ok((detail, leased.leases))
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
        Some(1..=3) => return crate::lock::read(root).map(drop).map_err(|e| format!("{}: {}", path.display(), e.message)),
        _ => return Err(format!("{} is not a stack.lock of version 1 to {}", path.display(), crate::runtime::lock::VERSION)),
    }
    let lock = crate::runtime::lock::parse(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    for pin in lock.tools.iter().chain(&lock.services).filter(|p| !p.is_local()) {
        for target in &pin.targets {
            into.insert(store.name(&request(pin, target)).map_err(|e| e.message)?);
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
    let store = store(&Ctx { root: PathBuf::new(), cache: PathBuf::new(), state: state.to_path_buf(), runtime: crate::runtime::Mode::Native, data: data.to_path_buf() });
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
