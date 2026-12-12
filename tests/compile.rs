//! End-to-end `stack compile` tests against real git repositories in temp dirs.
//!
//! The file runs on the default path, or with `STACK_TEST_RUNTIME=native` on Stack's own runtime
//! (`stack::project::compile_in`), where every tool and preset service a compile needs is pinned
//! in a version 4 `stack.lock` first ([`Sandbox::pin`]): native resolution reaches the network,
//! and no test may. (Run natively with `HTTPS_PROXY` at a closed port to check: a request then
//! fails `resolve_failed`.)

use stack::error::StackError;
use stack::lock;
use stack::project::{Options, Report};
use stack::provider::mise::{self, Resolver};
use stack::source::Mode;
use stack::tool::{OptionValue, ToolSpec};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

#[path = "support/native.rs"]
mod native;
use native::Runtime;

/// Why a test does not run on the native runtime.
#[derive(Clone, Copy)]
enum NotNative {
    /// It tests only the external tool (its generated configuration, its lock, its release
    /// rules): deleted with it at the cutover.
    ExternalTool,
    /// Stack's behaviour, checked through the provider's configuration here and natively by
    /// the named unit test.
    Covered(&'static str),
    /// The native runtime refuses the request; the named test asserts the refusal.
    Refused(&'static str),
}

/// True, after saying why, when this run is native and the test cannot run on it: the test then
/// returns at once.
fn skip_native(why: NotNative) -> bool {
    let native = Runtime::from_test_env().is_native();
    if native {
        match why {
            NotNative::ExternalTool => eprintln!("skipped on the native runtime: tests only the external tool (to be deleted)"),
            NotNative::Covered(test) => eprintln!("skipped on the native runtime: covered by {test}"),
            NotNative::Refused(test) => eprintln!("skipped on the native runtime: refused there, as {test} asserts"),
        }
    }
    native
}

/// A controlled upstream: the releases each tool has published so far. Resolution picks the
/// highest release matching a prefix, as `mise latest` does, and every call is counted.
#[derive(Default)]
struct Upstream {
    releases: Mutex<BTreeMap<String, Vec<String>>>,
    calls: Mutex<Vec<String>>,
    /// Every request as the resolver received it, options included.
    specs: Mutex<Vec<(String, ToolSpec)>>,
}

impl Upstream {
    fn new() -> Arc<Self> {
        let up = Arc::new(Self::default());
        for (tool, versions) in [
            ("python", &["3.12.9", "3.13.1", "3.13.2"][..]),
            ("uv", &["0.11.0", "0.12.1"]),
            ("jq", &["1.7.1", "1.8.0"]),
            ("pitchfork", &["2.29.0"]),
            ("postgres", &["16.4", "17.1", "17.2"]),
            ("redis", &["7.4.1", "8.0.2", "8.2.1"]),
            ("cockroach", &["25.2.0"]),
            ("nats-server", &["2.11.0"]),
            ("spicedb", &["1.45.0"]),
            ("rust", &["1.92.0", "1.93.0", "1.93.1"]),
            ("mbx", &["1.22.0"]),
            ("packslip:example.com/acme/tool", &["2.0.0", "2.1.0"]),
            ("fnox", &["1.39.0"]),
        ] {
            up.publish(tool, versions);
        }
        up
    }

    fn publish(&self, tool: &str, versions: &[&str]) {
        let mut releases = self.releases.lock().unwrap();
        releases.entry(tool.into()).or_default().extend(versions.iter().map(|v| v.to_string()));
    }

    fn calls(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

fn numeric(v: &str) -> Vec<u64> {
    v.split('.').map(|p| p.parse().unwrap_or(0)).collect()
}

impl Resolver for Upstream {
    fn resolve(&self, tool: &str, request: &str) -> Result<String, StackError> {
        self.calls.lock().unwrap().push(format!("{tool}@{request}"));
        let releases = self.releases.lock().unwrap();
        let fail = |why: &str| StackError::new("resolve_failed", format!("cannot resolve {tool}@{request}: {why}"));
        let all = releases.get(tool).ok_or_else(|| fail("not found in registry"))?;
        all.iter()
            .filter(|v| request == "latest" || *v == request || v.starts_with(&format!("{request}.")))
            .max_by_key(|v| numeric(v))
            .cloned()
            .ok_or_else(|| fail("no release matches"))
    }

    fn resolve_spec(&self, tool: &str, spec: &ToolSpec) -> Result<String, StackError> {
        self.specs.lock().unwrap().push((tool.to_string(), spec.clone()));
        self.resolve(tool, &spec.version)
    }

    fn registry_backend(&self, tool: &str) -> Result<Option<String>, StackError> {
        self.calls.lock().unwrap().push(format!("registry {tool}"));
        Ok(match tool {
            "fnox" => Some("packslip:github.com/jdx/fnox".into()),
            "jq" => Some("aqua:jqlang/jq".into()),
            _ => None,
        })
    }
}

/// mise for artifact locking: a current release whose `mise lock` adds nothing, as offline.
/// Artifact behaviour itself is tested in `tests/artifacts.rs`.
struct QuietLocker;

impl mise::Locker for QuietLocker {
    fn version(&self, _: &Path) -> Result<mise::CalVer, StackError> {
        Ok(mise::CalVer(2026, 10, 3))
    }

    fn lock(&self, _: &mise::ScratchRoot, _: &[String], _: &[String]) -> Result<mise::LockRun, StackError> {
        Ok(mise::LockRun { exit_code: Some(0), stderr: String::new() })
    }
}

const PYBASE: &str = r#"
[bundle]
name = "pybase"
version = "1.0.0"

[tools]
python = "3.13"
uv = "latest"

[env]
LOG_LEVEL = "info"
SEED_FILE = "{{bundle_dir}}/fixtures/seed.sql"

[services.postgres]
preset = "postgres"
version = "17"

[services.redis]
preset = "redis"
version = "8"

[tasks.seed]
run = "psql \"$DATABASE_URL\" -f {{bundle_dir}}/fixtures/seed.sql"
services = ["postgres"]

[paths]
bin = ["bin"]
"#;

/// [`PYBASE`] with nothing to resolve: for a native test that runs `--update` or migrates a lock,
/// which natively resolve every request afresh over the network.
const BARE: &str = r#"
[bundle]
name = "pybase"
version = "1.0.0"

[env]
SEED_FILE = "{{bundle_dir}}/fixtures/seed.sql"

[services.api]
run = "serve"
"#;

const OBS: &str = r#"
[bundle]
name = "obs"

[tools]
jq = "latest"
uv = "latest"

[env]
LOG_LEVEL = "debug"
"#;

struct Sandbox {
    tmp: TempDir,
    upstream: Arc<Upstream>,
    runtime: Runtime,
}

impl Sandbox {
    fn new() -> Self {
        Self { tmp: TempDir::new().unwrap(), upstream: Upstream::new(), runtime: Runtime::from_test_env() }
    }

    fn native(&self) -> bool {
        self.runtime.is_native()
    }

    /// `stack compile` (or, with `opts.write` false, `stack inspect`) on this run's runtime.
    fn run(&self, opts: &Options) -> Result<Report, StackError> {
        stack::project::compile_in(opts, self.runtime.mode(), &self.path("data"))
    }

    /// On the native runtime, pins `tools` in `root`'s version 4 stack.lock, beside what it pins
    /// already (a row of the same name is replaced), as the controlled upstream would resolve
    /// them; the next ordinary compile keeps them and reaches no network. Nothing on the default
    /// path, where [`Upstream`] resolves.
    fn pin(&self, root: &Path, tools: &[native::Tool]) {
        if !self.native() {
            return;
        }
        let fresh = native::Sandbox::serving(tools.to_vec()).lock().replace(
            "name = \"python\"\nkind = \"catalog\"\n",
            &format!("name = \"python\"\nkind = \"catalog\"\ntag = \"{PYTHON_BUILD}\"\n"),
        );
        let path = root.join("stack.lock");
        let text = match fs::read_to_string(&path) {
            Ok(old) => {
                let mut old: toml::Table = old.parse().unwrap();
                assert_eq!(old["version"].as_integer(), Some(4), "pins go into a version 4 lock");
                let fresh: toml::Table = fresh.parse().unwrap();
                for key in ["tool", "service"] {
                    let rows = old.entry(key).or_insert(toml::Value::Array(Vec::new())).as_array_mut().unwrap();
                    for row in fresh.get(key).and_then(toml::Value::as_array).into_iter().flatten() {
                        match rows.iter_mut().find(|r| r["name"] == row["name"]) {
                            Some(existing) => *existing = row.clone(),
                            None => rows.push(row.clone()),
                        }
                    }
                }
                toml::to_string(&old).unwrap()
            }
            Err(_) => fresh,
        };
        fs::write(path, text).unwrap();
    }

    /// [`Sandbox::pin`] of what [`PYBASE`] asks for.
    fn pin_pybase(&self, root: &Path) {
        self.pin(root, &[tool("python", "3.13"), tool("uv", "latest"), service("postgres", "postgres", "17"), service("redis", "valkey", "8")]);
    }

    fn options(&self, root: &Path, mode: Mode, write: bool) -> Options {
        Options {
            root: root.to_path_buf(),
            mode,
            write,
            cache: self.path("cache"),
            state: self.path("state"),
            reassign_ports: false,
            resolver: Some(self.upstream.clone()),
            locker: Some(Arc::new(QuietLocker)),
        }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.tmp.path().join(rel)
    }

    /// A git repo with `bundle.toml` and supporting files, tagged v1.
    fn bundle(&self, name: &str, manifest: &str) -> PathBuf {
        let repo = self.path(&format!("bundles/{name}"));
        fs::create_dir_all(repo.join("bin")).unwrap();
        fs::create_dir_all(repo.join("fixtures")).unwrap();
        fs::write(repo.join("bundle.toml"), manifest).unwrap();
        fs::write(repo.join("fixtures/seed.sql"), "select 1;\n").unwrap();
        fs::write(repo.join("bin/acme"), "#!/bin/sh\necho acme\n").unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        commit_all(&repo, "v1");
        git(&repo, &["tag", "v1"]);
        repo
    }

    fn project(&self, stack_toml: &str) -> PathBuf {
        let root = self.path("app");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("stack.toml"), stack_toml).unwrap();
        root
    }

    fn compile(&self, root: &Path, mode: Mode) -> Result<Report, StackError> {
        self.run(&self.options(root, mode, true))
    }
}

/// The python-build-standalone build a native python pin names.
const PYTHON_BUILD: &str = "20250317";

/// The release the controlled upstream gives `tool` for `request` on the native runtime: what
/// [`Upstream`] answers (without counting it), but for Valkey, the `redis` preset's tool, whose
/// only line Stack builds is 8.1.
fn release(tool: &str, request: &str) -> String {
    if tool == "valkey" {
        return "8.1.12".into();
    }
    Upstream::new().resolve(tool, request).unwrap()
}

/// Where a native pin of `tool` at `version` must point for this machine, when the catalog
/// checks it (python, and the PostgreSQL and Valkey builds of `usharma123/stack-binaries`).
fn published(tool: &str, version: &str) -> Option<String> {
    let platform = native::platform();
    let binaries = "https://github.com/usharma123/stack-binaries/releases/download";
    match tool {
        "python" => {
            let triple = match platform.as_str() {
                "macos-arm64" => "aarch64-apple-darwin",
                "macos-x64" => "x86_64-apple-darwin",
                "linux-x64" => "x86_64-unknown-linux-gnu",
                "linux-arm64" => "aarch64-unknown-linux-gnu",
                "linux-x64-musl" => "x86_64-unknown-linux-musl",
                "linux-arm64-musl" => "aarch64-unknown-linux-musl",
                other => panic!("no python build for {other}"),
            };
            Some(format!("https://github.com/astral-sh/python-build-standalone/releases/download/{PYTHON_BUILD}/cpython-{version}+{PYTHON_BUILD}-{triple}-install_only.tar.gz"))
        }
        "postgres" => Some(format!("{binaries}/postgres-{version}/postgresql-{version}-{platform}.tar.gz")),
        "valkey" => Some(format!("{binaries}/valkey-{version}/valkey-{version}-{platform}.tar.gz")),
        _ => None,
    }
}

fn locked_at(tool: native::Tool) -> native::Tool {
    match published(&tool.name, &tool.version) {
        Some(url) => tool.published(&url, 1),
        None => tool,
    }
}

/// Catalog tool `name` as requested, for [`Sandbox::pin`].
fn tool(name: &str, request: &str) -> native::Tool {
    let payload = native::Payload::tar_gz(name, "#!/bin/sh\n");
    locked_at(native::Tool::catalog(name, &release(name, request), payload).requested(request))
}

/// Preset service `name`, running catalog tool `tool`, as requested, for [`Sandbox::pin`].
fn service(name: &str, tool: &str, request: &str) -> native::Tool {
    let payload = native::Payload::tar_gz(tool, "#!/bin/sh\n");
    locked_at(native::Tool::service(name, tool, &release(tool, request), payload).requested(request))
}

/// stack.lock at `root`, as TOML (either version).
fn lock_toml(root: &Path) -> toml::Table {
    fs::read_to_string(root.join("stack.lock")).unwrap().parse().unwrap()
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn commit_all(repo: &Path, msg: &str) -> String {
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", msg]);
    git(repo, &["rev-parse", "HEAD"])
}

fn use_git(repo: &Path, reference: &str) -> String {
    format!("[[use]]\nbundle = \"git+file://{}?ref={reference}\"\n", repo.display())
}

#[test]
fn compiles_git_bundle_with_services_files_and_pinned_commit() {
    let sb = Sandbox::new();
    let repo = sb.bundle("pybase", PYBASE);
    let head = git(&repo, &["rev-parse", "HEAD"]);
    let root = sb.project(&use_git(&repo, "v1"));
    sb.pin_pybase(&root);

    let report = sb.compile(&root, Mode::UseLock).unwrap();

    let locked = &lock_toml(&root)["bundle"][0];
    assert_eq!(locked["commit"].as_str(), Some(head.as_str()));
    assert!(locked["content_hash"].as_str().unwrap().starts_with("sha256:"));

    // Supporting files travel with the bundle and paths resolve to the bundle, not the project.
    let bundle_dir = &report.bundles[0].dir;
    let seed = &report.stack.env["SEED_FILE"].value;
    assert_eq!(seed, &format!("{}/fixtures/seed.sql", bundle_dir.display()));
    assert!(Path::new(seed).exists());
    assert!(report.stack.bin_paths[0].join("acme").exists());
    // A bundle task's `{{bundle_dir}}` is Stack's own, expanded before task bodies are checked
    // for template syntax; tasks are not provider configuration.
    let task = &report.stack.tasks["seed"].value.run;
    assert_eq!(task, &format!("psql \"$DATABASE_URL\" -f {}/fixtures/seed.sql", bundle_dir.display()));

    // Each service's connection variables name its assigned loopback port.
    for (service, port) in &report.ports {
        assert!((20000..=29999).contains(port), "{service} got {port}");
    }
    assert_eq!(report.ports.len(), 2);
    if sb.native() {
        // Nothing of the provider's: the environment is composed when a command runs.
        assert!(!mise::output_path(&root).exists());
        return;
    }
    let rendered = fs::read_to_string(mise::output_path(&root)).unwrap();
    for expected in [
        "python = \"3.13.2\"",
        "uv = \"0.12.1\"",
        // Each preset's server at its pinned release, installed like any tool.
        "postgres = \"17.2\"",
        "redis = \"8.2.1\"",
        "UV_PYTHON_PREFERENCE = \"only-system\"",
        "UV_PYTHON = \"3.13.2\"",
    ] {
        assert!(rendered.contains(expected), "missing `{expected}` in:\n{rendered}");
    }
    assert!(!rendered.contains("{{bundle_dir}}"));
    // Services and tasks are Stack's own: nothing of them, nor of Pitchfork, is provider configuration.
    for absent in ["pitchfork", "[daemons", "experimental", "daemons = ", "STACK_SUPERVISOR_BINDING", "[tasks"] {
        assert!(!rendered.contains(absent), "`{absent}` in:\n{rendered}");
    }
    assert!(rendered.contains(&format!("DATABASE_URL = \"postgresql://postgres@127.0.0.1:{}/postgres\"", report.ports["postgres"])), "{rendered}");
    assert!(rendered.contains(&format!("REDIS_URL = \"redis://127.0.0.1:{}\"", report.ports["redis"])), "{rendered}");
}

#[test]
fn custom_services_get_their_loopback_address_as_their_url() {
    if skip_native(NotNative::Covered("runtime::env::tests::explicit_env_wins_over_tool_implicit_and_service_values")) {
        return;
    }
    let sb = Sandbox::new();
    let root = sb.project(
        "[services.api]\nrun = \"serve\"\n[services.web-ui]\nrun = \"serve\"\n[services.own]\nrun = \"serve\"\n\
         [services.db]\npreset = \"postgres\"\n[env]\nOWN_URL = \"https://own.example\"\n",
    );
    let report = sb.compile(&root, Mode::UseLock).unwrap();
    let rendered: toml::Table = fs::read_to_string(mise::output_path(&root)).unwrap().parse().unwrap();
    let env = rendered["env"].as_table().unwrap();
    // Not mise's `https://<name>.<project>.localhost`, which needs Pitchfork's proxy.
    assert_eq!(env["API_URL"].as_str(), Some(format!("http://127.0.0.1:{}", report.ports["api"]).as_str()));
    assert_eq!(env["WEB_UI_URL"].as_str(), Some(format!("http://127.0.0.1:{}", report.ports["web-ui"]).as_str()));
    assert_eq!(env["OWN_URL"].as_str(), Some("https://own.example"), "an explicit value is kept");
    assert!(!env.contains_key("DB_URL"), "a preset's own variables name its endpoint: {env:?}");
}

#[test]
fn the_lock_names_the_stack_that_wrote_it_without_ever_going_stale_for_it() {
    let sb = Sandbox::new();
    let root = sb.project("[tools]\njq = \"1.7\"\n");
    if sb.native() {
        // A lock written by the test names no writer: Stack writes this one before jq is pinned
        // into it.
        fs::write(root.join("stack.toml"), "").unwrap();
        sb.compile(&root, Mode::UseLock).unwrap();
        fs::write(root.join("stack.toml"), "[tools]\njq = \"1.7\"\n").unwrap();
    }
    sb.pin(&root, &[tool("jq", "1.7")]);
    sb.compile(&root, Mode::UseLock).unwrap();
    let path = root.join("stack.lock");
    let text = fs::read_to_string(&path).unwrap();
    let me = format!("written_by = \"stack {}\"", env!("CARGO_PKG_VERSION"));
    assert!(text.contains(&me), "{text}");
    // Another release wrote it: nothing it pins differs, so it is neither outdated nor rewritten,
    // and compile says which release wrote it.
    let other = text.replace(&me, "written_by = \"stack 0.0.1\"");
    fs::write(&path, &other).unwrap();
    sb.compile(&root, Mode::Frozen).unwrap();
    let report = sb.compile(&root, Mode::UseLock).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), other, "an unchanged lock is not rewritten");
    assert!(report.warnings.iter().any(|w| w.contains("last written by stack 0.0.1")), "{:?}", report.warnings);
    // A lock without the field (Stack 0.1.22 and earlier) is current too.
    fs::write(&path, text.replace(&format!("{me}\n"), "")).unwrap();
    sb.compile(&root, Mode::Frozen).unwrap();
}

#[test]
fn service_dependencies_must_name_services_and_never_form_a_cycle() {
    let sb = Sandbox::new();
    let error = |text: &str| sb.compile(&sb.project(text), Mode::UseLock).unwrap_err();
    let e = error("[services.api]\nrun = 'x'\ndepends_on = ['db']\n");
    assert_eq!(e.code, "unknown_service", "{e:?}");
    assert!(e.message.contains("service 'api' (project) depends on 'db'"), "{e:?}");
    let e = error("[services.api]\nrun = 'x'\ndepends_on = ['api']\n");
    assert_eq!(e.code, "dependency_cycle", "{e:?}");
    let e = error("[services.a]\nrun = 'x'\ndepends_on = ['b']\n[services.b]\nrun = 'x'\ndepends_on = ['c']\n[services.c]\nrun = 'x'\ndepends_on = ['a']\n");
    assert_eq!((e.code, e.message.as_str()), ("dependency_cycle", "services depend on each other in a cycle: a -> b -> c -> a"), "{e:?}");
    let root = sb.project("[services.api]\nrun = 'x'\ndepends_on = ['db']\n[services.db]\npreset = 'postgres'\n");
    sb.pin(&root, &[service("db", "postgres", "latest")]);
    sb.compile(&root, Mode::UseLock).unwrap();
}

#[test]
fn a_postgres_preset_initializes_with_a_fixed_utf8_locale_whatever_the_callers() {
    if skip_native(NotNative::Covered("runtime::preset::tests::postgres_gets_a_utf8_locale_and_redis_one_every_system_has")) {
        return;
    }
    let sb = Sandbox::new();
    let root = sb.project("[services.db]\npreset = \"postgres\"\n[services.cache]\npreset = \"redis\"\n[services.web]\nrun = \"serve\"\n");
    sb.compile(&root, Mode::UseLock).unwrap();
    let rendered: toml::Table = fs::read_to_string(mise::output_path(&root)).unwrap().parse().unwrap();
    // The service's own environment, which its one-time `initdb` runs with, replaces the
    // caller's locale (Stack's supervisor sets it; see the runtime tests); it is not in
    // `[env]`, so commands keep theirs.
    assert_eq!(mise::preset_env(Some("postgres")), [("LC_ALL", "C.UTF-8")]);
    // Redis starts under any caller's locale, including one the machine lacks.
    assert_eq!(mise::preset_env(Some("redis")), [("LC_ALL", "C")]);
    assert!(mise::preset_env(None).is_empty());
    assert!(rendered.get("env").and_then(|e| e.get("LC_ALL")).is_none(), "{rendered:?}");
}

#[test]
fn uv_python_selection_is_left_to_the_project_when_it_sets_one() {
    if skip_native(NotNative::Covered("runtime::env::tests::explicit_env_wins_over_tool_implicit_and_service_values")) {
        return;
    }
    let sb = Sandbox::new();
    let root = sb.project("[tools]\npython = \"3.13\"\n[env]\nUV_PYTHON_PREFERENCE = \"managed\"\n");
    sb.compile(&root, Mode::UseLock).unwrap();
    let rendered = fs::read_to_string(mise::output_path(&root)).unwrap();
    assert!(rendered.contains("UV_PYTHON_PREFERENCE = \"managed\""), "{rendered}");
    assert!(!rendered.contains("only-system"), "{rendered}");
    assert!(rendered.contains("UV_PYTHON = \"3.13.2\""), "each variable is overridden on its own: {rendered}");

    let root = sb.project("[tools]\npython = \"3.13\"\n[env]\nUV_PYTHON = \"3.12\"\n");
    sb.compile(&root, Mode::UseLock).unwrap();
    let rendered = fs::read_to_string(mise::output_path(&root)).unwrap();
    assert!(rendered.contains("UV_PYTHON = \"3.12\"") && !rendered.contains("3.13.2\"\nUV"), "{rendered}");

    let root = sb.project("[tools]\njq = \"1.8\"\n");
    sb.compile(&root, Mode::UseLock).unwrap();
    let rendered = fs::read_to_string(mise::output_path(&root)).unwrap();
    assert!(!rendered.contains("UV_PYTHON_PREFERENCE"), "only projects that pin python: {rendered}");
}

#[test]
fn independent_checkouts_get_distinct_stable_ports() {
    let sb = Sandbox::new();
    let repo = sb.bundle("pybase", PYBASE);
    let a = sb.path("a");
    let b = sb.path("b");
    for dir in [&a, &b] {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("stack.toml"), use_git(&repo, "v1")).unwrap();
        sb.pin_pybase(dir);
    }
    let pa = sb.compile(&a, Mode::UseLock).unwrap().ports;
    let pb = sb.compile(&b, Mode::UseLock).unwrap().ports;
    for port in pa.values() {
        assert!(!pb.values().any(|p| p == port), "a and b share port {port}");
    }
    assert_eq!(sb.compile(&a, Mode::UseLock).unwrap().ports, pa, "ports are stable across compiles");
}

#[test]
fn pinned_ports_cannot_collide_across_projects() {
    let sb = Sandbox::new();
    let repo = sb.bundle("pybase", PYBASE);
    let pin = "[override.services.redis]\npreset = \"redis\"\nversion = \"8\"\nport = 46379\n";
    let a = sb.path("a");
    let b = sb.path("b");
    for dir in [&a, &b] {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("stack.toml"), format!("{}{pin}", use_git(&repo, "v1"))).unwrap();
        sb.pin_pybase(dir);
    }
    assert_eq!(sb.compile(&a, Mode::UseLock).unwrap().ports["redis"], 46379);
    assert_eq!(sb.compile(&b, Mode::UseLock).unwrap_err().code, "port_conflict");
}

/// A pin added to a project that already compiled, on the port Stack gave another of its
/// services: the next ordinary compile gives the pinned service that port and moves the other,
/// whether the pinned service comes after it (redis) or before it (postgres).
#[test]
fn a_pin_added_on_a_port_its_own_project_was_given_moves_the_other_service() {
    let sb = Sandbox::new();
    let repo = sb.bundle("pybase", PYBASE);
    for (pinned, other, version) in [("redis", "postgres", "8"), ("postgres", "redis", "17")] {
        let dir = sb.path(&format!("pin-{pinned}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("stack.toml"), use_git(&repo, "v1")).unwrap();
        sb.pin_pybase(&dir);
        let port = sb.compile(&dir, Mode::UseLock).unwrap().ports[other];
        let pin = format!("[override.services.{pinned}]\npreset = \"{pinned}\"\nversion = \"{version}\"\nport = {port}\n");
        fs::write(dir.join("stack.toml"), format!("{}{pin}", use_git(&repo, "v1"))).unwrap();
        let after = sb.compile(&dir, Mode::UseLock).unwrap_or_else(|e| panic!("{pinned}: {}: {}", e.code, e.message)).ports;
        assert_eq!(after[pinned], port, "{pinned}");
        assert_ne!(after[other], port, "{pinned}");
        assert_eq!(stack::ports::lookup(&sb.path("state"), &dir).unwrap(), after, "{pinned}");
    }
}

#[test]
fn deleted_projects_release_their_ports() {
    let sb = Sandbox::new();
    let repo = sb.bundle("pybase", PYBASE);
    let a = sb.path("a");
    fs::create_dir_all(&a).unwrap();
    fs::write(a.join("stack.toml"), use_git(&repo, "v1")).unwrap();
    sb.pin_pybase(&a);
    sb.compile(&a, Mode::UseLock).unwrap();
    assert_eq!(stack::ports::lookup(&sb.path("state"), &a).unwrap().len(), 2);

    fs::remove_dir_all(&a).unwrap();
    let b = sb.project(&use_git(&repo, "v1"));
    sb.pin_pybase(&b);
    sb.compile(&b, Mode::UseLock).unwrap();
    assert!(stack::ports::lookup(&sb.path("state"), &a).unwrap().is_empty());
}

#[test]
fn moved_tag_does_not_change_a_locked_project() {
    let sb = Sandbox::new();
    let repo = sb.bundle("pybase", if sb.native() { BARE } else { PYBASE });
    let v1 = git(&repo, &["rev-parse", "HEAD"]);
    let root = sb.project(&use_git(&repo, "v1"));
    sb.compile(&root, Mode::UseLock).unwrap();

    // Publisher retags v1 onto new content.
    fs::write(repo.join("fixtures/seed.sql"), "select 2;\n").unwrap();
    let v2 = commit_all(&repo, "v2");
    git(&repo, &["tag", "-f", "v1"]);

    let again = sb.compile(&root, Mode::UseLock).unwrap();
    assert_eq!(again.bundles[0].commit.as_deref(), Some(v1.as_str()));
    assert!(!again.lock_changed);

    let updated = sb.compile(&root, Mode::Update).unwrap();
    assert_eq!(updated.bundles[0].commit.as_deref(), Some(v2.as_str()));
    assert_eq!(updated.bundles[0].moved_from.as_deref(), Some(v1.as_str()));
}

#[test]
fn locked_mode_refuses_to_change_the_lock() {
    let sb = Sandbox::new();
    let base = sb.bundle("pybase", PYBASE);
    let obs = sb.bundle("obs", OBS);
    let root = sb.project(&use_git(&base, "v1"));

    let err = sb.compile(&root, Mode::Frozen).unwrap_err();
    assert_eq!(err.code, "lock_outdated");

    sb.pin_pybase(&root);
    sb.compile(&root, Mode::UseLock).unwrap();
    fs::write(
        root.join("stack.toml"),
        format!("{}{}[override.env]\nLOG_LEVEL = \"warn\"\n", use_git(&base, "v1"), use_git(&obs, "v1")),
    )
    .unwrap();
    let err = sb.compile(&root, Mode::Frozen).unwrap_err();
    assert_eq!(err.code, "lock_outdated");
}

#[test]
fn conflicting_bundles_require_an_explicit_override() {
    let sb = Sandbox::new();
    let base = sb.bundle("pybase", PYBASE);
    let obs = sb.bundle("obs", OBS);
    let uses = format!("{}{}", use_git(&base, "v1"), use_git(&obs, "v1"));
    let root = sb.project(&uses);

    let err = sb.compile(&root, Mode::UseLock).unwrap_err();
    assert_eq!(err.code, "conflict");
    assert_eq!(err.details.len(), 1, "identical uv definitions must not conflict");
    assert_eq!(err.details[0]["key"], "LOG_LEVEL");
    assert!(!mise::output_path(&root).exists(), "nothing written on conflict");

    fs::write(root.join("stack.toml"), format!("{uses}[override.env]\nLOG_LEVEL = \"warn\"\n")).unwrap();
    sb.pin_pybase(&root);
    sb.pin(&root, &[tool("jq", "latest")]);
    let report = sb.compile(&root, Mode::UseLock).unwrap();
    assert_eq!(report.stack.env["LOG_LEVEL"].value, "warn");
    assert_eq!(report.stack.overrides[0].replaced, vec!["bundle:pybase", "bundle:obs"]);
}

#[test]
fn project_cannot_silently_redefine_a_bundle_value() {
    let sb = Sandbox::new();
    let base = sb.bundle("pybase", PYBASE);
    let root = sb.project(&format!("{}[env]\nLOG_LEVEL = \"trace\"\n", use_git(&base, "v1")));
    let err = sb.compile(&root, Mode::UseLock).unwrap_err();
    assert_eq!(err.code, "conflict");
    assert!(err.hint.unwrap().contains("[override.env] LOG_LEVEL"));
}

#[test]
fn project_can_add_its_own_service_and_pin_a_port() {
    let sb = Sandbox::new();
    let base = sb.bundle("pybase", PYBASE);
    let root = sb.project(&format!(
        "{}[services.api]\nrun = \"exec ./serve\"\nready_port = 8080\n\n\
         [override.services.postgres]\npreset = \"postgres\"\nversion = \"17\"\nport = 15432\n",
        use_git(&base, "v1")
    ));
    sb.pin_pybase(&root);
    let report = sb.compile(&root, Mode::UseLock).unwrap();
    assert_eq!(report.stack.services["api"].origin, "project");
    assert_eq!(report.ports["postgres"], 15432);
    if sb.native() {
        return;
    }
    let rendered = fs::read_to_string(mise::output_path(&root)).unwrap();
    assert!(rendered.contains("PGPORT = \"15432\"") && rendered.contains("127.0.0.1:15432/postgres"), "{rendered}");
}

#[test]
fn bundles_may_not_pin_ports() {
    let sb = Sandbox::new();
    let manifest = PYBASE.replace("version = \"8\"", "version = \"8\"\nport = 6379");
    let base = sb.bundle("pybase", &manifest);
    let root = sb.project(&use_git(&base, "v1"));
    assert_eq!(sb.compile(&root, Mode::UseLock).unwrap_err().code, "bundle_fixed_port");
}

#[test]
fn tasks_must_reference_defined_services() {
    let sb = Sandbox::new();
    let manifest = PYBASE.replace("services = [\"postgres\"]", "services = [\"mysql\"]");
    let base = sb.bundle("pybase", &manifest);
    let root = sb.project(&use_git(&base, "v1"));
    assert_eq!(sb.compile(&root, Mode::UseLock).unwrap_err().code, "unknown_service");
}

#[test]
fn an_unknown_task_service_names_the_services_the_stack_defines() {
    let sb = Sandbox::new();
    let root = sb.project("[services.api]\nrun = 'x'\n[tasks.t]\nrun = 'x'\nservices = ['api', 'nope']\n");
    let e = sb.compile(&root, Mode::UseLock).unwrap_err();
    assert_eq!(e.code, "unknown_service", "{e:?}");
    assert_eq!(e.hint.as_deref(), Some("services: api"));
    fs::write(root.join("stack.toml"), "[tasks.t]\nrun = 'x'\nservices = ['nope']\n").unwrap();
    let e = sb.compile(&root, Mode::UseLock).unwrap_err();
    assert_eq!(e.code, "unknown_service", "{e:?}");
    assert!(e.hint.unwrap().contains("services = []"));
    // A name listed twice is the same requirement.
    fs::write(root.join("stack.toml"), "[services.api]\nrun = 'x'\n[tasks.t]\nrun = 'x'\nservices = ['api', 'api']\n").unwrap();
    sb.compile(&root, Mode::UseLock).unwrap();
}

#[test]
fn omitted_task_services_and_none_conflict_until_overridden() {
    let sb = Sandbox::new();
    let uses = sb.path_bundle("b", "[bundle]\nname = \"b\"\n[services.s]\nrun = \"x\"\n[tasks.t]\nrun = \"true\"\n");
    // The same definition in both layers agrees.
    let root = sb.project(&format!("{uses}[tasks.t]\nrun = \"true\"\n"));
    sb.compile(&root, Mode::UseLock).unwrap();
    // Omitted (every service) and `[]` (none) disagree.
    fs::write(root.join("stack.toml"), format!("{uses}[tasks.t]\nrun = \"true\"\nservices = []\n")).unwrap();
    let e = sb.compile(&root, Mode::UseLock).unwrap_err();
    assert_eq!(e.code, "conflict", "{e:?}");
    assert_eq!(e.details[0]["key"], "t");
    fs::write(root.join("stack.toml"), format!("{uses}[override.tasks.t]\nrun = \"true\"\nservices = []\n")).unwrap();
    let report = sb.compile(&root, Mode::UseLock).unwrap();
    assert_eq!(report.stack.tasks["t"].value.services, Some(vec![]));
}

#[test]
fn git_sources_must_be_pinned() {
    let sb = Sandbox::new();
    let base = sb.bundle("pybase", PYBASE);
    let root = sb.project(&format!("[[use]]\nbundle = \"git+file://{}\"\n", base.display()));
    assert_eq!(sb.compile(&root, Mode::UseLock).unwrap_err().code, "ref_required");
}

#[test]
fn inspect_writes_nothing() {
    let sb = Sandbox::new();
    let base = sb.bundle("pybase", PYBASE);
    let root = sb.project(&use_git(&base, "v1"));
    sb.pin_pybase(&root);
    sb.compile(&root, Mode::UseLock).unwrap();
    if !sb.native() {
        fs::remove_file(mise::output_path(&root)).unwrap();
    }
    let lock = lock_text(&root);

    let report = sb.run(&sb.options(&root, Mode::Frozen, false)).unwrap();
    assert_eq!(report.stack.services.len(), 2);
    assert!(!mise::output_path(&root).exists());
    assert_eq!(lock_text(&root), lock);
}

#[test]
fn git_bundles_can_live_in_a_repository_subdirectory() {
    let sb = Sandbox::new();
    let repo = sb.path("bundles/mono");
    fs::create_dir_all(repo.join("bundles/obs")).unwrap();
    fs::write(repo.join("README"), "not a bundle\n").unwrap();
    fs::write(repo.join("bundles/obs/bundle.toml"), OBS).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    commit_all(&repo, "v1");
    let spec = format!("git+file://{}?ref=main&dir=bundles/obs", repo.display());
    let root = sb.project(&format!("[[use]]\nbundle = \"{spec}\"\n"));
    let obs = [tool("jq", "latest"), tool("uv", "latest")];
    sb.pin(&root, &obs);
    let report = sb.compile(&root, Mode::UseLock).unwrap();
    assert_eq!(report.bundles[0].name, "obs");
    assert!(report.bundles[0].dir.ends_with("bundles/obs"));

    // Same content through a path source hashes identically.
    let path_root = sb.path("by-path");
    fs::create_dir_all(&path_root).unwrap();
    fs::write(path_root.join("stack.toml"), format!("[[use]]\nbundle = \"path:{}\"\n", repo.join("bundles/obs").display())).unwrap();
    sb.pin(&path_root, &obs);
    assert_eq!(sb.compile(&path_root, Mode::UseLock).unwrap().bundles[0].content_hash, report.bundles[0].content_hash);

    fs::write(root.join("stack.toml"), format!("[[use]]\nbundle = \"{spec}x\"\n")).unwrap();
    assert_eq!(sb.compile(&root, Mode::UseLock).unwrap_err().code, "bundle_not_found");

    // A symlinked directory cannot point the bundle outside the checkout.
    let outside = sb.path("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("bundle.toml"), OBS).unwrap();
    std::os::unix::fs::symlink(&outside, repo.join("escape")).unwrap();
    commit_all(&repo, "symlink");
    let escape = format!("git+file://{}?ref=main&dir=escape", repo.display());
    fs::write(root.join("stack.toml"), format!("[[use]]\nbundle = \"{escape}\"\n")).unwrap();
    assert_eq!(sb.compile(&root, Mode::Update).unwrap_err().code, "bundle_not_found");
}

#[test]
fn a_project_may_use_no_bundles() {
    let sb = Sandbox::new();
    let root = sb.project("[tools]\njq = \"1.7.1\"\n[services.web]\nrun = \"exec ./serve\"\n");
    sb.pin(&root, &[tool("jq", "1.7.1")]);
    let report = sb.compile(&root, Mode::UseLock).unwrap();
    assert!(report.bundles.is_empty());
    assert_eq!(report.stack.services["web"].origin, "project");
    assert!(report.warnings.is_empty());
}

#[test]
fn undocumented_service_presets_are_reported() {
    let sb = Sandbox::new();
    let root = sb.project("[services.db]\npreset = \"mysql\"\n[services.q]\npreset = \"nats\"\n");
    sb.pin(&root, &[service("q", "nats-server", "latest")]);
    let report = sb.compile(&root, Mode::UseLock).unwrap();
    assert!(report.warnings[0].starts_with("services.db (project) uses preset 'mysql'"), "{:?}", report.warnings);
    // Presets whose installed tool stack has not verified are never silently claimed pinned.
    if sb.native() {
        // Natively an unknown preset has no tool at all, so the one warning says it.
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
        assert!(report.warnings[0].contains("which Stack does not know"), "{:?}", report.warnings);
        assert!(report.versions.iter().all(|v| v.name != "db"), "{:?}", report.versions);
    } else {
        assert_eq!(report.warnings.len(), 2, "{:?}", report.warnings);
        assert!(report.warnings[1].contains("services.db (project) uses preset 'mysql'; stack does not know which tool"));
    }
    assert_eq!(resolved(&report, "q"), "2.11.0");
    assert_eq!(sb.compile(&root, Mode::Frozen).unwrap_err().code, "unlocked_service");
}

#[test]
fn requests_that_name_no_release_are_reported() {
    let sb = Sandbox::new();
    let base = sb.bundle("pybase", PYBASE);
    let root = sb.project(&use_git(&base, "v1"));
    sb.pin_pybase(&root);
    let report = sb.compile(&root, Mode::UseLock).unwrap();
    if sb.native() {
        // Natively the first writing compile also says, once, that the redis preset runs Valkey.
        assert_eq!(report.warnings.len(), 1, "`latest` is pinned by the lock now: {:?}", report.warnings);
        assert!(report.warnings[0].starts_with("services.redis: the redis preset runs Valkey"), "{:?}", report.warnings);
    } else {
        assert!(report.warnings.is_empty(), "`latest` is pinned by the lock now: {:?}", report.warnings);
    }
    fs::write(root.join("stack.toml"), "[tools]\nnode = \"system\"\n[services.db]\npreset = \"postgres\"\n").unwrap();
    sb.pin(&root, &[service("db", "postgres", "latest")]);
    let report = sb.compile(&root, Mode::UseLock).unwrap();
    if sb.native() {
        // The version 4 lock pins a `system` tool as such, so there is nothing to warn about.
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        assert_eq!(resolved(&report, "node"), "system");
    } else {
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
        assert!(report.warnings[0].contains("tools.node = \"system\" (project) names no release"));
    }
    assert_eq!(resolved(&report, "db"), "17.2");
}

#[test]
fn inspect_previews_a_project_before_its_first_compile() {
    let sb = Sandbox::new();
    let base = sb.bundle("pybase", PYBASE);
    let root = sb.project(&use_git(&base, "v1"));
    let calls = sb.upstream.calls();
    let report = sb.run(&sb.options(&root, stack::project::inspect_mode(&root), false)).unwrap();
    assert_eq!(sb.upstream.calls(), calls, "inspect never resolves versions");
    assert!(report.versions.iter().all(|v| v.resolved.is_none()), "{:?}", report.versions);
    assert!(report.lock_changed);
    assert_eq!(report.stack.services.len(), 2);
    assert!(!root.join("stack.lock").exists());
    assert!(!mise::output_path(&root).exists());
}

fn lock_text(root: &Path) -> String {
    fs::read_to_string(root.join("stack.lock")).unwrap()
}

fn resolved(report: &Report, name: &str) -> String {
    report.versions.iter().find(|v| v.name == name).and_then(|v| v.resolved.clone()).unwrap()
}

#[test]
fn exact_tool_and_service_versions_survive_upstream_releases_and_a_fresh_cache() {
    let sb = Sandbox::new();
    let base = sb.bundle("pybase", PYBASE);
    let root = sb.project(&use_git(&base, "v1"));
    sb.pin_pybase(&root);
    let first = sb.compile(&root, Mode::UseLock).unwrap();
    // Natively the redis preset runs Valkey, of which Stack builds the 8.1 line only.
    let redis = if sb.native() { "8.1.12" } else { "8.2.1" };
    for (name, version) in [("python", "3.13.2"), ("uv", "0.12.1"), ("postgres", "17.2"), ("redis", redis)] {
        assert_eq!(resolved(&first, name), version, "{name}");
    }
    if sb.native() {
        let locked = lock_toml(&root);
        assert_eq!(locked["version"].as_integer(), Some(4));
        let pg = locked["service"].as_array().unwrap().iter().find(|s| s["name"].as_str() == Some("postgres")).unwrap();
        assert_eq!((pg["tool"].as_str(), pg["requested"].as_str(), pg["resolved"].as_str()), (Some("postgres"), Some("17"), Some("17.2")));
    } else {
        let locked = lock::read(&root).unwrap().unwrap();
        assert_eq!(locked.version, 3);
        let pg = locked.service("postgres").unwrap();
        assert_eq!((pg.tool.as_deref(), pg.requested.as_str(), pg.resolved.as_str()), (Some("postgres"), "17", "17.2"));
    }
    let pinned = lock_text(&root);
    assert!(!pinned.contains("pitchfork"), "Stack adds no provider tool");
    let config = (!sb.native()).then(|| fs::read_to_string(mise::output_path(&root)).unwrap());

    // Upstream publishes newer releases that match every request.
    for (tool, v) in [("python", "3.13.9"), ("uv", "0.13.0"), ("postgres", "17.9"), ("redis", "8.4.0")] {
        sb.upstream.publish(tool, &[v]);
    }
    // A fresh machine: empty bundle cache, no generated config.
    fs::remove_dir_all(sb.path("cache")).unwrap();
    if config.is_some() {
        fs::remove_file(mise::output_path(&root)).unwrap();
    }
    let calls = sb.upstream.calls();
    for mode in [Mode::UseLock, Mode::Frozen] {
        let again = sb.compile(&root, mode).unwrap();
        assert!(!again.lock_changed, "{mode:?}");
        assert_eq!(resolved(&again, "python"), "3.13.2");
    }
    assert_eq!(sb.upstream.calls(), calls, "unchanged requests are never re-resolved");
    assert_eq!(lock_text(&root), pinned);
    let Some(config) = config else {
        // Natively an update resolves every request over the network; what it moves is covered
        // by runtime::resolve::tests::updating_everything_resolves_every_row_again.
        return;
    };
    assert_eq!(fs::read_to_string(mise::output_path(&root)).unwrap(), config, "identical provider config");

    // Only an explicit update moves pins, and it reports each move.
    let updated = sb.compile(&root, Mode::Update).unwrap();
    assert!(updated.lock_changed);
    for (name, from, to) in [("python", "3.13.2", "3.13.9"), ("uv", "0.12.1", "0.13.0"), ("postgres", "17.2", "17.9"), ("redis", "8.2.1", "8.4.0")] {
        let v = updated.versions.iter().find(|v| v.name == name).unwrap();
        assert_eq!((v.resolved.as_deref(), v.moved_from.as_deref()), (Some(to), Some(from)), "{name}");
    }
    let rendered = fs::read_to_string(mise::output_path(&root)).unwrap();
    assert!(rendered.contains("python = \"3.13.9\"") && rendered.contains("postgres = \"17.9\""), "{rendered}");
}

#[test]
fn changed_requests_resolve_on_compile_and_are_stale_in_locked_mode() {
    let sb = Sandbox::new();
    let root = sb.project("[tools]\npython = \"3.13\"\njq = \"1.7\"\n");
    sb.pin(&root, &[tool("python", "3.13"), tool("jq", "1.7")]);
    sb.compile(&root, Mode::UseLock).unwrap();
    sb.upstream.publish("python", &["3.13.5"]);
    fs::write(root.join("stack.toml"), "[tools]\npython = \"3.12\"\njq = \"1.7\"\n").unwrap();
    let pinned = lock_text(&root);

    let err = sb.compile(&root, Mode::Frozen).unwrap_err();
    assert_eq!(err.code, "lock_outdated");
    assert_eq!(err.details[0]["name"], "python");
    assert_eq!(err.details[0]["locked"], "3.13");
    assert_eq!(lock_text(&root), pinned, "locked mode never writes");

    if sb.native() {
        // Natively the changed request resolves over the network (covered by
        // runtime::resolve::tests::a_changed_request_is_resolved_again): pinned here instead.
        sb.pin(&root, &[tool("python", "3.12")]);
        let report = sb.compile(&root, Mode::UseLock).unwrap();
        assert_eq!(resolved(&report, "python"), "3.12.9");
        assert_eq!(resolved(&report, "jq"), "1.7.1", "unchanged pin kept");
    } else {
        let calls = sb.upstream.calls();
        let report = sb.compile(&root, Mode::UseLock).unwrap();
        assert_eq!(sb.upstream.calls(), calls + 1, "only the changed request resolves");
        let python = report.versions.iter().find(|v| v.name == "python").unwrap();
        assert_eq!((python.resolved.as_deref(), python.moved_from.as_deref()), (Some("3.12.9"), Some("3.13.2")));
        assert_eq!(resolved(&report, "jq"), "1.7.1", "unchanged pin kept despite a newer 1.x");
    }

    // A removed tool is a stale pin in locked mode.
    sb.compile(&root, Mode::UseLock).unwrap();
    let with_jq = lock_text(&root);
    fs::write(root.join("stack.toml"), "[tools]\npython = \"3.12\"\n").unwrap();
    assert_eq!(sb.compile(&root, Mode::Frozen).unwrap_err().code, "lock_outdated");
    assert_eq!(lock_text(&root), with_jq);
    assert!(sb.compile(&root, Mode::UseLock).unwrap().lock_changed);
    assert!(lock_toml(&root)["tool"].as_array().unwrap().iter().all(|t| t["name"].as_str() != Some("jq")));
}

#[test]
fn failed_resolution_changes_nothing_and_reports_every_request() {
    let sb = Sandbox::new();
    let root = sb.project("[tools]\npython = \"3.13\"\n");
    sb.pin(&root, &[tool("python", "3.13")]);
    sb.compile(&root, Mode::UseLock).unwrap();
    let pinned = lock_text(&root);
    let config = fs::read(mise::output_path(&root)).ok();
    fs::write(root.join("stack.toml"), "[tools]\npython = \"3.99\"\nnosuchtool = \"1\"\n").unwrap();
    let err = sb.compile(&root, Mode::UseLock).unwrap_err();
    if sb.native() {
        // A tool outside Stack's catalog is refused before anything resolves; a release the
        // catalog lacks failing resolution is covered by
        // runtime::compile::tests::a_release_the_catalog_cannot_provide_fails_the_migration_and_keeps_the_file.
        assert_eq!(err.code, "tool_unsupported", "{err:?}");
        assert!(err.message.contains("tools.nosuchtool"), "{err:?}");
    } else {
        assert_eq!(err.code, "resolve_failed");
        assert_eq!(err.details.len(), 2, "{:?}", err.details);
    }
    assert_eq!(lock_text(&root), pinned);
    assert_eq!(fs::read(mise::output_path(&root)).ok(), config);
}

#[test]
fn legacy_locks_keep_bundle_pins_and_migrate_only_through_compile() {
    let sb = Sandbox::new();
    let repo = sb.bundle("pybase", if sb.native() { BARE } else { PYBASE });
    let v1 = git(&repo, &["rev-parse", "HEAD"]);
    let root = sb.project(&use_git(&repo, "v1"));
    sb.compile(&root, Mode::UseLock).unwrap();
    let hash = lock_toml(&root)["bundle"][0]["content_hash"].as_str().unwrap().to_string();
    // What stack 0.1.3 wrote: bundle pins only.
    fs::write(
        root.join("stack.lock"),
        format!("version = 1\n\n[[bundle]]\nsource = \"git+file://{}?ref=v1\"\nname = \"pybase\"\ncommit = \"{v1}\"\ncontent_hash = \"{hash}\"\n", repo.display()),
    )
    .unwrap();
    let legacy = lock_text(&root);
    // The tag moves upstream; migration must not follow it.
    fs::write(repo.join("fixtures/seed.sql"), "select 2;\n").unwrap();
    commit_all(&repo, "v2");
    git(&repo, &["tag", "-f", "v1"]);

    let err = sb.compile(&root, Mode::Frozen).unwrap_err();
    assert_eq!(err.code, "lock_outdated");
    assert!(err.message.contains("version 1"), "{}", err.message);
    let inspect = sb.run(&sb.options(&root, stack::project::inspect_mode(&root), false)).unwrap_err();
    assert_eq!(inspect.code, "lock_outdated");
    assert_eq!(lock_text(&root), legacy, "locked operations never migrate");

    let migrated = sb.compile(&root, Mode::UseLock).unwrap();
    assert!(migrated.lock_changed);
    let lock = lock_toml(&root);
    assert_eq!(lock["version"].as_integer(), Some(if sb.native() { 4 } else { 3 }));
    assert_eq!(lock["bundle"][0]["commit"].as_str(), Some(v1.as_str()), "bundle pin kept");
    assert_eq!(lock["bundle"][0]["content_hash"].as_str(), Some(hash.as_str()));
    if !sb.native() {
        assert_eq!(lock::read(&root).unwrap().unwrap().tool("python").unwrap().resolved, "3.13.2");
    }
    sb.compile(&root, Mode::Frozen).unwrap();
}

#[test]
fn unsupported_or_inconsistent_lock_versions_are_rejected() {
    let sb = Sandbox::new();
    let root = sb.project("[tools]\njq = \"1.7\"\n");
    // Version 4 is the native runtime's own: the first it does not support is 5.
    fs::write(root.join("stack.lock"), if sb.native() { "version = 5\n" } else { "version = 4\n" }).unwrap();
    assert_eq!(sb.compile(&root, Mode::UseLock).unwrap_err().code, "lock_invalid");
    fs::write(root.join("stack.lock"), "version = 1\n[[tool]]\nname = \"jq\"\nrequested = \"1.7\"\nresolved = \"1.7.1\"\n").unwrap();
    assert_eq!(sb.compile(&root, Mode::UseLock).unwrap_err().code, "lock_invalid");
}

#[test]
fn identity_probes_are_validated() {
    let sb = Sandbox::new();
    let root = sb.project("");
    for (toml, code) in [
        ("[services.db]\npreset='postgres'\nversion='17'\n[services.db.identity]\ncommand='true'\n", "invalid_service"),
        ("[services.w]\nrun='x'\n[services.w.identity]\ncommand='  '\n", "invalid_service"),
        ("[services.w]\nrun='x'\n[services.w.identity]\ncommand='p'\ntimeout='31s'\n", "invalid_service"),
        ("[services.w]\nrun='x'\n[services.w.identity]\ncommand='p'\ntimeout='0s'\n", "invalid_service"),
        ("[services.w]\nrun='x'\n[services.w.identity]\ncommand='p'\nexpect='x'\n", "manifest_invalid"),
        ("[services.a-b]\nrun='x'\n[services.a-b.identity]\ncommand='p'\n[services.a_b]\nrun='x'\n[services.a_b.identity]\ncommand='p'\n", "invalid_service"),
        ("[env]\nSTACK_IDENTITY_W='forged'\n[services.w]\nrun='x'\n[services.w.identity]\ncommand='p'\n", "invalid_env"),
    ] {
        fs::write(root.join("stack.toml"), toml).unwrap();
        assert_eq!(sb.compile(&root, Mode::UseLock).unwrap_err().code, code, "{toml}");
    }
    fs::write(root.join("stack.toml"), "[services.w]\nrun='x'\n[services.w.identity]\ncommand='p'\ntimeout='30s'\n").unwrap();
    let report = sb.compile(&root, Mode::UseLock).unwrap();
    assert_eq!(report.identities.len(), 1);
    // Tokens are per checkout and stable across compiles.
    assert_eq!(sb.compile(&root, Mode::UseLock).unwrap().identities, report.identities);
    let other = sb.path("other");
    fs::create_dir_all(&other).unwrap();
    fs::copy(root.join("stack.toml"), other.join("stack.toml")).unwrap();
    assert_ne!(sb.compile(&other, Mode::UseLock).unwrap().identities["w"], report.identities["w"]);
}

#[test]
fn stack_session_is_reserved_in_every_env_layer_before_anything_is_written() {
    let sb = Sandbox::new();
    let uses = sb.path_bundle("b", "[bundle]\nname = \"b\"\n[env]\nSTACK_SESSION = \"fixture\"\n");
    let clean = sb.path_bundle("c", "[bundle]\nname = \"c\"\n[env]\nMODE = \"dev\"\n");
    let declared = [
        ("[env]\nSTACK_SESSION = \"fixture\"\n[tasks.t]\nrun = \"printf ok\"\n".to_string(), "project"),
        (uses.clone(), "bundle:b"),
        (format!("{uses}[override.env]\nSTACK_SESSION = \"mine\"\n"), "override"),
        (format!("{clean}[override.env]\nSTACK_SESSION = \"mine\"\n"), "override"),
    ];
    let refused = |root: &Path, toml: &str, origin: &str, modes: &[(Mode, bool)]| {
        fs::write(root.join("stack.toml"), toml).unwrap();
        for (mode, write) in modes {
            let err = sb.run(&sb.options(root, *mode, *write)).unwrap_err();
            assert_eq!(err.code, "invalid_env", "{toml}");
            assert!(err.message.contains("env.STACK_SESSION") && err.message.contains(origin), "{origin}: {}", err.message);
            assert!(err.hint.as_deref().unwrap_or("").contains("remove STACK_SESSION"), "{err:?}");
        }
    };

    // A fresh project: no lock, generated configuration or provider call.
    let root = sb.project("");
    for (toml, origin) in &declared {
        refused(&root, toml, origin, &[(Mode::UseLock, true), (Mode::Update, true), (Mode::UseLock, false)]);
        assert!(!root.join("stack.lock").exists(), "{toml}");
        assert!(!mise::output_path(&root).exists(), "{toml}");
        assert_eq!(sb.upstream.calls(), 0, "the provider is never asked for {toml}");
    }

    // A compiled project: locked operations (exec, run, up) and inspect refuse a declaration
    // added to its layers, and nothing already generated changes. (A bundle new to stack.lock
    // is refused as `lock_outdated` before composition.)
    fs::write(root.join("stack.toml"), format!("{clean}[tasks.t]\nrun = \"printf ok\"\n")).unwrap();
    sb.compile(&root, Mode::UseLock).unwrap();
    let lock_before = lock_text(&root);
    let output_before = fs::read(mise::output_path(&root)).ok();
    assert_eq!(output_before.is_some(), !sb.native(), "only the default path generates provider configuration");
    let calls = sb.upstream.calls();
    for (toml, origin) in [
        (format!("{clean}[env]\nSTACK_SESSION = \"fixture\"\n[tasks.t]\nrun = \"printf ok\"\n"), "project"),
        (format!("{clean}[override.env]\nSTACK_SESSION = \"mine\"\n[tasks.t]\nrun = \"printf ok\"\n"), "override"),
    ] {
        refused(&root, &toml, origin, &[(Mode::Frozen, true), (Mode::UseLock, true), (stack::project::inspect_mode(&root), false)]);
        assert_eq!(lock_text(&root), lock_before, "{toml}");
        assert_eq!(fs::read(mise::output_path(&root)).ok(), output_before, "{toml}");
        assert_eq!(sb.upstream.calls(), calls, "{toml}");
    }

    // Only the exact name is reserved; the session itself is still handed to tasks at run time.
    fs::write(root.join("stack.toml"), "[env]\nSTACK_SESSION_LABEL = \"x\"\nSTACK_SESSIONS = \"y\"\n[tasks.t]\nrun = \"printf ok\"\n").unwrap();
    let report = sb.compile(&root, Mode::UseLock).unwrap();
    assert!(report.stack.env.contains_key("STACK_SESSION_LABEL"));
    sb.compile(&root, Mode::Frozen).unwrap();
}

#[test]
fn damaged_release_pins_fail_offline_without_rewriting_outputs() {
    let sb = Sandbox::new();
    let root = sb.project("[tools]\npython='3.13'\n");
    sb.pin(&root, &[tool("python", "3.13")]);
    sb.compile(&root, Mode::UseLock).unwrap();
    let original = fs::read_to_string(root.join("stack.lock")).unwrap();
    assert!(original.contains("resolved = \"3.13.2\""), "{original}");
    let provider = fs::read(mise::output_path(&root)).ok();
    let calls = sb.upstream.calls();
    for bad in ["latest", "3.13", "system", "path:/tmp/foreign", "", "lts", "prefix:3", "sub-1:latest"] {
        let damaged = original.replace("resolved = \"3.13.2\"", &format!("resolved = {bad:?}"));
        fs::write(root.join("stack.lock"), &damaged).unwrap();
        for mode in [Mode::Frozen, Mode::UseLock] {
            assert_eq!(sb.compile(&root, mode).unwrap_err().code, "lock_invalid", "{bad}");
        }
        assert_eq!(fs::read_to_string(root.join("stack.lock")).unwrap(), damaged);
        assert_eq!(fs::read(mise::output_path(&root)).ok(), provider);
        assert_eq!(sb.upstream.calls(), calls);
    }
}

#[test]
fn exact_release_rules_preserve_provider_specific_and_non_semver_releases() {
    if skip_native(NotNative::ExternalTool) {
        return;
    }
    for (tool, release) in [("python", "3.13.16"), ("python", "3.14.0rc1"), ("postgres", "17.11"),
        ("jq", "1.7"), ("go", "1.20"), ("java", "temurin-21.0.4+7"), ("github:vendor/tool", "20260918")] {
        assert!(mise::exact_release(tool, release), "{tool}@{release}");
    }
    for bad in ["3", "3.13", "latest", "stable", "nightly", "system", "ref:main", "lts-22", "sub-1", "3.*"] {
        assert!(!mise::exact_release("python", bad), "{bad}");
    }
}

#[test]
fn every_known_preset_and_omitted_version_gets_a_reusable_exact_pin() {
    let sb = Sandbox::new();
    let root = sb.project("[services.pg]\npreset='postgres'\n[services.redis]\npreset='redis'\n[services.cr]\npreset='cockroachdb'\n[services.nats]\npreset='nats'\n[services.spice]\npreset='spicedb'\n");
    sb.pin(
        &root,
        &[service("pg", "postgres", "latest"), service("redis", "valkey", "latest"), service("cr", "cockroach", "latest"), service("nats", "nats-server", "latest"), service("spice", "spicedb", "latest")],
    );
    let first = sb.compile(&root, Mode::UseLock).unwrap();
    // Natively the redis preset runs Valkey, of which Stack builds the 8.1 line only.
    let redis = if sb.native() { "8.1.12" } else { "8.2.1" };
    for (name, version) in [("pg", "17.2"), ("redis", redis), ("cr", "25.2.0"), ("nats", "2.11.0"), ("spice", "1.45.0")] {
        assert_eq!(resolved(&first, name), version);
    }
    for (tool, version) in [("postgres", "18.1"), ("redis", "9.0.0"), ("cockroach", "26.0.0"), ("nats-server", "3.0.0"), ("spicedb", "2.0.0")] {
        sb.upstream.publish(tool, &[version]);
    }
    let calls = sb.upstream.calls();
    let frozen = sb.compile(&root, Mode::Frozen).unwrap();
    assert_eq!(sb.upstream.calls(), calls);
    for name in ["pg", "redis", "cr", "nats", "spice"] { assert_eq!(resolved(&frozen, name), resolved(&first, name)); }
    if sb.native() {
        // Natively an update resolves over the network: covered by
        // runtime::resolve::tests::updating_everything_resolves_every_row_again.
        return;
    }
    let updated = sb.compile(&root, Mode::Update).unwrap();
    assert_eq!(resolved(&updated, "nats"), "3.0.0");
    assert_eq!(resolved(&updated, "pg"), "18.1");
}

#[test]
fn malformed_manifests_are_located_by_file_line_and_column() {
    let sb = Sandbox::new();
    let root = sb.project("[env]\nA = '1'\n[services.api\nrun = 'x'\n");
    let err = sb.compile(&root, Mode::UseLock).unwrap_err();
    assert_eq!(err.code, "manifest_invalid");
    let file = root.join("stack.toml");
    assert!(err.message.starts_with(&format!("{}:3:14: unclosed table, expected `]`", file.display())), "{}", err.message);
    assert!(err.message.ends_with("3 | [services.api\n  |              ^"), "{}", err.message);
    assert_eq!((err.details[0]["line"].as_u64(), err.details[0]["column"].as_u64()), (Some(3), Some(14)));

    let repo = sb.bundle("broken", "[bundle]\nname = 'b'\n[services.w]\nrun = 'x'\nreddy_port = 3\n");
    fs::write(root.join("stack.toml"), use_git(&repo, "v1")).unwrap();
    let err = sb.compile(&root, Mode::UseLock).unwrap_err();
    assert_eq!(err.code, "bundle_invalid");
    let source = format!("git+file://{}?ref=v1", repo.display());
    assert!(err.message.starts_with(&format!("{source}: ")), "{}", err.message);
    assert!(err.message.contains("bundle.toml:5:1: unknown field `reddy_port`"), "{}", err.message);
    assert!(err.message.ends_with("5 | reddy_port = 3\n  | ^"), "{}", err.message);
    assert_eq!(err.details[0]["source"], source.as_str());
}

// ---- tool options (route 2) ------------------------------------------------------------------

const RUST_MBX: &str = r#"
[bundle]
name = "rust-mbx"
version = "1.0.0"

[tools]
rust = { version = "1.93", mr_boxington = true }
mbx = "1.22.0"
"#;

impl Sandbox {
    /// A local bundle directory, used through `path:`.
    fn path_bundle(&self, name: &str, manifest: &str) -> String {
        let dir = self.path(&format!("local/{name}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("bundle.toml"), manifest).unwrap();
        format!("[[use]]\nbundle = \"path:{}\"\n", dir.display())
    }
}

#[test]
fn string_and_optionless_table_requests_compose_lock_and_render_alike() {
    let sb = Sandbox::new();
    let uses = sb.path_bundle("b", "[bundle]\nname = \"b\"\n[tools]\njq = \"1.7\"\n");
    let root = sb.project(&format!("{uses}[tools]\njq = {{ version = \"1.7\" }}\n"));
    sb.pin(&root, &[tool("jq", "1.7")]);
    let report = sb.compile(&root, Mode::UseLock).unwrap();
    assert_eq!(report.stack.tools["jq"].origin, "bundle:b", "agreeing layers are not a conflict");
    assert_eq!(resolved(&report, "jq"), "1.7.1");
    let table_lock = lock_text(&root);
    let table_render = fs::read_to_string(mise::output_path(&root)).ok();
    assert_eq!(table_render.is_some(), !sb.native(), "only the default path generates provider configuration");
    if let Some(render) = &table_render {
        assert!(render.contains("jq = \"1.7.1\""), "{render}");
    }
    assert!(!table_lock.contains("options"), "{table_lock}");
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["stack"]["tools"]["jq"]["value"], "1.7", "optionless requests read as strings");
    assert!(json["versions"][0].get("options").is_none(), "{json}");

    fs::write(root.join("stack.toml"), format!("{uses}[tools]\njq = \"1.7\"\n")).unwrap();
    sb.compile(&root, Mode::Frozen).unwrap();
    assert_eq!(lock_text(&root), table_lock);
    assert_eq!(fs::read_to_string(mise::output_path(&root)).ok(), table_render);
}

#[test]
fn rust_mbx_bundle_locks_renders_and_reports_its_options() {
    let sb = Sandbox::new();
    let root = sb.project(&sb.path_bundle("rust-mbx", RUST_MBX));
    if sb.native() {
        // Stack's own runtime takes no tool options: the request is refused before anything
        // resolves or is written, naming the option and the layer.
        let e = sb.compile(&root, Mode::UseLock).unwrap_err();
        assert_eq!(e.code, "invalid_tool", "{e:?}");
        assert!(e.message.contains("tools.rust (bundle:rust-mbx) sets option `mr_boxington`"), "{e:?}");
        assert!(!root.join("stack.lock").exists());
        return;
    }
    let report = sb.compile(&root, Mode::UseLock).unwrap();

    let rendered = fs::read_to_string(mise::output_path(&root)).unwrap();
    let doc: toml::Table = toml::from_str(&rendered).unwrap();
    assert_eq!(doc["tools"]["rust"]["version"].as_str(), Some("1.93.1"), "{rendered}");
    assert_eq!(doc["tools"]["rust"]["mr_boxington"].as_bool(), Some(true), "{rendered}");
    assert_eq!(doc["tools"]["mbx"].as_str(), Some("1.22.0"));

    let lock = lock::read(&root).unwrap().unwrap();
    let rust = lock.tool("rust").unwrap();
    assert_eq!((rust.requested.as_str(), rust.resolved.as_str()), ("1.93", "1.93.1"));
    assert_eq!(rust.options.get("mr_boxington"), Some(&OptionValue::Bool(true)));
    assert!(lock.tool("mbx").unwrap().options.is_empty());
    assert_eq!(lock.version, 3, "options extend version 2 and survive into version 3");
    assert!(lock_text(&root).contains("[tool.options]\nmr_boxington = true"), "{}", lock_text(&root));

    // The resolver was asked with the options, so a backend that needs them can list releases.
    let specs = sb.upstream.specs.lock().unwrap().clone();
    let (_, spec) = specs.iter().find(|(tool, _)| tool == "rust").unwrap();
    assert!(spec.mr_boxington() && spec.version == "1.93");

    let json = serde_json::to_value(&report).unwrap();
    let rust_report = json["versions"].as_array().unwrap().iter().find(|v| v["name"] == "rust").unwrap();
    assert_eq!(rust_report["options"], serde_json::json!({ "mr_boxington": true }));
    assert_eq!(rust_report["resolved"], "1.93.1");
    assert_eq!(json["stack"]["tools"]["rust"]["value"], serde_json::json!({ "version": "1.93", "mr_boxington": true }));

    // Inspect reads the same options back from the lock without resolving.
    let calls = sb.upstream.calls();
    let inspected = sb.run(&sb.options(&root, Mode::Frozen, false)).unwrap();
    let rust_inspected = inspected.versions.iter().find(|v| v.name == "rust").unwrap();
    assert!(rust_inspected.options.contains_key("mr_boxington"));
    assert_eq!(sb.upstream.calls(), calls);
    assert_eq!(stack::project::provider_requirements(&inspected.stack).len(), 1);
}

#[test]
fn a_changed_option_is_a_changed_request() {
    if skip_native(NotNative::Refused("rust_mbx_bundle_locks_renders_and_reports_its_options")) {
        return;
    }
    let sb = Sandbox::new();
    let uses = sb.path_bundle("rust-mbx", RUST_MBX);
    let root = sb.project(&uses);
    sb.compile(&root, Mode::UseLock).unwrap();
    let before = lock_text(&root);

    fs::write(root.join("stack.toml"), format!("{uses}[override.tools]\nrust = \"1.93\"\n")).unwrap();
    let e = sb.compile(&root, Mode::Frozen).unwrap_err();
    assert_eq!(e.code, "lock_outdated", "{e:?}");
    let detail = e.details.iter().find(|d| d["name"] == "rust").unwrap();
    assert_eq!(detail["options"], serde_json::json!({}));
    assert_eq!(detail["locked_options"], serde_json::json!({ "mr_boxington": true }));
    assert_eq!(lock_text(&root), before, "locked mode changes nothing");

    let report = sb.compile(&root, Mode::UseLock).unwrap();
    assert!(report.lock_changed);
    assert!(lock::read(&root).unwrap().unwrap().tool("rust").unwrap().options.is_empty());
    assert!(fs::read_to_string(mise::output_path(&root)).unwrap().contains("rust = \"1.93.1\""));
    let record = report.stack.overrides.iter().find(|o| o.key == "rust").unwrap();
    assert_eq!(record.replaced, ["bundle:rust-mbx"]);
}

#[test]
fn layers_that_disagree_on_an_option_conflict_until_overridden() {
    let sb = Sandbox::new();
    let uses = sb.path_bundle("rust-mbx", RUST_MBX);
    let root = sb.project(&format!("{uses}[tools]\nrust = \"1.93\"\n"));
    let e = sb.compile(&root, Mode::UseLock).unwrap_err();
    assert_eq!(e.code, "conflict", "{e:?}");
    assert_eq!(e.details[0]["key"], "rust");
    assert_eq!(e.details[0]["defined_by"], serde_json::json!(["bundle:rust-mbx", "project"]));
    assert!(!root.join("stack.lock").exists());
    if sb.native() {
        // The override's own option is refused natively, as
        // rust_mbx_bundle_locks_renders_and_reports_its_options asserts.
        return;
    }

    // The override replaces the whole value and records both layers it replaced.
    fs::write(
        root.join("stack.toml"),
        format!("{uses}[tools]\nrust = \"1.93\"\n[override.tools]\nrust = {{ version = \"1.92\", mr_boxington = true }}\n"),
    )
    .unwrap();
    let report = sb.compile(&root, Mode::UseLock).unwrap();
    let rust = &report.stack.tools["rust"];
    assert_eq!((rust.origin.as_str(), rust.value.version.as_str()), ("override", "1.92"));
    assert!(rust.value.mr_boxington());
    let record = report.stack.overrides.iter().find(|o| o.key == "rust").unwrap();
    assert_eq!(record.replaced, ["bundle:rust-mbx", "project"]);
    assert_eq!(lock::read(&root).unwrap().unwrap().tool("rust").unwrap().resolved, "1.92.0");
}

#[test]
fn options_outside_the_allowlist_are_invalid_tool_naming_the_layer() {
    let sb = Sandbox::new();
    let key = "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";
    // (tools, origin, why, why natively): the manifest's own checks are the same on both
    // runtimes; what the default path asks of the provider's backends, the native runtime
    // refuses as an option it does not take at all.
    for (tools, origin, why, native_why) in [
        ("rust = { version = \"1.93\", pin = \"x\" }\nmbx = \"1.22.0\"", "project", "`pin` is not supported", None),
        ("rust = { version = \"1.93\", mr_boxington = 1 }\nmbx = \"1.22.0\"", "project", "must be a boolean", None),
        ("rust = { mr_boxington = true }\nmbx = \"1.22.0\"", "project", "must set `version`", None),
        ("jq = { version = \"1.7\", nested = { a = 1 } }", "project", "`nested` is not supported", None),
        ("\"packslip:example.com/acme/tool\" = { version = \"2\", pubkey = \"keys/tool.pub\" }", "project", "literal minisign", None),
        ("\"github:jdx/fnox\" = { version = \"1\", identity = \"x\" }", "project", "packslip backend", None),
        ("jq = { version = \"1.7\", identity = \"x\" }", "project", "installs it through aqua:jqlang/jq", Some("sets option `identity`")),
        ("unlisted = { version = \"1\", issuer = \"x\" }", "project", "does not say which backend", Some("sets option `issuer`")),
        ("rust = { version = \"1.93\", mr_boxington = true }", "project", "no layer adds Mr Boxington", None),
    ] {
        let why = if sb.native() { native_why.unwrap_or(why) } else { why };
        let root = sb.project(&format!("[tools]\n{tools}\n"));
        let e = sb.compile(&root, Mode::UseLock).unwrap_err();
        assert_eq!(e.code, "invalid_tool", "{tools}: {e:?}");
        assert!(e.message.contains(why) && e.message.contains(origin), "{tools}: {}", e.message);
        assert!(e.hint.is_some(), "{tools}");
        assert!(!root.join("stack.lock").exists(), "{tools}");
    }
    // A bundle's own invalid option is reported against the bundle.
    let uses = sb.path_bundle("bad", "[bundle]\nname = \"bad\"\n[tools]\nrust = { version = \"1.93\", mr_boxington = \"yes\" }\n");
    let e = sb.compile(&sb.project(&uses), Mode::UseLock).unwrap_err();
    assert!(e.code == "invalid_tool" && e.message.starts_with("tools.rust in bundle:bad: "), "{e:?}");

    // The packslip trust options are accepted on a packslip-named tool and reach resolution.
    let root = sb.project(&format!(
        "[tools]\n\"packslip:example.com/acme/tool\" = {{ version = \"2\", pubkey = \"{key}\", identity = \"https://ci.example.com/acme\", issuer = \"https://token.example.com\" }}\n"
    ));
    if sb.native() {
        // The native runtime installs no `<backend>:` tool.
        let e = sb.compile(&root, Mode::UseLock).unwrap_err();
        assert_eq!(e.code, "tool_unsupported", "{e:?}");
        assert!(e.message.contains("names the `packslip:` backend"), "{e:?}");
        assert!(!root.join("stack.lock").exists());
        return;
    }
    sb.compile(&root, Mode::UseLock).unwrap();
    let pin = lock::read(&root).unwrap().unwrap().tool("packslip:example.com/acme/tool").unwrap().clone();
    assert_eq!(pin.resolved, "2.1.0");
    assert_eq!(pin.options.get("pubkey"), Some(&OptionValue::String(key.into())));
    let specs = sb.upstream.specs.lock().unwrap().clone();
    assert!(specs.iter().any(|(t, s)| t == "packslip:example.com/acme/tool" && s.options.len() == 3));
}

#[test]
fn locked_pins_become_a_tools_only_scratch_configuration() {
    if skip_native(NotNative::ExternalTool) {
        return;
    }
    use stack::provider::scratch;
    let sb = Sandbox::new();
    let uses = sb.path_bundle("rust-mbx", RUST_MBX);
    let root = sb.project(&format!("{uses}[env]\nX = \"{{{{ exec(command='touch never') }}}}\"\n[services.db]\npreset = \"postgres\"\nversion = \"17\"\n"));
    sb.compile(&root, Mode::UseLock).unwrap();
    let pins = scratch::pins(&lock::read(&root).unwrap().unwrap());
    let names: Vec<String> = pins.iter().map(|p| format!("{}@{}", p.tool, p.spec.version)).collect();
    assert_eq!(names, ["rust@1.93.1", "mbx@1.22.0", "postgres@17.2"]);
    let root_a = scratch::ScratchRoot::create(&sb.path("cache"), "skills").unwrap();
    let written = fs::read_to_string(root_a.write_tools(&pins).unwrap()).unwrap();
    let doc: toml::Table = toml::from_str(&written).unwrap();
    assert_eq!(doc.keys().collect::<Vec<_>>(), ["tools"], "{written}");
    assert!(!written.contains("exec("), "{written}");
    assert_eq!(doc["tools"]["rust"]["mr_boxington"].as_bool(), Some(true));
}

#[test]
fn trust_options_on_a_registry_name_need_mises_packslip_backend() {
    if skip_native(NotNative::ExternalTool) {
        return;
    }
    let sb = Sandbox::new();
    let root = sb.project("[tools]\nfnox = { version = \"1.39.0\", identity = \"https://github.com/jdx/fnox/.github/workflows/release.yml@refs/tags/v1.39.0\" }\n");
    let report = sb.compile(&root, Mode::UseLock).unwrap();
    assert!(sb.upstream.calls.lock().unwrap().contains(&"registry fnox".to_string()));
    let lock = lock::read(&root).unwrap().unwrap();
    assert!(lock.tool("fnox").unwrap().options.contains_key("identity"));
    let reasons: Vec<String> = stack::project::provider_requirements(&report.stack).into_iter().map(|r| r.reason).collect();
    assert_eq!(reasons, ["tools.fnox (project) sets packslip trust options"]);
    // Locked and read-only modes never ask the registry again.
    sb.upstream.calls.lock().unwrap().clear();
    sb.compile(&root, Mode::Frozen).unwrap();
    sb.run(&sb.options(&root, Mode::Frozen, false)).unwrap();
    assert_eq!(sb.upstream.calls(), 0);
}

/// A stack.lock Stack 0.1.23 or earlier wrote pins Pitchfork for a stack with services (and
/// embeds its artifact entries). Locked operations accept it as it is; the next compile drops
/// the pin and its entries, and nothing else.
#[test]
fn a_lock_with_the_pitchfork_pin_an_older_stack_added_stays_valid_until_compile_drops_it() {
    if skip_native(NotNative::ExternalTool) {
        return;
    }
    let sb = Sandbox::new();
    let root = sb.project("[services.db]\npreset = \"postgres\"\nversion = \"17\"\n");
    sb.compile(&root, Mode::UseLock).unwrap();
    let current = lock_text(&root);
    let mut old: toml::Table = current.parse().unwrap();
    let mut pin = toml::Table::new();
    for (k, v) in [("name", "pitchfork"), ("requested", "2.29.0"), ("resolved", "2.29.0"), ("resolved_on", "macos-arm64")] {
        pin.insert(k.into(), toml::Value::String(v.into()));
    }
    old.entry("tool").or_insert(toml::Value::Array(Vec::new())).as_array_mut().unwrap().insert(0, toml::Value::Table(pin));
    if let Some(tools) = old.get_mut("provider_lock").and_then(|p| p.get_mut("tools")).and_then(toml::Value::as_table_mut) {
        let mut entry = toml::Table::new();
        entry.insert("version".into(), toml::Value::String("2.29.0".into()));
        entry.insert("backend".into(), toml::Value::String("packslip:github.com/jdx/pitchfork".into()));
        tools.insert("pitchfork".into(), toml::Value::Array(vec![toml::Value::Table(entry)]));
    }
    let old = toml::to_string(&old).unwrap();
    fs::write(root.join("stack.lock"), &old).unwrap();
    let locked = sb.compile(&root, Mode::Frozen).unwrap_or_else(|e| panic!("an older lock is refused: {e:?}"));
    assert!(!locked.lock_changed);
    assert_eq!(lock_text(&root), old, "locked operations never rewrite the lock");
    assert!(!fs::read_to_string(mise::output_path(&root)).unwrap().contains("pitchfork"));
    let compiled = sb.compile(&root, Mode::UseLock).unwrap();
    assert!(compiled.lock_changed);
    let rewritten: toml::Table = lock_text(&root).parse().unwrap();
    assert!(!lock_text(&root).contains("pitchfork"), "{rewritten}");
    assert_eq!(rewritten["service"], current.parse::<toml::Table>().unwrap()["service"], "every other pin is kept");
    // A project that asks for Pitchfork itself keeps it.
    let own = sb.project("[tools]\npitchfork = \"2.29.0\"\n[services.db]\npreset = \"postgres\"\nversion = \"17\"\n");
    sb.compile(&own, Mode::UseLock).unwrap();
    assert!(lock_text(&own).contains("name = \"pitchfork\""));
    sb.compile(&own, Mode::Frozen).unwrap();
}

#[test]
fn service_names_colliding_with_preset_secondary_ports_are_rejected() {
    let sb = Sandbox::new();
    for (preset, role) in [("cockroachdb", "http"), ("nats", "monitor"), ("spicedb", "http"), ("spicedb", "metrics")] {
        let root = sb.project(&format!(
            "[services.db]\npreset = \"{preset}\"\n[services.\"db.{role}\"]\nrun = \"true\"\n"
        ));
        for (mode, write) in [(Mode::UseLock, true), (Mode::UseLock, false), (Mode::Update, true)] {
            let err = sb.run(&sb.options(&root, mode, write)).unwrap_err();
            assert_eq!(err.code, "invalid_service", "{preset}/{role}: {err:?}");
            assert!(err.message.contains(&format!("db.{role}")) && err.message.contains(role), "{err:?}");
        }
        assert!(!root.join("stack.lock").exists(), "{preset}/{role}: lock written");
        assert!(!sb.path("state/ports.json").exists(), "{preset}/{role}: ports written");
    }
    assert_eq!(sb.upstream.calls(), 0, "rejected before resolving anything");

    // Unrelated dotted service names still compile alongside multi-port presets.
    let ok = sb.project("[services.db]\npreset = \"cockroachdb\"\n[services.\"api.v2\"]\nrun = \"true\"\n");
    sb.pin(&ok, &[service("db", "cockroach", "latest")]);
    let report = sb.compile(&ok, Mode::UseLock).unwrap();
    assert!(report.ports.contains_key("db") && report.ports.contains_key("api.v2"));
    assert!(report.secondary_ports.contains_key("db.http"));
    assert_ne!(report.ports["api.v2"], report.secondary_ports["db.http"]);
}

#[cfg(unix)]
#[test]
fn links_in_git_and_local_bundles_are_refused_not_left_unhashed() {
    let sb = Sandbox::new();
    let secret = sb.path("outside/secret");
    fs::create_dir_all(secret.parent().unwrap()).unwrap();
    fs::write(&secret, "not covered by any hash\n").unwrap();
    let repo = sb.bundle("linked", "[bundle]\nname = 'linked'\n");
    std::os::unix::fs::symlink(&secret, repo.join("fixtures/secret")).unwrap();
    commit_all(&repo, "link");
    git(&repo, &["tag", "v2"]);

    // Git: the checkout holds the link exactly as committed.
    let root = sb.project(&use_git(&repo, "v2"));
    let err = sb.compile(&root, Mode::UseLock).unwrap_err();
    assert_eq!(err.code, "bundle_invalid", "{}", err.message);
    assert!(err.message.contains("fixtures/secret is a symbolic link"), "{}", err.message);

    // Local: the same directory as a path source.
    fs::write(root.join("stack.toml"), format!("[[use]]\nbundle = \"path:{}\"\n", repo.display())).unwrap();
    let err = sb.compile(&root, Mode::UseLock).unwrap_err();
    assert_eq!(err.code, "bundle_invalid", "{}", err.message);

    // A symlinked bundle.toml is refused too.
    let other = sb.path("bundles/manifest-link");
    fs::create_dir_all(&other).unwrap();
    fs::write(sb.path("outside/bundle.toml"), "[bundle]\nname = 'elsewhere'\n").unwrap();
    std::os::unix::fs::symlink(sb.path("outside/bundle.toml"), other.join("bundle.toml")).unwrap();
    fs::write(root.join("stack.toml"), format!("[[use]]\nbundle = \"path:{}\"\n", other.display())).unwrap();
    assert_eq!(sb.compile(&root, Mode::UseLock).unwrap_err().code, "bundle_invalid");

    // Without the link the same bundle compiles, and both transports agree on its hash.
    fs::remove_file(repo.join("fixtures/secret")).unwrap();
    commit_all(&repo, "unlink");
    git(&repo, &["tag", "v3"]);
    fs::write(root.join("stack.toml"), use_git(&repo, "v3")).unwrap();
    let by_git = sb.compile(&root, Mode::UseLock).unwrap().bundles[0].content_hash.clone();
    fs::write(root.join("stack.toml"), format!("[[use]]\nbundle = \"path:{}\"\n", repo.display())).unwrap();
    assert_eq!(sb.compile(&root, Mode::UseLock).unwrap().bundles[0].content_hash, by_git);
}

#[cfg(unix)]
#[test]
fn paths_bin_must_stay_inside_the_hashed_bundle() {
    let sb = Sandbox::new();
    let outside = sb.path("bundles/tools");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("tool"), "#!/bin/sh\n").unwrap();
    let root = sb.project("");
    // (paths.bin, expected code)
    for (bin, code) in [("../tools", "bundle_invalid"), ("bin/../../tools", "bundle_invalid"), (".git", "bundle_invalid"), ("nope", "missing_path")] {
        let dir = sb.path(&format!("bundles/b-{}", bin.replace(['/', '.'], "_")));
        fs::create_dir_all(dir.join("bin")).unwrap();
        fs::write(dir.join("bundle.toml"), format!("[bundle]\nname = 'b'\n[paths]\nbin = [{bin:?}]\n")).unwrap();
        fs::write(root.join("stack.toml"), format!("[[use]]\nbundle = \"path:{}\"\n", dir.display())).unwrap();
        let err = sb.compile(&root, Mode::UseLock).unwrap_err();
        assert_eq!(err.code, code, "{bin}: {}", err.message);
    }

    // A committed link to a directory outside the checkout: refused by the hash before paths.bin
    // is looked at, so the target never reaches PATH.
    let repo = sb.bundle("escape", "[bundle]\nname = 'escape'\n[paths]\nbin = ['tools']\n");
    std::os::unix::fs::symlink(&outside, repo.join("tools")).unwrap();
    commit_all(&repo, "link");
    git(&repo, &["tag", "v2"]);
    fs::write(root.join("stack.toml"), use_git(&repo, "v2")).unwrap();
    let err = sb.compile(&root, Mode::UseLock).unwrap_err();
    assert_eq!(err.code, "bundle_invalid", "{}", err.message);
    assert!(err.message.contains("symbolic link"), "{}", err.message);
}

#[test]
fn a_second_postgres_or_redis_service_fails_compile_before_anything_starts() {
    let sb = Sandbox::new();
    let base = sb.bundle("pybase", PYBASE);
    let root = sb.project("");
    // (stack.toml, preset, services named, in composed order with their layers)
    for (toml, preset, named) in [
        (
            "[services.db]\npreset = 'postgres'\n[services.analytics]\npreset = 'postgres'\nversion = '16'\n".to_string(),
            "postgres",
            "'db' (project), 'analytics' (project)",
        ),
        (
            "[services.cache]\npreset = 'redis'\n[services.queue]\npreset = 'redis'\n".to_string(),
            "redis",
            "'cache' (project), 'queue' (project)",
        ),
        // Composed: the bundle's postgres beside the project's.
        (
            format!("{}[services.reports]\npreset = 'postgres'\n", use_git(&base, "v1")),
            "postgres",
            "'postgres' (bundle:pybase), 'reports' (project)",
        ),
        // An override can introduce the duplicate, too.
        (
            format!("{}[override.services.cache]\npreset = 'redis'\n", use_git(&base, "v1")),
            "redis",
            "'redis' (bundle:pybase), 'cache' (override)",
        ),
    ] {
        fs::write(root.join("stack.toml"), &toml).unwrap();
        let err = sb.compile(&root, Mode::UseLock).unwrap_err();
        assert_eq!(err.code, "invalid_service", "{toml}: {}", err.message);
        assert!(err.message.contains(&format!("2 services use preset '{preset}': {named}")), "{}", err.message);
        let hint = err.hint.as_deref().unwrap();
        assert!(hint.contains(&format!("keep one {preset} service")) && hint.contains("[override.services."), "{hint}");
        assert_eq!(err.details.len(), 2, "{:?}", err.details);
        assert!(!root.join("stack.lock").exists(), "{toml}: compile wrote a lock");
        assert!(!mise::output_path(&root).exists(), "{toml}: compile wrote provider config");
    }

    // Locked operations (`up`, `exec`, `run`) refuse it too, ahead of any lock check.
    fs::write(root.join("stack.toml"), use_git(&base, "v1")).unwrap();
    sb.pin_pybase(&root);
    sb.compile(&root, Mode::UseLock).unwrap();
    let lock = fs::read_to_string(root.join("stack.lock")).unwrap();
    fs::write(root.join("stack.toml"), format!("{}[services.reports]\npreset = 'postgres'\n", use_git(&base, "v1"))).unwrap();
    let err = sb.compile(&root, Mode::Frozen).unwrap_err();
    assert_eq!(err.code, "invalid_service", "{}", err.message);
    assert_eq!(fs::read_to_string(root.join("stack.lock")).unwrap(), lock);
}

#[test]
fn distinct_or_agreeing_postgres_and_redis_services_still_compile() {
    let sb = Sandbox::new();
    let base = sb.bundle("pybase", PYBASE);
    let root = sb.project(&use_git(&base, "v1"));
    sb.pin_pybase(&root);
    // The bundle's one postgres and one redis.
    assert_eq!(sb.compile(&root, Mode::UseLock).unwrap().stack.services.len(), 2);
    // The project repeating the bundle's definition is one service, not two.
    fs::write(
        root.join("stack.toml"),
        format!("{}[services.postgres]\npreset = 'postgres'\nversion = '17'\n", use_git(&base, "v1")),
    )
    .unwrap();
    assert_eq!(sb.compile(&root, Mode::UseLock).unwrap().stack.services.len(), 2);
    // A second database as a service of the project's own, as the hint suggests.
    fs::write(
        root.join("stack.toml"),
        format!("{}[services.reports]\nrun = 'exec ./reports-db'\n", use_git(&base, "v1")),
    )
    .unwrap();
    let report = sb.compile(&root, Mode::UseLock).unwrap();
    assert_eq!(report.stack.services.len(), 3);
    // And an override replacing a preset service resolves a duplicate.
    fs::write(
        root.join("stack.toml"),
        format!("{}[services.reports]\npreset = 'postgres'\n[override.services.postgres]\nrun = 'exec ./legacy-db'\n", use_git(&base, "v1")),
    )
    .unwrap();
    sb.pin(&root, &[service("reports", "postgres", "latest")]);
    let report = sb.compile(&root, Mode::UseLock).unwrap();
    assert_eq!(report.stack.services["reports"].value.preset.as_deref(), Some("postgres"));
    assert_eq!(report.stack.services["postgres"].value.preset, None);
}

/// The bytes `stack compile` writes for stack.lock and the generated mise configuration are
/// pinned: older Stack releases and mise read them, so a change of TOML library that changes
/// them must be deliberate.
#[test]
fn compiled_files_keep_their_bytes() {
    if skip_native(NotNative::ExternalTool) {
        return;
    }
    let sb = Sandbox::new();
    let uses = sb.path_bundle("rust-mbx", RUST_MBX);
    let project = format!(
        "{uses}[tools]\npython = \"3.13\"\njq = {{ version = \"1.7\" }}\n\n[env]\nPLAIN = \"x\"\nESC = \"\\u001b[0m\"\n\"a.b\" = \"dotted\"\nMULTI = \"\"\"\none\ntwo\n\"\"\"\nQUOTE = 'say \"hi\" \\ there'\n\n[services.db]\npreset = \"postgres\"\nversion = \"17\"\nport = 25432\n\n[services.api]\nrun = \"exec serve --port $PORT\"\nport = 8123\n\n[tasks.check]\nrun = \"pytest -q\"\ndescription = \"Run the \\\"tests\\\"\"\n"
    );
    let root = sb.project(&project);
    sb.compile(&root, Mode::UseLock).unwrap();
    let tmp = sb.tmp.path().display().to_string();
    let host = format!("resolved_on = \"{}\"", stack::artifacts::Host::current().base());
    let shown = |text: String| text.replace(&tmp, "<tmp>").replace(env!("CARGO_PKG_VERSION"), "<version>").replace(&host, "resolved_on = \"<host>\"");
    let lock = shown(lock_text(&root));
    assert_eq!(lock, COMPILED_LOCK, "\n{lock}");
    let config = shown(fs::read_to_string(mise::output_path(&root)).unwrap());
    assert_eq!(config, COMPILED_CONFIG, "\n{config}");
}

const COMPILED_LOCK: &str = concat!(
    "# Generated by `stack compile`. Commit this file.\n",
    "version = 3\n",
    "written_by = \"stack <version>\"\n",
    "\n",
    "[[bundle]]\n",
    "source = \"path:<tmp>/local/rust-mbx\"\n",
    "name = \"rust-mbx\"\n",
    "content_hash = \"sha256:851993dc8a015a4c91534feb91b0ebc0c42b8560a87ff28216c984dca4982178\"\n",
    "\n",
    "[[tool]]\n",
    "name = \"rust\"\n",
    "requested = \"1.93\"\n",
    "resolved = \"1.93.1\"\n",
    "resolved_on = \"<host>\"\n",
    "\n",
    "[tool.options]\n",
    "mr_boxington = true\n",
    "\n",
    "[[tool]]\n",
    "name = \"mbx\"\n",
    "requested = \"1.22.0\"\n",
    "resolved = \"1.22.0\"\n",
    "resolved_on = \"<host>\"\n",
    "\n",
    "[[tool]]\n",
    "name = \"python\"\n",
    "requested = \"3.13\"\n",
    "resolved = \"3.13.2\"\n",
    "resolved_on = \"<host>\"\n",
    "\n",
    "[[tool]]\n",
    "name = \"jq\"\n",
    "requested = \"1.7\"\n",
    "resolved = \"1.7.1\"\n",
    "resolved_on = \"<host>\"\n",
    "\n",
    "[[service]]\n",
    "name = \"db\"\n",
    "tool = \"postgres\"\n",
    "requested = \"17\"\n",
    "resolved = \"17.2\"\n",
    "resolved_on = \"<host>\"\n",
);

const COMPILED_CONFIG: &str = concat!(
    "# Generated by `stack compile` from stack.toml + stack.lock. Do not edit.\n",
    "[tools]\n",
    "mbx = \"1.22.0\"\n",
    "python = \"3.13.2\"\n",
    "jq = \"1.7.1\"\n",
    "postgres = \"17.2\"\n",
    "\n",
    "[tools.rust]\n",
    "version = \"1.93.1\"\n",
    "mr_boxington = true\n",
    "\n",
    "[env]\n",
    "PLAIN = \"x\"\n",
    "ESC = \"\\u001B[0m\"\n",
    "\"a.b\" = \"dotted\"\n",
    "MULTI = \"\"\"\n",
    "one\n",
    "two\n",
    "\"\"\"\n",
    "QUOTE = 'say \"hi\" \\ there'\n",
    "UV_PYTHON_PREFERENCE = \"only-system\"\n",
    "UV_PYTHON = \"3.13.2\"\n",
    "DATABASE_URL = \"postgresql://postgres@127.0.0.1:25432/postgres\"\n",
    "PGDATABASE = \"postgres\"\n",
    "PGHOST = \"127.0.0.1\"\n",
    "PGPORT = \"25432\"\n",
    "PGUSER = \"postgres\"\n",
    "API_URL = \"http://127.0.0.1:8123\"\n",
    "API_PORT = \"8123\"\n",
);
