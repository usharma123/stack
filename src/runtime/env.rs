//! The environment a native command runs in, composed in process from the composed manifest,
//! the version 4 lock and the store entries of this host's targets.
//!
//! [`compose_env`] is pure: no subprocess, no disk write, no cache. It reads the file system in
//! one place only, to check that a `path:` tool's directory exists (and whether it has `bin`).
//!
//! `PATH` precedence comes from the composed manifest, never from the lock (which sorts its pins
//! by name):
//! 1. bundle `paths.bin`, in `[[use]]` order;
//! 2. `[tools]` in composed order: a store entry's `bin` directories, a `path:` tool's
//!    `<dir>/bin` (or `<dir>` when it has no `bin`), nothing for `system`;
//! 3. preset services' tools, in composed order, unless the stack names that tool itself, each
//!    exact release once;
//! 4. the caller's `PATH`.
//!
//! Each directory appears once, where it first appears.
//!
//! Variables, lowest precedence first: each tool's own (`env` of its lock target, with `{entry}`
//! and `{state}` expanded; the first tool to set a variable keeps it, as `PATH` does), the
//! implicit Python environment, service connection variables, identity tokens, then the
//! stack's explicit `[env]`, which is literal text and wins over everything else, `PATH`
//! included. Session markers, withholding and secrets are applied on top by the caller.

use crate::compose::Composed;
use crate::error::{Result, StackError};
use crate::runtime::lock::{Kind, Lock, Pin, Target};
use crate::runtime::store;
use indexmap::IndexMap;
use std::collections::{BTreeMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// A store entry as the environment uses it: where it is, the directories it puts on `PATH`
/// and the variables its lock target declares (as templates).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Located {
    pub dir: PathBuf,
    /// Absolute, in the target's order.
    pub bin: Vec<PathBuf>,
    pub env: BTreeMap<String, String>,
}

impl Located {
    /// `entry`, installed for `target`.
    pub(crate) fn new(entry: &store::Entry, target: &Target) -> Located {
        Located { dir: entry.dir.clone(), bin: entry.bin.clone(), env: target.env.clone() }
    }

    /// `bin`, each spelled without `.` components (`<entry>/.` is `<entry>`).
    fn path(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.bin.iter().map(|b| b.components().collect())
    }
}

/// Everything [`compose_env`] reads.
pub(crate) struct Input<'a> {
    /// The checkout.
    pub root: &'a Path,
    /// Stack's state directory: `{state}` is `<state>/tool-state/<tool>`.
    pub state: &'a Path,
    pub stack: &'a Composed,
    pub lock: &'a Lock,
    /// Store entries of the stack's catalog and artifact tools on this host, by tool name.
    pub tools: &'a BTreeMap<String, Located>,
    /// Store entries of preset services' tools on this host, by service name.
    pub services: &'a BTreeMap<String, Located>,
    /// This checkout's service ports.
    pub ports: &'a IndexMap<String, u16>,
    /// Presets' further ports, as `<service>.<role>`.
    pub secondary_ports: &'a IndexMap<String, u16>,
    pub identities: &'a IndexMap<String, String>,
    /// The caller's `PATH`, appended last.
    pub caller_path: Option<&'a OsStr>,
}

/// The writable directory `{state}` names for `tool`: per machine, outside the store.
pub(crate) fn tool_state(state: &Path, tool: &str) -> PathBuf {
    state.join("tool-state").join(tool)
}

/// The environment `input` describes (see the module documentation), `PATH` included.
pub(crate) fn compose_env(input: &Input) -> Result<IndexMap<String, String>> {
    let stack = input.stack;
    let mut path: Vec<PathBuf> = stack.bin_paths.clone();
    let mut tool_env: IndexMap<String, String> = IndexMap::new();
    let mut add_tool_env = |vars: Vec<(String, String)>| {
        for (k, v) in vars {
            tool_env.entry(k).or_insert(v);
        }
    };
    for name in stack.tools.keys() {
        let pin = pin(&input.lock.tools, name, "tool")?;
        match pin.kind {
            Some(Kind::System) => {}
            Some(Kind::Path) => {
                let dir = local_dir(input.root, name, pin.path.as_deref().unwrap_or_default())?;
                let bin = dir.join("bin");
                path.push(if bin.is_dir() { bin } else { dir.clone() });
                add_tool_env(local_env(name, &dir, input.state));
            }
            _ => {
                let located = input.tools.get(name).ok_or_else(|| not_installed(name, &pin.resolved))?;
                path.extend(located.path());
                add_tool_env(expanded(located, &tool_state(input.state, name)));
            }
        }
    }
    let mut releases: HashSet<(&str, &str)> = HashSet::new();
    for name in stack.services.keys() {
        // Services that run no catalog tool (a custom `run`) have no pin.
        let Some(pin) = input.lock.services.iter().find(|p| p.name == *name) else { continue };
        let tool = pin.tool.as_deref().unwrap_or(&pin.name);
        if stack.tools.contains_key(tool) || !releases.insert((tool, pin.resolved.as_str())) {
            continue;
        }
        let located = input.services.get(name).ok_or_else(|| not_installed(tool, &pin.resolved))?;
        path.extend(located.path());
        add_tool_env(expanded(located, &tool_state(input.state, tool)));
    }
    if let Some(caller) = input.caller_path {
        path.extend(std::env::split_paths(caller));
    }

    let mut env = tool_env;
    let python = input.lock.tools.iter().find(|p| p.name == "python").map(|p| p.resolved.as_str()).filter(|v| !v.is_empty());
    env.extend(implicit_env(stack, python));
    let mut ports = input.ports.clone();
    ports.extend(input.secondary_ports.iter().map(|(k, v)| (k.clone(), *v)));
    for (name, e) in &stack.services {
        let Some(port) = input.ports.get(name) else { continue };
        env.extend(service_urls(name, e.value.preset.as_deref(), *port, &ports));
    }
    for (service, token) in input.identities {
        env.insert(crate::manifest::identity_var(service), token.clone());
    }
    env.insert("PATH".into(), joined(dedup(path))?);
    for (k, e) in &stack.env {
        env.insert(k.clone(), e.value.clone());
    }
    Ok(env)
}

/// `base` (a service's environment `PATH`) for one preset service: its own release's `bin`
/// directories first, and no other release of the same tool anywhere, so the server and the
/// tools that ship beside it (`initdb` beside `postgres`) come from one release.
pub(crate) fn service_path(base: &OsStr, service: &Located, others: &[&Located]) -> Result<String> {
    let own: Vec<PathBuf> = service.path().collect();
    let other: HashSet<PathBuf> = others.iter().flat_map(|o| o.path()).filter(|b| !own.contains(b)).collect();
    let mut path = own;
    path.extend(std::env::split_paths(base).filter(|p| !other.contains(p)));
    joined(dedup(path))
}

fn pin<'a>(pins: &'a [Pin], name: &str, kind: &str) -> Result<&'a Pin> {
    pins.iter().find(|p| p.name == name).ok_or_else(|| {
        StackError::new("lock_outdated", format!("stack.lock pins no {kind} named {name}")).hint("run `stack compile` and commit stack.lock")
    })
}

fn not_installed(tool: &str, version: &str) -> StackError {
    StackError::new("tools_not_installed", format!("{tool} {version} is not installed in Stack's store")).with_detail(serde_json::json!({ "tool": tool, "version": version }))
}

/// A `path:` tool's directory, relative to the checkout unless absolute; it must be one.
fn local_dir(root: &Path, name: &str, declared: &str) -> Result<PathBuf> {
    let dir = root.join(declared);
    if dir.is_dir() {
        return Ok(dir);
    }
    Err(StackError::new("missing_path", format!("tools.{name} = \"path:{declared}\": {} is not a directory", dir.display()))
        .hint(format!("create {} or change tools.{name} in stack.toml", dir.display()))
        .with_detail(serde_json::json!({ "tool": name, "path": dir })))
}

/// What a `path:` tool exports: only what the catalog says its tool needs (Go's `GOROOT`, Rust's
/// `CARGO_HOME`), and nothing for any other tool.
fn local_env(name: &str, dir: &Path, state: &Path) -> Vec<(String, String)> {
    match name {
        "go" => vec![("GOROOT".into(), dir.to_string_lossy().into_owned())],
        "rust" => vec![("CARGO_HOME".into(), tool_state(state, name).to_string_lossy().into_owned())],
        _ => Vec::new(),
    }
}

/// `located`'s variables with `{entry}` and `{state}` replaced, in one pass so that neither
/// path is read as a placeholder.
fn expanded(located: &Located, state: &Path) -> Vec<(String, String)> {
    let entry = located.dir.to_string_lossy();
    let state = state.to_string_lossy();
    located
        .env
        .iter()
        .map(|(k, template)| {
            let mut out = String::with_capacity(template.len());
            let mut rest = template.as_str();
            while let Some(open) = rest.find('{') {
                out.push_str(&rest[..open]);
                let tail = &rest[open..];
                let (value, len) = if tail.starts_with("{entry}") {
                    (entry.as_ref(), "{entry}".len())
                } else if tail.starts_with("{state}") {
                    (state.as_ref(), "{state}".len())
                } else {
                    ("{", 1)
                };
                out.push_str(value);
                rest = &tail[len..];
            }
            out.push_str(rest);
            (k.clone(), out)
        })
        .collect()
}

fn dedup(path: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    path.into_iter().filter(|p| seen.insert(p.clone())).collect()
}

fn joined(path: Vec<PathBuf>) -> Result<String> {
    let joined: OsString = std::env::join_paths(&path).map_err(|e| StackError::new("invalid_path", format!("cannot put these directories on PATH: {e}")))?;
    joined.into_string().map_err(|p| StackError::new("invalid_path", format!("PATH {} is not UTF-8", Path::new(&p).display())))
}

/// Environment Stack adds beyond what the stack declares, given the exact Python release
/// stack.lock pins (if any). Part of the session fingerprint, so a change here
/// restarts services the way a declared change would.
pub(crate) fn implicit_env(stack: &Composed, python: Option<&str>) -> IndexMap<String, String> {
    let mut env = IndexMap::new();
    if !stack.tools.contains_key("python") {
        return env;
    }
    // uv prefers an active Conda environment, then Python builds it manages itself, over the
    // locked interpreter on PATH; `uv run` and `uv sync` would quietly use another release.
    // Name the locked release and allow only installed interpreters, so uv finds this one on
    // PATH (or a virtualenv built on it). A project's own `[env]` value wins for each variable.
    let mut add = |key: &str, value: &str| {
        if !stack.env.contains_key(key) {
            env.insert(key.to_string(), value.to_string());
        }
    };
    add("UV_PYTHON_PREFERENCE", "only-system");
    if let Some(version) = python.filter(|v| exact_release("python", v)) {
        add("UV_PYTHON", version);
    }
    env
}

/// Offline validation of release pins. Known tools have different release shapes: PostgreSQL
/// and jq use two numeric components, while Python/Node/Redis require three. Others may use
/// calendar or named releases, but never floating selectors.
pub(crate) fn exact_release(tool: &str, version: &str) -> bool {
    if version.is_empty() || version.len() > 128
        || !version.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
        || !version.bytes().any(|b| b.is_ascii_digit())
        || version.starts_with("sub-") || version.starts_with("lts-")
    {
        return false;
    }
    let name = tool.rsplit([':', '/']).next().unwrap_or(tool);
    let components = match name {
        "python" | "node" | "nodejs" | "ruby" | "rust" | "uv" | "redis"
        | "cockroach" | "nats-server" | "spicedb" => 3,
        "postgres" | "postgresql" | "jq" | "go" => 2,
        _ => return !version.bytes().all(|b| b.is_ascii_digit()) || version.len() >= 8,
    };
    let numeric = version.trim_start_matches(|c: char| !c.is_ascii_digit());
    numeric.split('.').take(components).filter(|part| part.starts_with(|c: char| c.is_ascii_digit())).count() == components
}

/// The connection variables of one service on `port`: a preset's exports (see
/// [`crate::supervisor::preset_exports`]), else `<NAME>_URL` and `<NAME>_PORT` (nothing for a
/// name whose variable would start with a digit). `ports` holds the preset's further ports, as
/// `<service>.<role>`.
pub fn service_urls(name: &str, preset: Option<&str>, port: u16, ports: &IndexMap<String, u16>) -> Vec<(String, String)> {
    match preset {
        Some(preset) => {
            // The preset's further ports, reserved as `<service>.<role>` (see `secondary_roles`).
            let secondary: crate::supervisor::Secondary = crate::supervisor::secondary_roles(preset)
                .iter()
                .filter_map(|role| Some((role.to_string(), *ports.get(&format!("{name}.{role}"))?)))
                .collect();
            crate::supervisor::preset_exports(preset, port, &secondary).into_iter().map(|(k, v)| (k.to_string(), v)).collect()
        }
        None if !name.starts_with(|c: char| c.is_ascii_digit()) => {
            let base: String = name.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' }).collect();
            vec![(format!("{base}_URL"), format!("http://127.0.0.1:{port}")), (format!("{base}_PORT"), port.to_string())]
        }
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests;
