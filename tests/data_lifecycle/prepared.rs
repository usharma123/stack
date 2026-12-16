//! Real concurrent CLI processes, linked worktrees, one project snapshot store.
//! The stand-in keeps the applied schema in the directory reported by psql.

use super::*;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

const PROJECT: &str = r#"
[env]
MIGRATIONS = "{{project_root}}/migrations"

[services.db]
preset = "postgres"
version = "17"
init = ["migrate"]

[tasks.migrate]
services = ["db"]
inputs = ["migrations/**"]
run = '''
set -eu
D=$(psql "$DATABASE_URL" -Atc "show data_directory")
echo "$D" >> "$REVIEW_FIXTURE/tasks.log"
cat "$MIGRATIONS"/*.sql > "$D/applied"
'''

[tasks.read]
services = ["db"]
run = 'D=$(psql "$DATABASE_URL" -Atc "show data_directory"); cat "$D/applied"'
"#;

fn worktrees(stack: &str, count: usize) -> (Fixture, Vec<PathBuf>) {
    let f = Fixture::with_presets(stack);
    let repo = f.repo();
    fs::create_dir(repo.join("migrations")).unwrap();
    fs::write(repo.join("migrations/001.sql"), "schema v1\n").unwrap();
    git(&repo, &["add", "migrations"]);
    git(&repo, &["commit", "-q", "-m", "first migration"]);
    let mut dirs = vec![repo.clone()];
    for i in 1..count {
        let at = f.root.join(format!("branch-{i}"));
        git(&repo, &["worktree", "add", "-q", at.to_str().unwrap()]);
        dirs.push(at);
    }
    for at in &dirs {
        f.compile(at);
    }
    (f, dirs)
}

fn spawn_up(f: &Fixture, at: &Path) -> Child {
    f.command(at, &["--json", "up", "--prepared", "--timeout", "60s"])
        .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()
}

fn wait_up(child: Child) -> Value {
    let out = child.wait_with_output().unwrap();
    let v = result(&out);
    assert!(out.status.success() && v["ok"] == true, "{v} {}", String::from_utf8_lossy(&out.stderr));
    v["data"].clone()
}

fn prepared(up: &Value) -> &Value {
    &up["steps"].as_array().unwrap().iter().find(|s| s["step"] == "prepared").unwrap()["detail"]
}

#[test]
fn generated_files_during_init_are_ignored_and_another_worktree_hits() {
    let project = PROJECT.replace("set -eu", r#"set -eu
mkdir -p migrations/__pycache__
touch migrations/__pycache__/001.pyc migrations/__pycache__/index migrations/001.pyc migrations/.DS_Store"#);
    let (f, dirs) = worktrees(&project, 2);
    let built = f.ok(&dirs[0], &["up", "--prepared"]);
    assert_eq!(prepared(&built)["outcome"], "built", "{built}");
    assert_eq!(f.ok(&dirs[0], &["status"])["init"]["db"], "done");
    let hit = f.ok(&dirs[1], &["up", "--prepared"]);
    assert_eq!(prepared(&hit)["outcome"], "hit", "{hit}");
    assert_eq!(prepared(&hit)["snapshot"], prepared(&built)["snapshot"]);
    assert_eq!(f.applied(&dirs[1]), "schema v1\n");
    assert_eq!(f.tasks_log().lines().count(), 1);
}

fn concurrent(edited: Option<usize>, expected: usize) {
    let (f, dirs) = worktrees(PROJECT, 10);
    if let Some(i) = edited {
        // Deliberately uncommitted, with no recompile after the edit.
        fs::write(dirs[i].join("migrations/001.sql"), "schema v2\n").unwrap();
    }
    let children: Vec<_> = dirs.iter().map(|at| spawn_up(&f, at)).collect();
    let results: Vec<_> = children.into_iter().map(wait_up).collect();
    assert_eq!(f.tasks_log().lines().count(), expected, "{}", f.tasks_log());
    assert_eq!(results.iter().filter(|v| prepared(v)["outcome"] == "built").count(), expected);
    let list = f.ok(&dirs[0], &["snapshot", "list"]);
    assert_eq!(list["snapshots"].as_array().unwrap().len(), expected, "{list}");
    for (i, (at, up)) in dirs.iter().zip(&results).enumerate() {
        let expected = if Some(i) == edited { "schema v2\n" } else { "schema v1\n" };
        let detail = prepared(up);
        assert_eq!(detail["snapshot"] == prepared(&results[0])["snapshot"], Some(i) != edited);
        assert_eq!(up["init"]["db"]["status"], "done", "{up}");
        match detail["outcome"].as_str() {
            Some("built") => assert_eq!(up["init"]["db"]["ran"], json!(["migrate"])),
            Some("hit") => assert!(up["init"]["db"].get("ran").is_none(), "{up}"),
            _ => panic!("{up}"),
        }
        let status = f.ok(at, &["status"]);
        assert!(up["checks"][0]["pid"].is_number(), "{up}");
        assert_eq!(up["checks"][0]["pid"], status["session"]["services"]["db"]["pid"], "{up}");
        assert_eq!(f.applied(at), expected);
        let read = result(&f.command(at, &["--json", "run", "read"]).output().unwrap());
        assert_eq!(read["data"]["stdout"], expected, "{read}");
        f.ok(at, &["down"]);
    }
}

#[test]
fn ten_worktrees_build_once() {
    concurrent(None, 1);
}

#[test]
fn nine_worktrees_share_one_schema_and_an_edited_checkout_builds_the_other() {
    concurrent(Some(7), 2);
}

#[test]
fn a_waiter_rechecks_its_checkout_before_restoring_and_waits_respect_the_deadline() {
    let (f, dirs) = worktrees(PROJECT, 3);
    let [a, b, c] = &dirs[..] else { unreachable!() };
    let original = f.ok(a, &["up", "--prepared"]);
    let project = f.ok(a, &["snapshot", "list"])["project"]["id"].as_str().unwrap().to_string();
    // Hold the store like a builder in the middle of publishing. Both
    // checkouts see the same inputs until the first waiter times out.
    let lock = stack::state::FileLock::acquire(&f.sandbox.state().join(format!("snapshots/{project}.lock"))).unwrap();
    let waiting = spawn_up(&f, b);
    let until = Instant::now() + Duration::from_secs(30);
    while stack::state::project_try_lock(&f.sandbox.state(), b).unwrap().is_some() {
        assert!(Instant::now() < until, "waiter did not enter startup");
        std::thread::sleep(Duration::from_millis(20));
    }
    let expired = f.json(c, &["up", "--prepared", "--timeout", "1s"]);
    assert_eq!(expired["error"]["code"], "timed_out", "{expired}");
    assert!(!f.data_dir(c).exists() && !f.data_dir(b).exists());
    fs::write(b.join("migrations/001.sql"), "schema v2\n").unwrap();
    drop(lock);
    let changed = wait_up(waiting);
    assert_eq!(prepared(&changed)["outcome"], "built", "{changed}");
    assert_eq!(f.applied(b), "schema v2\n");
    let hit = f.ok(c, &["up", "--prepared"]);
    assert_eq!(prepared(&hit)["snapshot"], prepared(&original)["snapshot"]);
    assert_eq!(f.applied(c), "schema v1\n");
    assert_eq!(f.tasks_log().lines().count(), 2);
}

#[test]
fn killed_builder_releases_waiters_without_publishing_partial_data() {
    kill_builder(false);
}

#[test]
fn killed_builder_after_the_copy_leaves_no_published_or_staged_generation() {
    kill_builder(true);
}

fn kill_builder(after_copy: bool) {
    // Only the first checkout blocks. Its subprocess exits when reparented.
    let block = r#"exec "$REVIEW_PYTHON" -c 'import os,time,pathlib
parent = os.getppid()
until = time.monotonic() + 30
(pathlib.Path(os.environ["REVIEW_FIXTURE"]) / "blocked").touch()
while parent != 1 and os.getppid() == parent and time.monotonic() < until:
    time.sleep(.05)
raise SystemExit(1)'
"#;
    let stack = if after_copy {
        PROJECT.replace("[services.db]", &format!(r#"[services.db]
setup = '''
if test -f kill-this-builder && test -f started; then
    {block}
fi
touch started
'''"#))
    } else {
        PROJECT.replace("cat \"$MIGRATIONS\"", &format!(r#"if test -f kill-this-builder; then
    echo partial > "$D/applied"
    {block}
fi
cat "$MIGRATIONS""#))
    };
    let (f, dirs) = worktrees(&stack, 4);
    fs::write(dirs[0].join("kill-this-builder"), "").unwrap();
    let mut builder = spawn_up(&f, &dirs[0]);
    let until = Instant::now() + Duration::from_secs(30);
    while !f.root.join("blocked").is_file() {
        if builder.try_wait().unwrap().is_some() || Instant::now() >= until {
            let _ = builder.kill();
            panic!("builder never reached init: {:?}", builder.wait_with_output().unwrap());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(f.ok(&dirs[1], &["snapshot", "list"])["snapshots"], json!([]));
    let waiters: Vec<_> = dirs[1..].iter().map(|at| spawn_up(&f, at)).collect();
    let until = Instant::now() + Duration::from_secs(30);
    while dirs[1..].iter().any(|at| stack::state::project_try_lock(&f.sandbox.state(), at).unwrap().is_some()) {
        assert!(Instant::now() < until, "waiters did not enter startup");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(dirs[1..].iter().all(|at| !f.data_dir(at).exists()));
    builder.kill().unwrap();
    assert!(!builder.wait().unwrap().success());
    let results: Vec<_> = waiters.into_iter().map(wait_up).collect();
    assert_eq!(results.iter().filter(|v| prepared(v)["outcome"] == "built").count(), 1);
    assert_eq!(f.tasks_log().lines().count(), 2); // the killed task and one replacement
    assert_eq!(f.applied(&dirs[0]), if after_copy { "schema v1\n" } else { "partial\n" });
    let name = prepared(&results[0])["snapshot"].as_str().unwrap();
    let generation = f.snapshot_dir(name);
    assert_eq!(fs::read_dir(generation.parent().unwrap()).unwrap().count(), 1);
    for dir in &dirs[1..] {
        assert_eq!(f.applied(dir), "schema v1\n");
        f.ok(dir, &["down"]);
    }
    f.ok(&dirs[0], &["down"]);
}

#[test]
fn failed_builder_does_not_publish_and_existing_data_is_never_promoted_or_replaced() {
    let stack = PROJECT.replace("set -eu", "set -eu\ntest ! -f fail-this-builder || exit 4");
    let (f, dirs) = worktrees(&stack, 3);
    let [a, b, c] = &dirs[..] else { unreachable!() };
    fs::write(a.join("fail-this-builder"), "").unwrap();
    assert_eq!(f.json(a, &["up", "--prepared"])["error"]["code"], "init_failed");
    assert_eq!(f.ok(a, &["snapshot", "list"])["snapshots"], json!([]));
    fs::remove_file(a.join("fail-this-builder")).unwrap();
    assert_eq!(prepared(&f.ok(a, &["up", "--prepared"]))["outcome"], "existing");
    assert_eq!(f.ok(a, &["snapshot", "list"])["snapshots"], json!([]));
    assert_eq!(prepared(&f.ok(b, &["up", "--prepared"]))["outcome"], "built");
    fs::write(f.data_dir(a).join("applied"), "local edits").unwrap();
    f.ok(a, &["down"]);
    assert_eq!(prepared(&f.ok(a, &["up", "--prepared"]))["outcome"], "existing");
    fs::write(a.join("migrations/002.sql"), "new input").unwrap();
    let stale = f.ok(a, &["up", "--prepared"]);
    assert_eq!(stale["init"]["db"]["status"], "stale", "{stale}");
    assert_eq!(f.applied(a), "local edits");
    assert_eq!(prepared(&f.ok(c, &["up", "--prepared"]))["outcome"], "hit");
    assert_eq!(f.applied(c), "schema v1\n");
    assert_eq!(f.tasks_log().lines().count(), 2);
}

#[test]
fn prepared_requires_inputs_and_refuses_grants_before_resolving_or_starting() {
    let (f, dirs) = worktrees(PROJECT, 1);
    let a = &dirs[0];
    for (body, why) in [
        (PROJECT.replace("inputs = [\"migrations/**\"]", ""), "inputs"),
        (PROJECT.replace("[tasks.migrate]", "[tasks.migrate]\nsecrets = ['SEED_TOKEN']"), "secret"),
        (PROJECT.replace("[services.db]", "[services.db]\nsecrets = ['SEED_TOKEN']"), "secret"),
    ] {
        f.rewrite_stack(a, &body);
        let out = f.command(a, &["--json", "up", "--prepared"]).env("SEED_TOKEN", "must-never-appear").output().unwrap();
        let v = result(&out);
        assert_eq!(v["error"]["code"], "init_invalid", "{v}");
        assert!(v["error"]["message"].as_str().unwrap().contains(why), "{v}");
        assert!(!v.to_string().contains("must-never-appear") && !String::from_utf8_lossy(&out.stderr).contains("must-never-appear"));
        assert!(!f.data_dir(a).exists());
    }
    assert!(f.tasks_log().is_empty());
    assert_eq!(f.ok(a, &["snapshot", "list"])["snapshots"], json!([]));
}

#[test]
fn cli_and_mcp_share_prepared_data_and_validate_options() {
    let (f, dirs) = worktrees(PROJECT, 3);
    let [a, b, c] = &dirs[..] else { unreachable!() };
    let mcp = |at: &Path, tool, args| native::mcp_session(f.command(at, &["mcp"]), at, &[(tool, args)]).remove(0);
    for args in [json!({"no_init":true}), json!({"reinit":["db"]}), json!({"from_snapshot":"foo"})] {
        let mut args = args;
        args["prepared"] = json!(true);
        assert_eq!(mcp(a, "stack_up", args)["error"]["code"], "usage");
    }
    assert_eq!(mcp(a, "stack_run", json!({"task":"read", "prepared":true}))["error"]["code"], "usage");
    assert_eq!(f.json(a, &["up", "--prepared", "--no-init"])["error"]["code"], "usage");
    let first = mcp(a, "stack_up", json!({"prepared":true}));
    assert_eq!(first["ok"], true, "{first}");
    assert_eq!(prepared(&first["data"])["outcome"], "built");
    let cli = result(&f.command(b, &["--json", "run", "--up", "--prepared", "read"]).output().unwrap());
    let via_mcp = mcp(c, "stack_run", json!({"task":"read","up":true,"prepared":true}));
    for run in [cli, via_mcp] {
        assert_eq!(run["data"]["prepared"][0]["prepared"]["outcome"], "hit", "{run}");
        assert_eq!(run["data"]["stdout"], "schema v1\n", "{run}");
    }
    assert_eq!(f.tasks_log().lines().count(), 1);
}

#[test]
fn a_named_snapshot_at_the_generated_name_stays_user_owned_and_the_alternate_can_be_removed() {
    let (f, dirs) = worktrees(PROJECT, 3);
    let [a, b, c] = &dirs[..] else { unreachable!() };
    let up = f.ok(a, &["up", "--prepared"]);
    let name = prepared(&up)["snapshot"].as_str().unwrap();
    fs::write(f.data_dir(a).join("applied"), "my own copy").unwrap();
    f.ok(a, &["snapshot", "save", name, "--force"]);
    let built = f.ok(b, &["up", "--prepared"]);
    let other = prepared(&built)["snapshot"].as_str().unwrap();
    assert_ne!(name, other);
    assert_eq!(prepared(&built)["outcome"], "built", "{built}");
    assert_eq!(f.applied(b), "schema v1\n");
    let list = f.ok(a, &["snapshot", "list"]);
    assert_eq!(list["snapshots"].as_array().unwrap().len(), 2, "{list}");
    assert_eq!(prepared(&f.ok(c, &["up", "--prepared"]))["snapshot"], other);
    f.ok(c, &["snapshot", "rm", other]);
    f.ok(c, &["snapshot", "restore", name]);
    assert_eq!(f.applied(c), "my own copy");
    let list = f.ok(a, &["snapshot", "list"]);
    assert_eq!(list["snapshots"].as_array().unwrap().len(), 1, "{list}");
    assert!(list["snapshots"][0].get("prepared_key").is_none(), "{list}");
}

#[test]
fn a_missing_init_digest_is_refused_before_claiming_or_restoring_data() {
    let (f, dirs) = worktrees(PROJECT, 2);
    let up = f.ok(&dirs[0], &["up", "--prepared"]);
    let name = prepared(&up)["snapshot"].as_str().unwrap();
    let path = f.snapshot_dir(name).join("meta.json");
    let mut meta: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    meta["services"]["db"].as_object_mut().unwrap().remove("init_digest");
    fs::write(&path, meta.to_string()).unwrap();
    let error = f.json(&dirs[1], &["up", "--prepared"]);
    assert_eq!(error["error"]["code"], "snapshot_invalid", "{error}");
    assert!(!f.data_dir(&dirs[1]).exists());
    assert!(!f.data_of(&dirs[1], "db.stack-checkout").exists());
    assert_eq!(f.tasks_log().lines().count(), 1);
    f.ok(&dirs[1], &["snapshot", "rm", name]);
    assert_eq!(prepared(&f.ok(&dirs[1], &["up", "--prepared"]))["outcome"], "built");
}

#[test]
fn changes_to_declared_env_task_and_locked_service_have_distinct_generations() {
    let (f, dirs) = worktrees(PROJECT, 5);
    let base = &dirs[0];
    f.rewrite_stack(&dirs[1], &PROJECT.replace("[env]", "[env]\nLANGUAGE = 'es'"));
    f.rewrite_stack(&dirs[2], &PROJECT.replace("set -eu", "set -eu\necho new-task"));
    f.write_stack(&dirs[3], &PROJECT.replace("version = \"17\"", "version = \"18\""), &[("db", "18")]);
    f.rewrite_stack(&dirs[4], &PROJECT.replace("[services.db]", "[services.db]\nsetup = 'true'"));
    let mut names = std::collections::HashSet::new();
    for (i, dir) in dirs.iter().enumerate() {
        let up = f.ok(dir, &["up", "--prepared"]);
        assert_eq!(prepared(&up)["outcome"], "built", "{up}");
        assert!(names.insert(prepared(&up)["snapshot"].as_str().unwrap().to_string()));
        if i == 0 {
            f.ok(dir, &["snapshot", "save", "prepared-mine"]);
        }
        f.ok(dir, &["down"]);
    }
    let list = f.ok(base, &["snapshot", "list"]);
    let kept = list["snapshots"].as_array().unwrap();
    assert_eq!(kept.len(), 5, "{list}");
    assert!(kept.iter().any(|m| m["name"] == "prepared-mine" && m.get("prepared_key").is_none()));
    assert_eq!(kept.iter().filter(|m| m.get("prepared_key").is_some()).count(), 4);
}

#[test]
fn a_changed_input_during_init_or_a_failed_restart_cannot_publish() {
    for (project, why) in [
        (PROJECT.replace("set -eu", "set -eu\necho changed > migrations/001.sql"), "snapshot_failed"),
        (PROJECT.replace("[services.db]", "[services.db]\nsetup = 'test ! -f started && touch started'"), "setup_failed"),
    ] {
        let (f, dirs) = worktrees(&project, 1);
        let a = &dirs[0];
        let failure = f.json(a, &["up", "--prepared"]);
        assert_eq!(failure["error"]["code"], why, "{failure}");
        let progress = failure["error"]["details"].as_array().unwrap().last().unwrap();
        assert_eq!(progress["changed"], true, "{failure}");
        assert_eq!(progress["steps"].as_array().unwrap().last().unwrap()["step"], "prepared");
        assert_eq!(f.ok(a, &["snapshot", "list"])["snapshots"], json!([]));
    }
}

#[test]
fn local_bundle_and_project_templates_share_a_generation_but_run_with_local_paths() {
    let (f, dirs) = worktrees(PROJECT, 2);
    let [a, b] = &dirs[..] else { unreachable!() };
    let (declarations, read) = PROJECT.split_once("[tasks.read]").unwrap();
    let bundle = String::from("[bundle]\nname = 'team'\n") + &declarations
        .replace("[env]", r#"[env]
TEAM_ROOT = "{{bundle_dir}}"
BOTH = "{{project_root}}:{{bundle_dir}}""#)
        .replace("set -eu", r#"set -eu
test "$TEAM_ROOT" = "{{bundle_dir}}"
test "$BOTH" = "$PWD:$PWD/team""#) + r#"
[services.app]
depends_on = ["db"]
watch = ["{{bundle_dir}}/bundle.toml"]
ready_cmd = 'test -r "{{bundle_dir}}/bundle.toml"'
run = '''
test -r "{{bundle_dir}}/bundle.toml" || exit 4
echo "$STACK_IDENTITY_APP" > app-instance
exec "$REVIEW_PYTHON" -c 'import os,socket,time; s=socket.socket(); s.bind(("127.0.0.1", int(os.environ["PORT"]))); s.listen(); time.sleep(300)'
'''
[services.app.identity]
command = 'test -r "{{bundle_dir}}/bundle.toml" && cat app-instance'
"#;
    for at in &dirs {
        fs::create_dir(at.join("team")).unwrap();
        fs::write(at.join("team/bundle.toml"), &bundle).unwrap();
        f.rewrite_stack(at, &format!("[[use]]\nbundle = 'path:team'\n[tasks.read]{read}"));
        f.compile(at);
    }
    assert_eq!(fs::read(a.join("stack.lock")).unwrap(), fs::read(b.join("stack.lock")).unwrap());
    let built = f.ok(a, &["up", "--prepared"]);
    let hit = f.ok(b, &["up", "--prepared"]);
    assert_eq!(prepared(&hit)["outcome"], "hit", "{hit}");
    assert_eq!(prepared(&hit)["snapshot"], prepared(&built)["snapshot"]);
    assert_eq!(f.tasks_log().lines().count(), 1);
    assert_eq!(f.ok(b, &["status"])["init"]["db"], "done");
    assert_eq!(f.applied(b), "schema v1\n");
}
