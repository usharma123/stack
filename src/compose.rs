//! Merge bundles and the project into one stack.
//!
//! Rule: two layers may define the same key only if they agree. Any disagreement is a conflict
//! unless the project resolves it in `[override.*]`. Nothing is silently "last one wins".

use crate::error::{shown_archive_text, shown_archive_text_within, Result, StackError, MAX_SHOWN_ARCHIVE_TEXT};
use crate::manifest::{BundleManifest, Overrides, ProjectManifest, Service, Task};
use crate::tool::{self, ToolSpec};
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::json;
use std::fs;
use std::path::{Component, Path, PathBuf};

pub const BUNDLE_DIR_VAR: &str = "{{bundle_dir}}";
/// The checkout's root in a native `[env]` value.
pub const PROJECT_ROOT_VAR: &str = "{{project_root}}";

#[derive(Debug, Clone, Serialize)]
pub struct Entry<T> {
    pub value: T,
    /// `bundle:<name>`, `project` or `override`.
    pub origin: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct OverrideRecord {
    pub kind: &'static str,
    pub key: String,
    /// Layers whose value the override replaced. Empty if the override only adds the key.
    pub replaced: Vec<String>,
}

#[derive(Debug, Default, Serialize)]
pub struct Composed {
    pub tools: IndexMap<String, Entry<ToolSpec>>,
    pub env: IndexMap<String, Entry<String>>,
    /// Declarations before expansion, used only for portable init and snapshot
    /// keys. Runtime configuration and session identity keep the expanded paths.
    #[serde(skip)]
    pub(crate) templates: Templates,
    pub services: IndexMap<String, Entry<Service>>,
    pub tasks: IndexMap<String, Entry<Task>>,
    pub bin_paths: Vec<PathBuf>,
    pub overrides: Vec<OverrideRecord>,
    /// `services.<name>.init` of every layer, composed as its own key (see `init_tasks`).
    /// Not serialized with the stack, so the session fingerprint does not depend on it;
    /// reports show it beside the stack.
    #[serde(skip)]
    pub init: IndexMap<String, Entry<Vec<String>>>,
}

#[derive(Debug, Default, Serialize)]
pub(crate) struct Templates {
    pub env: IndexMap<String, String>,
    pub tasks: IndexMap<String, String>,
    pub services: IndexMap<String, Entry<Service>>,
}

#[derive(Debug)]
struct Conflict {
    kind: &'static str,
    key: String,
    origins: Vec<String>,
}

/// A bundle after fetching, with `{{bundle_dir}}` already resolved.
pub struct LoadedBundle {
    pub manifest: BundleManifest,
    pub dir: PathBuf,
    templates: Templates,
}

impl LoadedBundle {
    pub fn new(mut manifest: BundleManifest, dir: PathBuf) -> Result<Self> {
        crate::secrets::validate_bundle_names(&manifest)?;
        let origin = format!("bundle:{}", manifest.bundle.name);
        let dir_str = dir.to_string_lossy().to_string();
        let expand = |s: &mut String| *s = s.replace(BUNDLE_DIR_VAR, &dir_str);

        let mut templates = Templates::default();
        for (name, value) in &mut manifest.env {
            if value.contains(BUNDLE_DIR_VAR) {
                templates.env.insert(name.clone(), value.clone());
                expand(value);
            }
        }
        for (name, task) in &mut manifest.tasks {
            if task.run.contains(BUNDLE_DIR_VAR) {
                templates.tasks.insert(name.clone(), task.run.clone());
                expand(&mut task.run);
            }
        }
        for (name, service) in manifest.services.iter_mut() {
            service.validate(name, &origin)?;
            if let Some(toml::Value::Integer(port)) = &service.port {
                return Err(StackError::new(
                    "bundle_fixed_port",
                    format!("{origin} pins service '{name}' to port {port}"),
                )
                .hint("bundles must use port = \"auto\"; fixed ports belong in a project's [override.services]"));
            }
            let original = service.clone();
            service.run.as_mut().map(expand);
            service.ready_cmd.as_mut().map(expand);
            if let Some(probe) = service.identity.as_mut() {
                expand(&mut probe.command);
            }
            service.watch.iter_mut().for_each(expand);
            if original != *service {
                templates.services.insert(name.clone(), Entry { origin: origin.clone(), value: original });
            }
        }
        for bin in &manifest.paths.bin {
            bin_dir(&dir, bin, &origin)?;
        }
        Ok(Self { manifest, dir, templates })
    }
}

/// `paths.bin` entry `bin` as a directory of the bundle at `dir`, whose content the bundle's hash
/// covers: a relative path of plain names, none of them `..` or a directory the hash excludes
/// (`.git`, `.stack`), each a real directory rather than a symbolic link. Checked on the tree as
/// it is, so neither spelling nor a link can put a directory outside the bundle on PATH.
fn bin_dir(dir: &Path, bin: &str, origin: &str) -> Result<()> {
    // `why` may show `shown` characters of bundle text too: both share the one limit.
    let escapes_showing = |why: &str, shown: usize| {
        let bin = shown_archive_text_within(bin, MAX_SHOWN_ARCHIVE_TEXT - shown);
        StackError::new("bundle_invalid", format!("{origin} declares paths.bin '{bin}', which {why}"))
            .hint("name a directory inside the bundle by a relative path, e.g. paths.bin = [\"bin\"]")
    };
    let escapes = |why: &str| escapes_showing(why, 0);
    let mut path = dir.to_path_buf();
    let mut named = false;
    for part in Path::new(bin).components() {
        match part {
            Component::CurDir => continue,
            Component::Normal(name) if crate::hash::excluded(name) => {
                let name = shown_excluded_name(&name.to_string_lossy());
                return Err(escapes_showing(&format!("is inside {name}, which is not bundle content"), name.chars().count()));
            }
            Component::Normal(name) => path.push(name),
            Component::ParentDir => return Err(escapes("leaves the bundle through '..'")),
            Component::RootDir | Component::Prefix(_) => return Err(escapes("is not a relative path")),
        }
        named = true;
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                // A leading part of `bin`, so given half the limit, cut at its start: it ends
                // in the link's own name.
                let link = shown_tail_within(&path.strip_prefix(dir).unwrap_or(&path).to_string_lossy(), MAX_SHOWN_ARCHIVE_TEXT / 2);
                return Err(escapes_showing(
                    &format!("passes through the symbolic link {}/{link}", dir.display()),
                    link.chars().count(),
                ));
            }
            Ok(meta) if meta.is_dir() => {}
            _ => {
                return Err(StackError::new(
                    "missing_path",
                    format!("{origin} declares paths.bin '{}' but it is not a directory in the bundle", shown_archive_text(bin)),
                ))
            }
        }
    }
    if !named {
        return Err(escapes("names the bundle root rather than a directory in it"));
    }
    Ok(())
}

/// An excluded directory's name (`.git`, `.stack`, folded) as an error shows it: escaped, or,
/// when padded past a quarter of the limit with the invisible code points `excluded` ignores
/// (the only characters of such a name that are shown escaped), its visible letters and how
/// many were left out.
fn shown_excluded_name(name: &str) -> String {
    let shown = shown_archive_text_within(name, MAX_SHOWN_ARCHIVE_TEXT / 4);
    // An excluded name never ends in `...` itself.
    if !shown.ends_with("...") {
        return shown;
    }
    let escaped = |c: &char| c.escape_debug().nth(1).is_some();
    let visible: String = name.chars().filter(|c| !escaped(c)).take(MAX_SHOWN_ARCHIVE_TEXT / 8).collect();
    format!("{visible} (padded with {} invisible characters)", name.chars().filter(escaped).count())
}

/// `text` escaped as [`shown_archive_text_within`] shows it, but cut at its start, so that its
/// end stays: `...` and then as much of the end as fits in `budget` (at least 3) characters.
fn shown_tail_within(text: &str, budget: usize) -> String {
    let mut pieces: Vec<String> = Vec::new();
    let (mut count, mut keep) = (0, 0);
    for c in text.chars().rev() {
        let piece: String = c.escape_debug().collect();
        let len = piece.chars().count();
        if count + len > budget {
            pieces.truncate(keep);
            pieces.reverse();
            return format!("...{}", pieces.concat());
        }
        count += len;
        pieces.push(piece);
        if count + 3 <= budget {
            keep = pieces.len();
        }
    }
    pieces.reverse();
    pieces.concat()
}

pub fn compose(bundles: &[LoadedBundle], project: &ProjectManifest) -> Result<Composed> {
    let mut out = Composed::default();
    let mut conflicts = Vec::new();

    for b in bundles {
        let origin = format!("bundle:{}", b.manifest.bundle.name);
        let tools = tool_specs(&b.manifest.tools, &origin)?;
        merge("tools", &mut out.tools, &tools, &origin, &mut conflicts);
        merge("env", &mut out.env, &b.manifest.env, &origin, &mut conflicts);
        let (services, init) = crate::init_tasks::split(&b.manifest.services);
        merge("services", &mut out.services, &services, &origin, &mut conflicts);
        merge("init", &mut out.init, &init, &origin, &mut conflicts);
        merge("tasks", &mut out.tasks, &b.manifest.tasks, &origin, &mut conflicts);
        for bin in &b.manifest.paths.bin {
            // Checked again here: compose may run long after the bundle was loaded.
            bin_dir(&b.dir, bin, &origin)?;
            out.bin_paths.push(b.dir.join(bin));
        }
    }

    for (name, service) in &project.services {
        service.validate(name, "project")?;
    }
    let tools = tool_specs(&project.tools, "project")?;
    merge("tools", &mut out.tools, &tools, "project", &mut conflicts);
    merge("env", &mut out.env, &project.env, "project", &mut conflicts);
    let (services, init) = crate::init_tasks::split(&project.services);
    merge("services", &mut out.services, &services, "project", &mut conflicts);
    merge("init", &mut out.init, &init, "project", &mut conflicts);
    merge("tasks", &mut out.tasks, &project.tasks, "project", &mut conflicts);

    apply_overrides(&mut out, &project.overrides, &mut conflicts)?;

    if !conflicts.is_empty() {
        let details = conflicts
            .iter()
            .map(|c| json!({ "kind": c.kind, "key": c.key, "defined_by": c.origins }))
            .collect::<Vec<_>>();
        let first = &conflicts[0];
        return Err(StackError::new(
            "conflict",
            format!(
                "{} conflicting definition(s); first: {}.{} defined differently by {}",
                conflicts.len(),
                first.kind,
                first.key,
                first.origins.join(" and ")
            ),
        )
        .hint(if first.kind == "init" {
            format!("resolve explicitly in stack.toml, e.g. [override.services.{}] init = [...]", first.key)
        } else {
            format!("resolve explicitly in stack.toml, e.g. [override.{}] {} = ...", first.kind, first.key)
        })
        .details(details));
    }

    // Select the template of the layer that actually won composition. Never
    // infer a template by replacing substrings in expanded or overridden values.
    for b in bundles {
        let origin = format!("bundle:{}", b.manifest.bundle.name);
        let t = &b.templates;
        for (name, value) in &t.env {
            if out.env[name].origin == origin {
                out.templates.env.insert(name.clone(), value.clone());
            }
        }
        for (name, value) in &t.tasks {
            if out.tasks[name].origin == origin {
                out.templates.tasks.insert(name.clone(), value.clone());
            }
        }
        for (name, value) in &t.services {
            if out.services[name].origin == origin {
                out.templates.services.insert(name.clone(), value.clone());
            }
        }
    }
    validate_tasks(&out)?;
    validate_service_dependencies(&out)?;
    crate::init_tasks::validate(&out)?;
    validate_tool_options(&out)?;
    crate::secrets::validate_declarations(&out, project.security)?;
    Ok(out)
}

/// Each `tools.<name>` of one layer in canonical form; a value outside the allowlist is
/// `invalid_tool` naming the layer.
fn tool_specs(tools: &IndexMap<String, toml::Value>, origin: &str) -> Result<IndexMap<String, ToolSpec>> {
    tools.iter().map(|(name, value)| Ok((name.clone(), ToolSpec::parse(name, value, origin)?))).collect()
}

/// The 0.1.x build-cache option ([`tool::CACHE_WRAPPER_OPTION`]) took effect only with Mr
/// Boxington among the tools; a stack that sets it without is refused for that reason, as it was
/// before `check_native` refused the option itself.
fn validate_tool_options(out: &Composed) -> Result<()> {
    let has_mbx = out.tools.keys().any(|name| tool::is_cache_wrapper(name));
    if let Some((name, e)) = out.tools.iter().find(|(_, e)| e.value.wraps_cargo()) {
        if !has_mbx {
            return Err(StackError::new(
                "invalid_tool",
                format!("tools.{name} ({}) sets {}, but no layer adds Mr Boxington, which that option needs", e.origin, tool::CACHE_WRAPPER_OPTION),
            )
            .hint(format!("remove `{}` from tools.{name}: Stack's own runtime does not support it", tool::CACHE_WRAPPER_OPTION))
            .with_detail(json!({ "tool": name, "origin": e.origin, "option": tool::CACHE_WRAPPER_OPTION })));
        }
    }
    Ok(())
}

fn merge<T: Clone + PartialEq>(
    kind: &'static str,
    acc: &mut IndexMap<String, Entry<T>>,
    items: &IndexMap<String, T>,
    origin: &str,
    conflicts: &mut Vec<Conflict>,
) {
    for (key, value) in items {
        match acc.get(key) {
            None => {
                acc.insert(key.clone(), Entry { value: value.clone(), origin: origin.to_string() });
            }
            Some(existing) if existing.value == *value => {}
            Some(existing) => {
                if let Some(c) = conflicts.iter_mut().find(|c| c.kind == kind && c.key == *key) {
                    c.origins.push(origin.to_string());
                } else {
                    conflicts.push(Conflict {
                        kind,
                        key: key.clone(),
                        origins: vec![existing.origin.clone(), origin.to_string()],
                    });
                }
            }
        }
    }
}

fn apply_overrides(out: &mut Composed, o: &Overrides, conflicts: &mut Vec<Conflict>) -> Result<()> {
    for (name, service) in &o.services {
        service.validate(name, "[override.services]")?;
    }
    let tools = tool_specs(&o.tools, "[override.tools]")?;
    override_kind("tools", &mut out.tools, &tools, conflicts, &mut out.overrides);
    override_kind("env", &mut out.env, &o.env, conflicts, &mut out.overrides);
    let (services, init) = crate::init_tasks::split(&o.services);
    override_kind("services", &mut out.services, &services, conflicts, &mut out.overrides);
    override_kind("init", &mut out.init, &init, conflicts, &mut out.overrides);
    override_kind("tasks", &mut out.tasks, &o.tasks, conflicts, &mut out.overrides);
    Ok(())
}

fn override_kind<T: Clone>(
    kind: &'static str,
    acc: &mut IndexMap<String, Entry<T>>,
    items: &IndexMap<String, T>,
    conflicts: &mut Vec<Conflict>,
    records: &mut Vec<OverrideRecord>,
) {
    for (key, value) in items {
        let mut replaced: Vec<String> = acc.get(key).map(|e| vec![e.origin.clone()]).unwrap_or_default();
        if let Some(pos) = conflicts.iter().position(|c| c.kind == kind && c.key == *key) {
            replaced = conflicts.remove(pos).origins;
        }
        acc.insert(key.clone(), Entry { value: value.clone(), origin: "override".into() });
        records.push(OverrideRecord { kind, key: key.clone(), replaced });
    }
}

/// Every `depends_on` names another service, and no service depends on itself through others.
fn validate_service_dependencies(out: &Composed) -> Result<()> {
    for (name, service) in &out.services {
        for dependency in &service.value.depends_on {
            if dependency == name {
                return Err(StackError::new("dependency_cycle", format!("service '{name}' ({}) depends on itself", service.origin))
                    .hint("remove it from its own depends_on"));
            }
            if !out.services.contains_key(dependency) {
                let known: Vec<&str> = out.services.keys().map(String::as_str).collect();
                return Err(StackError::new(
                    "unknown_service",
                    format!("service '{name}' ({}) depends on '{dependency}', which no layer defines", service.origin),
                )
                .hint(format!("services: {}", known.join(", "))));
            }
        }
    }
    // Depth-first, in declaration order: a service met again while its own dependencies are
    // being walked closes a cycle.
    fn walk<'a>(out: &'a Composed, name: &'a str, path: &mut Vec<&'a str>, done: &mut Vec<&'a str>) -> Result<()> {
        if done.contains(&name) {
            return Ok(());
        }
        if let Some(start) = path.iter().position(|n| *n == name) {
            let cycle: Vec<&str> = path[start..].iter().copied().chain([name]).collect();
            return Err(StackError::new("dependency_cycle", format!("services depend on each other in a cycle: {}", cycle.join(" -> ")))
                .hint("remove one of these depends_on entries"));
        }
        path.push(name);
        for dependency in &out.services[name].value.depends_on {
            walk(out, dependency, path, done)?;
        }
        path.pop();
        done.push(name);
        Ok(())
    }
    let mut done = Vec::new();
    for name in out.services.keys() {
        walk(out, name, &mut Vec::new(), &mut done)?;
    }
    Ok(())
}

/// `[env]` as the native runtime uses it: literal text. `{{project_root}}` becomes `root`
/// (`{{bundle_dir}}` was expanded when each bundle was loaded), and any other `{{`, `{%` or
/// `{#` is refused, as in task bodies: nothing evaluates templates any more, and a value that
/// was one must not reach a command with a different meaning. `$` is passed through as is.
pub(crate) fn literal_env(out: &mut Composed, root: &Path) -> Result<()> {
    let root = root.to_string_lossy();
    for (name, e) in out.env.iter_mut() {
        // Checked before expanding, so that a root spelled with braces is not refused.
        let rest = e.value.replace(PROJECT_ROOT_VAR, "");
        if let Some(syntax) = ["{{", "{%", "{#"].into_iter().find(|s| rest.contains(s)) {
            return Err(StackError::new(
                "manifest_invalid",
                format!("env.{name} ({}) contains template syntax `{syntax}`; [env] values are literal text, and only {BUNDLE_DIR_VAR} and {PROJECT_ROOT_VAR} are expanded", e.origin),
            )
            .hint(format!("write the value out in full; for a literal pair such as `{{{{`, there is no escape: move the value into a task, which may split it across shell quotes ({})", crate::runtime::task::LITERAL_ALTERNATIVE))
            .with_detail(json!({ "env": name, "origin": e.origin, "syntax": syntax })));
        }
        if e.value.contains(PROJECT_ROOT_VAR) {
            out.templates.env.entry(name.clone()).or_insert_with(|| e.value.clone());
            e.value = e.value.replace(PROJECT_ROOT_VAR, &root);
        }
    }
    Ok(())
}

/// Each task names services that exist, and its body holds no template syntax (see
/// [`crate::runtime::task::check_body`]): checked on the composed stack, so a bundle's
/// `{{bundle_dir}}`, expanded when the bundle was loaded, is not refused.
fn validate_tasks(out: &Composed) -> Result<()> {
    for (name, task) in &out.tasks {
        crate::runtime::task::check_body(name, &task.origin, &task.value.run)?;
        for service in task.value.services.iter().flatten() {
            if !out.services.contains_key(service) {
                let known: Vec<&str> = out.services.keys().map(String::as_str).collect();
                return Err(StackError::new(
                    "unknown_service",
                    format!("task '{name}' ({}) requires service '{service}', which no layer defines", task.origin),
                )
                .hint(if known.is_empty() {
                    "this stack defines no services; use services = [] if this task needs none".to_string()
                } else {
                    format!("services: {}", known.join(", "))
                }));
            }
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn manifest(bin: &[&str]) -> BundleManifest {
        let bin: Vec<String> = bin.iter().map(|b| format!("{b:?}")).collect();
        toml::from_str(&format!("[bundle]\nname = 'b'\n[paths]\nbin = [{}]\n", bin.join(", "))).unwrap()
    }

    /// A bundle directory (canonical, as fetched) with `bin/`, `tools/bin/` and a file, beside a
    /// directory outside it.
    fn layout() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let bundle = root.path().canonicalize().unwrap().join("bundle");
        let outside = root.path().canonicalize().unwrap().join("outside");
        for d in [bundle.join("bin"), bundle.join("tools/bin"), outside.clone(), bundle.join(".stack/bin"), bundle.join(".git/hooks")] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(bundle.join("file"), "x").unwrap();
        symlink(&outside, bundle.join("out")).unwrap();
        symlink("tools", bundle.join("alias")).unwrap();
        (root, bundle, outside)
    }

    #[test]
    fn bundle_grant_names_are_checked_before_expansion_publication_or_overrides() {
        let (_root, bundle, _) = layout();
        for kind in ["services", "tasks"] {
            for key in ["TRICK\u{1b}[1mbold", "KEY\nNEXT", "API_KEY=fake-value", "bad-name", "PGPASSWORD", "PATH", "STACK_DATA_DIR"] {
                let mut parsed = manifest(&[]);
                let body = format!("[{kind}.app]\nrun = 'true'\nsecrets = [{}]\n", serde_json::to_string(key).unwrap());
                let layer = toml::from_str::<ProjectManifest>(&body).unwrap();
                parsed.services = layer.services;
                parsed.tasks = layer.tasks;
                let e = LoadedBundle::new(parsed, bundle.clone()).err().expect("unsafe secret name");
                assert_eq!(e.code, "invalid_secret");
                assert!(!format!("{}{:?}", e.message, e.details).contains("fake-value"));
                assert!(!e.message.chars().any(char::is_control), "{:?}", e.message);
            }
        }
        let parsed = toml::from_str("[bundle]\nname = 'b'\n[services.app]\nrun = 'true'\nsecrets = ['API_KEY']\n").unwrap();
        let loaded = LoadedBundle::new(parsed, bundle).unwrap();
        let stack = compose(&[loaded], &ProjectManifest::default()).unwrap();
        assert_eq!(stack.services["app"].value.secrets, ["API_KEY"]);
    }

    #[test]
    fn bin_paths_inside_the_bundle_are_kept() {
        let (_root, bundle, _) = layout();
        let loaded = LoadedBundle::new(manifest(&["bin", "./tools/bin", "tools/./bin"]), bundle.clone()).unwrap();
        let stack = compose(&[loaded], &ProjectManifest::default()).unwrap();
        assert_eq!(stack.bin_paths, [bundle.join("bin"), bundle.join("./tools/bin"), bundle.join("tools/./bin")]);
    }

    #[test]
    fn bin_paths_cannot_leave_the_bundle_or_reach_unhashed_content() {
        let (_root, bundle, outside) = layout();
        let outside_name = outside.file_name().unwrap().to_string_lossy().into_owned();
        for (bin, code, why) in [
            (format!("../{outside_name}"), "bundle_invalid", "'..'"),
            (format!("bin/../../{outside_name}"), "bundle_invalid", "'..'"),
            ("bin/..".to_string(), "bundle_invalid", "'..'"),
            (outside.display().to_string(), "bundle_invalid", "not a relative path"),
            ("out".to_string(), "bundle_invalid", "symbolic link"),
            ("alias/bin".to_string(), "bundle_invalid", "symbolic link"),
            (".stack/bin".to_string(), "bundle_invalid", "not bundle content"),
            ("tools/.git".to_string(), "bundle_invalid", "not bundle content"),
            (".git/hooks".to_string(), "bundle_invalid", "not bundle content"),
            (".".to_string(), "bundle_invalid", "bundle root"),
            ("".to_string(), "bundle_invalid", "bundle root"),
            ("missing".to_string(), "missing_path", "not a directory"),
            ("file".to_string(), "missing_path", "not a directory"),
        ] {
            let err = LoadedBundle::new(manifest(&[&bin]), bundle.clone()).err().unwrap_or_else(|| panic!("{bin:?} was accepted"));
            assert_eq!(err.code, code, "{bin:?}: {}", err.message);
            assert!(err.message.contains(why), "{bin:?}: {}", err.message);
        }
    }

    #[test]
    fn bin_path_errors_show_the_bundle_text_bounded_and_escaped() {
        let (_root, bundle, outside) = layout();
        let hostile = format!("\x1b[2J\n{}after-the-limit", "a".repeat(300));
        symlink(&outside, bundle.join(&hostile[..10])).unwrap();
        for bin in [format!("../{hostile}"), format!(".git/{hostile}"), format!("missing/{hostile}"), hostile[..10].to_string()] {
            // As a TOML string can carry it: escaped in the file, raw once parsed.
            let toml_bin = toml::Value::String(bin.clone()).to_string();
            let parsed: BundleManifest = toml::from_str(&format!("[bundle]\nname = 'b'\n[paths]\nbin = [{toml_bin}]\n")).unwrap();
            let err = LoadedBundle::new(parsed, bundle.clone()).err().unwrap_or_else(|| panic!("{bin:?} was accepted"));
            assert!(!err.message.chars().any(char::is_control), "{bin:?}: {:?}", err.message);
            assert!(err.message.contains("\\u{1b}[2J\\n"), "{bin:?}: {}", err.message);
            assert!(!err.message.contains("after-the-limit"), "{bin:?}: {}", err.message);
        }
    }

    #[test]
    fn a_bin_path_error_showing_two_pieces_of_bundle_text_keeps_them_within_one_limit() {
        let (_root, bundle, _) = layout();
        let cap = MAX_SHOWN_ARCHIVE_TEXT;
        let error = |bin: &str| {
            let toml_bin = toml::Value::String(bin.to_string()).to_string();
            let parsed: BundleManifest = toml::from_str(&format!("[bundle]\nname = 'b'\n[paths]\nbin = [{toml_bin}]\n")).unwrap();
            LoadedBundle::new(parsed, bundle.clone()).err().unwrap().message
        };
        // An excluded directory padded with characters `excluded` ignores, each shown escaped.
        let padded = format!(".g{}it", "\u{200c}".repeat(60));
        let message = error(&format!("{padded}/{}", "a".repeat(300)));
        let fixed = "bundle:b declares paths.bin '', which is inside , which is not bundle content".chars().count();
        assert!(message.chars().count() <= fixed + cap, "{} > {}: {message}", message.chars().count(), fixed + cap);
        assert!(message.contains("...', which is inside .git (padded with 60 invisible characters), which"), "{message}");
        // However long the padding, the directory's name stays visible.
        let message = error(&format!(".{}STACK/bin", "\u{feff}".repeat(500)));
        assert!(message.contains("which is inside .STACK (padded with 500 invisible characters), which"), "{message}");
        assert!(message.chars().count() <= fixed + cap, "{message}");
        // A symbolic link whose name escapes to more than the limit, inside a long path.
        let link = "\x1b".repeat(40);
        symlink(bundle.join("bin"), bundle.join(&link)).unwrap();
        let message = error(&format!("{link}/{}", "a".repeat(300)));
        let fixed = format!("bundle:b declares paths.bin '', which passes through the symbolic link {}/", bundle.display()).chars().count();
        assert!(message.chars().count() <= fixed + cap, "{} > {}: {message}", message.chars().count(), fixed + cap);
        // Cut at its start: the end of the link's name is what shows.
        assert!(message.ends_with(&format!("symbolic link {}/...{}", bundle.display(), "\\u{1b}".repeat(16))), "{message}");
        assert!(!message.chars().any(char::is_control), "{message:?}");
        // A long parent before the link: the link's own name is still shown, at the end.
        let parent = "p".repeat(120);
        fs::create_dir(bundle.join(&parent)).unwrap();
        symlink(bundle.join("bin"), bundle.join(&parent).join("link")).unwrap();
        let message = error(&format!("{parent}/link/subdir"));
        assert!(message.chars().count() <= fixed + cap, "{} > {}: {message}", message.chars().count(), fixed + cap);
        assert!(message.ends_with("ppp/link"), "{message}");
        assert!(message.contains("which passes through the symbolic link"), "{message}");
        // Ordinary paths read as before.
        assert_eq!(
            error(".git/hooks"),
            "bundle:b declares paths.bin '.git/hooks', which is inside .git, which is not bundle content"
        );
        assert_eq!(
            error("out"),
            format!("bundle:b declares paths.bin 'out', which passes through the symbolic link {}/out", bundle.display())
        );
    }

    #[test]
    fn compose_rechecks_bin_paths_that_changed_after_loading() {
        let (_root, bundle, outside) = layout();
        let loaded = LoadedBundle::new(manifest(&["bin"]), bundle.clone()).unwrap();
        fs::remove_dir(bundle.join("bin")).unwrap();
        symlink(&outside, bundle.join("bin")).unwrap();
        let err = compose(&[loaded], &ProjectManifest::default()).unwrap_err();
        assert_eq!(err.code, "bundle_invalid", "{}", err.message);
    }

    #[test]
    fn native_env_values_are_literal_with_the_project_root_expanded() {
        let env = |pairs: &[(&str, &str)]| {
            let mut out = Composed::default();
            for (k, v) in pairs {
                out.env.insert(k.to_string(), Entry { value: v.to_string(), origin: "project".into() });
            }
            out
        };
        let mut ok = env(&[("DATA", "{{project_root}}/data"), ("SHELLISH", "$HOME/${X}/{single}")]);
        literal_env(&mut ok, Path::new("/w/{{odd}}")).unwrap();
        assert_eq!(ok.env["DATA"].value, "/w/{{odd}}/data");
        assert_eq!(ok.env["SHELLISH"].value, "$HOME/${X}/{single}");
        for (value, syntax) in [("{{ config_root }}/x", "{{"), ("{% if a %}b{% endif %}", "{%"), ("a{#b#}", "{#"), ("{{project_root}}{{x}}", "{{")] {
            let e = literal_env(&mut env(&[("V", value)]), Path::new("/w")).unwrap_err();
            assert_eq!(e.code, "manifest_invalid", "{value}");
            assert!(e.message.starts_with("env.V (project) contains template syntax") && e.message.contains(syntax), "{}", e.message);
        }
    }
}
