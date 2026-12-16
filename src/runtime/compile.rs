//! `stack compile` and `stack inspect` on the native runtime: `stack.lock` version 4, resolved
//! through Stack's own catalog ([`crate::runtime::resolve`]). No provider configuration and no
//! rendered provider lock are written.
//!
//! What each mode does with the lock it finds:
//! - ordinary compile: none is resolved afresh; version 4 is brought up to date
//!   ([`resolve::refresh`]: unchanged pins kept byte for byte, with no request); versions 1 to 3
//!   are migrated in the same single write, keeping bundle pins and each unchanged tool's and
//!   service's exact release. A release the catalog cannot provide fails with `resolve_failed`
//!   and leaves the file as it is: a migration never moves a version.
//! - `--update`: every request resolved afresh (a malformed lock is replaced).
//! - locked operations (`compile --locked`, `inspect` with a lock): never migrate, never write
//!   the lock, never use the network. A missing lock, a version 1 to 3 lock, drift between
//!   `stack.toml` and the lock, and a platform the lock was never resolved for (a `[lock]
//!   platforms` entry or this machine's key) are `lock_outdated`; a version above 4, bad TOML
//!   or a lock that fails the version 4 checks is `lock_invalid`; under `[lock] artifacts =
//!   "required"` an unlisted machine (checked before any bundle is fetched) or a recorded miss
//!   on a listed platform or this machine is `artifact_unlocked`.
//!
//! A writing compile also removes the files Stack 0.1.x generated for its old provider in that
//! tool's directory under `.config/` ([`remove_generated_provider_files`]): only a regular file
//! with the content Stack generated, never anything else there, and never the skills
//! directory's ignore file.

use crate::runtime::policy::Policy;
use crate::compose::{compose, Composed, LoadedBundle};
use crate::error::{io_error, Result, StackError};
use crate::lock::{LockedBundle, Lockfile, LOCK_FILE};
use crate::manifest::read_project;
use crate::ports::{self, Request};
use crate::project::{self, BundleReport, Options, Report, VersionReport};
use crate::runtime::catalog;
use crate::runtime::lock::{self as v4, ArtifactSpec, Coverage, Kind, Lock, Pin};
use crate::runtime::platform::Host;
use crate::runtime::preset::Preset;
use crate::runtime::resolve::{self, Fetch, Session, Step, Update, Wanted};
use crate::source::{Mode, Source};
use crate::tool::ToolOptions;
use indexmap::IndexMap;
use serde_json::json;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

/// What the native runtime needs beside [`Options`].
pub(crate) struct Native<'a> {
    /// The network, as resolution uses it ([`resolve::Live`] outside tests).
    pub fetch: &'a dyn Fetch,
    /// The machine locked operations check coverage for.
    pub host: Host,
    /// Stack's data directory; the store is its `store`.
    pub data: PathBuf,
}

/// Checked by a writing compile once everything is validated and before the first write.
pub(crate) type Preflight<'a> = &'a dyn Fn(&Composed, &Lock) -> Result<()>;

/// `stack compile` or `stack inspect` (`opts.write` false, read-only) on the native runtime.
pub(crate) fn compile(opts: &Options, native: &Native) -> Result<Report> {
    if !opts.write {
        return compile_checked(opts, native, &|_, _| Ok(()));
    }
    crate::snapshot::prepared::require_idle_at(&opts.state, &opts.root)?;
    let _guard = crate::state::project_lock(&opts.state, &opts.root)?;
    crate::snapshot::prepared::require_idle_at(&opts.state, &opts.root)?;
    compile_checked(opts, native, &|stack, _| crate::init_tasks::check_inputs(&opts.root, stack))
}

/// What `stack.lock` held before this compile.
enum Previous {
    None,
    Current(Lock),
    Older(Lockfile),
}

/// The caller holds the project lock when the compile writes.
pub(crate) fn compile_checked(opts: &Options, native: &Native, preflight: Preflight) -> Result<Report> {
    let mut project = read_project(&opts.root)?;
    if let Some(skills) = &project.skills {
        crate::skills::validate_dir(&skills.dir)?;
    }
    let host = &native.host;
    let policy = Policy::from_settings_on(&project.lock, host)?;
    let (previous, mut lock_digest) = read(&opts.root, opts.mode)?;
    if opts.mode == Mode::Frozen {
        match &previous {
            Previous::None => return Err(StackError::new("lock_outdated", "stack.lock does not exist").hint("run `stack compile` and commit stack.lock")),
            Previous::Older(old) => return Err(older_lock(old.version)),
            Previous::Current(_) => {}
        }
        // Before any bundle is fetched or the store is touched.
        policy.check_host(host)?;
    }

    // Generic artifact declarations are the native runtime's own keys: taken out of every
    // layer before composing, and composed beside it (see `artifact_specs`).
    let mut layers: Vec<(String, IndexMap<String, Option<ArtifactSpec>>)> = Vec::new();
    let project_artifacts = take_artifacts(&mut project.tools, "project")?;
    let override_artifacts = take_artifacts(&mut project.overrides.tools, "[override.tools]")?;
    let prior: Vec<LockedBundle> = match &previous {
        Previous::Current(l) => l.bundles.iter().map(|b| LockedBundle { source: b.source.clone(), name: b.name.clone(), commit: b.commit.clone(), digest: b.digest.clone(), content_hash: b.content_hash.clone() }).collect(),
        Previous::Older(l) => l.bundles.clone(),
        Previous::None => Vec::new(),
    };
    let mut loaded = Vec::new();
    let mut reports = Vec::new();
    let mut locked = Vec::new();
    let mut names = HashSet::new();
    for entry in &project.uses {
        let spec = entry.bundle.as_str();
        let source = Source::parse(spec, &opts.root)?;
        let fetched = source.fetch(spec, prior.iter().find(|b| b.source == spec), opts.mode, &opts.cache)?;
        let mut manifest = crate::manifest::parse_bundle(fetched.manifest.as_deref(), &fetched.dir, spec)?;
        let name = manifest.bundle.name.clone();
        if !names.insert(name.clone()) {
            return Err(StackError::new("duplicate_bundle", format!("two [[use]] entries resolve to a bundle named '{name}'")));
        }
        let origin = format!("bundle:{name}");
        layers.push((origin.clone(), take_artifacts(&mut manifest.tools, &origin)?));
        locked.push(v4::Bundle { source: spec.to_string(), name: name.clone(), commit: fetched.commit.clone(), digest: fetched.digest.clone(), content_hash: fetched.content_hash.clone() });
        reports.push(BundleReport {
            name,
            version: manifest.bundle.version.clone(),
            source: spec.to_string(),
            commit: fetched.commit.clone(),
            digest: fetched.digest.clone(),
            content_hash: fetched.content_hash.clone(),
            dir: fetched.dir.clone(),
            moved_from: fetched.moved_from.clone(),
        });
        loaded.push(LoadedBundle::new(manifest, fetched.dir)?);
    }
    layers.push(("project".into(), project_artifacts));

    let mut stack = compose(&loaded, &project)?;
    crate::compose::literal_env(&mut stack, &opts.root)?;
    project::reserved_env(&stack)?;
    let probed = project::probed_services(&stack)?;
    let wanted_secondary = project::secondary_keys(&stack)?;
    project::check_single_instance_presets(&stack)?;
    crate::security::validate(project.security, &stack)?;
    let artifacts = artifact_specs(&mut stack, &layers, &override_artifacts)?;
    let wanted = requests(&stack, artifacts, opts.mode)?;

    let current = match &previous {
        Previous::Current(l) => Some(l),
        _ => None,
    };
    let mut warnings = preset_warnings(&stack);
    // A frozen command uses the lock it just checked. Only a writing, unlocked
    // compile needs to resolve a second candidate or compare canonical forms.
    let mut new_lock = if opts.mode == Mode::Frozen {
        check_locked(current.expect("a frozen compile has a version 4 lock"), &locked, &wanted, &stack, &policy, host)?;
        None
    } else if !opts.write {
        None
    } else {
        let mut s = Session::new(native.fetch);
        let update = opts.mode == Mode::Update;
        let migrated = match &previous {
            Previous::Older(old) if !update => Some(migrate(&mut s, old, &wanted, &policy.platforms)?),
            _ => None,
        };
        let existing = current.or(migrated.as_ref());
        let refreshed = resolve::refresh(&mut s, existing, &wanted, &policy.platforms, if update { &Update::All } else { &Update::None }).map_err(|e| resolve_failed(e, &stack))?;
        for u in &refreshed.unsupported {
            warnings.push(format!("{} has no build for {}: {}", u.name, u.platform, u.reason));
        }
        let mut lock = refreshed.lock;
        check_built(&lock, &refreshed.unsupported)?;
        lock.bundles = locked;
        if policy.required() {
            check_required(&lock, &policy)?;
        }
        Some(lock)
    };
    let lock_changed = match (&new_lock, current) {
        (Some(new), Some(old)) => new != old && v4::content(new) != v4::content(old),
        (_, None) => true,
        (None, Some(_)) => false,
    };
    if let Some(lock) = &mut new_lock {
        lock.written_by = if lock_changed { Some(crate::lock::writer()) } else { current.and_then(|c| c.written_by.clone()) };
    }
    let selected = if opts.mode == Mode::Frozen { current } else { new_lock.as_ref() };
    let versions = versions(&wanted, &stack, selected, &previous);
    if selected.is_some() {
        crate::security::validate_pins(project.security, &stack, &versions)?;
    }
    if opts.write && opts.mode != Mode::Frozen {
        warnings.extend(relocked_warnings(&versions, &previous));
    }
    let notice = if opts.write && opts.mode != Mode::Frozen { ValkeyNotice::pending(&stack, &opts.state, &opts.root) } else { None };
    if let Some(lock) = selected {
        preflight(&stack, lock)?;
    }

    let output = opts.root.join(LOCK_FILE);
    let mut ignore_warning = None;
    let (ports, identities) = if opts.write {
        let mut requests: Vec<Request> = stack.services.iter().map(|(name, e)| Request { service: name.clone(), fixed: e.value.fixed_port() }).collect();
        requests.extend(wanted_secondary.iter().map(|service| Request { service: service.clone(), fixed: None }));
        // Every step that can fail comes before the lock is written, so a failed compile leaves
        // stack.lock as it was.
        let text = match (lock_changed, &new_lock) {
            (true, Some(lock)) => Some(v4::render(lock).map_err(|e| StackError::new("lock_invalid", format!("{LOCK_FILE}: {e}")))?),
            _ => None,
        };
        let ports = ports::assign_project(&opts.state, &opts.root, &requests, opts.reassign_ports, |name| {
            stack.services.get(name).is_some_and(|entry| project.security.uds(&entry.value))
        })?;
        let identities = crate::identity::assign(&opts.state, &opts.root, &probed)?;
        if let Some(text) = text {
            project::write_if_changed(&output, &text)?;
            lock_digest = crate::hash::sha256_hex(text.as_bytes());
        }
        warnings.extend(remove_generated_provider_files(&opts.root, project.skills.as_ref().map(|s| s.dir.as_str())));
        ignore_warning = crate::ignore::update(&opts.root, project.skills.as_ref().map(|s| s.dir.as_str()));
        (ports, identities)
    } else {
        // The session digest includes map order. Registries record insertion
        // order, which can differ after a reassignment or manifest edit.
        let mut reserved = ports::lookup(&opts.state, &opts.root)?;
        let mut tokens = crate::identity::lookup(&opts.state, &opts.root)?;
        let ports = stack.services.keys().chain(&wanted_secondary).filter_map(|k| reserved.swap_remove_entry(k)).collect();
        let identities = probed.iter().filter_map(|k| tokens.swap_remove_entry(k)).collect();
        (ports, identities)
    };
    let (secondary_ports, ports): (IndexMap<String, u16>, IndexMap<String, u16>) =
        ports.into_iter().partition(|(k, _)| wanted_secondary.contains(k));

    if let Some(other) = current.and_then(|p| p.written_by.clone()).filter(|w| *w != crate::lock::writer() && !lock_changed) {
        warnings.push(format!("stack.lock was last written by {other}, and this is {}; check which `stack` your PATH runs (`stack doctor`)", crate::lock::writer()));
    }
    warnings.extend(ignore_warning);
    if let Some((notice, text)) = notice {
        warnings.extend(text);
        notice.given();
    }
    let native_lock = new_lock.or(match previous {
        Previous::Current(lock) => Some(lock),
        _ => None,
    });
    Ok(Report {
        native_lock,
        lock_digest,
        config_digest: Default::default(),
        store: native.data.join("store"),
        host: host.clone(),
        artifact_policy: policy,
        bundles: reports,
        warnings,
        init: stack.init.iter().filter(|(_, e)| !e.value.is_empty()).map(|(k, e)| (k.clone(), e.clone())).collect(),
        stack,
        ports,
        secondary_ports,
        versions,
        identities,
        lock_changed,
        provider: "native",
        output,
        written: opts.write,
        skills: None,
        provider_skills: None,
        default_ttl_secs: project.default_ttl_secs()?,
        security: project.security,
        clean_env: project.security.clean_env,
        skills_dir: project.skills.map(|s| s.dir),
    })
}

// ---- reading ----

/// `stack.lock` by its version. Under `--update` a lock that cannot be read is replaced.
/// What Stack 0.1.x generated in its old provider's directory under `.config/`, each by its
/// generated content: the provider config and the rendered artifact lock by their first line,
/// which only those two files carried, and the `.gitignore` naming them by its whole text (0.1.22 to
/// 0.1.28 wrote it, always this). The header that `.gitignore` starts with is the one every
/// ignore file Stack keeps starts with (a skills directory's too), so it alone says nothing.
const GENERATED_PROVIDER_FILES: [(&str, Generated); 3] = [
    ("conf.d/stack.toml", Generated::FirstLine("# Generated by `stack compile` from stack.toml + stack.lock. Do not edit.")),
    ("mise.lock", Generated::FirstLine("# Generated by stack from stack.lock [provider_lock]. Do not edit; run `stack compile`.")),
    (".gitignore", Generated::Exactly(GENERATED_PROVIDER_IGNORE)),
];

/// The directory under `.config` Stack 0.1.x generated its old provider's files in.
const PROVIDER_DIR: &str = "mise";

/// The whole of the `.gitignore` Stack 0.1.x wrote in that directory.
const GENERATED_PROVIDER_IGNORE: &str = concat!(
    "# Generated by stack: its generated files in this directory. Do not edit.\n",
    "/.gitignore\n/conf.d/stack.toml\n/mise.lock\n/locks/\n"
);

/// How a file of [`GENERATED_PROVIDER_FILES`] is known to be the one Stack generated.
#[derive(Clone, Copy)]
enum Generated {
    FirstLine(&'static str),
    Exactly(&'static str),
}

impl Generated {
    fn matches(self, text: &str) -> bool {
        match self {
            Generated::FirstLine(line) => text.lines().next() == Some(line),
            Generated::Exactly(whole) => text == whole,
        }
    }
}

/// Remove the files of [`GENERATED_PROVIDER_FILES`] that are Stack's (a regular file, reached
/// through no symbolic link, with the generated content), then that directory's `conf.d`, the
/// directory itself and `.config`, each if this emptied it. Anything else is kept: a file of
/// the user's beside them, a file whose generated content was edited, a link, a directory this
/// did not empty, and the ignore file of the configured skills directory (`skills_dir`, as
/// written) when that is the old provider's directory, whatever it holds. Returns one warning
/// naming what was removed, or why something could not be; a compile never fails because of it.
pub(crate) fn remove_generated_provider_files(root: &Path, skills_dir: Option<&str>) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let real_dir = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    let config = root.join(".config");
    let dir = config.join(PROVIDER_DIR);
    // A link on the way may lead into another checkout, whose files are never touched.
    if !real_dir(&config) || !real_dir(&dir) {
        return None;
    }
    let identity = |p: &Path| std::fs::metadata(p).ok().map(|m| (m.dev(), m.ino()));
    let skills_here = skills_dir.is_some_and(|skills| identity(&root.join(skills)).is_some_and(|id| Some(id) == identity(&dir)));
    let (mut removed, mut failed) = (Vec::new(), Vec::new());
    for (name, generated) in GENERATED_PROVIDER_FILES {
        if name == ".gitignore" && skills_here {
            continue;
        }
        let path = dir.join(name);
        if name.contains('/') && !path.parent().is_some_and(real_dir) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
        if !meta.is_file() {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        if !generated.matches(&text) {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => removed.push(name),
            Err(e) => failed.push(format!("cannot remove {}: {e}", path.display())),
        }
    }
    let mut paths: Vec<String> = removed.iter().map(|name| format!(".config/{PROVIDER_DIR}/{name}")).collect();
    // Only a directory this emptied: one it removed something from (or whose emptied
    // subdirectory it removed), and that is empty now (`remove_dir` refuses one that is not).
    let conf_d = removed.contains(&"conf.d/stack.toml") && std::fs::remove_dir(dir.join("conf.d")).is_ok();
    if conf_d {
        paths.push(format!(".config/{PROVIDER_DIR}/conf.d/"));
    }
    let emptied = (conf_d || removed.iter().any(|name| !name.contains('/'))) && std::fs::remove_dir(&dir).is_ok();
    if emptied {
        paths.push(format!(".config/{PROVIDER_DIR}/"));
        if std::fs::remove_dir(&config).is_ok() {
            paths.push(".config/".into());
        }
    }
    let mut parts = Vec::new();
    if !paths.is_empty() {
        parts.push(format!("removed {}, which an older Stack generated for its retired provider and this Stack does not use", paths.join(", ")));
    }
    parts.extend(failed);
    (!parts.is_empty()).then(|| parts.join("; "))
}

fn read(root: &Path, mode: Mode) -> Result<(Previous, String)> {
    let path = root.join(LOCK_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Previous::None, String::new())),
        Err(e) => return Err(io_error(path.display(), e)),
    };
    let parsed = std::str::from_utf8(&bytes)
        .map_err(|e| StackError::new("lock_invalid", format!("{LOCK_FILE} is not UTF-8 text: {e}")))
        .and_then(parse);
    match parsed {
        Err(e) if mode == Mode::Update && e.code == "lock_invalid" => Ok((Previous::None, String::new())),
        other => other.map(|previous| (previous, crate::hash::sha256_hex(&bytes))),
    }
}

fn parse(text: &str) -> Result<Previous> {
    let table: toml::Table = toml::from_str(text).map_err(|e| {
        let at = crate::manifest::error_line_column(text, &e).map(|(line, column)| format!(":{line}:{column}")).unwrap_or_default();
        StackError::new("lock_invalid", format!("{LOCK_FILE}{at}: {}", e.message()))
    })?;
    match table.get("version").and_then(toml::Value::as_integer) {
        Some(4) => {
            let lock = v4::from_table(table).map_err(|e| StackError::new("lock_invalid", format!("{LOCK_FILE}: {e}")))?;
            for pin in lock.tools.iter().chain(&lock.services) {
                catalog::check_pin(pin).map_err(|why| StackError::new("lock_invalid", format!("{LOCK_FILE}: {}: {why}", pin.name)))?;
            }
            Ok(Previous::Current(lock))
        }
        Some(n) if n > 4 => Err(StackError::new("lock_invalid", format!("unsupported {LOCK_FILE} version {n}")).hint("this stack.lock was written by a newer stack; upgrade stack")),
        Some(1..=3) => crate::lock::parse(text).map(Previous::Older),
        _ => Err(StackError::new("lock_invalid", format!("{LOCK_FILE} has no supported `version`"))),
    }
}

fn older_lock(version: u32) -> StackError {
    StackError::new("lock_outdated", format!("stack.lock is version {version}, and Stack's own runtime requires version 4"))
        .hint("run `stack compile` once to migrate stack.lock to version 4 (bundle and pinned versions are preserved where supported), then commit stack.lock")
        .with_detail(json!({ "lock_version": version, "required_version": v4::VERSION }))
}

// ---- requests ----

fn take_artifacts(tools: &mut IndexMap<String, toml::Value>, origin: &str) -> Result<IndexMap<String, Option<ArtifactSpec>>> {
    tools.iter_mut().map(|(name, value)| Ok((name.clone(), crate::tool::take_artifact(name, value, origin)?))).collect()
}

/// Each composed tool's verified artifact declaration, composed by the rule `compose` applies
/// to the rest of the request: the layers that define a tool agree on it (declaring none is a
/// value too), unless `[override.tools]` defines the tool, whose declaration then stands, and
/// whose record then lists every layer it replaced, as for a conflict `compose` saw.
fn artifact_specs(stack: &mut Composed, layers: &[(String, IndexMap<String, Option<ArtifactSpec>>)], overrides: &IndexMap<String, Option<ArtifactSpec>>) -> Result<BTreeMap<String, ArtifactSpec>> {
    let mut out = BTreeMap::new();
    let names: Vec<String> = stack.tools.keys().cloned().collect();
    for name in &names {
        let defined: Vec<(&String, &Option<ArtifactSpec>)> = layers.iter().filter_map(|(origin, tools)| Some((origin, tools.get(name)?))).collect();
        let spec = match overrides.get(name) {
            Some(spec) => {
                // `compose` compared the requests without their artifacts: a layer that differs
                // from the first only in its artifact was replaced too.
                let differing: Vec<&String> = defined.iter().filter(|(_, s)| Some(*s) != defined.first().map(|(_, f)| *f)).map(|(o, _)| *o).collect();
                if let Some(record) = stack.overrides.iter_mut().find(|r| r.kind == "tools" && r.key == *name).filter(|_| !differing.is_empty()) {
                    let mut replaced: Vec<String> = Vec::new();
                    for (origin, _) in &defined {
                        if record.replaced.contains(origin) || differing.contains(origin) || defined.first().is_some_and(|(f, _)| f == origin) {
                            replaced.push((*origin).clone());
                        }
                    }
                    record.replaced = replaced;
                }
                spec.clone()
            }
            None => {
                if defined.windows(2).any(|w| w[0].1 != w[1].1) {
                    let origins: Vec<&String> = defined.iter().map(|(o, _)| *o).collect();
                    return Err(StackError::new("conflict", format!("tools.{name} declares a different verified artifact in {}", origins.iter().map(|o| o.as_str()).collect::<Vec<_>>().join(" and ")))
                        .hint(format!("resolve explicitly in stack.toml, e.g. [override.tools] {name} = ..."))
                        .with_detail(json!({ "kind": "tools", "key": name, "defined_by": origins })));
                }
                defined.first().and_then(|(_, s)| (*s).clone())
            }
        };
        if let Some(spec) = spec {
            out.insert(name.clone(), spec);
        }
    }
    Ok(out)
}

fn origin<'a>(request: &Wanted, stack: &'a Composed) -> &'a str {
    if request.service.is_some() {
        &stack.services[&request.name].origin
    } else {
        &stack.tools[&request.name].origin
    }
}

/// The versions the `redis` preset accepts, all meaning Valkey 8.1.x.
const REDIS_VERSIONS: [&str; 3] = ["latest", "7", "8"];

/// The `redis` preset runs Valkey 8.1, so it accepts no version, `latest`, `7` or `8`; any other
/// (every dotted version among them) is refused before anything is resolved.
fn check_redis_version(name: &str, version: &str, origin: &str) -> Result<()> {
    if REDIS_VERSIONS.contains(&version) {
        return Ok(());
    }
    Err(StackError::new("version_unavailable", format!("services.{name} ({origin}): version = {version:?} is not available"))
        .hint(format!(
            "the redis preset runs Valkey {}.x, and accepts only \"7\", \"8\", \"latest\" or no version (all select Valkey {}.x); use one of those, or omit version",
            catalog::binaries::VALKEY_LINE,
            catalog::binaries::VALKEY_LINE
        ))
        .with_detail(json!({ "service": name, "origin": origin, "preset": "redis", "requested": version, "accepted": REDIS_VERSIONS })))
}

/// A preset service's version, checked the same way by every mode (compile, `--update`,
/// `--locked`, `inspect`) before anything is resolved: a version request at all, and for the
/// presets Stack builds itself, one of the forms those builds answer.
fn check_preset_version(name: &str, preset: Preset, version: &str, origin: &str) -> Result<()> {
    if preset == Preset::Redis {
        return check_redis_version(name, version, origin);
    }
    let refused = |why: String| {
        let preset = preset.name();
        StackError::new("version_unavailable", format!("services.{name} ({origin}): version = {version:?} is not available: {why}"))
            .hint(format!("use a version the {preset} preset accepts, as the message says, or omit version"))
            .with_detail(json!({ "service": name, "origin": origin, "preset": preset, "requested": version }))
    };
    preset.recipe().check_service_version(version, None).map_err(refused)
}

/// Keep single errors intact. For several invalid entries, report each fix with
/// its source while preserving the first error code for existing clients.
fn check_requests(mut errors: Vec<StackError>) -> Result<()> {
    match errors.len() {
        0 => return Ok(()),
        1 => return Err(errors.pop().unwrap()),
        _ => {}
    }
    let code = errors[0].code;
    let message = errors.iter().map(|e| e.message.as_str()).collect::<Vec<_>>().join("\n");
    let details = errors.into_iter().map(|mut e| {
        let mut detail = e.details.pop().unwrap_or_else(|| json!({}));
        detail["code"] = json!(e.code);
        detail["hint"] = json!(e.effective_hint());
        detail["error"] = json!(e.message);
        detail
    }).collect();
    Err(StackError::new(code, message).hint("fix the listed requests and run `stack compile` again").details(details))
}

fn requests(stack: &Composed, mut artifacts: BTreeMap<String, ArtifactSpec>, mode: Mode) -> Result<Vec<Wanted>> {
    let mut out = Vec::with_capacity(stack.tools.len() + stack.services.len());
    let mut errors = Vec::new();
    for (name, e) in &stack.tools {
        let artifact = artifacts.remove(name);
        if let Err(error) = crate::tool::check_native(name, &e.value, &e.origin, artifact.is_some()) {
            errors.push(error);
            continue;
        }
        out.push(match artifact {
            Some(spec) => Wanted::artifact(name, &e.value.version, spec),
            None => Wanted::tool(name, &e.value.version),
        });
    }
    for (name, e) in &stack.services {
        let Some(preset) = e.value.preset.as_deref() else { continue };
        if preset == "pgvector" {
            errors.push(StackError::new("unlocked_service", format!("services.{name} ({}): pgvector is a PostgreSQL extension and cannot run as a standalone service", e.origin))
                .hint(crate::runtime::preset::PGVECTOR_HINT)
                .with_detail(json!({ "service": name, "origin": e.origin, "preset": preset })));
            continue;
        }
        let Some(preset) = Preset::find(preset) else {
            if mode == Mode::Frozen {
                errors.push(StackError::new("unlocked_service", format!("services.{name} uses unsupported preset {preset:?}; locked mode cannot establish its tool or version"))
                    .with_detail(json!({ "service": name, "origin": e.origin, "preset": preset })));
            }
            continue;
        };
        let version = e.value.version.as_deref().unwrap_or("latest");
        if let Err(error) = check_preset_version(name, preset, version, &e.origin) {
            errors.push(error);
            continue;
        }
        out.push(Wanted::service(name, preset.recipe().name(), version));
    }
    check_requests(errors)?;
    Ok(out)
}

fn preset_warnings(stack: &Composed) -> Vec<String> {
    stack
        .services
        .iter()
        .filter_map(|(name, e)| Some((name, e, e.value.preset.as_deref()?)))
        .filter(|(_, _, preset)| Preset::find(preset).is_none())
        .map(|(name, e, preset)| {
            format!("services.{name} ({}) uses preset '{preset}', which Stack does not know (known: {}); `stack up` will fail to start it", e.origin, Preset::names())
        })
        .collect()
}

// ---- resolving ----

fn resolve_failed(e: resolve::Error, stack: &Composed) -> StackError {
    let error = StackError::new("resolve_failed", format!("{e}; stack.lock was not changed"))
        .hint("fix the tool name or version, or check network access to the tool's release source");
    let resolve::Error::Several(failures) = e else {
        return error.with_detail(json!({ "error": e.to_string() }));
    };
    error.details(failures.into_iter().map(|(w, why)| {
        let key = if w.service.is_some() { "service" } else { "tool" };
        json!({ (key): w.name, "requested": w.requested, "origin": origin(&w, stack), "error": why })
    }).collect())
}

/// The pins of `old` (version 1 to 3) as version 4 pins: each tool and service whose request is
/// unchanged, at its exact release, every platform resolved again from the catalog at that
/// release. Requests that changed are left to be resolved afresh. A release the catalog cannot
/// provide is `resolve_failed`, never another release.
fn migrate(s: &mut Session, old: &Lockfile, wanted: &[Wanted], platforms: &[String]) -> Result<Lock> {
    let mut out = Lock::default();
    for w in wanted {
        let local = w.requested == "system" || w.requested.starts_with("path:");
        if w.artifact.is_some() || local {
            continue;
        }
        // Stack's own PostgreSQL and Valkey builds are not the releases an older lock pinned:
        // those services are locked afresh (see `relocked_warnings`).
        if w.service.as_deref().is_some_and(relocks_on_migration) {
            continue;
        }
        let prior = if w.service.is_some() { old.service(&w.name) } else { old.tool(&w.name) };
        let Some(prior) = prior.filter(|p| p.requested == w.requested && p.tool == w.service && p.options.is_empty()) else { continue };
        let seed = Pin {
            name: w.name.clone(),
            kind: w.service.is_none().then_some(Kind::Catalog),
            tool: w.service.clone(),
            spec: None,
            tag: None,
            path: None,
            requested: w.requested.clone(),
            resolved: prior.resolved.clone(),
            platforms: Vec::new(),
            targets: Vec::new(),
        };
        let seeded = if w.service.is_some() { Lock { services: vec![seed], ..Lock::default() } } else { Lock { tools: vec![seed], ..Lock::default() } };
        let failed = |why: String| {
            StackError::new("resolve_failed", format!("stack.lock version {} pins {} {}, and Stack's catalog cannot provide that exact release: {why}; stack.lock was not changed", old.version, w.name, prior.resolved))
                .hint(format!("run `stack compile --update` to resolve {} again (its version may change), then commit stack.lock", w.name))
                .with_detail(json!({ "name": w.name, "requested": w.requested, "resolved": prior.resolved, "lock_version": old.version, "error": why }))
        };
        let migrated = resolve::refresh(s, Some(&seeded), std::slice::from_ref(w), platforms, &Update::None).map_err(|e| failed(e.to_string()))?;
        // A release with no build on any listed platform is not one the catalog supplies.
        if let Some(pin) = migrated.lock.tools.iter().chain(&migrated.lock.services).find(|p| p.targets.is_empty()) {
            let reasons: Vec<String> = migrated.unsupported.iter().map(|u| format!("{}: {}", u.platform, u.reason)).collect();
            let why = if reasons.is_empty() { format!("no build for {}", pin.platforms.join(", ")) } else { reasons.join("; ") };
            return Err(failed(why));
        }
        out.tools.extend(migrated.lock.tools);
        out.services.extend(migrated.lock.services);
    }
    Ok(out)
}

/// A PostgreSQL or Valkey row with no build on any platform it was resolved for is an error,
/// never a row without a target: Stack publishes these itself, so a release without assets is
/// not one it provides.
fn check_built(lock: &Lock, unsupported: &[resolve::Unsupported]) -> Result<()> {
    let Some(pin) = lock.services.iter().chain(&lock.tools).find(|p| {
        let tool = p.tool.as_deref().unwrap_or(&p.name);
        p.kind != Some(Kind::Artifact) && !p.is_local() && relocks_on_migration(tool) && p.targets.is_empty() && !p.platforms.is_empty()
    }) else {
        return Ok(());
    };
    let reasons: Vec<String> = unsupported.iter().filter(|u| u.name == pin.name).map(|u| format!("{}: {}", u.platform, u.reason)).collect();
    let tool = pin.tool.as_deref().unwrap_or(&pin.name);
    Err(StackError::new("resolve_failed", format!("{tool} {} has no build for any of {}; stack.lock was not changed", pin.resolved, pin.platforms.join(", ")))
        .hint("check network access to github.com/usharma123/stack-binaries, or request a release it publishes for your platforms")
        .with_detail(json!({ "name": pin.name, "tool": tool, "resolved": pin.resolved, "platforms": pin.platforms, "reasons": reasons })))
}

/// Whether a version 1 to 3 pin of a service running `tool` is resolved afresh on migration
/// rather than kept: Stack's own builds publish the current minor of each PostgreSQL major, and
/// Valkey where Redis was.
fn relocks_on_migration(tool: &str) -> bool {
    matches!(tool, "postgres" | "valkey")
}

/// A warning for each PostgreSQL or Redis service an older lock pinned: migration locks Stack's
/// own build in its place, whether or not the version changed.
fn relocked_warnings(versions: &[VersionReport], previous: &Previous) -> Vec<String> {
    let Previous::Older(old) = previous else { return Vec::new() };
    versions
        .iter()
        .filter(|v| v.kind == "service" && v.tool.as_deref().is_some_and(relocks_on_migration))
        .filter_map(|v| {
            let before = old.service(&v.name)?;
            let now = v.resolved.as_deref()?;
            let tool = v.tool.as_deref()?;
            let was = before.tool.as_deref().unwrap_or(&v.name);
            Some(format!("services.{}: stack.lock version {} pinned {was} {} from another source; locked Stack's own build of {tool} {now} instead", v.name, old.version, before.resolved))
        })
        .collect()
}

/// The `redis` preset now runs Valkey: said once per project, by the first writing compile,
/// and recorded under the state directory (never in the checkout).
struct ValkeyNotice {
    path: PathBuf,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Notices {
    #[serde(default)]
    valkey_redis: bool,
}

impl ValkeyNotice {
    fn path(state: &Path, root: &Path) -> PathBuf {
        state.join("notices").join(format!("{}.json", crate::state::project_key(root)))
    }

    /// The notice for each `redis` service, when it has not been given for this project.
    fn pending(stack: &Composed, state: &Path, root: &Path) -> Option<(ValkeyNotice, Vec<String>)> {
        let services: Vec<&String> = stack.services.iter().filter(|(_, e)| e.value.preset.as_deref() == Some("redis")).map(|(n, _)| n).collect();
        if services.is_empty() {
            return None;
        }
        let path = Self::path(state, root);
        // An unreadable record is not worth failing a compile over: the notice is given again.
        if crate::state::read_json::<Notices>(&path).is_ok_and(|n| n.valkey_redis) {
            return None;
        }
        let line = catalog::binaries::VALKEY_LINE;
        let text = services
            .into_iter()
            .map(|name| {
                format!(
                    "services.{name}: the redis preset runs Valkey {line}.x (BSD-3-Clause), a Redis-compatible server. Redis itself is no longer provided. Valkey 8 speaks the Redis 7.2 protocol and commands; Redis 7.4+/8-only features (hash-field expiry, vector sets) are absent."
                )
            })
            .collect();
        Some((ValkeyNotice { path }, text))
    }

    /// Records that the notice was given; best effort, as above.
    fn given(self) {
        let _ = crate::state::write_json(&self.path, &Notices { valkey_redis: true });
    }
}

/// The key `pin` holds this machine's build under: a catalog pin's may be a build variant
/// (Bun's baseline), every other pin's is the machine's platform.
pub(crate) fn host_key(pin: &Pin, host: &Host) -> String {
    match pin.kind {
        Some(Kind::Artifact) => host.name(),
        _ => catalog::host_key(pin.tool.as_deref().unwrap_or(&pin.name), host),
    }
}

/// `lock_outdated` for a machine whose C library cannot be told, naming the keys it could be.
pub(crate) fn undetermined_host(host: &Host, pins: &[&Pin]) -> Option<StackError> {
    if pins.is_empty() || host.undetermined().is_none() {
        return None;
    }
    let candidates: std::collections::BTreeSet<String> = [crate::runtime::platform::Libc::Gnu, crate::runtime::platform::Libc::Musl]
        .into_iter()
        .flat_map(|libc| {
            let candidate = Host { libc: Some(libc), ..host.clone() };
            pins.iter().map(move |pin| host_key(pin, &candidate)).collect::<Vec<_>>()
        })
        .collect();
    let candidates: Vec<String> = candidates.into_iter().collect();
    Some(
        StackError::new(
            "lock_outdated",
            format!("Stack cannot tell whether this {} machine uses glibc or musl (no /etc/os-release ID and no ld-linux-* or ld-musl-* loader in /lib or /lib64), and does not guess which build stack.lock names for it", host.base()),
        )
            .hint(format!("make the C library detectable (an /etc/os-release ID, or its loader in /lib or /lib64); this machine is one of {}", candidates.join(" or ")))
            .with_detail(json!({ "candidates": candidates })),
    )
}

/// The platform keys a pin answering `w` must have been resolved for.
fn needed(pin: &Pin, platforms: &[String]) -> Vec<String> {
    if pin.is_local() {
        return Vec::new();
    }
    match catalog::find(pin.tool.as_deref().unwrap_or(&pin.name)).filter(|_| pin.kind != Some(Kind::Artifact)) {
        Some(recipe) => recipe.lock_platforms(platforms),
        None => platforms.to_vec(),
    }
}

/// `[lock] artifacts = "required"` after resolving: no listed platform may be a recorded miss.
fn check_required(lock: &Lock, policy: &Policy) -> Result<()> {
    let missing: Vec<serde_json::Value> = lock
        .tools
        .iter()
        .chain(&lock.services)
        .flat_map(|pin| needed(pin, &policy.platforms).into_iter().filter(|p| pin.coverage(p) == Coverage::Missing).map(move |p| json!({ "name": pin.name, "version": pin.resolved, "platform": p, "state": "missing" })))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(StackError::new("artifact_unlocked", format!("[lock] artifacts = \"required\", but {} pinned release(s) have no build for a listed platform; stack.lock was not changed", missing.len()))
        .hint("pin releases that build for every `[lock] platforms` entry, list fewer platforms, or relax `[lock] artifacts`")
        .details(missing))
}

// ---- locked ----

/// A locked operation's checks of `lock` against the composed requests and the bundles this
/// compile fetched at their pins, from the lock alone.
fn check_locked(lock: &Lock, bundles: &[v4::Bundle], wanted: &[Wanted], stack: &Composed, policy: &Policy, host: &Host) -> Result<()> {
    let mut theirs: Vec<&v4::Bundle> = lock.bundles.iter().collect();
    let mut ours: Vec<&v4::Bundle> = bundles.iter().collect();
    theirs.sort_by(|a, b| a.source.cmp(&b.source));
    ours.sort_by(|a, b| a.source.cmp(&b.source));
    if theirs != ours {
        return Err(StackError::new("lock_outdated", "stack.toml and stack.lock disagree about bundles").hint("run `stack compile` and commit stack.lock"));
    }
    let steps = resolve::steps(Some(lock), wanted, &policy.platforms, &Update::None).map_err(|e| StackError::new("lock_invalid", e.to_string()))?;
    let mut stale = Vec::new();
    let mut not_locked = Vec::new();
    let mut unlocked = Vec::new();
    // Pins this machine installs from; with no key to name for it, none can be checked.
    let mut on_host: Vec<Pin> = Vec::new();
    let undetermined = host.undetermined().is_some();
    for (w, step) in wanted.iter().zip(steps) {
        let rows = if w.service.is_some() { &lock.services } else { &lock.tools };
        let pin = match step {
            Step::Resolve => {
                stale.push(json!({ "name": w.name, "requested": w.requested, "origin": origin(w, stack), "locked": rows.iter().find(|p| p.name == w.name).map(|p| &p.requested) }));
                continue;
            }
            Step::Extend(_, missing) => {
                not_locked.push(json!({ "name": w.name, "platforms": missing }));
                continue;
            }
            // Trimmed to the platforms the current policy locks.
            Step::Keep(kept) => kept,
        };
        if pin.is_local() {
            continue;
        }
        let mut platforms = if policy.required() { needed(&pin, &policy.platforms) } else { Vec::new() };
        if undetermined {
            on_host.push(pin.as_ref().clone());
        } else {
            platforms.push(host_key(&pin, host));
        }
        for p in platforms {
            match pin.coverage(&p) {
                Coverage::Locked(_) => {}
                Coverage::NotLocked => not_locked.push(json!({ "name": pin.name, "platforms": [p] })),
                Coverage::Missing if policy.required() => unlocked.push(json!({ "name": pin.name, "version": pin.resolved, "platform": p, "state": "missing" })),
                Coverage::Missing => {}
            }
        }
    }
    for (rows, service) in [(&lock.tools, false), (&lock.services, true)] {
        for pin in rows.iter().filter(|p| !wanted.iter().any(|w| w.name == p.name && w.service.is_some() == service)) {
            stale.push(json!({ "name": pin.name, "requested": null, "locked": pin.requested }));
        }
    }
    if !stale.is_empty() {
        return Err(StackError::new("lock_outdated", format!("stack.toml and stack.lock disagree about {} tool or service pin(s)", stale.len())).hint("run `stack compile` and commit stack.lock").details(stale));
    }
    if let Some(e) = undetermined_host(host, &on_host.iter().collect::<Vec<_>>()) {
        return Err(e);
    }
    if !not_locked.is_empty() {
        let listed: HashSet<String> = lock.tools.iter().chain(&lock.services).flat_map(|p| needed(p, &policy.platforms)).collect();
        let unlisted = not_locked.iter().flat_map(|d| d["platforms"].as_array().cloned().unwrap_or_default()).filter_map(|p| p.as_str().map(String::from)).find(|p| !listed.contains(p));
        let hint = match unlisted {
            Some(p) => format!("add {p} to `[lock] platforms` in stack.toml, run `stack compile` and commit stack.lock"),
            None => "run `stack compile` and commit stack.lock".to_string(),
        };
        return Err(StackError::new("lock_outdated", format!("stack.lock was not resolved for every platform {} pin(s) need", not_locked.len())).hint(hint).details(not_locked));
    }
    if !unlocked.is_empty() {
        return Err(StackError::new("artifact_unlocked", format!("[lock] artifacts = \"required\", but {} pinned release(s) have no build for a platform they must run on", unlocked.len()))
            .hint("pin releases that build for every `[lock] platforms` entry and this machine, or relax `[lock] artifacts`")
            .details(unlocked));
    }
    Ok(())
}

// ---- reporting ----

/// Each request with the exact release the lock pins (its request, for `system` and `path:`),
/// and the release it moved from when that changed.
fn versions(requests: &[Wanted], stack: &Composed, lock: Option<&Lock>, previous: &Previous) -> Vec<VersionReport> {
    requests
        .iter()
        .map(|w| {
            let find = |pins: &[Pin]| pins.iter().find(|p| p.name == w.name).map(|p| p.resolved.clone());
            let pinned = lock.and_then(|l| {
                let rows = if w.service.is_some() { &l.services } else { &l.tools };
                rows.iter().find(|p| p.name == w.name).map(|p| if p.is_local() { w.requested.clone() } else { p.resolved.clone() })
            });
            let before = match previous {
                Previous::Current(l) => find(if w.service.is_some() { &l.services } else { &l.tools }),
                Previous::Older(l) => (if w.service.is_some() { l.service(&w.name) } else { l.tool(&w.name) }).map(|p| p.resolved.clone()),
                Previous::None => None,
            };
            VersionReport {
                kind: if w.service.is_some() { "service" } else { "tool" },
                name: w.name.clone(),
                tool: w.service.clone(),
                requested: w.requested.clone(),
                options: ToolOptions::new(),
                moved_from: before.filter(|b| !b.is_empty() && pinned.as_ref().is_some_and(|p| p != b)),
                resolved: pinned,
                origin: origin(w, stack).to_owned(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests;
