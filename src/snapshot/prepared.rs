//! Automatic snapshots have the same store, verification, recovery and removal
//! paths as named snapshots. Only the choice of generation and builder is new.

use super::*;
use crate::init_tasks::Digests;
use std::io;

/// The logical bytes of data one project's automatic builds may hold together.
pub(super) const BUDGET: u64 = 20 << 30;

fn checkout_lock(state: &Path, root: &Path) -> PathBuf {
    state.join("init").join(format!("{}.preparing", crate::state::project_key(root)))
}

pub(crate) fn active(ctx: &Ctx) -> Result<bool> {
    FileLock::writer_active(&checkout_lock(&ctx.state, &ctx.root))
}

pub(crate) fn busy() -> StackError {
    StackError::new("session_busy", "this checkout is building a prepared snapshot")
        .hint("wait for the prepared startup to finish, then retry")
}

pub(crate) fn require_idle(ctx: &Ctx) -> Result<()> {
    require_idle_at(&ctx.state, &ctx.root)
}

pub(crate) fn require_idle_at(state: &Path, root: &Path) -> Result<()> {
    if FileLock::writer_active(&checkout_lock(state, root))? { Err(busy()) } else { Ok(()) }
}

pub(crate) fn check(report: &Report) -> Result<()> {
    for (service, def) in &report.stack.services {
        let refuse = |why: String| StackError::new("init_invalid", format!("--prepared: {why}"))
            .hint("declare non-empty inputs for every init task and keep secrets out of reusable data, or omit --prepared");
        if !def.value.secrets.is_empty() {
            return Err(refuse(format!("service '{service}' has a secret grant")));
        }
        if let Some(list) = init_tasks::declared(&report.stack, service) {
            for task in list {
                let def = &report.stack.tasks[task].value;
                if !def.secrets.is_empty() {
                    return Err(refuse(format!("init task '{task}' has a secret grant")));
                }
                if def.inputs.is_empty() {
                    return Err(refuse(format!("init task '{task}' needs inputs under [tasks.{task}]")));
                }
            }
            if !preset(report, service).is_some_and(|p| SUPPORTED.contains(&p)) {
                return Err(StackError::new("snapshot_unsupported", format!("--prepared cannot restore init for '{service}'"))
                    .hint("only postgres and redis data can be prepared; omit --prepared for other init tasks"));
            }
        }
    }
    chosen(report, &[]).map(drop)
}

/// Init list digests include ordered task names, definitions and input hashes.
/// The service definitions (including setup), environment and tool order describe
/// what runs. The canonical lock pins bundles, binaries and artifacts, and the host
/// selects the build. Include runtime and policy changes, but never allocated ports,
/// paths substituted for {{project_root}} or {{bundle_dir}}, credentials or session IDs.
/// Like a migration itself, init must be deterministic given these declarations.
pub(crate) fn key(report: &Report, digests: &Digests) -> String {
    let stack = &report.stack;
    let env: IndexMap<_, _> = stack.env.iter().map(|(k, e)| (k, stack.templates.env.get(k).unwrap_or(&e.value))).collect();
    let services: IndexMap<_, _> = stack.services.iter().map(|(k, e)| (k, stack.templates.services.get(k).unwrap_or(e))).collect();
    let bundles: Vec<_> = report.bundles.iter().map(|b| (&b.name, &b.content_hash)).collect();
    let bundled_tasks: Vec<_> = stack.tasks.iter().filter(|(_, t)| t.origin.starts_with("bundle:")).map(|(name, _)| name).collect();
    let identity = json!({
        "format": 2, "stack": env!("CARGO_PKG_VERSION"), "provider": report.provider,
        "platform": report.host.name(), "bun": report.host.bun_key(),
        "lock": session::normalized_lock_digest(report.native_lock.as_ref()), "versions": report.versions,
        "bundles": bundles, "bundled_tasks": bundled_tasks, "tools": stack.tools, "env": env, "services": services,
        "security": report.security, "clean_env": report.clean_env, "init": digests.lists,
    });
    sha256_hex(identity.to_string().as_bytes())
}

/// A hit must be a complete, indexed generation for these exact services.
/// In particular, never take a missing marker as permission to run init on a copy.
fn matches(meta: &Meta, project: &ProjectId, services: &[String], report: &Report, digests: &Digests) -> bool {
    meta.project == project.id && meta.manifest_digest.is_some()
        && meta.services.keys().eq(services)
        && meta.services.iter().all(|(service, data)| {
            let expected = digests.lists.get(service);
            let state = if expected.is_some() { InitState::Done } else { InitState::None };
            data.init == state && data.init_digest.as_ref() == expected && data.init_resume.is_none()
                && locked_version(report, service).as_ref() == Some(&data.version)
        })
}

/// The key of the prepared build that filled data of `services`, each given with its data
/// directory, and which of them it filled: those with an init marker. `None` in doubt: when a
/// marker of this checkout names anything else, when a service that declares init has none for its
/// data, or when that build is no longer stored.
pub(crate) fn filled<'a>(ctx: &Ctx, report: &Report, services: impl Iterator<Item = (&'a String, &'a Path)>) -> Option<(String, Vec<&'a String>)> {
    let markers = init_tasks::read_markers(&ctx.state, &ctx.root).ok()?;
    let source = &markers.values().next()?.source;
    let marked = services.filter(|(service, _)| markers.contains_key(*service));
    let filled: Vec<_> = marked.map(|(service, dir)| init_tasks::applicable(markers.get(service), dir.to_str()).map(|_| service)).collect::<Option<_>>()?;
    let known = !filled.is_empty() && markers.values().all(|m| m.status == "done" && m.source == *source)
        && report.init.keys().all(|service| markers.contains_key(service));
    let name = source.strip_prefix("snapshot:").filter(|_| known)?;
    let key = lookup(&store(&ctx.state, &project_id_offline(&ctx.root)), name).ok()??.1.prepared_key?;
    Some((key, filled))
}

pub(crate) enum Decision {
    /// Drop the old compilation, including its installation and port checks.
    Restart,
    Existing,
    Hit { seed: Box<Seed>, replace: bool },
    Build(Box<Build>),
}

/// Installation and store/key locks can outlive an edit. Compare the entire
/// compiled declaration, including tasks and init lists deliberately omitted
/// from a running session's fingerprint, before using the new input bytes.
fn still_current(ctx: &Ctx, report: &Report) -> Result<bool> {
    let current = ctx.compile_locked(false)?;
    let declaration = |r: &Report| json!([
        r.lock_digest, r.stack, r.stack.templates, r.init, r.security,
        r.default_ttl_secs, r.skills_dir,
    ]);
    Ok(declaration(report) == declaration(&current))
}

/// Check again after potentially slow verification or a wait on the data
/// ledger. An edit can make a pending replacement unnecessary.
pub(crate) fn still_matches(ctx: &Ctx, report: &Report, digests: &Digests) -> Result<bool> {
    Ok(still_current(ctx, report)? && Digests::read(&ctx.root, &report.stack, digests.lists.keys())?.lists == digests.lists)
}

/// Both the last check before swapping and the last check before publication
/// must use the original environment policy and the current checkout.
pub(super) fn current_key(ctx: &Ctx, clean_env: bool) -> Result<String> {
    let mut report = ctx.compile_locked(false)?;
    report.clean_env |= clean_env;
    let inputs = Digests::read(&ctx.root, &report.stack, report.stack.services.keys())?;
    Ok(key(&report, &inputs))
}

/// A replacement miss runs the regular supervisor on empty, private data
/// directories. Its claims and init markers live here too. The original
/// directories and their records only change in the ordinary restore transaction.
pub(crate) struct Stage {
    pub(crate) data: Ctx,
    pub(crate) targets: Vec<DaemonStatus>,
}

fn staging_root(ctx: &Ctx) -> PathBuf {
    ctx.state.join("preparing").join(crate::state::project_key(&ctx.root))
}

pub(crate) fn staged(ctx: &Ctx, path: &Path) -> bool {
    path.starts_with(staging_root(ctx))
}

fn pending_file(ctx: &Ctx) -> PathBuf {
    ctx.state.join("init").join(format!("{}.staging.json", crate::state::project_key(&ctx.root)))
}

/// Written before a spec can refer to scratch data. Never removed on Drop.
#[derive(Serialize, Deserialize)]
pub(crate) struct Pending {
    dir: PathBuf,
    identity: [u64; 2],
    pub(crate) services: Vec<String>,
}

pub(crate) fn refuse_pending(ctx: &Ctx) -> Result<()> {
    if Pending::read(ctx)?.is_some() {
        return Err(StackError::new("session_stale", "a prepared replacement was interrupted")
            .hint("run `stack up` to stop the temporary databases and recover this checkout"));
    }
    Ok(())
}

impl Pending {
    pub(crate) fn read(ctx: &Ctx) -> Result<Option<Self>> {
        let file = pending_file(ctx);
        match fs::read(&file) {
            Ok(bytes) => serde_json::from_slice(&bytes).map(Some)
                .map_err(|e| StackError::new("state_invalid", format!("cannot read {}: {e}", file.display()))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io_error(file.display(), e)),
        }
    }

    /// Only after confirming the staged services stopped, under the project lock.
    pub(crate) fn clear_stopped(ctx: &Ctx) -> Result<()> {
        if let Some(pending) = Self::read(ctx)? {
            pending.clear(ctx)?;
        }
        Ok(())
    }

    /// Clear the exact stage whose services the caller stopped.
    pub(crate) fn clear(self, ctx: &Ctx) -> Result<()> {
        let root = staging_root(ctx);
        if self.dir.parent() != Some(root.as_path()) {
            return Err(StackError::new("state_invalid", "invalid prepared staging directory"));
        }
        let dir = root.canonicalize().map_err(|e| io_error(root.display(), e))?.join(self.dir.file_name().unwrap());
        match datadirs::remove_tree(&dir, self.identity) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_error(dir.display(), e)),
        }
        let file = pending_file(ctx);
        fs::remove_file(&file).map_err(|e| io_error(file.display(), e))
    }
}

impl Stage {
    fn new(ctx: &Ctx, services: &[String]) -> Result<Self> {
        let base = staging_root(ctx);
        fs::create_dir_all(&base).map_err(|e| io_error(base.display(), e))?;
        let fresh = tempfile::Builder::new().prefix("build-").tempdir_in(&base).map_err(|e| io_error(base.display(), e))?;
        let dir = fresh.path().to_owned();
        let identity = dir_at(&dir).ok_or_else(|| StackError::new("snapshot_failed", "prepared staging directory vanished"))?;
        write_json(&pending_file(ctx), &Pending { dir, identity, services: services.to_vec() })?;
        let data = Ctx { root: ctx.root.clone(), state: fresh.keep(), data: ctx.data.clone(), cache: ctx.cache.clone() };
        Ok(Self { data, targets: Vec::new() })
    }

    pub(crate) fn directory(&self, service: &str) -> PathBuf {
        crate::supervisor::new_data_dir(&self.data.state, &self.data.root, service)
    }
}

pub(crate) struct Build {
    _lock: FileLock,
    _checkout: FileLock,
    project: ProjectId,
    name: String,
    pub(crate) services: Vec<String>,
    pub(crate) stage: Option<Stage>,
    pub(super) key: String,
    pub(crate) clean_env: bool,
    /// The `origin` (see [`crate::supervisor::init_data`]) of every directory this build makes.
    pub(crate) origin: String,
}

/// Bound to the registered execution and carried through nested run and exec
/// calls. Only the original init task can declare project files for this chain.
#[derive(Serialize, Deserialize)]
pub(crate) struct InitScope {
    caller: String,
    key: String,
    clean_env: bool,
}

impl InitScope {
    pub(crate) fn check(&self, ctx: &Ctx, report: &mut Report, name: &str) -> Result<()> {
        let inputs = Digests::read(&ctx.root, &report.stack, report.stack.services.keys())?;
        if !inputs.covers_task(&self.caller, name) && !report.stack.tasks[name].origin.starts_with("bundle:") {
            return Err(StackError::new("init_invalid", format!("the prepared snapshot key does not cover nested task '{name}'"))
                .hint(format!("add \"stack.toml\" to [tasks.{}] inputs or list '{name}' in init", self.caller)));
        }
        report.clean_env |= self.clean_env;
        if key(report, &inputs) != self.key {
            return Err(changed());
        }
        Ok(())
    }
}

/// Mirror the claim in ordinary startup.
pub(crate) fn stale<'a>(ctx: &Ctx, digests: &Digests, statuses: &'a [DaemonStatus]) -> Result<Option<&'a str>> {
    let markers = init_tasks::read_markers(&ctx.state, &ctx.root)?;
    for status in statuses {
        let Some(dir) = status.data_dir.as_deref() else { continue };
        if digests.classify(&status.name, markers.get(&status.name), Some(dir)) == InitState::Stale
            && (session::data_in_use(status) || !crate::supervisor::fresh_data_dir(Path::new(dir)).map_err(|e| io_error(dir, e))?) {
            return Ok(Some(&status.name));
        }
    }
    Ok(None)
}

/// Called under this checkout's init and project locks. Never wait for a builder while holding the
/// snapshot store lock. The kernel releases the key lock on exit, including SIGKILL. Waiting
/// readers wake together and recheck the store, electing a new writer only on a miss. Data found
/// after a wait where there was none restarts the decision.
pub(crate) fn begin(ctx: &Ctx, report: &Report, digests: &mut Digests, statuses: &[DaemonStatus], replace_stale: bool) -> Result<Decision> {
    let services = chosen(report, &[])?;
    let look = || -> Result<bool> {
        let mut existing = false;
        for service in &services {
            let missing = || StackError::new("snapshot_failed", format!("cannot determine the data directory of '{service}'"));
            let status = statuses.iter().find(|d| d.name == *service).ok_or_else(missing)?;
            let dir = status.data_dir.as_deref().ok_or_else(missing)?;
            existing |= session::may_run(status);
            match fs::symlink_metadata(dir) {
                Ok(_) => existing = true,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(io_error(dir, e)),
            }
        }
        Ok(existing)
    };
    let existing = look()?;
    if existing {
        let Some(service) = stale(ctx, digests, statuses)? else { return Ok(Decision::Existing) };
        if !replace_stale {
            return Err(init_tasks::stale_error(service));
        }
        for service in &services {
            let dir = statuses.iter().find(|d| d.name == *service).and_then(|d| d.data_dir.as_deref()).unwrap();
            if fs::symlink_metadata(dir).is_ok() {
                restore_target(ctx, statuses, service)?;
            }
        }
    }
    let project = project_id(&ctx.root);
    loop {
        let reader = seed_lock(&ctx.state, &project)?;
        if !still_current(ctx, report)? || (!existing && look()?) {
            return Ok(Decision::Restart);
        }
        *digests = Digests::read(&ctx.root, &report.stack, &services)?;
        if existing && stale(ctx, digests, statuses)?.is_none() {
            return Ok(Decision::Existing);
        }
        let key = key(report, digests);
        let (name, found) = locate(&ctx.state, &project, &key)?;
        if let Some(generation) = found {
            if !matches(&generation.meta, &project, &services, report, digests) {
                return Err(StackError::new("snapshot_invalid", format!("prepared snapshot '{name}' has inconsistent service or init metadata"))
                    .hint(format!("run `stack snapshot rm {name}`, then retry")));
            }
            compatible(&generation.meta, report)?;
            let image = generation.verify()?;
            if existing && !still_matches(ctx, report, digests)? { return Ok(Decision::Restart); }
            return Ok(Decision::Hit { seed: Box::new(Seed { _store: reader, generation, image }), replace: existing });
        }
        let path = ctx.state.join("snapshots").join(format!("{}-{}.lock", project.id, &key[..2]));
        if let Some(_lock) = FileLock::try_acquire(&path)? {
            for service in &services {
                let definition = &report.stack.services[service].value;
                let tasks = init_tasks::declared(&report.stack, service).into_iter().flatten();
                let required = tasks.filter_map(|t| report.stack.tasks[t].value.services.as_ref()).flatten();
                if let Some(app) = definition.depends_on.iter().chain(required).find(|n| !services.contains(n)) {
                    return Err(StackError::new("snapshot_unsupported", format!("preparing '{service}' requires '{app}' before the snapshot can be copied"))
                        .hint("start only postgres and redis during prepared init, or omit --prepared"));
                }
            }
            let _checkout = FileLock::acquire(&checkout_lock(&ctx.state, &ctx.root))?;
            let stage = existing.then(|| Stage::new(ctx, &services)).transpose()?;
            let build = Build {
                _lock, _checkout, project, name, services, key, clean_env: report.clean_env,
                stage, origin: crate::identity::random_token()?,
            };
            return Ok(Decision::Build(Box::new(build)));
        }
        drop(reader);
        drop(FileLock::with_mode(&path, LockMode::Shared)?);
    }
}

/// The name is for people. Only the full key in metadata identifies a hit.
/// A named snapshot at this spelling stays put, even if it was saved with --force.
fn locate(state: &Path, project: &ProjectId, key: &str) -> Result<(String, Option<Generation>)> {
    let base = store(state, project);
    let prefix = format!("prepared-{}", &key[..40]);
    for name in names(state, project).into_iter().filter(|n| n.starts_with(&prefix)) {
        if let Some(located) = lookup(&base, &name)? {
            if located.1.prepared_key.as_deref() == Some(key) {
                return Ok((name, Some(Generation::new(located)?)));
            }
        }
    }
    for i in 0u64.. {
        let name = if i == 0 { prefix.clone() } else { format!("{prefix}-{i}") };
        match fs::symlink_metadata(base.join(&name)) {
            Ok(_) => continue,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((name, None)),
            Err(e) => return Err(io_error(base.display(), e)),
        }
    }
    unreachable!()
}

impl Build {
    pub(crate) fn scope(&self, caller: &str) -> InitScope {
        InitScope { caller: caller.into(), key: self.key.clone(), clean_env: self.clean_env }
    }

    pub(crate) fn finish(self, ctx: &Ctx, up: &mut session::UpReport) -> Result<Value> {
        if up.init.values().any(|o| o.status != InitState::Done || o.ran.is_empty() || !o.resumed_after.is_empty()) {
            return Err(changed());
        }
        let saved = save_as(ctx, &self.name, &self.services, false, false, Some((&self, up)))?;
        if self.stage.is_none() {
            let markers = init_tasks::read_markers(&ctx.state, &ctx.root)?.into_iter().filter(|(service, _)| self.services.contains(service));
            let markers = markers.map(|(service, m)| (service, Some(Marker { source: format!("snapshot:{}", self.name), ..m }))).collect();
            init_tasks::set_markers(&ctx.state, &ctx.root, &markers)?;
        }
        up.warnings.extend(saved.warnings);
        if up.session.lease.is_some() {
            up.session = session::renew_with(ctx, None)?;
        }
        Ok(json!({ "outcome": "built", "snapshot": self.name, "replaced_stale": self.stage.is_some() }))
    }

    /// The data copied to `copy` is of a directory this build made: it holds the build's origin,
    /// which is removed from the copy.
    pub(super) fn made(&self, copy: &Path) -> Result<()> {
        let origin = copy.join(crate::supervisor::ORIGIN_FILE);
        if fs::read(&origin).ok().as_deref() != Some(self.origin.as_bytes()) {
            return Err(changed());
        }
        fs::remove_file(&origin).map_err(|e| io_error(origin.display(), e))
    }

    pub(super) fn verify(&self, project: &ProjectId, report: &Report, digests: &Digests, meta: &Meta) -> Result<()> {
        if self.project.id != project.id || self.key != key(report, digests) || !matches(meta, project, &self.services, report, digests) {
            return Err(changed());
        }
        Ok(())
    }

    /// Restarting services can run setup again. Check the key at the
    /// publication boundary, including any changes made by deferred setup.
    pub(super) fn recheck(&self, ctx: &Ctx) -> Result<()> {
        if self.key != current_key(ctx, self.clean_env)? {
            return Err(changed());
        }
        Ok(())
    }
}

fn changed() -> StackError {
    StackError::new("snapshot_failed", "the project, inputs or initialized data changed during preparation; no snapshot was published")
        .hint("check `stack status` and the declared inputs; build again in a fresh checkout")
}

/// Under the writer lock, which no restore from a build overlaps. Remove the least recently
/// published or restored builds first, never `new`, until those left fit in `budget` logical bytes.
/// Older user snapshots have no prepared_key, even with the same name prefix.
pub(super) fn prune(state: &Path, project: &ProjectId, new: &str, budget: u64) -> Result<()> {
    let base = store(state, project);
    let mut builds = Vec::new();
    for name in names(state, project).into_iter().filter(|n| n.starts_with("prepared-")) {
        let Some((dir, meta, _)) = lookup(&base, &name)? else { continue };
        if meta.project == project.id && meta.prepared_key.is_some() {
            let used = fs::metadata(dir.join(META)).and_then(|m| m.modified()).map_err(|e| io_error(dir.display(), e))?;
            builds.push((name == new, used, name, meta.services.values().map(|s| s.bytes).sum::<u64>()));
        }
    }
    builds.sort_unstable();
    let mut total: u64 = builds.iter().map(|b| b.3).sum();
    for (current, _, name, bytes) in &builds {
        if *current || total <= budget {
            break;
        }
        remove_generation(&base, name)?;
        total -= bytes;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pruning_keeps_the_most_recently_used_builds_within_the_budget() {
        use std::time::{Duration, SystemTime};
        let work = tempfile::tempdir().unwrap();
        let project = project_id_offline(work.path());
        let base = store(work.path(), &project);
        let start = SystemTime::now();
        let build = |name: &str, bytes: u64, used: u64, key: Option<&str>| {
            let data = SnapService { preset: "redis".into(), version: "8".into(), major: "8".into(), files: 1, bytes, init: InitState::Done, init_digest: None, init_resume: None, marker: None };
            let meta = Meta {
                name: name.into(), format: 1, project: project.id.clone(), created_at: 1, source: "/src".into(),
                services: [("db".to_string(), data)].into_iter().collect(), manifest_digest: None, prepared_key: key.map(Into::into),
            };
            write_json(&base.join(name).join(META), &meta).unwrap();
            fs::File::open(base.join(name).join(META)).unwrap().set_modified(start + Duration::from_millis(used)).unwrap();
        };
        build("prepared-a", 40, 3, Some("a"));
        build("prepared-b", 40, 1, Some("b"));
        build("prepared-c", 40, 2, Some("c"));
        build("prepared-mine", 900, 0, None);
        build("prepared-new", 20, 0, Some("new"));
        let left = |budget| {
            prune(work.path(), &project, "prepared-new", budget).unwrap();
            names(work.path(), &project)
        };
        assert_eq!(left(140), ["prepared-a", "prepared-b", "prepared-c", "prepared-mine", "prepared-new"]);
        assert_eq!(left(139), ["prepared-a", "prepared-c", "prepared-mine", "prepared-new"]);
        #[cfg(target_os = "macos")]
        {
            let flag = |flag| std::process::Command::new("/usr/bin/chflags").arg(flag).arg(base.join("prepared-c")).status().unwrap().success();
            assert!(flag("uchg"));
            let stuck = prune(work.path(), &project, "prepared-new", 0);
            assert!(flag("nouchg"));
            stuck.unwrap_err();
            assert!(base.join("prepared-a").exists(), "the oldest goes first, or none");
        }
        assert_eq!(left(60), ["prepared-a", "prepared-mine", "prepared-new"]);
        assert_eq!(left(1), ["prepared-mine", "prepared-new"], "the build just published always stays");
    }

    #[test]
    fn key_follows_the_platform_pins_and_policy_but_not_runtime_assignments() {
        let work = tempfile::tempdir().unwrap();
        let at = work.path();
        let ctx = Ctx { root: at.into(), state: at.join("state"), data: at.join("data"), cache: at.join("cache") };
        fs::write(at.join("stack.toml"), "[tasks.lint]\nrun = 'true'\n").unwrap();
        let mut report = ctx.preview().unwrap();
        report.native_lock = Some(Default::default());
        let digests = Digests::default();
        let initial = key(&report, &digests);
        report.ports.insert("db".into(), 5432);
        report.identities.insert("db".into(), "per-instance".into());
        report.native_lock.as_mut().unwrap().written_by = Some("another writer".into());
        report.stack.tasks["lint"].value.run = "false".into();
        assert_eq!(initial, key(&report, &digests));
        report.clean_env = true;
        assert_ne!(initial, key(&report, &digests));
        report.clean_env = false;
        report.host.os.push_str("-other");
        assert_ne!(initial, key(&report, &digests));
        report.host = crate::runtime::platform::Host::current();
        assert_eq!(initial, key(&report, &digests));
        report.native_lock.as_mut().unwrap().bundles.push(crate::runtime::lock::Bundle {
            source: "github:example/bundle".into(), name: "tools".into(), commit: None, digest: None, content_hash: "abc".into(),
        });
        assert_ne!(initial, key(&report, &digests));
    }
}
