//! `stack compile`'s shared parts: options, the report, and the checks every compile runs on
//! the composed stack. The compile itself is [`crate::runtime::compile`].

use crate::compose::{Composed, Entry};
use crate::error::{io_error, Result, StackError};
use crate::lock;
use crate::manifest::Service;
use crate::source::Mode;
use crate::tool::ToolOptions;
use indexmap::IndexMap;
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};

/// One checkout and its machine directories, shared by the CLI and MCP.
pub struct Ctx {
    pub root: PathBuf,
    pub cache: PathBuf,
    pub state: PathBuf,
    pub data: PathBuf,
}

impl Ctx {
    pub fn new(root: PathBuf) -> Self {
        Self { root, cache: default_cache_dir(), state: crate::state::default_state_dir(), data: crate::runtime::data_dir() }
    }

    fn options(&self, mode: Mode, write: bool, reassign_ports: bool) -> Options {
        Options {
            root: self.root.clone(),
            cache: self.cache.clone(),
            state: self.state.clone(),
            mode,
            write,
            reassign_ports,
        }
    }

    /// Compile a project, including the skills in the resulting report.
    pub fn compile(&self, mode: Mode, reassign_ports: bool) -> Result<Report> {
        use crate::progress::{self, Event, Phase};
        progress::started("compile");
        let result = compile_in(&self.options(mode, true, reassign_ports), &self.data);
        progress::notify(Event {
            step: "compile",
            phase: if result.is_ok() { Phase::Ok } else { Phase::Failed },
            code: result.as_ref().err().map(|e| e.code),
            detail: None,
        });
        let mut report = result?;
        report.attach_skills(false);
        Ok(report)
    }

    /// Read-only composition for inspect, doctor and skill retrieval.
    pub(crate) fn preview(&self) -> Result<Report> {
        compile_in(&self.options(inspect_mode(&self.root), false, false), &self.data)
    }

    pub fn inspect(&self, all_skills: bool) -> Result<Report> {
        let mut report = self.preview()?;
        report.warnings.extend(crate::session::stale_session(self, &report));
        report.attach_skills(all_skills);
        Ok(report)
    }

    /// Lifecycle commands must use the existing lock. The caller holds the project
    /// lock for any writes, including port reservations.
    pub(crate) fn compile_locked(&self, write: bool) -> Result<Report> {
        self.compile_locked_with(write, &|_, _| Ok(()))
    }

    pub(crate) fn compile_locked_with(&self, write: bool, preflight: crate::runtime::compile::Preflight) -> Result<Report> {
        let live = crate::runtime::resolve::Live::default();
        let native = crate::runtime::compile::Native { fetch: &live, host: crate::runtime::platform::Host::current(), data: self.data.clone() };
        crate::runtime::compile::compile_checked(&self.options(Mode::Frozen, write, false), &native, preflight)
    }
}

pub struct Options {
    pub root: PathBuf,
    pub mode: Mode,
    /// Persist the lock and checkout reservations. Inspection is read-only.
    pub write: bool,
    pub cache: PathBuf,
    /// Machine-wide state (port reservations, session index).
    pub state: PathBuf,
    /// Drop this project's port reservations and assign fresh ones.
    pub reassign_ports: bool,
}

#[derive(Debug, Serialize)]
pub struct BundleReport {
    pub name: String,
    pub version: Option<String>,
    pub source: String,
    pub commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    pub content_hash: String,
    pub dir: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub moved_from: Option<String>,
}

/// A tool or preset service version: what was requested and what stack.lock pins.
#[derive(Debug, Clone, Serialize)]
pub struct VersionReport {
    /// `tool` or `service`.
    pub kind: &'static str,
    pub name: String,
    /// For services, the provider tool the preset installs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    pub requested: String,
    /// Allowlisted provider options declared with the request; omitted when there are none.
    #[serde(skip_serializing_if = "ToolOptions::is_empty")]
    pub options: ToolOptions,
    /// `None` only when nothing is locked yet and the command may not resolve (`inspect`).
    pub resolved: Option<String>,
    /// `bundle:<name>`, `project`, `override`, or `provider` for tools stack adds itself.
    pub origin: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub moved_from: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub bundles: Vec<BundleReport>,
    pub stack: Composed,
    /// Init tasks of each service that declares them, and the layer each list came from.
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    pub init: IndexMap<String, crate::compose::Entry<Vec<String>>>,
    /// Ports assigned to this checkout. Machine-specific; never written to bundles or stack.lock.
    pub ports: IndexMap<String, u16>,
    /// Further ports a preset needs besides its own (CockroachDB's HTTP console, NATS
    /// monitoring, SpiceDB's HTTP and metrics), as `<service>.<role>`, reserved per checkout
    /// like the others.
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    pub secondary_ports: IndexMap<String, u16>,
    /// Requested and exact versions of every tool and resolvable preset service.
    pub versions: Vec<VersionReport>,
    /// Instance tokens of services with identity probes. Machine-specific, like ports.
    #[serde(skip)]
    pub identities: IndexMap<String, String>,
    pub lock_changed: bool,
    pub provider: &'static str,
    pub output: PathBuf,
    pub written: bool,
    /// Valid but risky choices, such as tools that are not pinned to a version.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Agent skills of the pinned releases (`inspect`, `compile`); see `skills::discover`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skills: Option<Vec<crate::skills::Skill>>,
    /// Skills of tools stack adds for its provider, listed only when asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_skills: Option<Vec<crate::skills::Skill>>,
    /// `[skills] dir`: where `up` and `install` link the stack's skills.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skills_dir: Option<String>,
    /// `[lock]` of the project.
    #[serde(skip)]
    pub artifact_policy: crate::runtime::policy::Policy,
    /// `[session] default_ttl` of the project, in seconds.
    #[serde(skip)]
    pub default_ttl_secs: Option<u64>,
    /// The version 4 lock this report was compiled against (as written, when the command
    /// writes).
    #[serde(skip)]
    pub(crate) native_lock: Option<crate::runtime::lock::Lock>,
    /// Hash of the bytes actually read or written, used by older session records.
    #[serde(skip)]
    pub(crate) lock_digest: String,
    /// Computed only when comparing or recording the session for this compilation.
    #[serde(skip)]
    pub(crate) config_digest: std::sync::OnceLock<String>,
    /// Store used for skill discovery.
    #[serde(skip)]
    pub(crate) store: PathBuf,
    /// The machine the native runtime compiled for.
    #[serde(skip)]
    pub(crate) host: crate::runtime::platform::Host,
}

impl Report {
    /// Discover skills from the committed or newly written pins. A fresh checkout has none.
    pub(crate) fn discover_skills(&self) -> crate::skills::Discovery {
        let store = crate::runtime::store::Store::open(self.store.clone());
        crate::skills::discover_native(&store, self.native_lock.as_ref(), &self.host, &self.versions)
    }

    // TEMPORARY: `all` (`inspect --all-skills`) is accepted until 0.3.0; Stack adds no tool of
    // its own, so `provider_skills` is always empty.
    /// Add the skills of the releases this report pins. `all` also lists `provider_skills`,
    /// which is empty.
    fn attach_skills(&mut self, all: bool) {
        let found = self.discover_skills();
        self.warnings.extend(found.warnings);
        self.skills = Some(found.skills);
        if all {
            self.provider_skills = Some(found.provider_skills);
        }
    }

}

/// `stack inspect` previews a project that has no lock yet; once locked it reports drift.
pub fn inspect_mode(root: &Path) -> Mode {
    if root.join(lock::LOCK_FILE).exists() {
        Mode::Frozen
    } else {
        Mode::UseLock
    }
}

/// Presets Stack's supervisor runs (`stack __preset`, see [`crate::supervisor::main_preset`]).
/// Another name only warns here; `stack up` fails on it.
pub(crate) const KNOWN_PRESETS: &[&str] = &["cockroachdb", "nats", "postgres", "redis", "spicedb"];

pub fn default_cache_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("STACK_CACHE_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(dir) = std::env::var_os("XDG_CACHE_HOME") {
        return PathBuf::from(dir).join("stack");
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".cache").join("stack")
}

/// `stack compile` (or `stack inspect`, when `opts.write` is false) on Stack's own runtime,
/// with the store in Stack's data directory (see [`crate::runtime::data_dir`]).
pub fn compile(opts: &Options) -> Result<Report> {
    compile_in(opts, &crate::runtime::data_dir())
}

/// [`compile`]; `data` is Stack's data directory (the store's parent).
pub fn compile_in(opts: &Options, data: &Path) -> Result<Report> {
    let live = crate::runtime::resolve::Live::default();
    crate::runtime::compile::compile(opts, &crate::runtime::compile::Native { fetch: &live, host: crate::runtime::platform::Host::current(), data: data.to_path_buf() })
}

/// `STACK_SESSION` is stack's: `run` and `exec` set it to the session's id and remove it when
/// there is none, so a declared value would be overridden or left dangling.
/// `STACK_COMMAND_MARK` likewise: every command Stack starts gets the checkout's mark, and
/// services must never carry one (see `checkout::COMMAND_VAR`).
pub(crate) fn reserved_env(stack: &Composed) -> Result<()> {
    if let Some(e) = stack.env.get(crate::checkout::COMMAND_VAR) {
        return Err(StackError::new(
            "invalid_env",
            format!("env.{} ({}) is reserved; stack sets it to mark the commands it starts for this checkout", crate::checkout::COMMAND_VAR, e.origin),
        )
        .hint(format!("remove {} from [env]", crate::checkout::COMMAND_VAR)));
    }
    match stack.env.get("STACK_SESSION") {
        Some(e) => Err(StackError::new(
            "invalid_env",
            format!("env.STACK_SESSION ({}) is reserved; stack sets it to the running session's id", e.origin),
        )
        .hint("remove STACK_SESSION from [env]; tasks and `stack exec` receive it while a session is up")),
        None => Ok(()),
    }
}

/// Services with identity probes. Their token variables must not collide with each other or
/// with variables the stack defines, or a service could be handed another's token.
pub(crate) fn probed_services(stack: &Composed) -> Result<Vec<String>> {
    let mut seen: IndexMap<String, &String> = IndexMap::new();
    for (name, _) in stack.services.iter().filter(|(_, e)| e.value.identity.is_some()) {
        let var = crate::manifest::identity_var(name);
        if let Some(other) = seen.insert(var.clone(), name) {
            return Err(StackError::new(
                "invalid_service",
                format!("services '{other}' and '{name}' would share the identity variable {var}; rename one"),
            ));
        }
    }
    if let Some((var, e)) = stack.env.iter().find(|(k, _)| k.starts_with("STACK_IDENTITY_")) {
        return Err(StackError::new(
            "invalid_env",
            format!("env.{var} ({}) uses the STACK_IDENTITY_ prefix, which stack reserves for instance tokens", e.origin),
        ));
    }
    Ok(seen.into_values().cloned().collect())
}

/// Secondary ports are reserved under `<service>.<role>` (see [`secondary_keys`]); reject any
/// service whose name collides with one so port reservations and lookups stay unambiguous.
pub(crate) fn check_secondary_collisions(stack: &Composed) -> Result<()> {
    for (name, e) in &stack.services {
        let Some(preset) = e.value.preset.as_deref() else { continue };
        for role in crate::supervisor::secondary_roles(preset) {
            let key = format!("{name}.{role}");
            if let Some(other) = stack.services.get(&key) {
                return Err(StackError::new(
                    "invalid_service",
                    format!(
                        "service '{key}' ({}) collides with the {role} port reserved for {preset} service '{name}' ({}); rename one",
                        other.origin, e.origin
                    ),
                )
                .hint(format!("rename service '{key}' or '{name}' so neither matches '<service>.<role>'")));
            }
        }
    }
    Ok(())
}

/// Presets every service of which exports the same connection variables, through which Stack
/// also verifies it is reaching that service's own server. With two in one stack only one
/// service's values reach the app, and the other can never verify.
const SINGLE_INSTANCE_PRESETS: [(&str, &str); 2] = [("postgres", "DATABASE_URL and PG*"), ("redis", "REDIS_URL")];

/// At most one service per [`SINGLE_INSTANCE_PRESETS`] preset in the composed stack, whichever
/// layers define them: refused at compile, before any port is reserved or service started,
/// instead of `up` failing for one of them.
pub(crate) fn check_single_instance_presets(stack: &Composed) -> Result<()> {
    for (preset, vars) in SINGLE_INSTANCE_PRESETS {
        let services: Vec<(&String, &Entry<Service>)> =
            stack.services.iter().filter(|(_, e)| e.value.preset.as_deref() == Some(preset)).collect();
        if services.len() < 2 {
            continue;
        }
        let named: Vec<String> = services.iter().map(|(name, e)| format!("'{name}' ({})", e.origin)).collect();
        let (keep, other) = (services[0].0, services[1].0);
        return Err(StackError::new(
            "invalid_service",
            format!(
                "{} services use preset '{preset}': {}; every {preset} service exports the same {vars}, so only one could be reached and verified",
                services.len(),
                named.join(", ")
            ),
        )
        .hint(format!(
            "keep one {preset} service ('{keep}') and point the app at it, or replace '{other}' in stack.toml with a service of your own, e.g. [override.services.{other}] run = \"...\""
        ))
        .details(
            services
                .iter()
                .map(|(name, e)| serde_json::json!({ "service": name, "origin": e.origin, "preset": preset }))
                .collect(),
        ));
    }
    Ok(())
}

/// `<service>.<role>` for each further port the stack's presets need (see
/// [`crate::supervisor::secondary_roles`]).
pub(crate) fn secondary_keys(stack: &Composed) -> Vec<String> {
    stack
        .services
        .iter()
        .filter_map(|(name, e)| Some((name, e.value.preset.as_deref()?)))
        .flat_map(|(name, preset)| crate::supervisor::secondary_roles(preset).iter().map(move |role| format!("{name}.{role}")))
        .collect()
}

pub(crate) fn write_if_changed(path: &Path, contents: &str) -> Result<()> {
    if fs::read_to_string(path).ok().as_deref() == Some(contents) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| io_error(parent.display(), e))?;
    }
    // Replaced in one step: a command planning under the shared project lock may be reading it.
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|e| io_error(parent.display(), e))?;
    // The mode a plain write would have given it (the temporary file is private).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path).map(|m| m.permissions().mode() & 0o777).unwrap_or(0o644);
        temp.as_file().set_permissions(fs::Permissions::from_mode(mode)).map_err(|e| io_error(temp.path().display(), e))?;
    }
    std::io::Write::write_all(&mut temp, contents.as_bytes()).map_err(|e| io_error(temp.path().display(), e))?;
    temp.persist(path).map_err(|e| io_error(path.display(), e.error))?;
    Ok(())
}
