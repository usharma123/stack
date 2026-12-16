//! Automatic snapshots have the same store, verification, recovery and removal
//! paths as named snapshots. Only the choice of generation and builder is new.

use super::*;
use crate::init_tasks::Digests;
use std::io;

const KEEP: usize = 4;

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
                // A secret may change the data or be written into it. Neither a
                // secret hash in a key nor a shared copy of its value is safe.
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
fn key(report: &Report, digests: &Digests) -> String {
    let stack = &report.stack;
    let env: IndexMap<_, _> = stack.env.iter().map(|(k, e)| (k, stack.templates.env.get(k).unwrap_or(&e.value))).collect();
    let services: IndexMap<_, _> = stack.services.iter().map(|(k, e)| (k, stack.templates.services.get(k).unwrap_or(e))).collect();
    let bundles: Vec<_> = report.bundles.iter().map(|b| (&b.name, &b.content_hash)).collect();
    let identity = json!({
        "format": 1, "stack": env!("CARGO_PKG_VERSION"), "provider": report.provider,
        "platform": report.host.name(), "bun": report.host.bun_key(),
        "lock": session::normalized_lock_digest(report.native_lock.as_ref()), "versions": report.versions,
        "bundles": bundles, "tools": stack.tools, "env": env, "services": services,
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

pub(crate) enum Decision {
    Existing,
    Hit(Box<Seed>),
    Build(Box<Build>),
}

pub(crate) struct Build {
    _lock: FileLock,
    project: ProjectId,
    name: String,
    services: Vec<String>,
    pub(super) key: String,
    pub(super) clean_env: bool,
}

/// Called under this checkout's init and project locks. Never wait for a builder
/// while holding the snapshot store lock: the builder needs it to publish.
/// The kernel releases the key lock on exit, including SIGKILL. Waiting readers
/// wake together and recheck the store, electing a new writer only on a miss.
pub(crate) fn begin(ctx: &Ctx, report: &Report, digests: &mut Digests, statuses: &[DaemonStatus]) -> Result<Decision> {
    let services = chosen(report, &[])?;
    for service in &services {
        let missing = || StackError::new("snapshot_failed", format!("cannot determine the data directory of '{service}'"));
        let status = statuses.iter().find(|d| d.name == *service).ok_or_else(missing)?;
        let dir = status.data_dir.as_deref().ok_or_else(missing)?;
        // Never promote a user's database, including a previous failed or
        // partial build, into the shared store. Keep mixed sets together too.
        if session::may_run(status) {
            return Ok(Decision::Existing);
        }
        match fs::symlink_metadata(dir) {
            Ok(_) => return Ok(Decision::Existing),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_error(dir, e)),
        }
    }
    let project = project_id(&ctx.root);
    loop {
        let reader = seed_lock(&ctx.state, &project)?;
        // Installation or either lock may have taken minutes. An edit while
        // waiting must select a new generation before this checkout has data.
        *digests = Digests::read(&ctx.root, &report.stack, &services)?;
        let key = key(report, digests);
        let (name, found) = locate(&ctx.state, &project, &key)?;
        if let Some(generation) = found {
            if !matches(&generation.meta, &project, &services, report, digests) {
                return Err(StackError::new("snapshot_invalid", format!("prepared snapshot '{name}' has inconsistent service or init metadata"))
                    .hint(format!("run `stack snapshot rm {name}`, then retry")));
            }
            compatible(&generation.meta, report)?;
            let image = generation.verify()?;
            return Ok(Decision::Hit(Box::new(Seed { _store: reader, generation, image })));
        }
        // Holding the reader makes the miss and nonblocking election atomic
        // with respect to publication. Lock inodes cannot be safely unlinked,
        // so unrelated keys sharing a byte may wait but never share a build.
        let path = ctx.state.join("snapshots").join(format!("{}-{}.lock", project.id, &key[..2]));
        if let Some(_lock) = FileLock::try_acquire(&path)? {
            let build = Build { _lock, project, name, services, key, clean_env: report.clean_env };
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
    pub(crate) fn finish(self, ctx: &Ctx, up: &mut session::UpReport) -> Result<Value> {
        if up.init.values().any(|o| o.status != InitState::Done || o.ran.is_empty() || !o.resumed_after.is_empty()) {
            return Err(changed());
        }
        let saved = save_as(ctx, &self.name, &self.services, false, false, Some((&self, up)))?;
        up.warnings.extend(saved.warnings);
        Ok(json!({ "outcome": "built", "snapshot": self.name }))
    }

    pub(super) fn verify(&self, project: &ProjectId, report: &Report, digests: &Digests, meta: &Meta) -> Result<()> {
        if self.project.id != project.id || self.key != key(report, digests) || !matches(meta, project, &self.services, report, digests) {
            return Err(changed());
        }
        Ok(())
    }
}

fn changed() -> StackError {
    StackError::new("snapshot_failed", "the project, inputs or initialized data changed during preparation; no snapshot was published")
        .hint("check `stack status` and the declared inputs; build again in a fresh checkout")
}

/// Under the writer lock. Keep the new generation and the most recent others.
/// Older user snapshots have no prepared_key, even with the same name prefix.
pub(super) fn prune(state: &Path, project: &ProjectId, new: &str) -> Result<()> {
    let base = store(state, project);
    let mut old = Vec::new();
    for name in names(state, project).into_iter().filter(|n| n != new && n.starts_with("prepared-")) {
        let Some((_, meta, _)) = lookup(&base, &name)? else { continue };
        if meta.project == project.id && meta.prepared_key.is_some() {
            old.push((meta.created_at, name));
        }
    }
    old.sort_unstable();
    for (_, name) in old.iter().rev().skip(KEEP - 1) {
        remove_generation(&base, name)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
