#![cfg(unix)]
//! A saved task plan, through the public API: planned, then a normal compile publishes a new
//! definition, then the plan runs. Its own test binary, because Stack finds what it runs on this
//! process's PATH and environment, which no other test binary may share: on the default path the
//! fake provider (`mise`), on the native runtime the failing sentinels and the loopback origin
//! the store downloads from. The two runtimes' scenarios take turns (see [`SERIAL`]).

use serde_json::{json, Value};
use stack::project::{self, Options};
use stack::session::{self, Ctx};
use stack::source::Mode;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

#[path = "support/native.rs"]
mod native;
#[path = "support/python.rs"]
mod python;

use native::{Payload, Runtime, Sandbox, Tool};

const FAKE_MISE: &str = include_str!("fakes/mise.sh");
const FAKE_FNOX: &str = include_str!("fakes/fnox.sh");
const SENTINELS: &[&str] = &["leak-sentinel-deploy-0001", "leak-sentinel-sentry-0002", "leak-sentinel-dependency-0003"];

/// Held by each scenario throughout: each sets this process's environment, which nothing else
/// may read while it changes.
static SERIAL: Mutex<()> = Mutex::new(());

/// This process's PATH before any scenario changed it, for the default path's fake provider and
/// Python whichever scenario ran first.
static HOST_PATH: OnceLock<Option<std::ffi::OsString>> = OnceLock::new();

fn write_exe(path: &Path, script: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// fnox 1.39.0 on the native runtime: [`FAKE_FNOX`] served from loopback and pinned in the lock.
fn fnox_tool() -> Tool {
    Tool::artifact("fnox", "1.39.0", Payload::tar_gz("fnox", FAKE_FNOX))
}

/// The project's `[tools]`: fnox 1.39.0 (natively the loopback artifact, on the platform its lock
/// lists).
fn tools(runtime: Runtime) -> String {
    if runtime.is_native() {
        return format!("{}[tools]\n{}", native::lock_table(), fnox_tool().declaration());
    }
    "[tools]\nfnox = \"1.39.0\"\n".to_string()
}

/// `ASSET` is evaluated once, when the task is planned: on the default path a template mise
/// evaluates against the configuration that declares it, natively a literal value with the
/// project root expanded. The body says which definition ran and shows its environment.
fn manifest(runtime: Runtime, body: &str, secret: &str, asset: &str) -> String {
    let asset = if runtime.is_native() { format!("{{{{project_root}}}}/asset-{asset}") } else { format!("{{{{ config_source }}}}-{asset}") };
    format!("[[use]]\nbundle='path:../bundle'\n{}[env]\nASSET = '{asset}'\n[tasks.showenv]\nrun = '''\n{body}\n'''\nsecrets = ['{secret}']\n", tools(runtime))
}

/// What `ASSET` holds once planned.
fn planned_asset(runtime: Runtime, fixture: &Path, asset: &str) -> String {
    if runtime.is_native() {
        format!("{}/app/asset-{asset}", fixture.display())
    } else {
        format!("{}/app/.config/mise/conf.d/stack.toml-{asset}", fixture.display())
    }
}

/// A shebang body, written to its private file when the task is planned.
const OLD: &str = "#!/bin/sh\necho ran=old-definition\nenv | sort";
/// A shell body, held in the plan's command.
const NEW: &str = "echo ran=new-definition\nenv | sort";

/// What `mise env` reports for the project's own configuration, as planning reads it.
fn planning_env(fixture: &Path, path: &str, asset: &str) {
    let env = json!({ "PATH": path, "ASSET": planned_asset(Runtime::Default, fixture, asset) });
    fs::write(fixture.join("env.json"), env.to_string()).unwrap();
}

/// Run the plan as MCP runs it: its standard output, which names the definition that ran.
fn run(ctx: &Ctx, plan: &session::ExecPlan) -> String {
    let result = stack::mcp::run_captured(ctx, plan, Duration::from_secs(20), "raise timeout_secs").unwrap();
    assert_eq!(result["exit_code"], 0, "{result}");
    let text = result.to_string();
    for sentinel in SENTINELS {
        assert!(!text.contains(sentinel), "{sentinel} leaked: {text}");
    }
    result["stdout"].as_str().unwrap().to_string()
}

/// A normal compile of the checkout at `root`: on the default path the library's, natively the
/// CLI's (the native compile has no public library entry), in a process of its own.
enum Compiler<'a> {
    Library(Options),
    Cli(&'a Sandbox),
}

impl Compiler<'_> {
    fn compile(&self, root: &Path) {
        match self {
            Compiler::Library(opts) => {
                project::compile(opts).unwrap();
            }
            Compiler::Cli(sandbox) => {
                sandbox.ok_at(root, &["compile"]);
            }
        }
    }
}

both_runtimes! {
    a_saved_task_plan_runs_its_planned_definition_and_grant_after_a_later_compile,
}

fn a_saved_task_plan_runs_its_planned_definition_and_grant_after_a_later_compile(runtime: Runtime) {
    let _serial = SERIAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let host_path = HOST_PATH.get_or_init(|| std::env::var_os("PATH"));
    let (dir, sandbox) = if runtime.is_native() { (None, Some(Sandbox::serving(vec![fnox_tool()]))) } else { (Some(tempfile::tempdir().unwrap()), None) };
    let fixture = match (&dir, &sandbox) {
        (Some(dir), _) => dir.path().canonicalize().unwrap(),
        (_, Some(sandbox)) => sandbox.work().to_path_buf(),
        _ => unreachable!(),
    };
    let mut stack_path = String::new();
    if let Some(sandbox) = &sandbox {
        // Natively the store downloads fnox from the sandbox, and a provider would only reach the
        // failing sentinels.
        std::env::set_var("PATH", format!("{}:/usr/bin:/bin", sandbox.bin().display()));
        std::env::set_var("STACK_TEST_ARTIFACT_ORIGIN", sandbox.server().origin());
        std::env::set_var("NATIVE_SENTINEL_LOG", fixture.join("sentinel.log"));
    } else {
        if let Some(path) = host_path {
            std::env::set_var("PATH", path);
        }
        write_exe(&fixture.join("bin/mise"), FAKE_MISE);
        let install = fixture.join("installs/fnox/1.39.0");
        write_exe(&install.join("fnox"), FAKE_FNOX);
        fs::create_dir_all(install.join(".mise-bins")).unwrap();
        std::os::unix::fs::symlink(install.join("fnox"), install.join(".mise-bins/fnox")).unwrap();
        let rows = json!([{ "version": "1.39.0", "install_path": install, "installed": true, "active": true }]);
        fs::write(fixture.join("ls.json"), rows.to_string()).unwrap();
        let path = format!("{}:{}", fixture.join("bin").display(), std::env::var("PATH").unwrap());
        stack_path = format!("{}:{path}", install.join(".mise-bins").display());
        planning_env(&fixture, &stack_path, "v1");
        fs::write(fixture.join("daemons.json"), "[]").unwrap();
        std::env::set_var("PATH", &path);
        std::env::set_var("REVIEW_PYTHON", python::python());
        std::env::remove_var("STACK_TEST_ARTIFACT_ORIGIN");
    }
    fs::create_dir_all(fixture.join("bundle/bin")).unwrap();
    fs::write(fixture.join("bundle/bundle.toml"), "[bundle]\nname='test'\n[paths]\nbin=['bin']\n").unwrap();
    fs::create_dir_all(fixture.join("app")).unwrap();
    std::env::set_var("REVIEW_FIXTURE", &fixture);

    let root = fixture.join("app");
    let ctx = match &sandbox {
        Some(sandbox) => Ctx { root: root.clone(), cache: sandbox.cache(), state: sandbox.state(), runtime: stack::runtime::Mode::Native, data: sandbox.data() },
        None => Ctx { root: root.clone(), cache: fixture.join("cache"), state: fixture.join("state"), runtime: stack::runtime::Mode::Default, data: fixture.join("data") },
    };
    let options = || Options { root: root.clone(), mode: Mode::UseLock, write: true, cache: ctx.cache.clone(), state: ctx.state.clone(), reassign_ports: false, resolver: None, locker: None };
    let compiler = match &sandbox {
        Some(sandbox) => {
            sandbox.write_lock(&root);
            Compiler::Cli(sandbox)
        }
        None => Compiler::Library(options()),
    };
    fs::write(root.join("stack.toml"), manifest(runtime, OLD, "DEPLOY_KEY", "v1")).unwrap();
    compiler.compile(&root);

    let saved = session::plan_task(&ctx, "showenv", &[], true).unwrap();
    assert_eq!(saved.secrets, ["DEPLOY_KEY"]);
    let script = saved.task_script.as_ref().expect("a shebang body is written for its plan").path();
    assert_eq!(saved.program, script);
    let held = fs::read_to_string(&script).unwrap();
    assert!(held.contains("old-definition") && SENTINELS.iter().all(|s| !held.contains(s)), "{held}");
    // The plan holds the environment planning read, and points nothing at a copy of the
    // provider's configuration.
    let planned = planned_asset(runtime, &fixture, "v1");
    assert_eq!(saved.env["ASSET"], planned);
    let cache = ctx.cache.to_string_lossy().into_owned();
    assert!(!saved.env.values().any(|v| v.contains(&cache)), "{:?}", saved.env);
    // Control: run at once.
    let stdout = run(&ctx, &saved);
    assert!(stdout.starts_with("ran=old-definition\n"), "{stdout}");
    assert!(stdout.contains("\nDEPLOY_KEY=[redacted:DEPLOY_KEY]\n") && !stdout.contains("SENTRY_DSN="), "{stdout}");
    assert!(stdout.contains(&format!("\nASSET={planned}\n")), "{stdout}");

    // A normal compile, on another thread (natively in another process), publishes a new body,
    // grant and env value.
    fs::write(root.join("stack.toml"), manifest(runtime, NEW, "SENTRY_DSN", "v2")).unwrap();
    match &compiler {
        Compiler::Library(_) => {
            planning_env(&fixture, &stack_path, "v2");
            let opts = options();
            let published = std::thread::spawn(move || project::compile(&opts)).join().unwrap().unwrap();
            assert!(published.stack.tasks["showenv"].value.run.contains("new-definition"));
        }
        Compiler::Cli(sandbox) => {
            sandbox.ok_at(&root, &["compile"]);
            let inspect = sandbox.ok_at(&root, &["inspect", "--json"]);
            assert!(inspect.to_string().contains("new-definition"), "{inspect}");
        }
    }

    // The saved plan still runs what it was planned and granted for, with its planned env.
    let stdout = run(&ctx, &saved);
    assert!(stdout.starts_with("ran=old-definition\n") && !stdout.contains("new-definition"), "{stdout}");
    assert!(stdout.contains("\nDEPLOY_KEY=[redacted:DEPLOY_KEY]\n") && !stdout.contains("SENTRY_DSN="), "{stdout}");
    assert!(stdout.contains(&format!("\nASSET={planned}\n")) && !stdout.contains("-v2\n"), "{stdout}");

    // A plan made now runs the new definition with the new grant and env value.
    let fresh = session::plan_task(&ctx, "showenv", &[], true).unwrap();
    assert_eq!(fresh.secrets, ["SENTRY_DSN"]);
    assert!(fresh.task_script.is_none(), "a shell body needs no file");
    let stdout = run(&ctx, &fresh);
    assert!(stdout.starts_with("ran=new-definition\n"), "{stdout}");
    assert!(stdout.contains("\nSENTRY_DSN=[redacted:SENTRY_DSN]\n") && !stdout.contains("DEPLOY_KEY="), "{stdout}");
    assert!(stdout.contains(&format!("\nASSET={}\n", planned_asset(runtime, &fixture, "v2"))), "{stdout}");

    // Deleted after planning: the plan made before still runs; planning now is refused.
    fs::write(root.join("stack.toml"), format!("[[use]]\nbundle='path:../bundle'\n{}", tools(runtime))).unwrap();
    compiler.compile(&root);
    assert!(run(&ctx, &fresh).starts_with("ran=new-definition\n"));
    assert!(run(&ctx, &saved).starts_with("ran=old-definition\n"));
    let refused = session::plan_task(&ctx, "showenv", &[], true).err().expect("a deleted task is refused");
    assert_eq!(refused.code, "unknown_task");

    // No task went through the provider (natively, no provider ran at all), and the script is
    // gone with its plan.
    match &sandbox {
        Some(sandbox) => sandbox.assert_untouched(),
        None => {
            let calls = fs::read_to_string(fixture.join("mise.log")).unwrap();
            assert!(!calls.lines().any(|l| l.starts_with("run")), "{calls}");
        }
    }
    drop(saved);
    drop(fresh);
    assert!(!script.exists(), "{} outlived its plan", script.display());
    let left: Vec<Value> = fs::read_dir(ctx.cache.join("tasks")).unwrap().map(|e| json!(e.unwrap().path())).collect();
    assert!(left.is_empty(), "{left:?}");
}
