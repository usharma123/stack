#![cfg(unix)]
//! A saved task plan, through the public API: planned, then a normal compile publishes a new
//! definition, then the plan runs. Its own test binary, because stack finds `mise` (here the
//! fake provider) on this process's PATH, which no other test may share.

use serde_json::{json, Value};
use stack::project::{self, Options};
use stack::session::{self, Ctx};
use stack::source::Mode;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

const FAKE_MISE: &str = include_str!("fakes/mise.sh");

#[path = "support/python.rs"]
mod python;
const FAKE_FNOX: &str = include_str!("fakes/fnox.sh");
const SENTINELS: &[&str] = &["leak-sentinel-deploy-0001", "leak-sentinel-sentry-0002", "leak-sentinel-dependency-0003"];

fn write_exe(path: &Path, script: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// `ASSET` is a template mise evaluates against the configuration that declares it, read once
/// when the task is planned. The body says which definition ran and shows its environment.
fn manifest(body: &str, secret: &str, asset: &str) -> String {
    format!("[[use]]\nbundle='path:../bundle'\n[tools]\nfnox = \"1.39.0\"\n[env]\nASSET = '{{{{ config_source }}}}-{asset}'\n[tasks.showenv]\nrun = '''\n{body}\n'''\nsecrets = ['{secret}']\n")
}

/// A shebang body, written to its private file when the task is planned.
const OLD: &str = "#!/bin/sh\necho ran=old-definition\nenv | sort";
/// A shell body, held in the plan's command.
const NEW: &str = "echo ran=new-definition\nenv | sort";

/// What `mise env` reports for the project's own configuration, as planning reads it.
fn planning_env(fixture: &Path, path: &str, asset: &str) {
    let env = json!({ "PATH": path, "ASSET": format!("{}/app/.config/mise/conf.d/stack.toml-{asset}", fixture.display()) });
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

#[test]
fn a_saved_task_plan_runs_its_planned_definition_and_grant_after_a_later_compile() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = dir.path().canonicalize().unwrap();
    write_exe(&fixture.join("bin/mise"), FAKE_MISE);
    let install = fixture.join("installs/fnox/1.39.0");
    write_exe(&install.join("fnox"), FAKE_FNOX);
    fs::create_dir_all(install.join(".mise-bins")).unwrap();
    std::os::unix::fs::symlink(install.join("fnox"), install.join(".mise-bins/fnox")).unwrap();
    let rows = json!([{ "version": "1.39.0", "install_path": install, "installed": true, "active": true }]);
    fs::write(fixture.join("ls.json"), rows.to_string()).unwrap();
    let path = format!("{}:{}", fixture.join("bin").display(), std::env::var("PATH").unwrap());
    let stack_path = format!("{}:{path}", install.join(".mise-bins").display());
    planning_env(&fixture, &stack_path, "v1");
    fs::write(fixture.join("daemons.json"), "[]").unwrap();
    fs::create_dir_all(fixture.join("bundle/bin")).unwrap();
    fs::write(fixture.join("bundle/bundle.toml"), "[bundle]\nname='test'\n[paths]\nbin=['bin']\n").unwrap();
    fs::create_dir_all(fixture.join("app")).unwrap();
    // The only test in this binary: nothing else reads the environment while it changes.
    std::env::set_var("PATH", &path);
    std::env::set_var("REVIEW_FIXTURE", &fixture);
    std::env::set_var("REVIEW_PYTHON", python::python());

    let root = fixture.join("app");
    let ctx = Ctx { root: root.clone(), cache: fixture.join("cache"), state: fixture.join("state"), runtime: stack::runtime::Mode::Default, data: fixture.join("data") };
    let opts = Options { root: root.clone(), mode: Mode::UseLock, write: true, cache: ctx.cache.clone(), state: ctx.state.clone(), reassign_ports: false, resolver: None, locker: None };
    fs::write(root.join("stack.toml"), manifest(OLD, "DEPLOY_KEY", "v1")).unwrap();
    project::compile(&opts).unwrap();

    let saved = session::plan_task(&ctx, "showenv", &[], true).unwrap();
    assert_eq!(saved.secrets, ["DEPLOY_KEY"]);
    let script = saved.task_script.as_ref().expect("a shebang body is written for its plan").path();
    assert_eq!(saved.program, script);
    let held = fs::read_to_string(&script).unwrap();
    assert!(held.contains("old-definition") && SENTINELS.iter().all(|s| !held.contains(s)), "{held}");
    // The plan holds the environment planning read, and points nothing at a copy of the
    // provider's configuration.
    let planned_asset = format!("{}/app/.config/mise/conf.d/stack.toml-v1", fixture.display());
    assert_eq!(saved.env["ASSET"], planned_asset);
    let cache = ctx.cache.to_string_lossy().into_owned();
    assert!(!saved.env.values().any(|v| v.contains(&cache)), "{:?}", saved.env);
    // Control: run at once.
    let stdout = run(&ctx, &saved);
    assert!(stdout.starts_with("ran=old-definition\n"), "{stdout}");
    assert!(stdout.contains("\nDEPLOY_KEY=[redacted:DEPLOY_KEY]\n") && !stdout.contains("SENTRY_DSN="), "{stdout}");
    assert!(stdout.contains(&format!("\nASSET={planned_asset}\n")), "{stdout}");

    // A normal compile on another thread publishes a new body, grant and env value.
    fs::write(root.join("stack.toml"), manifest(NEW, "SENTRY_DSN", "v2")).unwrap();
    planning_env(&fixture, &stack_path, "v2");
    let published = std::thread::spawn(move || project::compile(&opts)).join().unwrap().unwrap();
    assert!(published.stack.tasks["showenv"].value.run.contains("new-definition"));

    // The saved plan still runs what it was planned and granted for, with its planned env.
    let stdout = run(&ctx, &saved);
    assert!(stdout.starts_with("ran=old-definition\n") && !stdout.contains("new-definition"), "{stdout}");
    assert!(stdout.contains("\nDEPLOY_KEY=[redacted:DEPLOY_KEY]\n") && !stdout.contains("SENTRY_DSN="), "{stdout}");
    assert!(stdout.contains(&format!("\nASSET={planned_asset}\n")) && !stdout.contains("-v2\n"), "{stdout}");

    // A plan made now runs the new definition with the new grant and env value.
    let fresh = session::plan_task(&ctx, "showenv", &[], true).unwrap();
    assert_eq!(fresh.secrets, ["SENTRY_DSN"]);
    assert!(fresh.task_script.is_none(), "a shell body needs no file");
    let stdout = run(&ctx, &fresh);
    assert!(stdout.starts_with("ran=new-definition\n"), "{stdout}");
    assert!(stdout.contains("\nSENTRY_DSN=[redacted:SENTRY_DSN]\n") && !stdout.contains("DEPLOY_KEY="), "{stdout}");
    assert!(stdout.contains("/app/.config/mise/conf.d/stack.toml-v2\n"), "{stdout}");

    // Deleted after planning: the plan made before still runs; planning now is refused.
    let opts = Options { root: root.clone(), mode: Mode::UseLock, write: true, cache: ctx.cache.clone(), state: ctx.state.clone(), reassign_ports: false, resolver: None, locker: None };
    fs::write(root.join("stack.toml"), "[[use]]\nbundle='path:../bundle'\n[tools]\nfnox = \"1.39.0\"\n").unwrap();
    project::compile(&opts).unwrap();
    assert!(run(&ctx, &fresh).starts_with("ran=new-definition\n"));
    assert!(run(&ctx, &saved).starts_with("ran=old-definition\n"));
    let refused = session::plan_task(&ctx, "showenv", &[], true).err().expect("a deleted task is refused");
    assert_eq!(refused.code, "unknown_task");

    // No task went through the provider, and the script is gone with its plan.
    let calls = fs::read_to_string(fixture.join("mise.log")).unwrap();
    assert!(!calls.lines().any(|l| l.starts_with("run")), "{calls}");
    drop(saved);
    drop(fresh);
    assert!(!script.exists(), "{} outlived its plan", script.display());
    let left: Vec<Value> = fs::read_dir(ctx.cache.join("tasks")).unwrap().map(|e| json!(e.unwrap().path())).collect();
    assert!(left.is_empty(), "{left:?}");
}
