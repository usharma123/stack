#![cfg(unix)]
//! A saved task plan, through the public API: planned, then a normal compile publishes a new
//! definition, then the plan runs. Its own test binary, because Stack finds what it runs on this
//! process's PATH and environment, which no other test binary may share: the failing sentinels
//! and the loopback origin the store downloads from.

use serde_json::{json, Value};
use stack::session::{self, Ctx};
use std::fs;
use std::path::Path;
use std::time::Duration;

#[path = "support/native.rs"]
mod native;

use native::{Payload, Runtime, Sandbox, Tool};

const FAKE_FNOX: &str = include_str!("fakes/fnox.sh");
const SENTINELS: &[&str] = &["leak-sentinel-deploy-0001", "leak-sentinel-sentry-0002", "leak-sentinel-dependency-0003"];

/// fnox 1.39.0: [`FAKE_FNOX`] served from loopback and pinned in the lock.
fn fnox_tool() -> Tool {
    Tool::artifact("fnox", "1.39.0", Payload::tar_gz("fnox", FAKE_FNOX))
}

/// The project's `[tools]`: fnox 1.39.0 (the loopback artifact, on the platform its lock lists).
fn tools() -> String {
    format!("{}[tools]\n{}", native::lock_table(), fnox_tool().declaration())
}

/// `ASSET` is evaluated once, when the task is planned: a literal value with the project root
/// expanded. The body says which definition ran and shows its environment.
fn manifest(body: &str, secret: &str, asset: &str) -> String {
    let asset = format!("{{{{project_root}}}}/asset-{asset}");
    format!("[[use]]\nbundle='path:../bundle'\n{}[env]\nASSET = '{asset}'\n[tasks.showenv]\nrun = '''\n{body}\n'''\nsecrets = ['{secret}']\n", tools())
}

/// What `ASSET` holds once planned.
fn planned_asset(fixture: &Path, asset: &str) -> String {
    format!("{}/app/asset-{asset}", fixture.display())
}

/// A shebang body, written to its private file when the task is planned.
const OLD: &str = "#!/bin/sh\necho ran=old-definition\nenv | sort";
/// A shell body, held in the plan's command.
const NEW: &str = "echo ran=new-definition\nenv | sort";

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

both_runtimes! {
    a_saved_task_plan_runs_its_planned_definition_and_grant_after_a_later_compile,
}

fn a_saved_task_plan_runs_its_planned_definition_and_grant_after_a_later_compile(_: Runtime) {
    let sandbox = Sandbox::serving(vec![fnox_tool()]);
    let fixture = sandbox.work().to_path_buf();
    // The store downloads fnox from the sandbox, and a provider would only reach the failing
    // sentinels.
    std::env::set_var("PATH", format!("{}:/usr/bin:/bin", sandbox.bin().display()));
    std::env::set_var("STACK_TEST_ARTIFACT_ORIGIN", sandbox.server().origin());
    std::env::set_var("NATIVE_SENTINEL_LOG", fixture.join("sentinel.log"));
    fs::create_dir_all(fixture.join("bundle/bin")).unwrap();
    fs::write(fixture.join("bundle/bundle.toml"), "[bundle]\nname='test'\n[paths]\nbin=['bin']\n").unwrap();
    fs::create_dir_all(fixture.join("app")).unwrap();
    std::env::set_var("REVIEW_FIXTURE", &fixture);

    let root = fixture.join("app");
    let ctx = Ctx { root: root.clone(), cache: sandbox.cache(), state: sandbox.state(), data: sandbox.data() };
    sandbox.write_lock(&root);
    // A normal compile of the checkout, by the CLI in a process of its own.
    let compile = || {
        sandbox.ok_at(&root, &["compile"]);
    };
    fs::write(root.join("stack.toml"), manifest(OLD, "DEPLOY_KEY", "v1")).unwrap();
    compile();

    let saved = session::plan_task(&ctx, "showenv", &[], true).unwrap();
    assert_eq!(saved.secrets, ["DEPLOY_KEY"]);
    let script = saved.task_script.as_ref().expect("a shebang body is written for its plan").path();
    assert_eq!(saved.program, script);
    let held = fs::read_to_string(&script).unwrap();
    assert!(held.contains("old-definition") && SENTINELS.iter().all(|s| !held.contains(s)), "{held}");
    // The plan holds the environment planning read, and points nothing at a copy of the
    // provider's configuration.
    let planned = planned_asset(&fixture, "v1");
    assert_eq!(saved.env["ASSET"], planned);
    let cache = ctx.cache.to_string_lossy().into_owned();
    assert!(!saved.env.values().any(|v| v.contains(&cache)), "{:?}", saved.env);
    // Control: run at once.
    let stdout = run(&ctx, &saved);
    assert!(stdout.starts_with("ran=old-definition\n"), "{stdout}");
    assert!(stdout.contains("\nDEPLOY_KEY=[redacted:DEPLOY_KEY]\n") && !stdout.contains("SENTRY_DSN="), "{stdout}");
    assert!(stdout.contains(&format!("\nASSET={planned}\n")), "{stdout}");

    // A normal compile, in another process, publishes a new body, grant and env value.
    fs::write(root.join("stack.toml"), manifest(NEW, "SENTRY_DSN", "v2")).unwrap();
    compile();
    let inspect = sandbox.ok_at(&root, &["inspect", "--json"]);
    assert!(inspect.to_string().contains("new-definition"), "{inspect}");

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
    assert!(stdout.contains(&format!("\nASSET={}\n", planned_asset(&fixture, "v2"))), "{stdout}");

    // Deleted after planning: the plan made before still runs; planning now is refused.
    fs::write(root.join("stack.toml"), format!("[[use]]\nbundle='path:../bundle'\n{}", tools())).unwrap();
    compile();
    assert!(run(&ctx, &fresh).starts_with("ran=new-definition\n"));
    assert!(run(&ctx, &saved).starts_with("ran=old-definition\n"));
    let refused = session::plan_task(&ctx, "showenv", &[], true).err().expect("a deleted task is refused");
    assert_eq!(refused.code, "unknown_task");

    // No provider ran at all, and the script is gone with its plan.
    sandbox.assert_untouched();
    drop(saved);
    drop(fresh);
    assert!(!script.exists(), "{} outlived its plan", script.display());
    let left: Vec<Value> = fs::read_dir(ctx.cache.join("tasks")).unwrap().map(|e| json!(e.unwrap().path())).collect();
    assert!(left.is_empty(), "{left:?}");
}
