//! `bundle.toml` (a shareable definition) and `stack.toml` (a project that uses bundles).

use crate::error::{Result, StackError};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use toml::de::{DeTable, DeValue};

pub const BUNDLE_FILE: &str = "bundle.toml";
pub const PROJECT_FILE: &str = "stack.toml";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleManifest {
    pub bundle: BundleMeta,
    #[serde(default)]
    /// Version requests, as written: a string or a table (see `tool::ToolSpec::parse`).
    pub tools: IndexMap<String, toml::Value>,
    #[serde(default)]
    pub env: IndexMap<String, String>,
    #[serde(default)]
    pub services: IndexMap<String, Service>,
    #[serde(default)]
    pub tasks: IndexMap<String, Task>,
    #[serde(default)]
    pub paths: Paths,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleMeta {
    pub name: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Paths {
    /// Directories inside the bundle to put on PATH.
    #[serde(default)]
    pub bin: Vec<String>,
}

/// A service definition. Either a provider `preset` or a custom `run` command.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Service {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_cmd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_port: Option<u16>,
    /// `"auto"` (default) or a fixed port. Fixed ports belong to projects, not bundles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<toml::Value>,
    /// Opt-in instance check for services without a built-in one. Without it a service is
    /// verified for liveness only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<IdentityProbe>,
    /// Files or directories the running process loaded, relative to the project. When any
    /// changes after the service started, checks report it so the service can be restarted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub watch: Vec<String>,
    /// Services this one needs running first. They are started (and ready) before it; restarting
    /// one, or `up` starting it again, restarts this one after it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    /// Names granted to this service process only. Never store values in a manifest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<String>,
    /// A command run before each start of the service (migrations, seeding, `uv sync`), with
    /// the stack's tools and environment, once the services it depends on are verified. A
    /// failure stops the start with `setup_failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup: Option<String>,
    /// Tasks `up` runs, in order, once per data directory (see `init_tasks`). Composed as its own
    /// key, apart from the rest of the definition. A table that sets only `init` adds it to a
    /// service another layer defines.
    #[serde(default, skip_serializing)]
    pub init: Option<Vec<String>>,
}

/// A command that asks the running service, through the app's own connection settings, which
/// instance it is. It must print exactly the instance token stack gave this checkout's service
/// (`$STACK_IDENTITY_<NAME>` in the service's environment), and nothing else.
///
/// Probes are trusted code from the bundle, like `run`; they are bounded, not sandboxed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdentityProbe {
    /// Run with `sh -c` in the project directory, with the stack's env minus identity tokens.
    pub command: String,
    /// Default 5s, at most 30s. The command's process group is killed at the deadline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<String>,
}

pub const IDENTITY_TIMEOUT_DEFAULT: u64 = 5;
pub const IDENTITY_TIMEOUT_MAX: u64 = 30;

impl IdentityProbe {
    pub fn timeout_secs(&self) -> u64 {
        self.timeout
            .as_deref()
            .and_then(|t| crate::duration::parse_duration(t).ok())
            .unwrap_or(IDENTITY_TIMEOUT_DEFAULT)
    }
}

/// Whether `name` can name a service: one component of a path, as its log file and its data
/// directory are named after it (not empty, `.` or `..`, and without `/` or NUL). Every other
/// name a TOML key can hold is one.
pub fn valid_service_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains(['/', '\0'])
}

/// The variable through which a service learns its instance token.
pub fn identity_var(service: &str) -> String {
    format!(
        "STACK_IDENTITY_{}",
        service
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' })
            .collect::<String>()
    )
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Task {
    pub run: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Services that must verify before `stack run` starts the task, each checked to name a
    /// service the stack defines (`unknown_service` otherwise). Omitted, every service must
    /// verify; `[]`, none need to. A listed service's `depends_on` is not added. A service the
    /// task does not require runs it either way, its endpoints withheld while it is unverified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub services: Option<Vec<String>>,
    /// Checkout-relative file patterns that contribute to this task's init digest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<String>,
    /// Names of secrets the task is granted (never values). Resolved by stack when the
    /// task runs; see `secrets.rs`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectManifest {
    #[serde(rename = "use", default)]
    pub uses: Vec<UseEntry>,
    #[serde(default)]
    /// Version requests, as written: a string or a table (see `tool::ToolSpec::parse`).
    pub tools: IndexMap<String, toml::Value>,
    #[serde(default)]
    pub env: IndexMap<String, String>,
    #[serde(default)]
    pub services: IndexMap<String, Service>,
    #[serde(default)]
    pub tasks: IndexMap<String, Task>,
    /// Explicit resolutions. The only way to replace a value another layer defines.
    #[serde(rename = "override", default)]
    pub overrides: Overrides,
    /// Opt-in links to the stack's agent skills. Project only: a bundle cannot write into a
    /// project's tree.
    #[serde(default)]
    pub skills: Option<SkillsConfig>,
    /// Artifact locking: which platforms stack.lock covers and whether coverage is required.
    /// Project only; a bundle cannot set it.
    #[serde(default)]
    pub lock: LockSettings,
    /// Session defaults (`default_ttl`). Project only; a bundle cannot set it.
    #[serde(default)]
    pub session: Option<SessionSettings>,
    /// Project-only settings. Bundles cannot relax the checkout's policy.
    #[serde(default)]
    pub security: Security,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Security {
    pub clean_env: bool,
    pub local_endpoints: LocalEndpoints,
}

/// How the native Postgres and Redis presets listen and authenticate.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalEndpoints {
    #[default]
    Legacy,
    Auth,
    Uds,
}

/// `[session]` in stack.toml.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionSettings {
    /// The lease TTL a session gets when the command starting it names no lease (`30m`, `2h`).
    #[serde(default)]
    pub default_ttl: Option<String>,
}

impl ProjectManifest {
    /// `[session] default_ttl` in seconds, checked: `manifest_invalid` when it is not a
    /// duration `--ttl` accepts.
    pub fn default_ttl_secs(&self) -> Result<Option<u64>> {
        let Some(text) = self.session.as_ref().and_then(|s| s.default_ttl.as_deref()) else { return Ok(None) };
        let invalid = |why: String| {
            StackError::new("manifest_invalid", format!("{PROJECT_FILE}: [session] default_ttl {text:?}: {why}"))
                .hint("write a positive duration such as \"30m\", \"2h\" or \"90s\", as `--ttl` takes")
                .with_detail(serde_json::json!({ "file": PROJECT_FILE, "key": "session.default_ttl", "value": text }))
        };
        match crate::duration::parse_duration(text) {
            Ok(0) => Err(invalid("a session would expire as soon as it started".into())),
            Ok(secs) => Ok(Some(secs)),
            Err(e) => Err(invalid(e.message)),
        }
    }
}

/// `[skills]` in stack.toml.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillsConfig {
    /// Directory, relative to the project root, where `up` and `install` link available skills.
    pub dir: String,
}

/// `[lock]` as written; see `runtime::policy::Policy` for defaults and validation.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockSettings {
    /// Platform names (`macos-arm64`, `linux-x64`), or `current`.
    #[serde(default)]
    pub platforms: Option<Vec<String>>,
    /// `best-effort` (default) or `required`.
    #[serde(default)]
    pub artifacts: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UseEntry {
    /// `git+<url>?ref=<ref>` or `path:<dir>`
    pub bundle: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Overrides {
    #[serde(default)]
    /// Version requests, as written: a string or a table (see `tool::ToolSpec::parse`).
    pub tools: IndexMap<String, toml::Value>,
    #[serde(default)]
    pub env: IndexMap<String, String>,
    #[serde(default)]
    pub services: IndexMap<String, Service>,
    #[serde(default)]
    pub tasks: IndexMap<String, Task>,
}

impl Service {
    /// A table that sets `init` and nothing else: it extends a service defined elsewhere.
    pub fn init_only(&self) -> bool {
        self.init.is_some() && Service { init: None, ..self.clone() } == Service::default()
    }

    pub fn validate(&self, name: &str, origin: &str) -> Result<()> {
        self.check(name, origin).map_err(|e| e.about("service", name, origin))
    }

    fn check(&self, name: &str, origin: &str) -> Result<()> {
        if !valid_service_name(name) {
            return Err(StackError::new("invalid_service", format!("service {name:?} in {origin}: a service name is one path component"))
                .hint("name it without `/` or NUL, and not `.` or `..`: its log file and data directory are named after it"));
        }
        if self.init_only() {
            return Ok(());
        }
        if self.preset.is_some() == self.run.is_some() {
            return Err(StackError::new(
                "invalid_service",
                format!("service '{name}' in {origin} must set exactly one of `preset` or `run`"),
            ));
        }
        for (field, value) in [("version", &self.version), ("preset", &self.preset)] {
            if value.as_deref().is_some_and(crate::tool::templated) {
                return Err(StackError::new(
                    "invalid_service",
                    format!("service '{name}' in {origin}: `{field}` must not contain template syntax (`{{{{`, `{{%` or `{{#`)"),
                )
                .hint("Stack does not evaluate templates in versions; write the literal version request")
                .with_detail(serde_json::json!({ "service": name, "origin": origin, "field": field })));
            }
        }
        if let Some(probe) = &self.identity {
            if matches!(self.preset.as_deref(), Some("postgres" | "redis")) {
                return Err(StackError::new(
                    "invalid_service",
                    format!("service '{name}' in {origin} sets `identity`, but its preset already has a built-in instance check"),
                ));
            }
            if probe.command.trim().is_empty() {
                return Err(StackError::new(
                    "invalid_service",
                    format!("service '{name}' in {origin} has an empty identity command"),
                ));
            }
            if let Some(t) = &probe.timeout {
                let secs = crate::duration::parse_duration(t).map_err(|e| {
                    StackError::new("invalid_service", format!("service '{name}' in {origin}: identity timeout: {}", e.message))
                })?;
                if !(1..=IDENTITY_TIMEOUT_MAX).contains(&secs) {
                    return Err(StackError::new(
                        "invalid_service",
                        format!("service '{name}' in {origin}: identity timeout must be 1s to {IDENTITY_TIMEOUT_MAX}s"),
                    ));
                }
            }
        }
        match &self.port {
            None => {}
            Some(toml::Value::String(s)) if s == "auto" => {}
            Some(toml::Value::Integer(p)) if (1..=65535).contains(p) => {}
            Some(other) => {
                return Err(StackError::new(
                    "invalid_service",
                    format!("service '{name}' in {origin} has port {other}; use \"auto\" or 1-65535"),
                ));
            }
        }
        Ok(())
    }

    /// The pinned port, if any. Only meaningful after `validate`.
    pub fn fixed_port(&self) -> Option<u16> {
        match &self.port {
            Some(toml::Value::Integer(p)) => u16::try_from(*p).ok(),
            _ => None,
        }
    }
}

pub fn read_project(root: &Path) -> Result<ProjectManifest> {
    parse_project(&read_text(root)?, root)
}

/// The text of stack.toml in `root`.
pub(crate) fn read_text(root: &Path) -> Result<String> {
    let path = root.join(PROJECT_FILE);
    fs::read_to_string(&path).map_err(|e| {
        let error = StackError::new("manifest_missing", format!("cannot read {}: {e}", path.display()));
        if e.kind() == std::io::ErrorKind::NotFound {
            return error;
        }
        StackError { no_next: true, ..error.hint("make stack.toml a readable file of UTF-8 text") }
    })
}

/// `text` as the stack.toml of `root`.
pub(crate) fn parse_project(text: &str, root: &Path) -> Result<ProjectManifest> {
    let project: ProjectManifest = parse(text).map_err(|e| e.into_error("manifest_invalid", &root.join(PROJECT_FILE), None))?;
    project.default_ttl_secs()?;
    Ok(project)
}

/// The manifest of the bundle at `dir`, parsed from `bytes`: the very bytes of its [`BUNDLE_FILE`]
/// the bundle's content hash covered (see [`crate::hash::hash_keeping`]), `None` when the tree
/// hashed had none. The manifest a compile uses is the one stack.lock pins, even if the file
/// changes while it runs.
pub fn parse_bundle(bytes: Option<&[u8]>, dir: &Path, source: &str) -> Result<BundleManifest> {
    let path = dir.join(BUNDLE_FILE);
    let bytes = bytes.ok_or_else(|| StackError::new("bundle_invalid", format!("{source} has no readable {BUNDLE_FILE}: it is not in the bundle")))?;
    let text = std::str::from_utf8(bytes).map_err(|e| StackError::new("bundle_invalid", format!("{source} has no readable {BUNDLE_FILE}: {e}")))?;
    parse_bundle_text(text, &path, source)
}

pub fn read_bundle(dir: &Path, source: &str) -> Result<BundleManifest> {
    let path = dir.join(BUNDLE_FILE);
    if fs::symlink_metadata(&path).is_ok_and(|m| !m.is_file()) {
        return Err(StackError::new(
            "bundle_invalid",
            format!("{source}: {BUNDLE_FILE} is not a regular file; bundles contain only regular files and directories"),
        )
        .hint(format!("replace {BUNDLE_FILE} with a regular file, then retry")));
    }
    let text = fs::read_to_string(&path).map_err(|e| {
        StackError::new("bundle_invalid", format!("{source} has no readable {BUNDLE_FILE}: {e}"))
    })?;
    parse_bundle_text(&text, &path, source)
}

/// Names are printed verbatim and copied into locks, origins and diagnostics. Check the
/// decoded strings on both compile and publish, before even an overridden definition can
/// contribute a name. Values such as commands and environment contents are not names.
fn parse_bundle_text(text: &str, path: &Path, source: &str) -> Result<BundleManifest> {
    let manifest: BundleManifest = parse_untrusted(text).map_err(|e| e.into_error("bundle_invalid", path, Some(source)))?;
    let check = |field: &str, name: &str| {
        const MAX_NAME_CHARS: usize = 200;
        let why = if name.chars().nth(MAX_NAME_CHARS).is_some() {
            format!("is longer than {MAX_NAME_CHARS} characters")
        } else if name.trim().is_empty() {
            "is blank".to_string()
        } else if let Some(c) = name.chars().find(|&c| forbidden_name_char(c)) {
            format!("contains a control or separator character (U+{:04X})", c as u32)
        } else {
            return Ok(());
        };
        let shown = if field.ends_with(".secrets") { String::new() } else { format!(" '{}'", crate::error::shown_archive_text(name)) };
        Err(StackError::new("bundle_invalid", format!("{source}: {}: name{shown} in {field} {why}", path.display()))
            .hint("rename it in bundle.toml and update references to it")
            .with_detail(serde_json::json!({ "file": path.to_string_lossy(), "source": source, "field": field })))
    };
    check("bundle.name", &manifest.bundle.name)?;
    for name in manifest.tools.keys() {
        check("tools", name)?;
    }
    for name in manifest.env.keys() {
        check("env", name)?;
    }
    for (name, service) in &manifest.services {
        check("services", name)?;
        if let Some(preset) = &service.preset {
            check("services.<name>.preset", preset)?;
        }
        for dependency in &service.depends_on {
            check("services.<name>.depends_on", dependency)?;
        }
        for task in service.init.iter().flatten() {
            check("services.<name>.init", task)?;
        }
        for secret in &service.secrets {
            check("services.<name>.secrets", secret)?;
        }
    }
    for (name, task) in &manifest.tasks {
        check("tasks", name)?;
        for service in task.services.iter().flatten() {
            check("tasks.<name>.services", service)?;
        }
        for secret in &task.secrets {
            check("tasks.<name>.secrets", secret)?;
        }
    }
    Ok(manifest)
}

/// C0, DEL, C1, Unicode line and paragraph separators, and Unicode bidi controls.
/// Keep spaces, punctuation, combining marks and other scripts exactly as written.
fn forbidden_name_char(c: char) -> bool {
    c.is_control() || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// `e` with the file, line and column of every service, tool, task or variable its details name,
/// where `text`, the stack.toml of `root`, defines it.
pub(crate) fn locate_entries(mut e: StackError, root: &Path, text: &str) -> StackError {
    let Ok(doc) = DeTable::parse(text) else { return e };
    for detail in &mut e.details {
        let key = [("service", "services"), ("tool", "tools"), ("task", "tasks"), ("env", "env")].into_iter().find_map(|(kind, table)| {
            let name = detail.get(kind)?.as_str()?;
            let layer = match detail.get("origin")?.as_str()? {
                "project" => doc.get_ref(),
                origin if origin.starts_with("bundle:") => return None,
                _ => doc.get_ref().get("override")?.get_ref().as_table()?,
            };
            Some(layer.get(table)?.get_ref().as_table()?.get_key_value(name)?.0.span().start)
        });
        if let Some(offset) = key {
            let (line, column) = line_column(text, offset);
            detail["file"] = root.join(PROJECT_FILE).to_string_lossy().into();
            detail["line"] = line.into();
            detail["column"] = column.into();
        }
    }
    e
}

/// A TOML document that failed to parse or to match its schema, located in its text.
#[derive(Debug)]
struct ParseFailure {
    message: String,
    at: Option<Location>,
    hint: Option<String>,
    /// The document's further unknown keys, each with none of its own.
    more: Vec<ParseFailure>,
}

#[derive(Debug, PartialEq)]
struct Location {
    /// 1-based line.
    line: usize,
    /// 1-based, in characters rather than bytes, as editors count.
    column: usize,
    /// The line, then a caret under the column; empty for a line that is not [`quotable`].
    excerpt: String,
}

/// Longest stretch of one line an excerpt shows; longer lines are cut around the column.
const EXCERPT_WIDTH: usize = 100;

/// `c` as a bundle's excerpt shows it: as it is if printable (tabs too, so the caret lines up),
/// else escaped as `\u{..}`. Quotes and backslashes stay as written, as the bundle has them.
fn shown_toml_char(c: char) -> String {
    let escaped: String = c.escape_debug().collect();
    if c == '\t' || matches!(c, '\\' | '\'' | '"') || !escaped.starts_with('\\') {
        c.to_string()
    } else {
        escaped
    }
}

/// Parses the project's own `stack.toml`: its text is the reader's, shown as written.
fn parse<T: serde::de::DeserializeOwned>(text: &str) -> std::result::Result<T, ParseFailure> {
    parse_shown(text, false)
}

/// Parses a fetched bundle's `bundle.toml`: the parser's message, which can echo the bundle's
/// text, is escaped and bounded like other bundle text, and the excerpt is escaped.
fn parse_untrusted<T: serde::de::DeserializeOwned>(text: &str) -> std::result::Result<T, ParseFailure> {
    parse_shown(text, true)
}

fn parse_shown<T: serde::de::DeserializeOwned>(text: &str, untrusted: bool) -> std::result::Result<T, ParseFailure> {
    toml::from_str(text).map_err(|e| {
        let mut more: Vec<_> = further_unknown_keys::<T>(text, &e).iter().map(|e| parse_failure(text, untrusted, e)).collect();
        more.iter_mut().filter_map(|f| f.at.as_mut()).for_each(|at| at.excerpt.clear());
        ParseFailure { more, ..parse_failure(text, untrusted, &e) }
    })
}

const MAX_MISTAKES: usize = 8;

/// The unknown keys `text` has besides the one `first` reports, found by reading it again
/// without each key already reported.
fn further_unknown_keys<T: serde::de::DeserializeOwned>(text: &str, first: &toml::de::Error) -> Vec<toml::de::Error> {
    let mut found = Vec::new();
    let Ok(mut doc) = DeTable::parse(text) else { return found };
    while found.len() + 1 < MAX_MISTAKES && remove_key(doc.get_mut(), found.last().unwrap_or(first)) {
        match T::deserialize(toml::Deserializer::from(doc.clone())) {
            Err(e) if unknown_name(e.message()).is_some() => found.push(e),
            _ => break,
        }
    }
    found
}

/// Removes the key `e` points at from `table` or a table in it, and returns whether there is one.
fn remove_key(table: &mut DeTable, e: &toml::de::Error) -> bool {
    if let Some(key) = table.keys().find(|k| Some(k.span()) == e.span()).cloned() {
        return table.remove(&key).is_some();
    }
    table.iter_mut().any(|(_, value)| if let DeValue::Table(inner) = value.get_mut() { remove_key(inner, e) } else { false })
}

/// The name serde refused and those it accepts there, from an ``unknown field `...` `` or
/// ``unknown variant `...` `` message.
fn unknown_name(message: &str) -> Option<(&str, Vec<&str>)> {
    let (found, expected) = message.strip_prefix("unknown ")?.rsplit_once(", expected ")?;
    let given = found.split_once('`')?.1.strip_suffix('`')?;
    Some((given, expected.split('`').skip(1).step_by(2).collect()))
}

fn parse_failure(text: &str, untrusted: bool, e: &toml::de::Error) -> ParseFailure {
    let raw = e.message().trim_end();
    let message = if untrusted { shown_parser_message(raw) } else { raw.to_string() };
    let at = error_offset(e).map(|offset| match untrusted {
        true => locate_shown(text, offset, true),
        false => locate(text, offset),
    });
    let hint = unknown_name(raw).and_then(|(given, known)| Some(format!("did you mean `{}`?", crate::error::closest(given, &known)?)));
    ParseFailure { at, message, hint, more: Vec::new() }
}

/// A bundle's parser message, escaped and bounded like other bundle text. A message too long to
/// show whole that has serde's shape (`invalid type: string "...", expected a sequence`, or
/// `unknown field `...`, expected one of ...`) keeps its explanation: the `expected ...` tail,
/// which serde words from the schema and puts last, is kept (itself bounded to half the limit) and
/// the echoed bundle text before it is cut to the rest. It splits at the last `, expected `.
fn shown_parser_message(raw: &str) -> String {
    use crate::error::{shown_archive_text, shown_archive_text_within, MAX_SHOWN_ARCHIVE_TEXT};
    const SERDE_FORMS: [&str; 5] = ["invalid type: ", "invalid value: ", "invalid length ", "unknown field `", "unknown variant `"];
    let fits = raw.chars().try_fold(0, |n, c| Some(n + c.escape_debug().count()).filter(|n| *n <= MAX_SHOWN_ARCHIVE_TEXT)).is_some();
    let split = raw.rsplit_once(", expected ").filter(|(found, _)| SERDE_FORMS.iter().any(|form| found.starts_with(form)));
    let Some((found, expected)) = split.filter(|_| !fits) else {
        return shown_archive_text(raw);
    };
    let expected = shown_archive_text_within(&format!("expected {expected}"), MAX_SHOWN_ARCHIVE_TEXT / 2);
    let found = shown_archive_text_within(found, MAX_SHOWN_ARCHIVE_TEXT - ", ".len() - expected.chars().count());
    format!("{found}, {expected}")
}

/// The byte offset a TOML error is reported at. Only a key missing from the document itself has
/// no place in the text to show; it is reported at an empty span. Every other error, syntax
/// errors included, is located, even one spanning the whole document: a key missing from a
/// table points at the table.
fn error_offset(e: &toml::de::Error) -> Option<usize> {
    let whole_document = e.message().starts_with("missing field ") && e.span().is_some_and(|span| span.is_empty());
    e.span().filter(|_| !whole_document).map(|span| span.start)
}

/// The line and column of a TOML error in a file whose errors are reported without an
/// excerpt. Some parser messages name neither the key nor its table (a duplicate key is only
/// "duplicate key"): the location says which.
pub(crate) fn error_line_column(text: &str, e: &toml::de::Error) -> Option<(usize, usize)> {
    error_offset(e).map(|offset| line_column(text, offset))
}

impl ParseFailure {
    /// `<file>:<line>:<column>: <message>` and the excerpt. A bundle names its `use` source
    /// first. The details repeat the location for programs. Further unknown keys are listed after it.
    fn into_error(mut self, code: &'static str, file: &Path, source: Option<&str>) -> StackError {
        let more = std::mem::take(&mut self.more);
        if !more.is_empty() {
            let errors = std::iter::once(self).chain(more).map(|f| f.into_error(code, file, source)).collect();
            return StackError::combined(errors, "fix each mistake at the line and column the message names, then retry");
        }
        let origin = source.map(|s| format!("{s}: ")).unwrap_or_default();
        let mut detail = serde_json::json!({ "file": file.to_string_lossy() });
        if let Some(source) = source {
            detail["source"] = source.into();
        }
        if self.at.as_ref().is_some_and(|at| at.excerpt.is_empty()) && self.message.starts_with("invalid ") {
            self.message = self.message.rsplit_once(", ").map_or("invalid value", |(_, expected)| expected).to_string();
        }
        let message = match &self.at {
            Some(at) => {
                detail["line"] = at.line.into();
                detail["column"] = at.column.into();
                format!("{origin}{}:{}:{}: {}\n{}", file.display(), at.line, at.column, self.message, at.excerpt).trim_end().to_string()
            }
            None => format!("{origin}{}: {}", file.display(), self.message),
        };
        StackError { hint: self.hint, ..StackError::new(code, message) }.with_detail(detail)
    }
}

/// `offset`, or the start of the character it is inside; at most the end of `text`.
fn char_start(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

/// The line and column (in characters) of byte `offset` of `text`, moved as [`char_start`] moves it.
fn line_column(text: &str, offset: usize) -> (usize, usize) {
    let offset = char_start(text, offset);
    let start = text[..offset].rfind('\n').map_or(0, |i| i + 1);
    (text[..start].matches('\n').count() + 1, text[start..offset].chars().count() + 1)
}

/// Where byte `offset` of `text` is. Offsets past the end, or inside a character, are moved
/// back to the nearest character start.
fn locate(text: &str, offset: usize) -> Location {
    locate_shown(text, offset, false)
}

/// As [`locate`]; an untrusted text's excerpt shows control characters escaped.
/// The window `[from, to)` of a bundle's `row` that an excerpt shows around `at`: at most
/// [`EXCERPT_WIDTH`] characters once escaped (see [`shown_toml_char`]), up to half of them
/// before `at`, and more before it only when the row ends sooner. For a row with nothing to
/// escape this is the window a project's excerpt shows.
fn shown_window(row: &[char], at: usize) -> (usize, usize) {
    let width = |c: char| shown_toml_char(c).chars().count();
    let (mut from, mut to, mut used) = (at, at, 0);
    while from > 0 && used + width(row[from - 1]) <= EXCERPT_WIDTH / 2 {
        from -= 1;
        used += width(row[from]);
    }
    while to < row.len() && used + width(row[to]) <= EXCERPT_WIDTH {
        used += width(row[to]);
        to += 1;
    }
    while from > 0 && used + width(row[from - 1]) <= EXCERPT_WIDTH {
        from -= 1;
        used += width(row[from]);
    }
    (from, to)
}

/// Whether an error may show `line`: no inline table, no element of an array begun earlier, and
/// nothing named like a credential.
fn quotable(line: &str) -> bool {
    !line.contains('{') && !line.trim_start().starts_with(['"', '\'']) && !crate::session::is_sensitive_key(line)
}

fn locate_shown(text: &str, offset: usize, untrusted: bool) -> Location {
    let offset = char_start(text, offset);
    let start = text[..offset].rfind('\n').map_or(0, |i| i + 1);
    let end = text[offset..].find('\n').map_or(text.len(), |i| offset + i);
    let (line, column) = line_column(text, offset);
    let before = column - 1;
    let row: Vec<char> = text[start..end].trim_end_matches('\r').chars().collect();

    let (from, to) = if untrusted {
        shown_window(&row, before.min(row.len()))
    } else {
        let from = before.saturating_sub(EXCERPT_WIDTH / 2).min(row.len().saturating_sub(EXCERPT_WIDTH));
        (from, (from + EXCERPT_WIDTH).min(row.len()))
    };
    let cut_before = if from > 0 { "…" } else { "" };
    let cut_after = if to < row.len() { "…" } else { "" };
    let show = |chars: &[char]| -> String {
        if untrusted { chars.iter().copied().map(shown_toml_char).collect() } else { chars.iter().collect() }
    };
    let shown = show(&row[from..to]);
    let pad: String = cut_before
        .chars()
        .chain(show(&row[from..before.min(row.len())]).chars())
        .map(|c| if c == '\t' { '\t' } else { ' ' })
        .collect();
    let number = line.to_string();
    let gutter = " ".repeat(number.len());
    let excerpt = format!("{gutter} |\n{number} | {cut_before}{shown}{cut_after}\n{gutter} | {pad}^");
    Location { line, column: before + 1, excerpt: if quotable(&text[start..end]) { excerpt } else { String::new() } }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_bundle_readers_check_decoded_names_before_composition() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(BUNDLE_FILE);
        let source = "path:../bundle";
        for (field, manifest) in [
            ("bundle.name", "[bundle]\nname=\"BAD\"\n"),
            ("tools", "[bundle]\nname='b'\n[tools]\n\"BAD\"='system'\n"),
            ("env", "[bundle]\nname='b'\n[env]\n\"BAD\"='value'\n"),
            ("services", "[bundle]\nname='b'\n[services.\"BAD\"]\ninit=[]\n"),
            ("services.<name>.preset", "[bundle]\nname='b'\n[services.db]\npreset=\"BAD\"\n"),
            ("services.<name>.depends_on", "[bundle]\nname='b'\n[services.db]\nrun='x'\ndepends_on=['ok', \"BAD\"]\n"),
            ("services.<name>.init", "[bundle]\nname='b'\n[services.db]\ninit=['ok', \"BAD\"]\n"),
            ("services.<name>.secrets", "[bundle]\nname='b'\n[services.db]\nsecrets=['OK', \"BAD\"]\n"),
            ("tasks", "[bundle]\nname='b'\n[tasks.\"BAD\"]\nrun='x'\n"),
            ("tasks.<name>.services", "[bundle]\nname='b'\n[tasks.t]\nrun='x'\nservices=['ok', \"BAD\"]\n"),
            ("tasks.<name>.secrets", "[bundle]\nname='b'\n[tasks.t]\nrun='x'\nsecrets=['OK', \"BAD\"]\n"),
        ] {
            let text = manifest.replace("BAD", r"bad\e[2J\nline");
            fs::write(&path, &text).unwrap();
            for result in [parse_bundle(Some(text.as_bytes()), dir.path(), source), read_bundle(dir.path(), source)] {
                let err = result.unwrap_err();
                assert_eq!(err.code, "bundle_invalid", "{field}: {err}");
                assert!(err.message.contains(field), "{field}: {err}");
                if field.ends_with(".secrets") {
                    assert!(!err.message.contains("bad") && err.message.contains("U+001B"), "{field}: {err}");
                } else {
                    assert!(err.message.contains(r"bad\u{1b}[2J\nline"), "{field}: {err}");
                }
                assert!(!err.message.chars().any(char::is_control), "{field}: {err:?}");
                assert_eq!(err.details, [serde_json::json!({ "source": source, "file": path, "field": field })]);
            }
        }
    }

    #[test]
    #[cfg(unix)]
    fn bundle_name_errors_can_report_a_cache_path_that_is_not_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let dir = Path::new(std::ffi::OsStr::from_bytes(b"/cache-\xff/bundle"));
        for value in ["''", "42"] {
            let text = format!("[bundle]\nname = {value}\n");
            let err = parse_bundle(Some(text.as_bytes()), dir, "oci:x").unwrap_err();
            assert_eq!(err.code, "bundle_invalid");
            assert_eq!(err.details[0]["file"], "/cache-\u{fffd}/bundle/bundle.toml");
        }
    }

    #[test]
    fn bundle_names_are_nonblank_single_line_labels_of_at_most_200_characters() {
        let parse_name = |name: &str| {
            let text = format!("[bundle]\nname=\"{name}\"\n");
            parse_bundle(Some(text.as_bytes()), Path::new("/fixture"), "path:fixture")
        };
        let at_limit = "界".repeat(200);
        assert_eq!(parse_name(&at_limit).unwrap().bundle.name, at_limit);
        let name = " Cafe\u{301} 👩\u{200d}💻 ";
        assert_eq!(parse_name(name).unwrap().bundle.name, name);
        let too_long = format!("{at_limit}x");
        for bad in [
            "", "  ", "\u{3000}", r"a\u0000b", r"a\tb", r"a\rb", r"a\x7fb", r"a\u009bb", r"a\u2028b", r"a\u2029b",
            r"a\u061cb", r"a\u200fb", r"a\u202eb", r"a\u2066b", &too_long,
        ] {
            let err = parse_name(bad).unwrap_err();
            assert_eq!(err.code, "bundle_invalid", "{bad:?}: {err}");
            assert!(err.message.contains("bundle.name"), "{err}");
        }
        let err = parse_name(&format!("{}after-the-limit", r"\u202e".repeat(4096))).unwrap_err();
        let shown = crate::error::shown_archive_text(&"\u{202e}".repeat(4096));
        assert!(shown.ends_with("...") && err.message.contains(&shown), "{err:?}");
        assert!(err.message.contains("200") && !err.message.contains('\u{202e}'), "{err:?}");
        let json = serde_json::to_string(&err).unwrap();
        assert!(json.len() < 1024 && !json.contains("after-the-limit"), "{} bytes", json.len());
    }

    #[test]
    fn bundle_parse_errors_escape_the_bundle_text_and_keep_the_caret_aligned() {
        let dir = Path::new("/cache/oci-x");
        let caret_under = |err: &StackError| {
            let lines: Vec<&str> = err.message.lines().collect();
            let (row, caret) = (lines[lines.len() - 2], lines[lines.len() - 1]);
            (row.to_string(), row[caret.find('^').unwrap()..].to_string())
        };
        let err = parse_bundle(Some(b"x = \"\x1b[2J\"\n"), dir, "oci:x").unwrap_err();
        assert!(!err.message.chars().any(|c| c.is_control() && c != '\n'), "{:?}", err.message);
        let (row, at) = caret_under(&err);
        assert!(row.ends_with("x = \"\\u{1b}[2J\""), "{row}");
        assert!(at.starts_with("\\u{1b}"), "caret under the escape: {row}");
        assert_eq!(err.details[0]["column"], 6, "the source column is kept");
        let err = parse_bundle(Some("x = \"\u{202e}\" !\n".as_bytes()), dir, "oci:x").unwrap_err();
        let (row, at) = caret_under(&err);
        assert!(row.ends_with("x = \"\\u{202e}\" !"), "{row}");
        assert_eq!(at, "!", "caret under the error: {row}");
        assert_eq!(err.details[0]["column"], 9, "the source column is kept");
        let err = parse_bundle(Some(b"\"\\u001b]52;c;x\\u0007\" = 1\n"), dir, "oci:x").unwrap_err();
        assert!(!err.message.chars().any(|c| c.is_control() && c != '\n'), "{:?}", err.message);
        assert!(err.message.contains("\\u{1b}]52;c;x\\u{7}"), "{}", err.message);
    }

    #[test]
    fn project_syntax_errors_render_as_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PROJECT_FILE);
        for (text, expected) in [
            ("[project\nname = 'x'\n", "1:9: unclosed table, expected `]`\n  |\n1 | [project\n  |         ^"),
            ("[project]\nname = \n", "2:8: string values must be quoted, expected literal string\n  |\n2 | name = \n  |        ^"),
        ] {
            fs::write(&path, text).unwrap();
            let err = read_project(dir.path()).unwrap_err();
            assert_eq!(err.message, format!("{}:{expected}", path.display()));
        }
    }

    #[test]
    fn bundle_parser_messages_are_bounded() {
        let key = "k".repeat(4096);
        let text = format!("[bundle]\nname = 'b'\n{key} = 1\n");
        let err = parse_bundle(Some(text.as_bytes()), Path::new("/cache/oci-x"), "oci:x").unwrap_err();
        let (head, _excerpt) = err.message.split_once('\n').unwrap();
        let shown = head.split_once(": ").and_then(|(_, rest)| rest.split_once(": ")).map(|(_, m)| m).unwrap();
        assert!(shown.chars().count() <= crate::error::MAX_SHOWN_ARCHIVE_TEXT, "{shown}");
        assert!(shown.starts_with("unknown field `kkk") && shown.contains("kkk..., expected one of `name`, `version`"), "{shown}");
        assert!(err.message.len() < 1024, "the key is not shown in full: {} bytes", err.message.len());
    }

    #[test]
    fn an_over_long_bundle_value_keeps_what_the_field_expected() {
        let cap = crate::error::MAX_SHOWN_ARCHIVE_TEXT;
        let long = "a".repeat(300);
        for (field, toml) in [
            ("paths.bin", format!("[paths]\nbin = '{long}'\n")),
            ("depends_on", format!("[services.s]\nrun = 'x'\ndepends_on = '{long}'\n")),
            ("watch", format!("[services.s]\nrun = 'x'\nwatch = '{long}'\n")),
            ("init", format!("[services.s]\nrun = 'x'\ninit = '{long}'\n")),
            ("service secrets", format!("[services.s]\nrun = 'x'\nsecrets = '{long}'\n")),
            ("task services", format!("[tasks.t]\nrun = 'x'\nservices = '{long}'\n")),
            ("task secrets", format!("[tasks.t]\nrun = 'x'\nsecrets = '{long}'\n")),
        ] {
            let f = parse_untrusted::<BundleManifest>(&format!("[bundle]\nname = 'b'\n{toml}")).unwrap_err();
            assert!(f.message.starts_with("invalid type: string \\\"aaa"), "{field}: {}", f.message);
            assert!(f.message.ends_with("aaa..., expected a sequence"), "{field}: {}", f.message);
            assert!(f.message.chars().count() <= cap, "{field}: {}", f.message.chars().count());
        }
        let f = parse_untrusted::<BundleManifest>("[bundle]\nname = 'b'\n[paths]\nbin = 'bin'\n").unwrap_err();
        assert_eq!(f.message, "invalid type: string \\\"bin\\\", expected a sequence");
        let hostile = format!("x, expected a string\\u001b[2J{}", "\\u0007".repeat(200));
        let text = format!("[bundle]\nname = 'b'\n[paths]\nbin = \"{hostile}\"\n");
        let f = parse_untrusted::<BundleManifest>(&text).unwrap_err();
        assert!(f.message.ends_with("..., expected a sequence"), "{}", f.message);
        assert!(f.message.contains("x, expected a string\\\\u{1b}[2J\\\\u{7}"), "{}", f.message);
        assert!(f.message.chars().count() <= cap, "{}", f.message);
        let err = parse_bundle(Some(text.as_bytes()), Path::new("/cache/oci-x"), "oci:x").unwrap_err();
        assert!(!err.message.chars().any(|c| c.is_control() && c != '\n'), "{:?}", err.message);
        let f = failure(&format!("[services.s]\nrun = 'x'\nwatch = '{long}'\n"));
        assert_eq!(f.message, format!("invalid type: string \"{long}\", expected a sequence"));
    }

    #[test]
    fn a_bundle_excerpt_is_bounded_after_escaping_with_the_caret_in_place() {
        let rlo = "\u{202e}".repeat(300);
        let text = format!("[bundle]\nname = 'b'\n[paths]\nbin = \"{rlo}\"\n");
        let at = parse_untrusted::<BundleManifest>(&text).unwrap_err().at.unwrap();
        let lines: Vec<&str> = at.excerpt.lines().collect();
        let row = lines[1].strip_prefix("4 | ").unwrap();
        assert!(row.chars().count() <= EXCERPT_WIDTH + 1, "{} characters: {row}", row.chars().count());
        assert!(row.starts_with("bin = \"\\u{202e}") && row.ends_with("\\u{202e}…"), "{row}");
        let caret = lines[2].strip_prefix("  | ").unwrap();
        let under = |row: &str, caret: &str| row.chars().skip(caret.chars().position(|c| c == '^').unwrap()).collect::<String>();
        assert!(under(row, caret).starts_with("\"\\u{202e}"), "{row}\n{caret}");
        let text = format!("x = \"{rlo}\" !\n");
        let at = parse_untrusted::<BundleManifest>(&text).unwrap_err().at.unwrap();
        let lines: Vec<&str> = at.excerpt.lines().collect();
        let row = lines[1].strip_prefix("1 | ").unwrap();
        assert!(row.chars().count() <= EXCERPT_WIDTH + 2, "{} characters: {row}", row.chars().count());
        let caret = lines[2].strip_prefix("  | ").unwrap();
        assert_eq!(under(row, caret), "!", "{row}\n{caret}");
    }

    #[test]
    fn a_bundle_row_with_nothing_to_escape_shows_the_project_window() {
        for len in [0usize, 1, 50, 99, 100, 101, 150, 400] {
            let row: Vec<char> = (0..len).map(|i| char::from(b'a' + (i % 26) as u8)).collect();
            for before in (0..=len).step_by(7).chain([len]) {
                let from = before.saturating_sub(EXCERPT_WIDTH / 2).min(len.saturating_sub(EXCERPT_WIDTH));
                assert_eq!(shown_window(&row, before), (from, (from + EXCERPT_WIDTH).min(len)), "{len} {before}");
            }
        }
    }

    #[test]
    fn bundle_parser_messages_of_other_shapes_are_cut_as_before() {
        let cap = crate::error::MAX_SHOWN_ARCHIVE_TEXT;
        let raw = format!("{}, expected a sequence", "z".repeat(300));
        assert_eq!(shown_parser_message(&raw), crate::error::shown_archive_text(&raw));
        let raw = format!("invalid type: string \"{}\", expected a sequence", "b".repeat(100));
        assert_eq!(shown_parser_message(&raw), crate::error::shown_archive_text(&raw));
        let raw = format!("unknown field `{}`, expected one of {}", "k".repeat(300), "`f`, ".repeat(100));
        let shown = shown_parser_message(&raw);
        assert!(shown.chars().count() <= cap && shown.contains("k..., expected one of `f`"), "{shown}");
        assert!(shown.ends_with("..."), "{shown}");
    }

    fn failure(text: &str) -> ParseFailure {
        parse::<ProjectManifest>(text).unwrap_err()
    }

    #[test]
    fn syntax_errors_name_the_line_and_column_under_a_caret() {
        let f = failure("[env]\nA = '1'\n[services.api\nrun = 'x'\n");
        let at = f.at.unwrap();
        assert_eq!((at.line, at.column), (3, 14));
        assert_eq!(at.excerpt, "  |\n3 | [services.api\n  |              ^");
        assert_eq!(f.message, "unclosed table, expected `]`");
    }

    #[test]
    fn schema_errors_point_at_the_offending_key() {
        let f = failure("[services.w]\nrun = 'x'\nrnu = 'y'\n");
        let at = f.at.unwrap();
        assert_eq!((at.line, at.column), (3, 1), "{}", at.excerpt);
        assert!(f.message.contains("unknown field `rnu`"), "{}", f.message);
    }

    #[test]
    fn every_unknown_key_is_reported_with_its_place_and_the_key_it_resembles() {
        let refused = |text: &str| parse::<ProjectManifest>(text).unwrap_err().into_error("manifest_invalid", Path::new("/p/stack.toml"), None);
        let e = refused("[tols]\na = 1\n[services.w]\nzzone = 'x'\nprest = 'redis'\n[[use]]\nbundel = 'b'\n");
        let found: Vec<_> = e.details.iter().map(|d| (d["line"].as_u64().unwrap(), d["hint"].as_str().unwrap().split('?').next().unwrap())).collect();
        assert_eq!((found[0], found[2], found[3]), ((1, "did you mean `tools`"), (5, "did you mean `preset`"), (7, "did you mean `bundle`")), "{e}");
        assert!(found.len() == 4 && found[1].0 == 4 && !found[1].1.contains("did you mean"), "{e}");
        assert!(["tols", "zzone", "prest", "bundel"].iter().all(|key| e.message.contains(key)), "{e}");

        let one = refused("[tasks.t]\nrun = 'x'\nservces = []\n");
        assert_eq!((one.details.len(), one.hint.as_deref()), (1, Some("did you mean `services`?")));
        let many: String = (0..50).map(|n| format!("zz{n} = 1\n")).collect();
        assert_eq!(refused(&many).details.len(), MAX_MISTAKES);
        assert_eq!(refused("[tasks.t]\nzz = 1\n").details.len(), 1, "the missing `run` may be what `zz` meant");
    }

    #[test]
    fn errors_never_quote_a_line_that_may_hold_a_secret() {
        let web = "web = { run = 'true', secrets = ['TOKEN=FIXTURE_VALUE'], ready_cm = 'true' }\n";
        for (text, line, names) in [
            (format!("[tols]\n[services]\n{web}"), 3, "ready_cm"),
            (format!("[services]\n{web}"), 2, "ready_cm"),
            ("[services.w]\nsecret = ['TOKEN=FIXTURE_VALUE']\n".into(), 2, "secret"),
            ("[services.w]\nsecrets = 'FIXTURE_VALUE'\n".into(), 2, "expected a sequence"),
            ("[services.w]\nenv = { A = 'FIXTURE_VALUE' }\n".into(), 2, "env"),
            ("[env]\nAPI_KEY = 'FIXTURE_VALUE' x\n".into(), 2, "unexpected"),
            ("[services.w]\nsecrets = [\n'FIXTURE_VALUE' x\n]\n".into(), 3, "3:"),
        ] {
            let e = parse::<ProjectManifest>(&text).unwrap_err().into_error("manifest_invalid", Path::new("/p/stack.toml"), None);
            assert!(!format!("{e:?}").contains("FIXTURE") && e.message.contains(names), "{text}: {e:?}");
            assert_eq!(e.details.last().unwrap()["line"], line, "{text}: {e:?}");
        }
    }

    #[test]
    fn a_manifest_that_exists_but_cannot_be_read_does_not_offer_init() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_project(dir.path()).unwrap_err().next(None).len(), 1);
        fs::write(dir.path().join(PROJECT_FILE), b"\xff").unwrap();
        let e = read_project(dir.path()).unwrap_err();
        assert!(e.code == "manifest_missing" && e.next(None).is_empty() && !e.effective_hint().unwrap().contains("init"), "{e}");
    }

    #[test]
    fn errors_about_the_whole_document_have_no_location() {
        let f = parse::<BundleManifest>("[tools]\npython = '3'\n").unwrap_err();
        assert!(f.message.contains("missing field `bundle`") && f.at.is_none(), "{f:?}");
        let e = f.into_error("bundle_invalid", Path::new("/b/bundle.toml"), Some("path:../b"));
        assert_eq!(e.message, "path:../b: /b/bundle.toml: missing field `bundle`");
    }

    #[test]
    fn errors_at_the_start_of_a_short_document_are_located_in_projects_and_bundles() {
        for (text, message, column) in [
            ("@", "key with no value, expected `=`", 2),
            ("@\n", "key with no value, expected `=`", 2),
            ("[", "unquoted keys cannot be empty", 2),
            ("@ = 1", "invalid unquoted key", 1),
            ("x = 1", "unknown field `x`", 1),
        ] {
            for (kind, f) in [("project", failure(text)), ("bundle", parse::<BundleManifest>(text).unwrap_err())] {
                assert!(f.message.contains(message), "{kind} {text:?}: {f:?}");
                let at = f.at.as_ref().unwrap_or_else(|| panic!("{kind} {text:?} lost its location: {f:?}"));
                assert_eq!((at.line, at.column), (1, column), "{kind} {text:?}");
                let pad = " ".repeat(column - 1);
                assert_eq!(at.excerpt, format!("  |\n1 | {}\n  | {pad}^", text.trim_end()), "{kind} {text:?}");
                let path = Path::new("/p/stack.toml");
                let e = f.into_error("manifest_invalid", path, None);
                assert!(e.message.starts_with(&format!("/p/stack.toml:1:{column}: ")), "{kind} {text:?}: {}", e.message);
                assert_eq!((e.details[0]["line"].as_u64(), e.details[0]["column"].as_u64()), (Some(1), Some(column as u64)));
            }
        }
    }

    #[test]
    fn a_key_missing_from_a_table_points_at_the_table() {
        for text in ["[tasks.t]\n", "[[use]]\n"] {
            let f = failure(text);
            assert!(f.message.starts_with("missing field"), "{text:?}: {f:?}");
            assert_eq!(f.at.map(|at| (at.line, at.column)), Some((1, 1)), "{text:?}");
        }
        let f = parse::<BundleManifest>("[bundle]\nversion = '1'\n").unwrap_err();
        assert!(f.message.contains("missing field `name`") && f.at.is_some(), "{f:?}");
    }

    #[test]
    fn columns_count_characters_not_bytes() {
        let f = failure("[env]\nNAME = \"ünï✓\" x\n");
        let at = f.at.unwrap();
        assert_eq!((at.line, at.column), (2, 15), "{at:?}");
        assert_eq!(at.excerpt, format!("  |\n2 | NAME = \"ünï✓\" x\n  | {}^", " ".repeat(14)));
    }

    #[test]
    fn syntax_errors_are_located_across_lines_line_endings_tabs_and_non_ascii_text() {
        for (text, message, line, column, excerpt) in [
            ("x = [1, 2\n", "unclosed array, expected `]`", 1, 10, "1 | x = [1, 2\n  |          ^"),
            ("x = 'a'\r\ny =\r\n", "string values must be quoted, expected literal string", 2, 4, "2 | y =\n  |    ^"),
            ("\tx = @\n", "string values must be quoted, expected literal string", 1, 6, "1 | \tx = @\n  | \t    ^"),
            ("x = '日本' @\n", "unexpected key or value, expected newline, `#`", 1, 10, ""),
            ("[project", "unclosed table, expected `]`", 1, 9, "1 | [project\n  |         ^"),
            ("x = 1\n\n\n@\n", "key with no value, expected `=`", 4, 2, "4 | @\n  |  ^"),
            ("[env]\nA = '1'\nA = '2'\n", "duplicate key", 3, 1, "3 | A = '2'\n  | ^"),
            ("[env]\nA = '1'\n[env]\n", "duplicate key", 3, 2, "3 | [env]\n  |  ^"),
        ] {
            let f = failure(text);
            assert_eq!(f.message, message, "{text:?}");
            let at = f.at.unwrap_or_else(|| panic!("{text:?} lost its location"));
            assert_eq!((at.line, at.column), (line, column), "{text:?}");
            if !excerpt.is_empty() {
                assert_eq!(at.excerpt, format!("  |\n{excerpt}"), "{text:?}");
            }
        }
    }

    #[test]
    fn toml_1_1_syntax_reads_in_projects_and_bundles() {
        let tables = "[tools]\nrust = {\n  version = \"1.93\",\n  strip = 1,\n}\n[env]\nESC = \"\\e[0m\"\nHEX = \"\\x41\\x7f\"\n";
        let project: ProjectManifest = parse(tables).unwrap();
        let bundle: BundleManifest = parse_untrusted(&format!("[bundle]\nname = 'b'\n{tables}")).unwrap();
        for (tools, env) in [(&project.tools, &project.env), (&bundle.tools, &bundle.env)] {
            assert_eq!(tools["rust"]["version"].as_str(), Some("1.93"));
            assert_eq!(tools["rust"]["strip"].as_integer(), Some(1));
            assert_eq!(env["ESC"], "\u{1b}[0m");
            assert_eq!(env["HEX"], "A\u{7f}");
        }
    }

    #[test]
    fn a_dotted_key_may_extend_a_table_only_a_deeper_header_implied() {
        let tables = "[services.api.identity]\ncommand = 'id'\n[services]\napi.run = 'serve'\n";
        let project: ProjectManifest = parse(tables).unwrap();
        let bundle: BundleManifest = parse_untrusted(&format!("[bundle]\nname = 'b'\n{tables}")).unwrap();
        for services in [&project.services, &bundle.services] {
            assert_eq!(services["api"].run.as_deref(), Some("serve"));
            assert_eq!(services["api"].identity.as_ref().map(|i| i.command.as_str()), Some("id"));
        }
        let f = failure("[services.api.identity]\ncommand = 'id'\n[services]\napi.identity.command = 'again'\n");
        assert_eq!((f.message.as_str(), f.at.map(|at| (at.line, at.column))), ("duplicate key", Some((4, 5))), "under `identity`, which its header defined");
    }

    #[test]
    fn control_characters_spelled_with_the_new_escapes_stay_escaped_in_bundle_errors() {
        let err = parse_bundle(Some(b"[bundle]\nname = 'b'\n\"\\e]52;c;x\\x07\" = 1\n"), Path::new("/cache/oci-x"), "oci:x").unwrap_err();
        assert_eq!(err.code, "bundle_invalid");
        assert!(!err.message.chars().any(|c| c.is_control() && c != '\n'), "{:?}", err.message);
        assert!(err.message.contains("unknown field `\\u{1b}]52;c;x\\u{7}`"), "{}", err.message);
    }

    #[test]
    fn datetimes_are_still_refused_where_a_string_version_or_port_is_expected() {
        for value in ["07:32", "1979-05-27T07:32", "1979-05-27 07:32:00", "1979-05-27T07:32:00Z"] {
            let f = failure(&format!("[env]\nA = {value}\n"));
            assert_eq!(f.message, "invalid type: map, expected a string", "{value}");
            assert_eq!(f.at.map(|at| (at.line, at.column)), Some((2, 5)), "{value}");
            let f = parse_untrusted::<BundleManifest>(&format!("[bundle]\nname = 'b'\nversion = {value}\n")).unwrap_err();
            assert_eq!(f.message, "invalid type: map, expected a string", "{value}");

            let project: ProjectManifest = parse(&format!("[tools]\nnode = {value}\nrust = {{ version = {value} }}\n")).unwrap();
            let refused = |name: &str| crate::tool::ToolSpec::parse(name, &project.tools[name], "stack.toml").unwrap_err().message;
            assert!(refused("node").ends_with("found datetime"), "{value}: {}", refused("node"));
            assert!(refused("rust").ends_with("`version` must be a string, found datetime"), "{value}: {}", refused("rust"));

            let project: ProjectManifest = parse(&format!("[services.s]\nrun = 'x'\nport = {value}\n")).unwrap();
            let e = project.services["s"].validate("s", "stack.toml").unwrap_err();
            let shown = value.replace(' ', "T");
            assert_eq!(e.message, format!("service 's' in stack.toml has port {shown}; use \"auto\" or 1-65535"));
        }
    }

    #[test]
    fn offsets_inside_a_character_or_past_the_end_still_locate() {
        let text = "a = 1\nb = \"ü\"";
        let inside = text.find('ü').unwrap() + 1;
        assert_eq!(locate(text, inside).column, 6);
        let end = locate(text, text.len() + 10);
        assert_eq!((end.line, end.column), (2, 8));
        assert_eq!(locate("", 0).excerpt, "  |\n1 | \n  | ^");
        assert_eq!(locate("x\r\ny", 1).excerpt, "  |\n1 | x\n  |  ^");
    }

    #[test]
    fn tabs_stay_under_the_caret_and_long_lines_are_cut_around_it() {
        assert_eq!(locate("\tk = ?", 5).excerpt, "  |\n1 | \tk = ?\n  | \t    ^");
        let long = format!("k = \"{}\" ?", "x".repeat(300));
        let at = locate(&long, long.len() - 1);
        let lines: Vec<&str> = at.excerpt.lines().collect();
        assert!(lines[1].starts_with("1 | …x") && lines[1].ends_with("\" ?"), "{}", at.excerpt);
        assert_eq!(lines[1].chars().count(), "1 | …".chars().count() + EXCERPT_WIDTH);
        assert_eq!(lines[2].chars().count(), lines[1].chars().count());
        assert_eq!(at.column, long.chars().count());
    }

    #[test]
    fn a_service_name_is_one_path_component() {
        let service: Service = toml::from_str("run = 'serve'").unwrap();
        for name in ["web", "api.v2", "db.http", "My Service", "w_1-2", "...", ".hidden", "サービス"] {
            assert!(valid_service_name(name), "{name}");
            service.validate(name, "project").unwrap();
        }
        for name in ["", ".", "..", "a/b", "../other", "/abs", "nul\0"] {
            assert!(!valid_service_name(name), "{name:?}");
            for origin in ["project", "bundle:pybase", "[override.services]"] {
                assert_eq!(service.validate(name, origin).unwrap_err().code, "invalid_service", "{name:?}");
            }
        }
        let init: Service = toml::from_str("init = ['true']").unwrap();
        assert_eq!(init.validate("../x", "project").unwrap_err().code, "invalid_service");
    }

    #[test]
    fn service_versions_and_presets_with_template_syntax_are_refused() {
        let service = |text: &str| -> Service { toml::from_str(text).unwrap() };
        for (field, text) in [
            ("version", "preset = 'postgres'\nversion = \"{{ exec(command='touch x') }}\""),
            ("version", "preset = 'redis'\nversion = '{% if true %}8{% endif %}'"),
            ("version", "preset = 'cockroachdb'\nversion = '25{# c #}'"),
            ("version", "run = 'serve'\nversion = '{{ env.V }}'"),
            ("preset", "preset = \"{{ exec(command='touch x') }}\""),
        ] {
            for origin in ["project", "bundle:pybase", "[override.services]"] {
                let e = service(text).validate("db", origin).unwrap_err();
                assert_eq!(e.code, "invalid_service", "{text}");
                assert!(
                    e.message.starts_with(&format!("service 'db' in {origin}: `{field}` must not contain template syntax")),
                    "{text}: {}",
                    e.message
                );
                assert_eq!(e.details[0], serde_json::json!({ "service": "db", "origin": origin, "field": field }));
            }
        }
        for text in ["preset = 'postgres'\nversion = '17'", "preset = 'postgres'\nversion = 'prefix:17'", "preset = 'redis'", "run = 'x'\nversion = '1{2}'"] {
            service(text).validate("db", "project").unwrap();
        }
    }

    #[test]
    fn session_default_ttl_is_read_checked_and_project_only() {
        let dir = tempfile::tempdir().unwrap();
        let write = |text: &str| fs::write(dir.path().join(PROJECT_FILE), text).unwrap();
        write("[tools]\n");
        assert_eq!(read_project(dir.path()).unwrap().default_ttl_secs().unwrap(), None);
        write("[session]\n");
        assert_eq!(read_project(dir.path()).unwrap().default_ttl_secs().unwrap(), None);
        for (text, secs) in [("30m", 1800), ("2h", 7200), ("90", 90), ("1d", 86400)] {
            write(&format!("[session]\ndefault_ttl = '{text}'\n"));
            assert_eq!(read_project(dir.path()).unwrap().default_ttl_secs().unwrap(), Some(secs), "{text}");
        }
        for bad in ["soon", "30x", "", "0", "0m", "-5m"] {
            write(&format!("[session]\ndefault_ttl = '{bad}'\n"));
            let e = read_project(dir.path()).unwrap_err();
            assert_eq!(e.code, "manifest_invalid", "{bad}: {e}");
            assert!(e.message.contains("[session] default_ttl"), "{bad}: {}", e.message);
            assert!(e.hint.as_deref().unwrap().contains("30m"), "{bad}: {e:?}");
            assert_eq!(e.details[0]["key"], "session.default_ttl");
        }
        write("[session]\ndefault_ttl = 30\n");
        assert_eq!(read_project(dir.path()).unwrap_err().code, "manifest_invalid");
        write("[session]\nttl = '30m'\n");
        let e = read_project(dir.path()).unwrap_err();
        assert!(e.code == "manifest_invalid" && e.message.contains("unknown field `ttl`"), "{e}");

        let f = parse::<BundleManifest>("[bundle]\nname = 'b'\n[session]\ndefault_ttl = '30m'\n").unwrap_err();
        assert!(f.message.contains("unknown field `session`"), "{f:?}");
        let bundle = tempfile::tempdir().unwrap();
        fs::write(bundle.path().join(BUNDLE_FILE), "[bundle]\nname = 'b'\n[session]\ndefault_ttl = '30m'\n").unwrap();
        assert_eq!(read_bundle(bundle.path(), "path:../b").unwrap_err().code, "bundle_invalid");
    }

    #[cfg(unix)]
    #[test]
    fn a_bundle_toml_is_read_only_as_a_regular_file() {
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("elsewhere.toml"), "[bundle]\nname = 'b'\n").unwrap();
        let bundle = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path().join("elsewhere.toml"), bundle.path().join(BUNDLE_FILE)).unwrap();
        let e = read_bundle(bundle.path(), "path:../b").unwrap_err();
        assert_eq!(e.code, "bundle_invalid");
        assert!(e.message.contains("not a regular file"), "{}", e.message);
        fs::remove_file(bundle.path().join(BUNDLE_FILE)).unwrap();
        fs::write(bundle.path().join(BUNDLE_FILE), "[bundle]\nname = 'b'\n").unwrap();
        assert_eq!(read_bundle(bundle.path(), "path:../b").unwrap().bundle.name, "b");
    }

    #[test]
    fn errors_keep_their_code_and_name_the_file_and_source() {
        let e = failure("[x\n").into_error("bundle_invalid", Path::new("/b/bundle.toml"), Some("path:../b"));
        assert_eq!(e.code, "bundle_invalid");
        assert!(e.message.starts_with("path:../b: /b/bundle.toml:1:3: "), "{}", e.message);
        assert_eq!(e.details[0]["line"], 1);
        assert_eq!(e.details[0]["column"], 3);
        assert_eq!(e.details[0]["source"], "path:../b");
    }

    #[test]
    fn a_task_tells_omitted_services_from_none() {
        let tasks = |text: &str| parse::<ProjectManifest>(text).unwrap().tasks;
        let t = tasks("[tasks.a]\nrun = 'x'\n[tasks.b]\nrun = 'x'\nservices = []\n[tasks.c]\nrun = 'x'\nservices = ['pg']\n");
        assert_eq!(t["a"].services, None);
        assert_eq!(t["b"].services, Some(vec![]));
        assert_eq!(t["c"].services, Some(vec!["pg".to_string()]));
        assert!(serde_json::to_value(&t["a"]).unwrap().get("services").is_none());
        assert_eq!(serde_json::to_value(&t["b"]).unwrap()["services"], serde_json::json!([]));
        assert_eq!(serde_json::to_value(&t["c"]).unwrap()["services"], serde_json::json!(["pg"]));
        assert_ne!(t["a"], t["b"], "omitted and [] are different definitions");
    }
}
