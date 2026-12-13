//! End-to-end `stack compile` tests against real git repositories in temp dirs.
//!
//! Every tool and preset service a compile needs is pinned in a version 4 `stack.lock` first
//! ([`Sandbox::pin`]): resolution reaches the network, and no test may. (Run with `HTTPS_PROXY`
//! at a closed port to check: a request then fails `resolve_failed`.)

use stack::error::StackError;
use stack::project::{Options, Report};
use stack::source::Mode;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

use crate::native;

/// The releases each tool has published, as [`release`] picks from them.
const RELEASES: &[(&str, &[&str])] = &[
    ("python", &["3.12.9", "3.13.1", "3.13.2"]),
    ("uv", &["0.11.0", "0.12.1"]),
    ("jq", &["1.7.1", "1.8.0"]),
    ("postgres", &["16.4", "17.1", "17.2"]),
    ("cockroach", &["25.2.0"]),
    ("nats-server", &["2.11.0"]),
    ("spicedb", &["1.45.0"]),
    ("fnox", &["1.39.0"]),
    ("rust", &["1.92.0", "1.93.0", "1.93.1"]),
];

fn numeric(v: &str) -> Vec<u64> {
    v.split('.').map(|p| p.parse().unwrap_or(0)).collect()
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
/// which resolve every request afresh over the network.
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
}

impl Sandbox {
    fn new() -> Self {
        Self { tmp: TempDir::new().unwrap() }
    }

    /// `stack compile` (or, with `opts.write` false, `stack inspect`).
    fn run(&self, opts: &Options) -> Result<Report, StackError> {
        stack::project::compile_in(opts, &self.path("data"))
    }

    /// Pins `tools` in `root`'s version 4 stack.lock, beside what it pins already (a row of the
    /// same name is replaced), as [`release`] resolves them; the next ordinary compile keeps them
    /// and reaches no network.
    fn pin(&self, root: &Path, tools: &[native::Tool]) {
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

    fn project(&self, text: &str) -> PathBuf {
        let root = self.path("app");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("stack.toml"), stack_toml(text)).unwrap();
        root
    }

    fn compile(&self, root: &Path, mode: Mode) -> Result<Report, StackError> {
        self.run(&self.options(root, mode, true))
    }
}

/// `text` as a project's stack.toml: with `[lock] platforms` naming this machine when the default
/// platforms do not (see `native::lock_table`), unless it sets `[lock]` itself.
fn stack_toml(text: impl AsRef<str>) -> String {
    let text = text.as_ref();
    if text.contains("[lock]") {
        return text.to_string();
    }
    format!("{text}\n{}", native::lock_table())
}

/// The python-build-standalone build a native python pin names.
const PYTHON_BUILD: &str = "20250317";

/// The release `tool` has for `request`: the highest of [`RELEASES`] matching it, but for Valkey,
/// the `redis` preset's tool, whose only line Stack builds is 8.1.
fn release(tool: &str, request: &str) -> String {
    if tool == "valkey" {
        return "8.1.12".into();
    }
    let all = RELEASES.iter().find(|(t, _)| *t == tool).unwrap_or_else(|| panic!("{tool} has no releases")).1;
    all.iter()
        .filter(|v| request == "latest" || **v == request || v.starts_with(&format!("{request}.")))
        .max_by_key(|v| numeric(v))
        .unwrap_or_else(|| panic!("no release of {tool} matches {request}"))
        .to_string()
}

/// Nothing of the configuration Stack 0.1 generated for its provider.
fn no_old_config(root: &Path) -> bool {
    !root.join(native::retired::CONFIG_DIR).exists()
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

/// stack.lock at `root`, as TOML.
fn lock_toml(root: &Path) -> toml::Table {
    fs::read_to_string(root.join("stack.lock")).unwrap().parse().unwrap()
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = stack::git::command()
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
fn updating_a_bundle_from_a_hook_cannot_fetch_into_the_callers_repository() {
    let sb = Sandbox::new();
    let repo = sb.bundle("upstream", BARE);
    let root = sb.project(&use_git(&repo, "main"));
    git(&root, &["init", "-q"]);
    sb.compile(&root, Mode::UseLock).unwrap();
    fs::write(repo.join("fixtures/seed.sql"), "select 2;\n").unwrap();
    let head = commit_all(&repo, "v2");

    // A hook in a different repository invokes Stack with -C. Its refs must remain private.
    let caller = sb.bundle("caller", BARE);
    git(&caller, &["tag", "caller-only"]);
    let before = git(&caller, &["show-ref"]);
    let out = Command::new(env!("CARGO_BIN_EXE_stack"))
        .current_dir(&caller)
        .arg("-C").arg(&root).args(["compile", "--update"])
        .env("GIT_DIR", caller.join(".git"))
        .env("GIT_WORK_TREE", &caller)
        .env("GIT_COMMON_DIR", caller.join(".git"))
        .env("GIT_INDEX_FILE", caller.join(".git/index"))
        .env("STACK_CACHE_DIR", sb.path("cache"))
        .env("STACK_STATE_DIR", sb.path("state"))
        .env("STACK_DATA_DIR", sb.path("data"))
        .output().unwrap();
    assert_eq!(git(&caller, &["show-ref"]), before);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(lock_toml(&root)["bundle"][0]["commit"].as_str(), Some(head.as_str()));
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
    // for template syntax.
    let task = &report.stack.tasks["seed"].value.run;
    assert_eq!(task, &format!("psql \"$DATABASE_URL\" -f {}/fixtures/seed.sql", bundle_dir.display()));

    // Each service's connection variables name its assigned loopback port.
    for (service, port) in &report.ports {
        assert!((20000..=29999).contains(port), "{service} got {port}");
    }
    assert_eq!(report.ports.len(), 2);
    // Nothing of the provider's: the environment is composed when a command runs.
    assert!(no_old_config(&root));
}

#[test]
fn bundle_names_keep_spaces_punctuation_and_unicode_through_a_locked_compile() {
    let sb = Sandbox::new();
    let repo = sb.bundle("labels", r#"
[bundle]
name = "Équipe A / 工具"
[tools]
"Compiler ++" = "system"
[env]
WELCOME = "hello\nworld"
[services."Base de données"]
run = "true"
init = ["seed:テスト"]
[services."api.v2"]
run = "true"
depends_on = ["Base de données"]
[tasks."seed:テスト"]
run = "true"
services = ["Base de données"]
"#);
    let root = sb.project(&use_git(&repo, "v1"));
    for mode in [Mode::UseLock, Mode::Frozen] {
        let report = sb.compile(&root, mode).unwrap();
        assert_eq!(report.bundles[0].name, "Équipe A / 工具");
        assert_eq!(report.stack.tools["Compiler ++"].origin, "bundle:Équipe A / 工具");
        assert_eq!(report.stack.env["WELCOME"].value, "hello\nworld");
        assert_eq!(report.stack.services["api.v2"].value.depends_on, ["Base de données"]);
        assert_eq!(report.init["Base de données"].value, ["seed:テスト"]);
        assert_eq!(report.stack.tasks["seed:テスト"].value.services.as_ref().unwrap(), &["Base de données"]);
    }
}

#[test]
fn the_lock_names_the_stack_that_wrote_it_without_ever_going_stale_for_it() {
    let sb = Sandbox::new();
    let root = sb.project("");
    // A lock written by the test names no writer: Stack writes this one before jq is pinned into
    // it.
    sb.compile(&root, Mode::UseLock).unwrap();
    fs::write(root.join("stack.toml"), stack_toml("[tools]\njq = \"1.7\"\n")).unwrap();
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
fn independent_checkouts_get_distinct_stable_ports() {
    let sb = Sandbox::new();
    let repo = sb.bundle("pybase", PYBASE);
    let a = sb.path("a");
    let b = sb.path("b");
    for dir in [&a, &b] {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("stack.toml"), stack_toml(use_git(&repo, "v1"))).unwrap();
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
        fs::write(dir.join("stack.toml"), stack_toml(format!("{}{pin}", use_git(&repo, "v1")))).unwrap();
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
        fs::write(dir.join("stack.toml"), stack_toml(use_git(&repo, "v1"))).unwrap();
        sb.pin_pybase(&dir);
        let port = sb.compile(&dir, Mode::UseLock).unwrap().ports[other];
        let pin = format!("[override.services.{pinned}]\npreset = \"{pinned}\"\nversion = \"{version}\"\nport = {port}\n");
        fs::write(dir.join("stack.toml"), stack_toml(format!("{}{pin}", use_git(&repo, "v1")))).unwrap();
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
    fs::write(a.join("stack.toml"), stack_toml(use_git(&repo, "v1"))).unwrap();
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
    let repo = sb.bundle("pybase", BARE);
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
        stack_toml(format!("{}{}[override.env]\nLOG_LEVEL = \"warn\"\n", use_git(&base, "v1"), use_git(&obs, "v1"))),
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
    assert!(no_old_config(&root), "nothing written on conflict");

    fs::write(root.join("stack.toml"), stack_toml(format!("{uses}[override.env]\nLOG_LEVEL = \"warn\"\n"))).unwrap();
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
    fs::write(root.join("stack.toml"), stack_toml("[tasks.t]\nrun = 'x'\nservices = ['nope']\n")).unwrap();
    let e = sb.compile(&root, Mode::UseLock).unwrap_err();
    assert_eq!(e.code, "unknown_service", "{e:?}");
    assert!(e.hint.unwrap().contains("services = []"));
    // A name listed twice is the same requirement.
    fs::write(root.join("stack.toml"), stack_toml("[services.api]\nrun = 'x'\n[tasks.t]\nrun = 'x'\nservices = ['api', 'api']\n")).unwrap();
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
    fs::write(root.join("stack.toml"), stack_toml(format!("{uses}[tasks.t]\nrun = \"true\"\nservices = []\n"))).unwrap();
    let e = sb.compile(&root, Mode::UseLock).unwrap_err();
    assert_eq!(e.code, "conflict", "{e:?}");
    assert_eq!(e.details[0]["key"], "t");
    fs::write(root.join("stack.toml"), stack_toml(format!("{uses}[override.tasks.t]\nrun = \"true\"\nservices = []\n"))).unwrap();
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
    let lock = lock_text(&root);

    let report = sb.run(&sb.options(&root, Mode::Frozen, false)).unwrap();
    assert_eq!(report.stack.services.len(), 2);
    assert!(no_old_config(&root));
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
    fs::write(path_root.join("stack.toml"), stack_toml(format!("[[use]]\nbundle = \"path:{}\"\n", repo.join("bundles/obs").display()))).unwrap();
    sb.pin(&path_root, &obs);
    assert_eq!(sb.compile(&path_root, Mode::UseLock).unwrap().bundles[0].content_hash, report.bundles[0].content_hash);

    fs::write(root.join("stack.toml"), stack_toml(format!("[[use]]\nbundle = \"{spec}x\"\n"))).unwrap();
    assert_eq!(sb.compile(&root, Mode::UseLock).unwrap_err().code, "bundle_not_found");

    // A symlinked directory cannot point the bundle outside the checkout.
    let outside = sb.path("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("bundle.toml"), OBS).unwrap();
    std::os::unix::fs::symlink(&outside, repo.join("escape")).unwrap();
    commit_all(&repo, "symlink");
    let escape = format!("git+file://{}?ref=main&dir=escape", repo.display());
    fs::write(root.join("stack.toml"), stack_toml(format!("[[use]]\nbundle = \"{escape}\"\n"))).unwrap();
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
    // An unknown preset has no tool at all, so the one warning says it.
    assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
    assert!(report.warnings[0].contains("which Stack does not know"), "{:?}", report.warnings);
    assert!(report.versions.iter().all(|v| v.name != "db"), "{:?}", report.versions);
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
    // The first writing compile also says, once, that the redis preset runs Valkey.
    assert_eq!(report.warnings.len(), 1, "`latest` is pinned by the lock now: {:?}", report.warnings);
    assert!(report.warnings[0].starts_with("services.redis: the redis preset runs Valkey"), "{:?}", report.warnings);
    fs::write(root.join("stack.toml"), stack_toml("[tools]\nnode = \"system\"\n[services.db]\npreset = \"postgres\"\n")).unwrap();
    sb.pin(&root, &[service("db", "postgres", "latest")]);
    let report = sb.compile(&root, Mode::UseLock).unwrap();
    // The version 4 lock pins a `system` tool as such, so there is nothing to warn about.
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    assert_eq!(resolved(&report, "node"), "system");
    assert_eq!(resolved(&report, "db"), "17.2");
}

#[test]
fn inspect_previews_a_project_before_its_first_compile() {
    let sb = Sandbox::new();
    let base = sb.bundle("pybase", PYBASE);
    let root = sb.project(&use_git(&base, "v1"));
    let report = sb.run(&sb.options(&root, stack::project::inspect_mode(&root), false)).unwrap();
    assert!(report.versions.iter().all(|v| v.resolved.is_none()), "{:?}", report.versions);
    assert!(report.lock_changed);
    assert_eq!(report.stack.services.len(), 2);
    assert!(!root.join("stack.lock").exists());
    assert!(no_old_config(&root));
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
    // The redis preset runs Valkey, of which Stack builds the 8.1 line only.
    for (name, version) in [("python", "3.13.2"), ("uv", "0.12.1"), ("postgres", "17.2"), ("redis", "8.1.12")] {
        assert_eq!(resolved(&first, name), version, "{name}");
    }
    let locked = lock_toml(&root);
    assert_eq!(locked["version"].as_integer(), Some(4));
    let pg = locked["service"].as_array().unwrap().iter().find(|s| s["name"].as_str() == Some("postgres")).unwrap();
    assert_eq!((pg["tool"].as_str(), pg["requested"].as_str(), pg["resolved"].as_str()), (Some("postgres"), Some("17"), Some("17.2")));
    let pinned = lock_text(&root);
    assert!(!native::retired::PROGRAMS.iter().any(|p| pinned.contains(p)), "Stack adds no provider tool");

    // A fresh machine: empty bundle cache. Unchanged requests are never resolved again (a request
    // would reach the network and fail).
    fs::remove_dir_all(sb.path("cache")).unwrap();
    for mode in [Mode::UseLock, Mode::Frozen] {
        let again = sb.compile(&root, mode).unwrap();
        assert!(!again.lock_changed, "{mode:?}");
        assert_eq!(resolved(&again, "python"), "3.13.2");
    }
    assert_eq!(lock_text(&root), pinned);
    // An update resolves every request over the network; what it moves is covered by
    // runtime::resolve::tests::updating_everything_resolves_every_row_again.
}

#[test]
fn changed_requests_resolve_on_compile_and_are_stale_in_locked_mode() {
    let sb = Sandbox::new();
    let root = sb.project("[tools]\npython = \"3.13\"\njq = \"1.7\"\n");
    sb.pin(&root, &[tool("python", "3.13"), tool("jq", "1.7")]);
    sb.compile(&root, Mode::UseLock).unwrap();
    fs::write(root.join("stack.toml"), stack_toml("[tools]\npython = \"3.12\"\njq = \"1.7\"\n")).unwrap();
    let pinned = lock_text(&root);

    let err = sb.compile(&root, Mode::Frozen).unwrap_err();
    assert_eq!(err.code, "lock_outdated");
    assert_eq!(err.details[0]["name"], "python");
    assert_eq!(err.details[0]["locked"], "3.13");
    assert_eq!(lock_text(&root), pinned, "locked mode never writes");

    // The changed request resolves over the network (covered by
    // runtime::resolve::tests::a_changed_request_is_resolved_again): pinned here instead.
    sb.pin(&root, &[tool("python", "3.12")]);
    let report = sb.compile(&root, Mode::UseLock).unwrap();
    assert_eq!(resolved(&report, "python"), "3.12.9");
    assert_eq!(resolved(&report, "jq"), "1.7.1", "unchanged pin kept");

    // A removed tool is a stale pin in locked mode.
    sb.compile(&root, Mode::UseLock).unwrap();
    let with_jq = lock_text(&root);
    fs::write(root.join("stack.toml"), stack_toml("[tools]\npython = \"3.12\"\n")).unwrap();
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
    fs::write(root.join("stack.toml"), stack_toml("[tools]\npython = \"3.99\"\nnosuchtool = \"1\"\njq = \"ref:main\"\n")).unwrap();
    let err = sb.compile(&root, Mode::UseLock).unwrap_err();
    // Local errors come first. No release lookup for python until both are fixed.
    assert_eq!(err.code, "tool_unsupported", "{err:?}");
    assert_eq!(err.details.len(), 2);
    assert_eq!(err.details[0]["tool"], "nosuchtool");
    assert_eq!(err.details[1]["tool"], "jq");
    assert!(err.message.contains("tools.nosuchtool") && err.message.contains("tools.jq"), "{err:?}");
    assert_eq!(lock_text(&root), pinned);
}

#[test]
fn legacy_locks_keep_bundle_pins_and_migrate_only_through_compile() {
    let sb = Sandbox::new();
    let repo = sb.bundle("pybase", BARE);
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
    assert_eq!(lock["version"].as_integer(), Some(4));
    assert_eq!(lock["bundle"][0]["commit"].as_str(), Some(v1.as_str()), "bundle pin kept");
    assert_eq!(lock["bundle"][0]["content_hash"].as_str(), Some(hash.as_str()));
    sb.compile(&root, Mode::Frozen).unwrap();
}

#[test]
fn unsupported_or_inconsistent_lock_versions_are_rejected() {
    let sb = Sandbox::new();
    let root = sb.project("[tools]\njq = \"1.7\"\n");
    // Version 4 is the current one: the first Stack does not support is 5.
    fs::write(root.join("stack.lock"), "version = 5\n").unwrap();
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
        fs::write(root.join("stack.toml"), stack_toml(toml)).unwrap();
        assert_eq!(sb.compile(&root, Mode::UseLock).unwrap_err().code, code, "{toml}");
    }
    fs::write(root.join("stack.toml"), stack_toml("[services.w]\nrun='x'\n[services.w.identity]\ncommand='p'\ntimeout='30s'\n")).unwrap();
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
        fs::write(root.join("stack.toml"), stack_toml(toml)).unwrap();
        for (mode, write) in modes {
            let err = sb.run(&sb.options(root, *mode, *write)).unwrap_err();
            assert_eq!(err.code, "invalid_env", "{toml}");
            assert!(err.message.contains("env.STACK_SESSION") && err.message.contains(origin), "{origin}: {}", err.message);
            assert!(err.hint.as_deref().unwrap_or("").contains("remove STACK_SESSION"), "{err:?}");
        }
    };

    // A fresh project: no lock, generated configuration or resolution.
    let root = sb.project("");
    for (toml, origin) in &declared {
        refused(&root, toml, origin, &[(Mode::UseLock, true), (Mode::Update, true), (Mode::UseLock, false)]);
        assert!(!root.join("stack.lock").exists(), "{toml}");
        assert!(no_old_config(&root), "{toml}");
    }

    // A compiled project: locked operations (exec, run, up) and inspect refuse a declaration
    // added to its layers, and nothing already generated changes. (A bundle new to stack.lock
    // is refused as `lock_outdated` before composition.)
    fs::write(root.join("stack.toml"), stack_toml(format!("{clean}[tasks.t]\nrun = \"printf ok\"\n"))).unwrap();
    sb.compile(&root, Mode::UseLock).unwrap();
    let lock_before = lock_text(&root);
    for (toml, origin) in [
        (format!("{clean}[env]\nSTACK_SESSION = \"fixture\"\n[tasks.t]\nrun = \"printf ok\"\n"), "project"),
        (format!("{clean}[override.env]\nSTACK_SESSION = \"mine\"\n[tasks.t]\nrun = \"printf ok\"\n"), "override"),
    ] {
        refused(&root, &toml, origin, &[(Mode::Frozen, true), (Mode::UseLock, true), (stack::project::inspect_mode(&root), false)]);
        assert_eq!(lock_text(&root), lock_before, "{toml}");
        assert!(no_old_config(&root), "{toml}");
    }

    // Only the exact name is reserved; the session itself is still handed to tasks at run time.
    fs::write(root.join("stack.toml"), stack_toml("[env]\nSTACK_SESSION_LABEL = \"x\"\nSTACK_SESSIONS = \"y\"\n[tasks.t]\nrun = \"printf ok\"\n")).unwrap();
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
    for bad in ["latest", "3.13", "system", "path:/tmp/foreign", "", "lts", "prefix:3", "sub-1:latest"] {
        let damaged = original.replace("resolved = \"3.13.2\"", &format!("resolved = {bad:?}"));
        fs::write(root.join("stack.lock"), &damaged).unwrap();
        for mode in [Mode::Frozen, Mode::UseLock] {
            assert_eq!(sb.compile(&root, mode).unwrap_err().code, "lock_invalid", "{bad}");
        }
        assert_eq!(fs::read_to_string(root.join("stack.lock")).unwrap(), damaged);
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
    // The redis preset runs Valkey, of which Stack builds the 8.1 line only.
    for (name, version) in [("pg", "17.2"), ("redis", "8.1.12"), ("cr", "25.2.0"), ("nats", "2.11.0"), ("spice", "1.45.0")] {
        assert_eq!(resolved(&first, name), version);
    }
    let frozen = sb.compile(&root, Mode::Frozen).unwrap();
    for name in ["pg", "redis", "cr", "nats", "spice"] { assert_eq!(resolved(&frozen, name), resolved(&first, name)); }
    // An update resolves over the network: covered by
    // runtime::resolve::tests::updating_everything_resolves_every_row_again.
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
    fs::write(root.join("stack.toml"), stack_toml(use_git(&repo, "v1"))).unwrap();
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
    assert!(!table_lock.contains("options"), "{table_lock}");
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["stack"]["tools"]["jq"]["value"], "1.7", "optionless requests read as strings");
    assert!(json["versions"][0].get("options").is_none(), "{json}");

    fs::write(root.join("stack.toml"), stack_toml(format!("{uses}[tools]\njq = \"1.7\"\n"))).unwrap();
    sb.compile(&root, Mode::Frozen).unwrap();
    assert_eq!(lock_text(&root), table_lock);
}

#[test]
fn rust_mbx_bundle_locks_renders_and_reports_its_options() {
    let sb = Sandbox::new();
    let root = sb.project(&sb.path_bundle("rust-mbx", RUST_MBX));
    // Stack takes no tool options: the request is refused before anything resolves or is
    // written, naming the option and the layer.
    let e = sb.compile(&root, Mode::UseLock).unwrap_err();
    assert_eq!(e.code, "invalid_tool", "{e:?}");
    assert!(e.message.contains("tools.rust (bundle:rust-mbx) sets option `mr_boxington`"), "{e:?}");
    assert!(!root.join("stack.lock").exists());
}

#[test]
fn layers_that_disagree_on_an_option_conflict_until_overridden() {
    let sb = Sandbox::new();
    // RUST_MBX without mbx, which Stack's catalog does not have.
    let uses = sb.path_bundle("rust-mbx", "[bundle]\nname = \"rust-mbx\"\n[tools]\nrust = { version = \"1.93\", mr_boxington = true }\n");
    let root = sb.project(&format!("{uses}[tools]\nrust = \"1.93\"\n"));
    let e = sb.compile(&root, Mode::UseLock).unwrap_err();
    assert_eq!(e.code, "conflict", "{e:?}");
    assert_eq!(e.details[0]["key"], "rust");
    assert_eq!(e.details[0]["defined_by"], serde_json::json!(["bundle:rust-mbx", "project"]));
    assert!(!root.join("stack.lock").exists());

    // The override replaces the whole value, the bundle's option with it, and records both
    // layers it replaced. (An override that sets an option is refused, as
    // rust_mbx_bundle_locks_renders_and_reports_its_options asserts of a bundle's.)
    fs::write(root.join("stack.toml"), stack_toml(format!("{uses}[tools]\nrust = \"1.93\"\n[override.tools]\nrust = \"1.92\"\n"))).unwrap();
    sb.pin(&root, &[tool("rust", "1.92")]);
    let report = sb.compile(&root, Mode::UseLock).unwrap();
    let rust = &report.stack.tools["rust"];
    assert_eq!((rust.origin.as_str(), rust.value.version.as_str()), ("override", "1.92"));
    assert!(!rust.value.wraps_cargo());
    let record = report.stack.overrides.iter().find(|o| o.key == "rust").unwrap();
    assert_eq!(record.replaced, ["bundle:rust-mbx", "project"]);
    assert_eq!(resolved(&report, "rust"), "1.92.0");
}

#[test]
fn options_outside_the_allowlist_are_invalid_tool_naming_the_layer() {
    let sb = Sandbox::new();
    let key = "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";
    // (tools, origin, why): the manifest's own checks, and an option Stack does not take at all.
    for (tools, origin, why) in [
        ("rust = { version = \"1.93\", pin = \"x\" }\nmbx = \"1.22.0\"", "project", "`pin` is not supported"),
        ("rust = { version = \"1.93\", mr_boxington = 1 }\nmbx = \"1.22.0\"", "project", "must be a boolean"),
        ("rust = { mr_boxington = true }\nmbx = \"1.22.0\"", "project", "must set `version`"),
        ("jq = { version = \"1.7\", nested = { a = 1 } }", "project", "`nested` is not supported"),
        ("\"packslip:example.com/acme/tool\" = { version = \"2\", pubkey = \"keys/tool.pub\" }", "project", "literal minisign"),
        ("\"github:jdx/fnox\" = { version = \"1\", identity = \"x\" }", "project", "packslip backend"),
        ("jq = { version = \"1.7\", identity = \"x\" }", "project", "sets option `identity`"),
        ("unlisted = { version = \"1\", issuer = \"x\" }", "project", "sets option `issuer`"),
        ("rust = { version = \"1.93\", mr_boxington = true }", "project", "no layer adds Mr Boxington"),
    ] {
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

    // A tool named with the signer backend's prefix is refused whatever its options: Stack installs no `<backend>:` tool.
    let root = sb.project(&format!(
        "[tools]\n\"packslip:example.com/acme/tool\" = {{ version = \"2\", pubkey = \"{key}\", identity = \"https://ci.example.com/acme\", issuer = \"https://token.example.com\" }}\n"
    ));
    let e = sb.compile(&root, Mode::UseLock).unwrap_err();
    assert_eq!(e.code, "tool_unsupported", "{e:?}");
    assert!(e.message.contains("names the `packslip:` backend"), "{e:?}");
    assert!(!root.join("stack.lock").exists());
}

#[test]
fn service_names_colliding_with_preset_secondary_ports_are_rejected() {
    let sb = Sandbox::new();
    for (preset, role) in [
        ("cockroachdb", "http"), ("mailpit", "http"), ("nats", "monitor"), ("qdrant", "grpc"),
        ("spicedb", "http"), ("spicedb", "metrics"), ("temporal", "http"), ("temporal", "ui"), ("temporal", "metrics"),
    ] {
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
    fs::write(root.join("stack.toml"), stack_toml(format!("[[use]]\nbundle = \"path:{}\"\n", repo.display()))).unwrap();
    let err = sb.compile(&root, Mode::UseLock).unwrap_err();
    assert_eq!(err.code, "bundle_invalid", "{}", err.message);

    // A symlinked bundle.toml is refused too.
    let other = sb.path("bundles/manifest-link");
    fs::create_dir_all(&other).unwrap();
    fs::write(sb.path("outside/bundle.toml"), "[bundle]\nname = 'elsewhere'\n").unwrap();
    std::os::unix::fs::symlink(sb.path("outside/bundle.toml"), other.join("bundle.toml")).unwrap();
    fs::write(root.join("stack.toml"), stack_toml(format!("[[use]]\nbundle = \"path:{}\"\n", other.display()))).unwrap();
    assert_eq!(sb.compile(&root, Mode::UseLock).unwrap_err().code, "bundle_invalid");

    // Without the link the same bundle compiles, and both transports agree on its hash.
    fs::remove_file(repo.join("fixtures/secret")).unwrap();
    commit_all(&repo, "unlink");
    git(&repo, &["tag", "v3"]);
    fs::write(root.join("stack.toml"), stack_toml(use_git(&repo, "v3"))).unwrap();
    let by_git = sb.compile(&root, Mode::UseLock).unwrap().bundles[0].content_hash.clone();
    fs::write(root.join("stack.toml"), stack_toml(format!("[[use]]\nbundle = \"path:{}\"\n", repo.display()))).unwrap();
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
        fs::write(root.join("stack.toml"), stack_toml(format!("[[use]]\nbundle = \"path:{}\"\n", dir.display()))).unwrap();
        let err = sb.compile(&root, Mode::UseLock).unwrap_err();
        assert_eq!(err.code, code, "{bin}: {}", err.message);
    }

    // A committed link to a directory outside the checkout: refused by the hash before paths.bin
    // is looked at, so the target never reaches PATH.
    let repo = sb.bundle("escape", "[bundle]\nname = 'escape'\n[paths]\nbin = ['tools']\n");
    std::os::unix::fs::symlink(&outside, repo.join("tools")).unwrap();
    commit_all(&repo, "link");
    git(&repo, &["tag", "v2"]);
    fs::write(root.join("stack.toml"), stack_toml(use_git(&repo, "v2"))).unwrap();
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
        fs::write(root.join("stack.toml"), stack_toml(&toml)).unwrap();
        let err = sb.compile(&root, Mode::UseLock).unwrap_err();
        assert_eq!(err.code, "invalid_service", "{toml}: {}", err.message);
        assert!(err.message.contains(&format!("2 services use preset '{preset}': {named}")), "{}", err.message);
        let hint = err.hint.as_deref().unwrap();
        assert!(hint.contains(&format!("keep one {preset} service")) && hint.contains("[override.services."), "{hint}");
        assert_eq!(err.details.len(), 2, "{:?}", err.details);
        assert!(!root.join("stack.lock").exists(), "{toml}: compile wrote a lock");
        assert!(no_old_config(&root), "{toml}: compile wrote provider config");
    }

    // Locked operations (`up`, `exec`, `run`) refuse it too, ahead of any lock check.
    fs::write(root.join("stack.toml"), stack_toml(use_git(&base, "v1"))).unwrap();
    sb.pin_pybase(&root);
    sb.compile(&root, Mode::UseLock).unwrap();
    let lock = fs::read_to_string(root.join("stack.lock")).unwrap();
    fs::write(root.join("stack.toml"), stack_toml(format!("{}[services.reports]\npreset = 'postgres'\n", use_git(&base, "v1")))).unwrap();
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
        stack_toml(format!("{}[services.postgres]\npreset = 'postgres'\nversion = '17'\n", use_git(&base, "v1"))),
    )
    .unwrap();
    assert_eq!(sb.compile(&root, Mode::UseLock).unwrap().stack.services.len(), 2);
    // A second database as a service of the project's own, as the hint suggests.
    fs::write(
        root.join("stack.toml"),
        stack_toml(format!("{}[services.reports]\nrun = 'exec ./reports-db'\n", use_git(&base, "v1"))),
    )
    .unwrap();
    let report = sb.compile(&root, Mode::UseLock).unwrap();
    assert_eq!(report.stack.services.len(), 3);
    // And an override replacing a preset service resolves a duplicate.
    fs::write(
        root.join("stack.toml"),
        stack_toml(format!("{}[services.reports]\npreset = 'postgres'\n[override.services.postgres]\nrun = 'exec ./legacy-db'\n", use_git(&base, "v1"))),
    )
    .unwrap();
    sb.pin(&root, &[service("reports", "postgres", "latest")]);
    let report = sb.compile(&root, Mode::UseLock).unwrap();
    assert_eq!(report.stack.services["reports"].value.preset.as_deref(), Some("postgres"));
    assert_eq!(report.stack.services["postgres"].value.preset, None);
}
