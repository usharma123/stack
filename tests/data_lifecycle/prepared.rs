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

fn edit(at: &Path) {
    fs::write(at.join("migrations/001.sql"), "schema v2\n").unwrap();
}

const REPLACE: &[&str] = &["up", "--prepared", "--replace-stale"];

const CACHE: &str = r#"
[services.cache]
preset = "redis"
version = "8"
init = ["warm"]

[tasks.warm]
services = ["cache"]
inputs = ["migrations/**"]
run = 'echo v1 >> cache-inits'
"#;

fn write_local(f: &Fixture, at: &Path) {
    fs::write(f.data_dir(at).join("applied"), "schema v1\nLOCAL_ROW\n").unwrap();
    fs::write(f.data_dir(at).join("local"), "must not be published").unwrap();
}

#[test]
fn replace_stale_replaces_only_when_stale_and_builds_from_empty_then_hits() {
    let stack = PROJECT.replace("cat \"$MIGRATIONS\"", "test ! -e \"$D/local\"\ncat \"$MIGRATIONS\"");
    let (f, dirs) = worktrees(&stack, 3);
    let [a, b, c] = &dirs[..] else { unreachable!() };
    for at in [a, b, c] {
        f.ok(at, &["up", "--prepared"]);
        write_local(&f, at);
        assert_eq!(prepared(&f.ok(at, REPLACE))["outcome"], "existing");
        let read = result(&f.command(at, &["--json", "run", "--up", "--prepared", "--replace-stale", "read"]).output().unwrap());
        assert_eq!(read["data"]["stdout"], "schema v1\nLOCAL_ROW\n", "{read}");
        edit(at);
        assert_eq!(f.json(at, &["up", "--prepared"])["error"]["code"], "init_stale");
        assert_eq!(f.applied(at), "schema v1\nLOCAL_ROW\n");
    }
    let read = result(&f.command(a, &["--json", "run", "--up", "--prepared", "--replace-stale", "read"]).output().unwrap());
    let built = &read["data"]["prepared"][0]["prepared"];
    assert_eq!(built["outcome"], "built", "{read}");
    assert_eq!(built["replaced_stale"], true);
    assert_eq!(read["data"]["stdout"], "schema v2\n");
    f.ok(b, &["down"]);
    let hit = native::mcp_session(f.command(b, &["mcp"]), b, &[("stack_up", json!({"prepared":true,"replace_stale":true}))]).remove(0);
    assert_eq!(hit["ok"], true, "{hit}");
    assert_eq!(prepared(&hit["data"])["outcome"], "hit");
    assert_eq!(prepared(&hit["data"])["snapshot"], built["snapshot"]);
    assert_eq!(prepared(&hit["data"])["replaced_stale"], true);
    let hit = native::mcp_session(f.command(c, &["mcp"]), c, &[("stack_run", json!({"task":"read","up":true,"prepared":true,"replace_stale":true}))]).remove(0);
    assert_eq!(hit["data"]["stdout"], "schema v2\n", "{hit}");
    assert_eq!(hit["data"]["prepared"][0]["prepared"]["outcome"], "hit");
    assert_eq!(f.tasks_log().lines().count(), 2);
    for at in [a, b, c] {
        assert_eq!(f.applied(at), "schema v2\n");
        assert!(!f.data_dir(at).join("local").exists());
        let status = f.ok(at, &["status"]);
        assert_eq!(status["healthy"], true, "{status}");
        assert_eq!(status["init"]["db"], "done");
    }
}

#[test]
fn ten_stale_worktrees_replace_from_one_clean_build() {
    let (f, dirs) = worktrees(PROJECT, 10);
    let first: Vec<_> = dirs.iter().map(|at| spawn_up(&f, at)).collect();
    for (at, child) in dirs.iter().zip(first) {
        wait_up(child);
        write_local(&f, at);
        edit(at);
    }
    assert_eq!(f.tasks_log().lines().count(), 1);
    let children: Vec<_> = dirs.iter().map(|at| f.command(at, &["--json"]).args(REPLACE)
        .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()).collect();
    let results: Vec<_> = children.into_iter().map(wait_up).collect();
    assert_eq!(results.iter().filter(|up| prepared(up)["outcome"] == "built").count(), 1);
    assert_eq!(results.iter().filter(|up| prepared(up)["outcome"] == "hit").count(), 9);
    assert_eq!(f.tasks_log().lines().count(), 2);
    for (at, up) in dirs.iter().zip(&results) {
        assert_eq!(prepared(up)["snapshot"], prepared(&results[0])["snapshot"]);
        assert_eq!(f.applied(at), "schema v2\n");
        assert!(!f.data_dir(at).join("local").exists());
    }
}

#[test]
fn interrupted_replacement_build_preserves_both_databases_until_the_journaled_restore() {
    let stack = PROJECT.replace("cat \"$MIGRATIONS\"", r#"if test -f block; then
    echo partial > "$D/applied"
    exec "$REVIEW_PYTHON" -c 'import time,os,pathlib
p = os.getppid()
until = time.monotonic() + 30
pathlib.Path("blocked").touch()
while os.getppid() == p and p != 1 and time.monotonic() < until: time.sleep(.02)
raise SystemExit(1)'
fi
cat "$MIGRATIONS""#) + "\n[services.cache]\npreset = 'redis'\nversion = '8'\n";
    let (f, dirs) = worktrees(&stack, 2);
    let [a, b] = &dirs[..] else { unreachable!() };
    f.ok(a, &["up", "--prepared"]);
    write_local(&f, a);
    let local = f.data_of(a, "cache").join("local");
    fs::write(&local, "cache row").unwrap();
    edit(a);
    fs::write(a.join("block"), "").unwrap();
    let mut builder = f.command(a, &["--json"]).args(REPLACE).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    wait_for_file(&mut builder, &a.join("blocked"));
    assert_eq!(f.json(a, &["env"])["error"]["code"], "session_busy");
    builder.kill().unwrap();
    assert!(!builder.wait().unwrap().success());
    assert_eq!(f.json(a, &["env"])["error"]["code"], "session_stale");
    assert_eq!(f.applied(a), "schema v1\nLOCAL_ROW\n");
    assert_eq!(fs::read_to_string(&local).unwrap(), "cache row");
    fs::remove_file(a.join("block")).unwrap();
    assert_eq!(f.json(a, &["up", "--prepared"])["error"]["code"], "init_stale");
    assert_eq!(f.applied(a), "schema v1\nLOCAL_ROW\n");
    assert_eq!(fs::read_to_string(&local).unwrap(), "cache row");
    assert_eq!(prepared(&f.ok(a, REPLACE))["outcome"], "built");
    edit(b);
    assert_eq!(prepared(&f.ok(b, REPLACE))["outcome"], "hit");
    for at in [a, b] {
        assert_eq!(f.applied(at), "schema v2\n");
        assert!(!f.data_of(at, "cache").join("local").exists());
    }
}

#[test]
fn purge_finishes_a_committed_replacement_and_reports_old_data_it_cannot_remove() {
    use std::os::unix::fs::PermissionsExt;
    let (f, dirs) = worktrees(&(PROJECT.to_owned() + CACHE), 3);
    let [miss, hit, source] = &dirs[..] else { unreachable!() };
    for at in [miss, hit] {
        f.ok(at, &["up"]);
        write_local(&f, at);
        edit(at);
        if at == hit {
            edit(source);
            assert_eq!(prepared(&f.ok(source, REPLACE))["outcome"], "built");
        }
        let lock = f.sandbox.state().join("init").join(format!("{}.markers.lock", stack::state::project_key(at)));
        let pause = stack::state::FileLock::acquire(&lock).unwrap();
        let mut child = f.command(at, &["--json"]).args(REPLACE).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let journal = f.journal(at);
        let committed = || fs::read(&journal).ok().is_some_and(|bytes| serde_json::from_slice::<Value>(&bytes).unwrap()["phase"] == "committed");
        let until = Instant::now() + Duration::from_secs(30);
        while !committed() && Instant::now() < until {
            assert!(child.try_wait().unwrap().is_none(), "replacement exited before the swap");
            std::thread::sleep(Duration::from_millis(10));
        }
        child.kill().unwrap();
        assert!(!child.wait().unwrap().success());
        drop(pause);
        assert!(committed());
        assert_eq!(f.applied(at), "schema v2\n");
        let swap = serde_json::from_slice::<Value>(&fs::read(&journal).unwrap()).unwrap()["swaps"][0].take();
        let old = ["fresh", "aside"].map(|k| PathBuf::from(swap[k].as_str().unwrap())).into_iter().find(|p| p.exists()).unwrap();
        let readonly = old.join("readonly");
        if at == miss {
            fs::create_dir(&readonly).unwrap();
            fs::write(readonly.join("rows"), "old rows").unwrap();
            fs::set_permissions(&readonly, fs::Permissions::from_mode(0o555)).unwrap();
        }
        let down = f.ok(at, &["down", "--purge"]);
        assert_eq!(down["purge"]["complete"], at != miss, "{down}");
        let kept: Vec<&Value> = down["purge"]["data"].as_array().unwrap().iter().filter(|d| d["kept"] == true).collect();
        if at == miss {
            assert!(kept.len() == 1 && kept[0]["service"] == swap["service"] && kept[0]["dir"] == json!(old), "{down}");
            assert!(kept[0]["outcome"].as_str().unwrap().contains(old.to_str().unwrap()), "{down}");
            assert!(readonly.join("rows").exists());
            fs::set_permissions(&readonly, fs::Permissions::from_mode(0o755)).unwrap();
        } else {
            assert!(kept.is_empty() && !old.exists(), "{down}");
        }
        assert!(!journal.exists() && !f.data_dir(at).exists() && !f.data_of(at, "cache").exists(), "{down}");
        assert_eq!(f.ok(at, &["up"])["init"]["db"]["ran"], json!(["migrate"]));
        assert_eq!(f.applied(at), "schema v2\n");
    }
}

#[test]
fn stale_prepared_init_refuses_the_task_even_when_the_service_is_healthy() {
    let project = PROJECT.replace("run = 'D=", "run = 'touch ran; D=");
    let (f, dirs) = worktrees(&project, 1);
    let a = &dirs[0];
    f.ok(a, &["up", "--prepared"]);
    edit(a);
    for args in [&["run", "--up", "--prepared", "read"][..], &["up", "--prepared"]] {
        let out = f.command(a, &["--json"]).args(args).output().unwrap();
        let v = result(&out);
        assert!(!out.status.success() && v["passed"] == false, "{v}");
        assert_eq!(v["error"]["code"], "init_stale", "{v}");
        let hint = v["error"]["hint"].as_str().unwrap();
        assert!(hint.contains("stack up --reinit db") && hint.contains("--replace-stale"), "{v}");
    }
    for (tool, args) in [
        ("stack_run", json!({"task":"read", "up":true, "prepared":true})),
        ("stack_up", json!({"prepared":true})),
    ] {
        let v = native::mcp_session(f.command(a, &["mcp"]), a, &[(tool, args)]).remove(0);
        assert_eq!(v["error"]["code"], "init_stale", "{v}");
    }
    assert!(!a.join("ran").exists());
    assert_eq!(f.applied(a), "schema v1\n");
    assert_eq!(f.tasks_log().lines().count(), 1);
}

#[test]
fn stale_required_init_warns_in_json_and_on_stderr_but_ordinary_commands_run() {
    let (f, dirs) = worktrees(PROJECT, 1);
    let a = &dirs[0];
    f.ok(a, &["up", "--prepared"]);
    edit(a);
    for args in [
        &["run", "read"][..], &["run", "--up", "read"],
        &["exec", "--require", "db", "--", "echo", "ran"], &["exec", "--up", "--require-all", "--", "echo", "ran"],
    ] {
        for json in [true, false] {
            let mut cmd = f.command(a, &[]);
            if json { cmd.arg("--json"); }
            let out = cmd.args(args).output().unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{args:?}: {stderr}");
            let warning = |s: &str| s.contains("stale") && s.contains("stack up --reinit db");
            if json {
                let v = result(&out);
                assert!(warning(&v["data"]["warnings"].to_string()), "{v}");
                assert_eq!(v["data"]["stdout"], if args[0] == "run" { "schema v1\n" } else { "ran\n" });
            }
            assert!(warning(&stderr), "{args:?}: {stderr}");
        }
    }
    assert_eq!(f.tasks_log().lines().count(), 1);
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

#[test]
fn prepared_reports_bounded_relative_input_changes_even_when_the_last_match_is_removed() {
    for (script, names) in [
        ("echo v2 > migrations/001.sql; rm migrations/002.sql; touch migrations/003.sql",
            &["changed migrations/001.sql", "removed migrations/002.sql", "added migrations/003.sql"][..]),
        ("rm migrations/*.sql", &["removed migrations/001.sql", "removed migrations/002.sql"]),
        ("for i in 0 1 2 3 4 5 6 7 8 9; do touch migrations/new-$i; done", &["added migrations/new-0", "2 more"]),
    ] {
        let project = PROJECT.replace("> \"$D/applied\"", &format!("> \"$D/applied\"\n{script}"));
        let (f, dirs) = worktrees(&project, 1);
        let at = &dirs[0];
        fs::write(at.join("migrations/002.sql"), "v1").unwrap();
        let error = &f.json(at, &["up", "--prepared"])["error"];
        assert_eq!(error["code"], "snapshot_failed", "{error}");
        let message = error["message"].as_str().unwrap();
        for name in names {
            assert!(message.contains(name), "missing {name} in {message}");
        }
        assert!(!message.contains("new-9") && !message.contains(at.to_str().unwrap()), "{message}");
        assert_eq!(f.ok(at, &["snapshot", "list"])["snapshots"], json!([]));
    }
}

#[test]
fn an_input_edited_by_setup_after_the_copy_prevents_publication() {
    let project = PROJECT.replace("[services.db]", r#"[services.db]
setup = 'if test -f started; then echo updated > migrations/001.sql; fi; touch started'"#);
    let (f, dirs) = worktrees(&project, 1);
    let at = &dirs[0];
    let error = &f.json(at, &["up", "--prepared"])["error"];
    assert_eq!(error["code"], "snapshot_failed", "{error}");
    assert!(error["message"].as_str().unwrap().contains("changed migrations/001.sql"), "{error}");
    assert_eq!(f.ok(at, &["snapshot", "list"])["snapshots"], json!([]));
}

fn wait_for_file(child: &mut Child, file: &Path) {
    let until = Instant::now() + Duration::from_secs(30);
    while !file.is_file() {
        if child.try_wait().unwrap().is_some() || Instant::now() >= until {
            let _ = child.kill();
            panic!("builder did not reach {}", file.display());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

const APPLY: &str = r#"
[tasks.apply]
services = ["db"]
inputs = ["migrations/**"]
run = 'D=$(psql "$DATABASE_URL" -Atc "show data_directory"); echo nested-v1 > "$D/applied"; cat "$MIGRATIONS"/*.sql >> "$D/applied"'
"#;

fn nested_project() -> String {
    PROJECT.replace(r#"cat "$MIGRATIONS"/*.sql > "$D/applied""#, r#""$REVIEW_STACK" run apply"#)
}

fn nested_up(f: &Fixture, at: &Path, args: &[&str]) -> Value {
    result(&f.command(at, &["--json", "up"]).args(args).env("REVIEW_STACK", env!("CARGO_BIN_EXE_stack")).output().unwrap())
}

#[test]
fn a_prepared_build_refuses_an_uncovered_nested_task_before_it_runs() {
    let project = nested_project().replace(r#"["migrate"]"#, r#"["migrate", "seed"]"#) + APPLY + r#"
[tasks.seed]
services = ["db"]
inputs = ["stack.toml"]
run = "true"
"#;
    let (f, dirs) = worktrees(&project, 2);
    for (i, at) in dirs.iter().enumerate() {
        if i == 1 {
            f.rewrite_stack(at, &project.replace("run apply", r#"exec --require db -- "$REVIEW_STACK" run apply"#));
        }
        let refused = nested_up(&f, at, &["--prepared"]);
        assert_eq!(refused["error"]["code"], "init_failed", "{refused}");
        let error = refused["error"].to_string();
        for text in ["nested task 'apply'", "stack.toml", "[tasks.migrate] inputs", "list 'apply' in init"] {
            assert!(error.contains(text), "{error}");
        }
        assert!(!f.data_dir(at).join("applied").exists());
        assert_eq!(f.ok(at, &["snapshot", "list"])["snapshots"], json!([]));
        let ordinary = nested_up(&f, at, &[]);
        assert_eq!(ordinary["ok"], true, "{ordinary}");
        assert_eq!(f.applied(at), "nested-v1\nschema v1\n");
    }
}

#[test]
fn an_init_task_cannot_add_its_helper_to_the_key_while_running() {
    let project = nested_project().replace(r#""$REVIEW_STACK" run apply"#, r#"cp stack.toml original
trap 'mv original stack.toml' EXIT
cp expanded stack.toml
"$REVIEW_STACK" run apply"#) + APPLY;
    let (f, dirs) = worktrees(&project, 1);
    let at = &dirs[0];
    let manifest = fs::read_to_string(at.join("stack.toml")).unwrap();
    fs::write(at.join("expanded"), manifest.replace(r#"["migrate"]"#, r#"["migrate", "apply"]"#)).unwrap();
    let refused = nested_up(&f, at, &["--prepared"]);
    assert_eq!(refused["error"]["code"], "init_failed", "{refused}");
    assert!(refused["error"].to_string().contains("changed during preparation"), "{refused}");
    assert_eq!(fs::read_to_string(at.join("stack.toml")).unwrap(), manifest);
    assert!(!f.data_dir(at).join("applied").exists());
}

#[test]
fn a_nested_task_covered_by_the_manifest_or_init_rebuilds_for_its_body() {
    for via_init in [false, true] {
        let project = if via_init {
            nested_project().replace(r#"["migrate"]"#, r#"["migrate", "apply"]"#)
        } else {
            nested_project().replace(r#"["migrations/**"]"#, r#"["migrations/**", "*.toml"]"#)
        } + APPLY;
        let (f, dirs) = worktrees(&project, 3);
        let [a, b, c] = &dirs[..] else { unreachable!() };
        let built = nested_up(&f, a, &["--prepared"]);
        assert_eq!(prepared(&built["data"])["outcome"], "built", "{built}");
        assert_eq!(f.applied(a), "nested-v1\nschema v1\n");
        f.rewrite_stack(b, &project.replace("nested-v1", "nested-v2"));
        let rebuilt = nested_up(&f, b, &["--prepared"]);
        assert_eq!(prepared(&rebuilt["data"])["outcome"], "built", "{rebuilt}");
        assert_eq!(f.applied(b), "nested-v2\nschema v1\n");
        if via_init {
            f.rewrite_stack(c, &project.replace("[tasks.read]", "[tasks.read]\ndescription = 'unrelated change'"));
        }
        assert_eq!(prepared(&f.ok(c, &["up", "--prepared"]))["outcome"], "hit");
        assert_eq!(f.applied(c), f.applied(a));
    }
}

#[test]
fn an_unmodified_bundle_helper_is_covered_until_a_project_overrides_it() {
    let (f, dirs) = worktrees(PROJECT, 2);
    let [a, b] = &dirs[..] else { unreachable!() };
    for at in &dirs {
        fs::create_dir(at.join("team")).unwrap();
        fs::write(at.join("team/bundle.toml"), String::from("[bundle]\nname = 'team'\n") + APPLY).unwrap();
        let mut project = format!("[[use]]\nbundle = 'path:team'\n{}", nested_project());
        if at == b {
            project += &APPLY.replace("[tasks.apply]", "[override.tasks.apply]").replace("nested-v1", "override");
        }
        f.rewrite_stack(at, &project);
        f.compile(at);
    }
    let built = nested_up(&f, a, &["--prepared"]);
    assert_eq!(built["ok"], true, "{built}");
    assert_eq!(f.applied(a), "nested-v1\nschema v1\n");
    let refused = nested_up(&f, b, &["--prepared"]);
    assert_eq!(refused["error"]["code"], "init_failed", "{refused}");
    assert!(refused["error"].to_string().contains("apply"), "{refused}");
    assert!(!f.data_dir(b).join("applied").exists());
}

#[test]
fn a_prepared_build_admits_nested_init_commands_but_not_outside_writers() {
    let stack = PROJECT.replace("cat \"$MIGRATIONS\"/*.sql > \"$D/applied\"", r#"cat "$MIGRATIONS"/*.sql > "$D/applied"
"$REVIEW_STACK" run --up read > nested
"$REVIEW_STACK" exec --up --require db -- sh -c 'test -n "$DATABASE_URL"'
echo "$STACK_PREPARED_INIT" > token
touch "$REVIEW_FIXTURE/mid"
exec "$REVIEW_PYTHON" -c 'import pathlib, os, time
done = pathlib.Path(os.environ["REVIEW_FIXTURE"]) / "release"
parent = os.getppid()
until = time.monotonic() + 30
while not done.exists() and os.getppid() == parent and time.monotonic() < until:
    time.sleep(.02)
raise SystemExit(not done.exists())'"#) + r#"
[tasks.write]
services = ["db"]
run = 'D=$(psql "$DATABASE_URL" -Atc "show data_directory"); echo LOCAL_ROW >> "$D/applied"'
"#;
    let stack = stack.replace(r#"["migrations/**"]"#, r#"["migrations/**", "stack.toml"]"#);
    let (f, dirs) = worktrees(&stack, 2);
    let [a, b] = &dirs[..] else { unreachable!() };
    let mut builder = f.command(a, &["--json", "up", "--prepared"]).env("REVIEW_STACK", env!("CARGO_BIN_EXE_stack"))
        .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    wait_for_file(&mut builder, &f.root.join("mid"));
    let blocked = [
        &["run", "write"][..], &["run", "--up", "write"], &["run", "--up", "--prepared", "write"],
        &["exec", "--", "true"], &["exec", "--up", "--", "true"], &["env"],
        &["up", "--timeout", "1s"], &["up", "--prepared", "--timeout", "1s"], &["restart", "db"], &["down"],
        &["compile"], &["install"], &["snapshot", "save", "during-init"], &["snapshot", "restore", "during-init"],
    ].map(|args| result(&f.command(a, &["--json"]).args(args).output().unwrap()));
    let token = fs::read_to_string(a.join("token")).unwrap();
    let copied = result(&f.command(a, &["--json", "run", "write"]).env("STACK_PREPARED_INIT", token.trim()).output().unwrap());
    let mcp = native::mcp_session(f.command(a, &["mcp"]), a, &[
        ("stack_run", json!({"task":"write"})), ("stack_exec", json!({"command":["true"],"up":true})),
        ("stack_env", json!({})), ("stack_restart", json!({"services":["db"]})), ("stack_down", json!({})),
    ]);
    let status = f.json(a, &["status"]);
    let logs = f.json(a, &["logs", "db"]);
    let other = f.json(b, &["env"]);
    fs::write(f.root.join("release"), "").unwrap();
    let finished = builder.wait_with_output().unwrap();
    for v in blocked.iter().chain(&mcp).chain([&copied]) {
        assert_eq!(v["error"]["code"], "session_busy", "{v}");
        assert_eq!(v["error"]["retryable"], true, "{v}");
    }
    for v in [status, logs, other] {
        assert_eq!(v["ok"], true, "{v}");
    }
    assert_eq!(fs::read_to_string(a.join("nested")).unwrap(), "schema v1\n");
    assert_eq!(prepared(&result(&finished)["data"])["outcome"], "built", "{finished:?}");
    assert_eq!(prepared(&f.ok(b, &["up", "--prepared"]))["outcome"], "hit");
    assert_eq!(f.applied(b), "schema v1\n");
    assert!(f.command(a, &["run", "write"]).status().unwrap().success());
    assert_eq!(f.applied(a), "schema v1\nLOCAL_ROW\n");
}

#[test]
fn an_application_that_depends_on_the_database_cannot_seed_the_snapshot() {
    let project = PROJECT.replace("> \"$D/applied\"", ">> \"$D/applied\"") + r#"
[services.app]
depends_on = ["db"]
setup = 'D=$(psql "$DATABASE_URL" -Atc "show data_directory"); echo APP_ROW >> "$D/applied"'
run = '''exec "$REVIEW_PYTHON" -c 'import os,socket,time; s=socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind(("127.0.0.1", int(os.environ["PORT"]))); s.listen(); time.sleep(600)''''
"#;
    let (f, dirs) = worktrees(&project, 2);
    for (dir, expected) in dirs.iter().zip(["built", "hit"]) {
        let up = f.ok(dir, &["up", "--prepared"]);
        assert_eq!(prepared(&up)["outcome"], expected);
        assert_eq!(f.applied(dir), "schema v1\nAPP_ROW\n");
        assert_eq!(f.ok(dir, &["status"])["healthy"], true);
    }
    assert_eq!(f.tasks_log().lines().count(), 1);
}

fn concurrent(edited: Option<usize>, expected: usize) {
    let (f, dirs) = worktrees(PROJECT, 10);
    if let Some(i) = edited {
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
    assert_ne!(f.json(&dirs[0], &["env"])["error"]["code"], "session_busy");
    let results: Vec<_> = waiters.into_iter().map(wait_up).collect();
    assert_eq!(results.iter().filter(|v| prepared(v)["outcome"] == "built").count(), 1);
    assert_eq!(f.tasks_log().lines().count(), 2);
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
    let stale = f.json(a, &["up", "--prepared"]);
    assert_eq!(stale["error"]["code"], "init_stale", "{stale}");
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
    assert_eq!(mcp(a, "stack_run", json!({"task":"read", "up":true, "replace_stale":true}))["error"]["code"], "usage");
    assert_eq!(mcp(a, "stack_up", json!({"replace_stale":true}))["error"]["code"], "usage");
    assert_eq!(f.json(a, &["up", "--replace-stale"])["error"]["code"], "usage");
    assert_eq!(f.json(a, &["run", "--up", "--replace-stale", "read"])["error"]["code"], "usage");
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
    assert_eq!(kept.len(), 6, "{list}");
    assert!(kept.iter().any(|m| m["name"] == "prepared-mine" && m.get("prepared_key").is_none()));
    assert_eq!(kept.iter().filter(|m| m.get("prepared_key").is_some()).count(), 5);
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
fn a_finished_database_stays_private_while_redis_is_still_in_init() {
    let project = PROJECT.to_owned() + r#"
[services.cache]
preset = "redis"
version = "8"
init = ["warm"]

[tasks.warm]
services = ["cache"]
inputs = ["migrations/**"]
run = 'touch warming; while test ! -f release; do sleep .05; done'

[tasks.write]
services = ["db"]
run = 'D=$(psql "$DATABASE_URL" -Atc "show data_directory"); echo LOCAL_ROW >> "$D/applied"'
"#;
    let (f, dirs) = worktrees(&project, 2);
    let [a, b] = &dirs[..] else { unreachable!() };
    let mut builder = spawn_up(&f, a);
    wait_for_file(&mut builder, &a.join("warming"));
    let status = f.ok(a, &["status"]);
    let edit = result(&f.command(a, &["--json", "run", "--up", "--timeout", "3s", "write"]).output().unwrap());
    fs::write(a.join("release"), "").unwrap();
    assert_eq!(status["init"]["db"], "done", "{status}");
    assert_eq!(status["init"]["cache"], "pending", "{status}");
    assert_eq!(edit["error"]["code"], "session_busy", "{edit}");
    assert_eq!(prepared(&wait_up(builder))["outcome"], "built");
    fs::write(b.join("release"), "").unwrap();
    assert_eq!(prepared(&f.ok(b, &["up", "--prepared"]))["outcome"], "hit");
    assert_eq!(f.applied(b), "schema v1\n");
}

#[test]
fn an_edit_during_readiness_is_used_for_the_completed_prefix_when_seed_fails() {
    let project = PROJECT.replace("init = [\"migrate\"]", "init = [\"migrate\", \"seed\"]") + r#"
[services.barrier]
run = '''exec "$REVIEW_PYTHON" -c 'import os,socket,time; s=socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind(("127.0.0.1", int(os.environ["PORT"]))); s.listen(); time.sleep(300)''''
ready_cmd = "touch waiting-ready; test -f ready"

[tasks.seed]
services = ["db"]
inputs = ["migrations/**"]
run = 'test ! -f fail-seed'
"#;
    let (f, dirs) = worktrees(&project, 1);
    let a = &dirs[0];
    fs::write(a.join("fail-seed"), "").unwrap();
    let mut start = f.command(a, &["--json", "up", "--timeout", "30s"])
        .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    wait_for_file(&mut start, &a.join("waiting-ready"));
    assert!(f.tasks_log().is_empty());
    edit(a);
    fs::write(a.join("ready"), "").unwrap();
    let failed = result(&start.wait_with_output().unwrap());
    assert_eq!(failed["error"]["code"], "init_failed", "{failed}");
    assert_eq!(f.applied(a), "schema v2\n");
    fs::write(a.join("migrations/001.sql"), "schema v1\n").unwrap();
    fs::remove_file(a.join("fail-seed")).unwrap();
    let retry = f.ok(a, &["up"]);
    assert_eq!(retry["init"]["db"]["ran"], json!(["migrate", "seed"]), "{retry}");
    assert_eq!(f.tasks_log().lines().count(), 2);
    assert_eq!(f.applied(a), "schema v1\n");
}

#[test]
fn an_edited_init_definition_cannot_be_recorded_as_the_original_on_retry() {
    let project = PROJECT.replace("init = [\"migrate\"]", r#"init = ["migrate", "seed"]
ready_cmd = "touch waiting-ready; test -f ready""#)
        .replace(r#"cat "$MIGRATIONS"/*.sql > "$D/applied""#, r#"echo body-v1 >> "$D/applied""#) + r#"
[tasks.seed]
services = ["db"]
inputs = ["migrations/**"]
run = 'test ! -f fail-seed'
"#;
    let legacy = project.replace(r#"inputs = ["migrations/**"]"#, "");
    for (project, args) in [(&project, &["up"][..]), (&legacy, &["up"]), (&project, &["up", "--prepared"])] {
        let (f, dirs) = worktrees(project, 1);
        let at = &dirs[0];
        fs::write(at.join("fail-seed"), "").unwrap();
        let mut start = f.command(at, &["--json"]).args(args).args(["--timeout", "30s"])
            .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        wait_for_file(&mut start, &at.join("waiting-ready"));
        assert!(f.tasks_log().is_empty());
        f.rewrite_stack(at, &project.replace("body-v1", "body-v2"));
        fs::write(at.join("ready"), "").unwrap();
        let failed = result(&start.wait_with_output().unwrap());
        assert_eq!(failed["error"]["code"], "init_failed", "{failed}");
        assert!(failed["error"]["message"].as_str().unwrap().contains("definition changed"), "{failed}");
        assert!(failed["error"]["details"].as_array().unwrap().iter().any(|d| d["task"] == "migrate" && d["completed"] == json!([])), "{failed}");
        assert!(f.applied(at).is_empty(), "{failed}");
        assert_eq!(f.ok(at, &["snapshot", "list"])["snapshots"], json!([]));

        f.rewrite_stack(at, project);
        fs::remove_file(at.join("fail-seed")).unwrap();
        let retry = f.ok(at, args);
        assert_eq!(retry["init"]["db"]["ran"], json!(["migrate", "seed"]), "{retry}");
        assert_eq!(f.applied(at), "body-v1\n");
    }
}

#[test]
fn a_task_that_changes_its_inputs_is_never_certified_for_either_version() {
    let project = PROJECT.replace("> \"$D/applied\"", r#"> "$D/applied"
if test -f edit; then echo 'schema v2' > migrations/001.sql; fi"#);
    let (f, dirs) = worktrees(&project, 2);
    for (i, at) in dirs.iter().enumerate() {
        fs::write(at.join("edit"), "").unwrap();
        let failed = f.json(at, &["up"]);
        assert_eq!(failed["error"]["code"], "init_failed", "{failed}");
        assert!(failed["error"]["message"].as_str().unwrap().contains("changed migrations/001.sql"), "{failed}");
        assert_eq!(f.ok(at, &["status"])["init"]["db"], "failed");
        fs::remove_file(at.join("edit")).unwrap();
        if i == 0 {
            fs::write(at.join("migrations/001.sql"), "schema v1\n").unwrap();
        }
        let retry = f.ok(at, &["up"]);
        assert_eq!(retry["init"]["db"]["ran"], json!(["migrate"]), "{retry}");
        assert_eq!(f.applied(at), if i == 0 { "schema v1\n" } else { "schema v2\n" });
    }
    assert_eq!(f.tasks_log().lines().count(), 4);
}

#[test]
fn a_waiter_never_combines_an_old_manifest_with_new_inputs() {
    let project = PROJECT.replace("[env]", "[env]\nLANGUAGE='es'")
        .replace(r#"cat "$MIGRATIONS"/*.sql"#, r#"(echo "$LANGUAGE"; cat "$MIGRATIONS"/*.sql)"#);
    let (f, dirs) = worktrees(&project, 3);
    let [a, b, c] = &dirs[..] else { unreachable!() };
    edit(a);
    let old = f.ok(a, &["up", "--prepared"]);
    assert_eq!(f.applied(a), "es\nschema v2\n");
    let id = f.ok(a, &["snapshot", "list"])["project"]["id"].as_str().unwrap().to_owned();
    let lock = stack::state::FileLock::acquire(&f.sandbox.state().join(format!("snapshots/{id}.lock"))).unwrap();
    let waiting = spawn_up(&f, b);
    let until = Instant::now() + Duration::from_secs(30);
    while stack::state::project_try_lock(&f.sandbox.state(), b).unwrap().is_some() {
        assert!(Instant::now() < until, "waiter did not enter startup");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(f.json(c, &["up", "--prepared", "--timeout", "1s"])["error"]["code"], "timed_out");
    for at in [b, c] {
        f.rewrite_stack(at, &project.replace("='es'", "='en'"));
        edit(at);
    }
    drop(lock);
    let current = wait_up(waiting);
    assert_ne!(prepared(&current)["snapshot"], prepared(&old)["snapshot"]);
    assert_eq!(prepared(&current)["outcome"], "built");
    assert_eq!(f.applied(b), "en\nschema v2\n");
    let control = f.ok(c, &["up", "--prepared"]);
    assert_eq!(prepared(&control)["outcome"], "hit");
    assert_eq!(f.applied(b), f.applied(c));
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
exec "$REVIEW_PYTHON" -c 'import os,socket,time; s=socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind(("127.0.0.1", int(os.environ["PORT"]))); s.listen(); time.sleep(300)'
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

#[test]
fn the_stopped_copy_and_restart_do_not_spend_the_idle_lease() {
    let project = PROJECT.replace("[services.db]", "[services.db]\nsetup='if test -f second; then sleep 3; else touch second; fi'");
    let (f, dirs) = worktrees(&project, 2);
    let [a, b] = &dirs[..] else { unreachable!() };
    let up = f.ok(a, &["up", "--prepared", "--ttl", "1s"]);
    let pid = up["checks"][0]["pid"].as_u64().unwrap() as u32;
    let gc = f.ok(a, &["gc"]);
    assert!(stack::state::pid_alive(pid), "{gc}");
    write_local(&f, a);
    edit(b);
    let read = result(&f.command(b, &["--json", "run", "--up", "--prepared", "--ttl", "1s", "--timeout", "30s", "read"]).output().unwrap());
    assert_eq!(read["data"]["stdout"], "schema v2\n", "{read}");
    assert_eq!(read["data"]["prepared"][0]["prepared"]["outcome"], "built");
    let gc = f.ok(a, &["gc"]);
    assert!(!stack::state::pid_alive(pid), "{gc}");
    assert_eq!(prepared(&f.ok(a, REPLACE))["outcome"], "existing");
    assert_eq!(f.applied(a), "schema v1\nLOCAL_ROW\n");
}

#[test]
fn an_in_flight_prepared_hit_keeps_its_generation_until_the_copy_finishes() {
    let (f, dirs) = worktrees(PROJECT, 3);
    let [a, b, c] = &dirs[..] else { unreachable!() };
    let built = f.ok(a, &["up", "--prepared"]);
    let name = prepared(&built)["snapshot"].as_str().unwrap();
    let busy = stack::state::FileLock::acquire(&f.sandbox.state().join("data.lock")).unwrap();
    let mut reader = spawn_up(&f, b);
    wait_for_file(&mut reader, &f.data_of(b, "db.stack-checkout"));
    let mut remover = f.command(a, &["--json", "snapshot", "rm", name])
        .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert!(remover.try_wait().unwrap().is_none());
    drop(busy);
    assert_eq!(prepared(&wait_up(reader))["outcome"], "hit");
    wait_up(remover);
    assert_eq!(f.applied(b), "schema v1\n");
    assert!(!f.snapshot_dir(name).exists());
    assert_eq!(prepared(&f.ok(c, &["up", "--prepared"]))["outcome"], "built");
    assert_eq!(f.applied(c), f.applied(b));
    assert_eq!(f.tasks_log().lines().count(), 2);
}

#[test]
fn killing_a_prepared_hit_after_claim_before_copy_leaves_retryable_data() {
    let (f, dirs) = worktrees(PROJECT, 2);
    let [a, b] = &dirs[..] else { unreachable!() };
    f.ok(a, &["up", "--prepared"]);
    let pause = stack::state::FileLock::acquire(&f.sandbox.state().join("data.lock")).unwrap();
    let mut reader = spawn_up(&f, b);
    wait_for_file(&mut reader, &f.data_of(b, "db.stack-checkout"));
    assert!(!f.data_dir(b).exists());
    reader.kill().unwrap();
    assert!(!reader.wait().unwrap().success());
    drop(pause);
    assert_eq!(prepared(&f.ok(b, &["up", "--prepared"]))["outcome"], "hit");
    assert_eq!(f.applied(b), "schema v1\n");
    assert_eq!(f.tasks_log().lines().count(), 1);
    assert!(!f.journal(b).exists());
}

#[test]
fn a_named_restore_losing_its_source_while_waiting_keeps_local_data() {
    let (f, dirs) = worktrees(PROJECT, 2);
    let [a, b] = &dirs[..] else { unreachable!() };
    f.ok(a, &["up"]);
    f.ok(a, &["snapshot", "save", "base"]);
    f.ok(b, &["up"]);
    let user_file = f.data_dir(b).join("applied");
    fs::write(&user_file, "keep me\n").unwrap();
    let id = ino(&user_file);
    let lock = stack::init_tasks::run_lock(&f.sandbox.state(), b).unwrap();
    let mut restore = f.command(b, &["--json", "snapshot", "restore", "base"])
        .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(400));
    assert!(restore.try_wait().unwrap().is_none());
    f.ok(a, &["snapshot", "rm", "base"]);
    drop(lock);
    let res = result(&restore.wait_with_output().unwrap());
    assert_eq!(res["error"]["code"], "snapshot_not_found", "{res}");
    assert_eq!(ino(&user_file), id);
    assert_eq!(f.applied(b), "keep me\n");
    assert_eq!(f.ok(b, &["status"])["healthy"], true);
}

#[test]
fn six_variants_visited_twice_build_six_times_and_a_hit_dates_the_build() {
    let (f, dirs) = worktrees(PROJECT, 1);
    let at = &dirs[0];
    let used = |up: &Value| {
        let meta = f.snapshot_dir(prepared(up)["snapshot"].as_str().unwrap()).join("meta.json");
        fs::metadata(meta).unwrap().modified().unwrap()
    };
    let mut visits = Vec::new();
    for variant in (0..6).chain(0..6) {
        fs::write(at.join("migrations/001.sql"), format!("variant {variant}\n")).unwrap();
        let up = f.ok(at, REPLACE);
        assert_eq!(f.applied(at), format!("variant {variant}\n"));
        visits.push((prepared(&up)["outcome"].clone(), used(&up)));
    }
    assert!(visits[..6].iter().all(|v| v.0 == "built") && visits[6..].iter().all(|v| v.0 == "hit"), "{visits:?}");
    assert!(visits.windows(2).all(|v| v[0].1 < v[1].1), "{visits:?}");
    assert_eq!(f.tasks_log().lines().count(), 6);
    f.ok(at, &["down"]);
}

#[test]
fn an_interrupted_prune_discards_abandoned_generations_and_keeps_named_snapshots() {
    let (f, dirs) = worktrees(PROJECT, 2);
    let [a, b] = &dirs[..] else { unreachable!() };
    let first = f.ok(a, &["up", "--prepared"]);
    let key = prepared(&first)["snapshot"].as_str().unwrap();
    f.ok(a, &["snapshot", "save", "prepared-keep"]);
    let path = f.snapshot_dir(key);
    let mut stopped = Command::new("true").spawn().unwrap();
    let id = stopped.id();
    stopped.wait().unwrap();
    let tomb = path.with_file_name(format!(".rm-{key}-{id}-12345"));
    fs::rename(&path, &tomb).unwrap();
    let staging = path.with_file_name(format!(".tmp-{key}-{id}-23456"));
    fs::create_dir(&staging).unwrap();
    fs::write(staging.join("meta.json"), "incomplete").unwrap();
    assert_eq!(prepared(&f.ok(b, &["up", "--prepared"]))["outcome"], "built");
    assert!(!staging.exists() && !tomb.exists());
    assert_eq!(f.applied(b), "schema v1\n");
    assert!(f.snapshot_dir("prepared-keep").exists());
    assert_eq!(f.ok(a, &["snapshot", "list"])["snapshots"].as_array().unwrap().len(), 2);
}

#[test]
fn a_corrupt_prepared_manifest_fails_before_claim_or_replacement_and_can_be_removed() {
    let (f, dirs) = worktrees(PROJECT, 3);
    let [a, b, c] = &dirs[..] else { unreachable!() };
    f.ok(c, &["up"]);
    write_local(&f, c);
    for at in &dirs {
        edit(at);
    }
    let built = f.ok(a, &["up", "--prepared"]);
    let name = prepared(&built)["snapshot"].as_str().unwrap();
    fs::write(f.snapshot_dir(name).join("manifest.json"), b"not an index").unwrap();
    for at in [b, c] {
        let error = f.json(at, REPLACE);
        assert_eq!(error["error"]["code"], "snapshot_invalid", "{error}");
    }
    assert!(!f.data_dir(b).exists() && !f.data_of(b, "db.stack-checkout").exists());
    assert_eq!(f.applied(c), "schema v1\nLOCAL_ROW\n");
    assert_eq!(f.ok(c, &["status"])["healthy"], true);
    f.ok(a, &["snapshot", "rm", name]);
    assert_eq!(prepared(&f.ok(b, &["up", "--prepared"]))["outcome"], "built");
    assert_eq!(f.applied(b), "schema v2\n");
}

#[test]
fn two_starts_in_one_checkout_build_once_and_only_purge_discards_current_edits() {
    let (f, dirs) = worktrees(PROJECT, 1);
    let a = &dirs[0];
    let children = [spawn_up(&f, a), spawn_up(&f, a)];
    let mut up = children.map(|child| {
        let result = result(&child.wait_with_output().unwrap());
        if result["error"]["code"] == "session_busy" {
            return None;
        }
        assert_eq!(result["ok"], true, "{result}");
        Some(result["data"].clone())
    });
    for item in &mut up {
        item.get_or_insert_with(|| f.ok(a, &["up", "--prepared"]));
    }
    let [Some(first), Some(second)] = &up else { unreachable!() };
    let mut outcomes = [first, second].map(|v| prepared(v)["outcome"].as_str().unwrap());
    outcomes.sort();
    assert_eq!(outcomes, ["built", "existing"]);
    assert_eq!(first["checks"][0]["pid"], second["checks"][0]["pid"]);
    write_local(&f, a);
    f.ok(a, &["down"]);
    assert_eq!(prepared(&f.ok(a, REPLACE))["outcome"], "existing");
    assert_eq!(f.applied(a), "schema v1\nLOCAL_ROW\n");
    f.ok(a, &["down", "--purge"]);
    assert_eq!(prepared(&f.ok(a, &["up", "--prepared"]))["outcome"], "hit");
    assert_eq!(f.applied(a), "schema v1\n");
    assert_eq!(f.tasks_log().lines().count(), 1);
}

#[test]
fn an_emptied_cache_cannot_authorize_replacing_current_postgres_rows() {
    let project = PROJECT.to_owned() + CACHE;
    let (f, dirs) = worktrees(&project, 3);
    let [miss, stale, hit] = &dirs[..] else { unreachable!() };
    for at in &dirs {
        f.ok(at, &["up"]);
        f.ok(at, &["down"]);
        write_local(&f, at);
        f.rewrite_stack(at, &project.replace("echo v1", "echo v2"));
    }
    for at in [miss, stale, hit] {
        let db = ino(&f.data_dir(at));
        if at == stale {
            let up = f.ok(at, REPLACE);
            assert_eq!(prepared(&up)["outcome"], "built", "{up}");
            assert_eq!(prepared(&up)["replaced_stale"], true);
            assert_eq!(f.applied(at), "schema v1\n");
            continue;
        }
        let cache = f.data_of(at, "cache");
        let before = ino(&cache);
        for entry in fs::read_dir(&cache).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() { fs::remove_dir_all(path).unwrap(); } else { fs::remove_file(path).unwrap(); }
        }
        assert_eq!(ino(&cache), before);
        let up = f.ok(at, REPLACE);
        assert_eq!(prepared(&up)["outcome"], "existing", "{up}");
        assert_eq!(up["init"]["cache"]["ran"], json!(["warm"]));
        assert_eq!(ino(&f.data_dir(at)), db);
        assert_eq!(f.applied(at), "schema v1\nLOCAL_ROW\n");
        assert!(f.data_dir(at).join("local").is_file());
    }
}

#[test]
fn a_missing_cache_does_not_authorize_replacing_an_existing_database() {
    let project = PROJECT.to_owned() + "\n[services.cache]\npreset = 'redis'\nversion = '8'\n";
    let (f, dirs) = worktrees(&project, 2);
    let [a, b] = &dirs[..] else { unreachable!() };
    f.ok(a, &["up", "--prepared"]);
    f.ok(b, &["up"]);
    f.ok(b, &["down"]);
    write_local(&f, b);
    let before = ino(&f.data_dir(b));
    fs::remove_dir_all(f.data_of(b, "cache")).unwrap();
    assert_eq!(prepared(&f.ok(b, REPLACE))["outcome"], "existing");
    assert_eq!(ino(&f.data_dir(b)), before);
    assert_eq!(f.applied(b), "schema v1\nLOCAL_ROW\n");
    assert!(f.data_of(b, "cache").is_dir());
    assert_eq!(f.ok(b, &["snapshot", "list"])["snapshots"].as_array().unwrap().len(), 1);
}

/// The same sandbox, pins and project with a pre-inputs binary.
fn previous(f: &Fixture, dir: &Path, args: &[&str]) -> Value {
    let base = std::env::var_os("STACK_LEGACY_BINARY").expect("provide ff599415 binary");
    let same = f.command(dir, &["--json"]);
    let mut cmd = Command::new(base);
    cmd.env_clear().args(same.get_args()).args(args);
    for (k, v) in same.get_envs() {
        if let Some(v) = v {
            cmd.env(k, v);
        }
    }
    result(&cmd.output().unwrap())
}

#[test]
#[ignore = "set STACK_LEGACY_BINARY to a stack binary from ff599415"]
fn legacy_sessions_and_snapshots_from_ff599415_are_reused() {
    let (f, dirs) = worktrees(STACK, 3);
    let [a, b, c] = &dirs[..] else { unreachable!() };
    let old_up = previous(&f, a, &["up"]);
    assert_eq!(old_up["ok"], true, "{old_up}");
    let new_up = f.ok(a, &["up"]);
    assert!(old_up["data"]["checks"][0]["pid"].is_number());
    assert_eq!(new_up["checks"][0]["pid"], old_up["data"]["checks"][0]["pid"]);
    assert_eq!(new_up["session"], old_up["data"]["session"]);
    assert_eq!(new_up["init"]["db"]["status"], "done");
    assert_eq!(f.tasks_log().lines().count(), 2);
    let saved = previous(&f, a, &["snapshot", "save", "legacy"]);
    assert_eq!(saved["ok"], true, "{saved}");
    let hit = f.ok(b, &["up", "--from-snapshot", "legacy"]);
    assert_eq!(hit["init"]["db"]["status"], "done");
    assert_eq!(f.applied(b), "migrate\nseed\n");
    fs::write(f.data_dir(b).join("applied"), "local\n").unwrap();
    f.ok(b, &["snapshot", "restore", "legacy"]);
    assert_eq!(f.applied(b), "migrate\nseed\n");
    assert_eq!(f.tasks_log().lines().count(), 2);
    fs::write(f.root.join("fail-seed"), "").unwrap();
    let failure = previous(&f, c, &["up"]);
    assert_eq!(failure["error"]["code"], "init_failed", "{failure}");
    fs::remove_file(f.root.join("fail-seed")).unwrap();
    let resumed = f.ok(c, &["up"]);
    assert_eq!(resumed["init"]["db"]["ran"], json!(["seed"]));
    assert_eq!(resumed["init"]["db"]["resumed_after"], json!(["migrate"]));
    assert_eq!(f.tasks_log().lines().count(), 4);
    assert_eq!(f.applied(c), "migrate\nseed\n");
}

#[test]
fn a_hit_rechecks_the_generation_after_waiting_to_record_the_claim() {
    let (f, dirs) = worktrees(PROJECT, 3);
    let [a, b, c] = &dirs[..] else { unreachable!() };
    let first = f.ok(a, &["up", "--prepared"]);
    let pause = stack::state::FileLock::acquire(&f.sandbox.state().join("data.lock")).unwrap();
    let mut reader = spawn_up(&f, b);
    wait_for_file(&mut reader, &f.data_of(b, "db.stack-checkout"));
    edit(b);
    drop(pause);
    let next = wait_up(reader);
    assert_eq!(prepared(&next)["outcome"], "built");
    assert_ne!(prepared(&next)["snapshot"], prepared(&first)["snapshot"]);
    assert_eq!(f.applied(b), "schema v2\n");
    edit(c);
    assert_eq!(prepared(&f.ok(c, &["up", "--prepared"]))["outcome"], "hit");
    assert_eq!(f.applied(c), f.applied(b));
}

#[test]
fn reverting_an_edit_while_a_replacement_hit_waits_keeps_local_rows() {
    let (f, dirs) = worktrees(PROJECT, 2);
    let [a, b] = &dirs[..] else { unreachable!() };
    edit(a);
    f.ok(a, &["up", "--prepared"]);
    let before = f.ok(b, &["up"]);
    let pid = before["checks"][0]["pid"].as_u64().unwrap() as u32;
    let inode = ino(&f.data_dir(b));
    write_local(&f, b);
    edit(b);
    let pause = stack::state::FileLock::acquire(&f.sandbox.state().join("data.lock")).unwrap();
    let mut reader = f.command(b, &["--json"]).args(REPLACE).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    while stack::state::pid_alive(pid) && Instant::now() < until {
        assert!(reader.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(10));
    }
    let stopped = !stack::state::pid_alive(pid);
    fs::write(b.join("migrations/001.sql"), "schema v1\n").unwrap();
    drop(pause);
    let up = wait_up(reader);
    assert!(stopped, "did not reach the stopped replacement");
    assert_eq!(prepared(&up)["outcome"], "existing");
    assert_eq!(ino(&f.data_dir(b)), inode);
    assert_eq!(f.applied(b), "schema v1\nLOCAL_ROW\n");
}

#[test]
fn a_failed_replacement_discards_scratch_data_on_recovery_and_retries_from_empty() {
    let project = PROJECT.replace("cat \"$MIGRATIONS\"", r#"test ! -e "$D/local"
if test -f fail; then touch "$D/local"; exit 1; fi
cat "$MIGRATIONS""#);
    let (f, dirs) = worktrees(&project, 1);
    let a = &dirs[0];
    f.ok(a, &["up"]);
    write_local(&f, a);
    let inode = ino(&f.data_dir(a));
    edit(a);
    fs::write(a.join("fail"), "").unwrap();
    let failed = f.json(a, REPLACE);
    assert_eq!(failed["error"]["code"], "init_failed", "{failed}");
    assert!(failed["error"]["hint"].as_str().unwrap().contains("original data is intact"), "{failed}");
    assert_eq!(ino(&f.data_dir(a)), inode);
    assert_eq!(f.applied(a), "schema v1\nLOCAL_ROW\n");
    assert_eq!(f.ok(a, &["snapshot", "list"])["snapshots"], json!([]));
    fs::remove_file(a.join("fail")).unwrap();
    let read = result(&f.command(a, &["--json", "run", "--up", "--prepared", "--replace-stale", "read"]).output().unwrap());
    assert_eq!(read["data"]["stdout"], "schema v2\n", "{read}");
    assert_eq!(f.tasks_log().lines().count(), 3);
}

#[test]
fn gc_removes_a_deleted_checkouts_failed_stage_after_stopping_its_database() {
    let project = PROJECT.replace("set -eu", "set -eu\ntest ! -e fail");
    let (f, dirs) = worktrees(&project, 2);
    let [repo, at] = &dirs[..] else { unreachable!() };
    f.ok(at, &["up"]);
    write_local(&f, at);
    edit(at);
    fs::write(at.join("fail"), "").unwrap();
    assert_eq!(f.json(at, REPLACE)["error"]["code"], "init_failed");
    let pending = f.sandbox.state().join("init").join(format!("{}.staging.json", stack::state::project_key(at)));
    let record: Value = serde_json::from_slice(&fs::read(&pending).unwrap()).unwrap();
    let stage = PathBuf::from(record["dir"].as_str().unwrap());
    let session: Value = serde_json::from_slice(&fs::read(at.join(".stack/session.json")).unwrap()).unwrap();
    let pid = session["services"]["db"]["pid"].as_u64().unwrap() as u32;
    assert!(stage.is_dir() && stack::state::pid_alive(pid));
    git(repo, &["worktree", "remove", "--force", at.to_str().unwrap()]);
    let gc = f.ok(repo, &["gc", "--reclaim-data"]);
    assert!(!stack::state::pid_alive(pid), "{gc}");
    assert!(!pending.exists() && !stage.exists() && !f.data_dir(at).exists(), "{gc}");
    assert_eq!(f.ok(repo, &["gc", "--reclaim-data"])["reclaimed"], json!([]));
}

#[test]
fn purge_and_gc_remove_only_the_copies_of_a_restore_killed_while_copying() {
    use std::os::unix::fs::PermissionsExt;
    let (f, dirs) = worktrees(PROJECT, 4);
    let killed = |at: &Path| {
        f.ok(at, &["up"]);
        f.ok(at, &["down"]);
        let target = f.data_dir(at).canonicalize().unwrap();
        let fresh = target.with_file_name(".db.stack-restore-99-1");
        fs::create_dir_all(fresh.join("part")).unwrap();
        fs::write(fresh.join("part/applied"), "partial").unwrap();
        let journal = json!({
            "snapshot": "x", "phase": "swapping", "token": "t", "markers": {},
            "swaps": [{ "service": "db", "dir": f.data_dir(at), "target": target, "fresh": fresh, "aside": target.with_file_name(".db.stack-old-99-1"), "old": ino(&target), "new": ino(&fresh) }],
        });
        fs::write(f.journal(at), journal.to_string()).unwrap();
        fresh
    };
    let delete = |at: &Path| git(&dirs[0], &["worktree", "remove", "--force", at.to_str().unwrap()]);
    let substitute = |fresh: &Path| {
        fs::rename(fresh, fresh.with_file_name("moved")).unwrap();
        fs::create_dir(fresh).unwrap();
        fs::write(fresh.join("only-copy"), "important").unwrap();
    };
    let gone = |at: &Path, fresh: &Path| !fresh.exists() && !f.data_dir(at).exists() && !f.journal(at).exists();

    let fresh = killed(&dirs[1]);
    f.ok(&dirs[0], &["gc", "--reclaim-data"]);
    assert!(fresh.exists() && f.journal(&dirs[1]).exists(), "a present checkout's restore is its own to finish");
    f.ok(&dirs[1], &["down", "--purge"]);
    assert!(gone(&dirs[1], &fresh));

    let fresh = killed(&dirs[1]);
    substitute(&fresh);
    let purge = f.ok(&dirs[1], &["down", "--purge"])["purge"].take();
    assert!(purge["complete"] == false && purge["data"].as_array().unwrap().iter().any(|d| d["kept"] == true && d["dir"] == json!(fresh)), "{purge}");
    assert!(fresh.join("only-copy").exists() && !f.data_dir(&dirs[1]).exists() && !f.journal(&dirs[1]).exists());

    let fresh = killed(&dirs[2]);
    let mode = |mode| fs::set_permissions(fresh.join("part"), fs::Permissions::from_mode(mode)).unwrap();
    mode(0o555);
    delete(&dirs[2]);
    let kept = f.ok(&dirs[0], &["gc", "--reclaim-data"]);
    assert!(kept.to_string().contains("removing the copy at"), "{kept}");
    assert!(fresh.exists() && f.data_dir(&dirs[2]).exists() && f.journal(&dirs[2]).exists());
    mode(0o755);
    f.ok(&dirs[0], &["gc", "--reclaim-data"]);
    assert!(gone(&dirs[2], &fresh));

    let fresh = killed(&dirs[3]);
    substitute(&fresh);
    delete(&dirs[3]);
    let left = f.ok(&dirs[0], &["gc"]);
    assert!(left.to_string().contains("left_in_place"), "{left}");
    assert!(fresh.join("only-copy").exists() && f.data_dir(&dirs[3]).exists() && !f.journal(&dirs[3]).exists());
}

#[test]
fn a_build_cannot_require_an_application_before_the_copy() {
    let app = "\n[services.app]\nrun='exit 1'\n";
    for project in [
        PROJECT.replace("version = \"17\"", "version = \"17\"\ndepends_on = [\"app\"]") + app,
        PROJECT.replacen("services = [\"db\"]", "services = [\"db\", \"app\"]", 1) + app,
    ] {
        let (f, dirs) = worktrees(&project, 1);
        let a = &dirs[0];
        let error = f.json(a, &["up", "--prepared"]);
        assert_eq!(error["error"]["code"], "snapshot_unsupported", "{error}");
        assert!(error["error"]["message"].as_str().unwrap().contains("app"));
        assert!(!f.data_dir(a).exists() && f.tasks_log().is_empty());
    }
}

#[test]
fn ordinary_commands_only_warn_for_required_services_and_reinit_keeps_rows() {
    let project = PROJECT.to_owned() + "\n[tasks.unit]\nservices=[]\nrun='echo ok'\n";
    let (f, dirs) = worktrees(&project, 1);
    let a = &dirs[0];
    f.ok(a, &["up", "--prepared"]);
    write_local(&f, a);
    let row = f.data_dir(a).join("local");
    let inode = ino(&row);
    edit(a);
    for args in [&["run", "unit"][..], &["run", "--up", "unit"], &["exec", "--", "true"], &["exec", "--up", "--", "true"]] {
        let out = f.command(a, &["--json"]).args(args).output().unwrap();
        let v = result(&out);
        assert!(out.status.success(), "{v}");
        assert!(!v["data"]["warnings"].to_string().contains("stale"), "{v}");
        assert!(!String::from_utf8_lossy(&out.stderr).contains("stale"));
    }
    let refused = result(&f.command(a, &["--json", "run", "--up", "--prepared", "unit"]).output().unwrap());
    assert_eq!(refused["error"]["code"], "init_stale");
    let mcp = native::mcp_session(f.command(a, &["mcp"]), a, &[
        ("stack_run", json!({"task":"read", "up":true})),
        ("stack_exec", json!({"command":["true"], "require":["db"]})),
    ]);
    for v in mcp {
        assert!(v["data"]["warnings"].to_string().contains("stack up --reinit db"), "{v}");
    }
    f.ok(a, &["up", "--reinit", "db"]);
    assert_eq!(prepared(&f.ok(a, REPLACE))["outcome"], "existing");
    assert_eq!(f.applied(a), "schema v2\n");
    assert_eq!(ino(&row), inode);
    assert_eq!(f.tasks_log().lines().count(), 2);
}

#[test]
fn prepared_setup_guards_the_checkout_before_registration() {
    let project = PROJECT.replace("[services.db]", r#"[services.db]
setup = '''
touch starting
exec "$REVIEW_PYTHON" -c 'import pathlib, time
until = time.monotonic() + 20
while not pathlib.Path("release").exists() and time.monotonic() < until: time.sleep(.02)
raise SystemExit(not pathlib.Path("release").exists())'
'''"#);
    let (f, dirs) = worktrees(&project, 1);
    let a = &dirs[0];
    let mut builder = spawn_up(&f, a);
    wait_for_file(&mut builder, &a.join("starting"));
    let results = [
        &["run", "--up", "--timeout", "1s", "read"][..], &["exec", "--timeout", "1s", "--", "true"],
        &["env"], &["compile", "--reassign-ports"], &["restart", "db"], &["down", "--purge"],
    ].map(|args| result(&f.command(a, &["--json"]).args(args).output().unwrap()));
    fs::write(a.join("release"), "").unwrap();
    assert_eq!(prepared(&wait_up(builder))["outcome"], "built");
    for result in results {
        assert_eq!(result["error"]["code"], "session_busy", "{result}");
    }
    assert_eq!(f.applied(a), "schema v1\n");
}

#[test]
fn a_waiter_rechecks_a_changed_lock_before_restoring_a_hit() {
    let (f, dirs) = worktrees(PROJECT, 2);
    let [a, b] = &dirs[..] else { unreachable!() };
    let built = f.ok(a, &["up", "--prepared"]);
    let pause = stack::state::FileLock::acquire(&f.sandbox.state().join("data.lock")).unwrap();
    let mut reader = spawn_up(&f, b);
    wait_for_file(&mut reader, &f.data_of(b, "db.stack-checkout"));
    let lock = b.join("stack.lock");
    let original = fs::read(&lock).unwrap();
    fs::write(&lock, "this is not a valid lockfile").unwrap();
    drop(pause);
    let out = reader.wait_with_output().unwrap();
    let err = result(&out);
    assert!(!out.status.success() && err["error"]["code"] == "lock_invalid", "{err}");
    assert!(!f.data_dir(b).exists() && !f.journal(b).exists());
    fs::write(&lock, original).unwrap();
    let up = f.ok(b, &["up", "--prepared"]);
    assert_eq!(prepared(&up)["outcome"], "hit");
    assert_eq!(prepared(&up)["snapshot"], prepared(&built)["snapshot"]);
}

#[test]
fn stopped_copy_failure_does_not_expose_an_unverified_session_to_older_stack() {
    let project = PROJECT.replace("cat \"$MIGRATIONS\"", "ln -s applied \"$D/link\"\ncat \"$MIGRATIONS\"");
    let (f, dirs) = worktrees(&project, 1);
    let at = &dirs[0];
    let failed = f.json(at, &["up", "--prepared"]);
    assert_eq!(failed["error"]["code"], "snapshot_unsupported", "{failed}");
    let status = f.json(at, &["status"]);
    let restart = f.json(at, &["restart", "db", "--timeout", "6s"]);
    f.ok(at, &["down"]);
    let session = &status["data"]["session"];
    assert_eq!(session["services"]["db"]["verified_at"], 0);
    assert_eq!(restart["error"]["code"], "session_stale");
    assert!(session["config_digest"].as_str().unwrap().starts_with("partial:"), "{session}");
}

#[test]
fn a_waiter_whose_inputs_went_back_ignores_a_damaged_snapshot_it_no_longer_needs() {
    let (f, dirs) = worktrees(PROJECT, 2);
    let [a, b] = &dirs[..] else { unreachable!() };
    edit(a);
    let old = f.ok(a, &["up", "--prepared"]);
    let name = prepared(&old)["snapshot"].as_str().unwrap();
    f.ok(b, &["up"]);
    write_local(&f, b);
    edit(b);
    let id = f.ok(a, &["snapshot", "list"])["project"]["id"].as_str().unwrap().to_owned();
    fs::write(f.snapshot_dir(name).join("manifest.json"), b"not an index").unwrap();
    let lock = stack::state::FileLock::acquire(&f.sandbox.state().join(format!("snapshots/{id}.lock"))).unwrap();
    let mut waiting = f.command(b, &["--json"]).args(REPLACE).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while stack::state::project_try_lock(&f.sandbox.state(), b).unwrap().is_some() {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(450));
    assert!(waiting.try_wait().unwrap().is_none());
    fs::write(b.join("migrations/001.sql"), "schema v1\n").unwrap();
    drop(lock);
    let v = result(&waiting.wait_with_output().unwrap());
    assert_eq!(f.applied(b), "schema v1\nLOCAL_ROW\n");
    let retry = f.ok(b, REPLACE);
    f.ok(a, &["down"]);
    f.ok(b, &["down"]);
    assert_eq!(prepared(&retry)["outcome"], "existing");
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(prepared(&v["data"])["outcome"], "existing");
}

#[test]
fn run_up_ignores_the_unusable_data_path_of_a_service_the_task_does_not_need() {
    let manifest = PROJECT.to_owned() + "\n[services.cache]\npreset='redis'\nversion='8'\n";
    let (f, dirs) = worktrees(&manifest, 1);
    let b = &dirs[0];
    let cache = f.data_of(b, "cache");
    fs::create_dir_all(cache.parent().unwrap()).unwrap();
    let old = f.root.join("home/.local/state/mise/oldcache");
    fs::create_dir_all(&old).unwrap();
    std::os::unix::fs::symlink(&old, &cache).unwrap();
    let v = result(&f.command(b, &["--json", "run", "--up", "read"]).output().unwrap());
    f.ok(b, &["down"]);
    assert_eq!(v["data"]["stdout"], "schema v1\n", "{v}");
}

#[test]
fn a_prepared_run_covers_every_service_after_a_partial_start() {
    let manifest = PROJECT.to_owned() + CACHE + "\n[tasks.none]\nservices=[]\nrun='echo ran'\n";
    let (f, dirs) = worktrees(&manifest, 1);
    let b = &dirs[0];
    let run = |args: &[&str]| result(&f.command(b, &["--json", "run", "--up"]).args(args).output().unwrap());
    assert_eq!(run(&["read"])["data"]["stdout"], "schema v1\n");
    let prepared = run(&["--prepared", "none"]);
    assert_eq!(prepared["data"]["stdout"], "ran\n", "{prepared}");
    assert_eq!(f.ok(b, &["status"])["healthy"], true);
    assert_eq!(fs::read_to_string(b.join("cache-inits")).unwrap(), "v1\n");
    f.rewrite_stack(b, &manifest.replace("echo v1", "echo v2"));
    let stale = run(&["--prepared", "read"]);
    let replaced = run(&["--prepared", "--replace-stale", "read"]);
    f.ok(b, &["down"]);
    assert_eq!(stale["error"]["code"], "init_stale", "{stale}");
    assert_eq!(replaced["data"]["stdout"], "schema v1\n", "{replaced}");
}

#[test]
fn a_restore_that_cannot_make_its_first_copy_reports_every_service_unchanged() {
    use std::os::unix::fs::PermissionsExt;
    let (f, dirs) = worktrees(&(PROJECT.to_owned() + CACHE), 1);
    let b = &dirs[0];
    f.ok(b, &["up"]);
    f.ok(b, &["snapshot", "save", "before"]);
    f.ok(b, &["down"]);
    write_local(&f, b);
    let parent = f.data_dir(b).parent().unwrap().to_owned();
    let initial = fs::metadata(&parent).unwrap().permissions();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o555)).unwrap();
    let failed = f.json(b, &["snapshot", "restore", "before"]);
    fs::set_permissions(&parent, initial).unwrap();
    assert_eq!(f.applied(b), "schema v1\nLOCAL_ROW\n");
    assert_eq!(failed["error"]["code"], "snapshot_failed", "{failed}");
    let details = failed["error"]["details"].as_array().unwrap();
    let services = details.iter().find_map(|d| d["services"].as_array()).unwrap();
    assert_eq!(services.len(), 2, "{failed}");
    assert!(services.iter().all(|s| s["outcome"] == "unchanged"), "{failed}");
}

#[test]
fn a_prepared_run_initializes_a_stopped_service_whose_directory_was_emptied() {
    let project = PROJECT.to_owned() + CACHE;
    let (f, dirs) = worktrees(&project, 1);
    let b = &dirs[0];
    f.ok(b, &["up"]);
    f.ok(b, &["down"]);
    write_local(&f, b);
    f.rewrite_stack(b, &project.replace("echo v1", "echo v2"));
    let cache = f.data_of(b, "cache");
    let before = ino(&cache);
    for entry in fs::read_dir(&cache).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            fs::remove_dir_all(path).unwrap();
        } else {
            fs::remove_file(path).unwrap();
        }
    }
    assert_eq!(ino(&cache), before);
    let run = |args: &[&str]| result(&f.command(b, &["--json", "run", "--up"]).args(args).output().unwrap());
    assert_eq!(run(&["read"])["data"]["stdout"], "schema v1\nLOCAL_ROW\n");
    let prepared = run(&["--prepared", "read"]);
    let plain = f.ok(b, &["up", "--prepared"]);
    f.ok(b, &["down"]);
    assert_eq!(f.applied(b), "schema v1\nLOCAL_ROW\n");
    assert_eq!(prepared["data"]["stdout"], "schema v1\nLOCAL_ROW\n", "{prepared} direct up={}", plain["init"]);
}

#[test]
fn a_prepared_start_that_starts_over_keeps_the_lease_and_labels() {
    let (f, dirs) = worktrees(PROJECT, 1);
    let b = &dirs[0];
    let pid = std::process::id().to_string();
    f.ok(b, &["up", "--ttl", "66m", "--owner-pid", &pid, "--label", "lane=review"]);
    write_local(&f, b);
    let initial = f.ok(b, &["status"])["session"].clone();
    f.rewrite_stack(b, &PROJECT.replace("[env]", "[env]\nRESTART='yes'"));
    edit(b);
    let id = f.ok(b, &["snapshot", "list"])["project"]["id"].as_str().unwrap().to_owned();
    let lock = stack::state::FileLock::acquire(&f.sandbox.state().join(format!("snapshots/{id}.lock"))).unwrap();
    let mut waiting = f
        .command(b, &["--json", "run", "--up", "--prepared", "--replace-stale", "--timeout", "10s", "read"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let until = Instant::now() + Duration::from_secs(6);
    let session_path = b.join(".stack/session.json");
    while session_path.exists() && Instant::now() < until {
        if waiting.try_wait().unwrap().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    let stopped = !session_path.exists();
    std::thread::sleep(Duration::from_millis(100));
    fs::write(b.join("migrations/001.sql"), "schema v1\n").unwrap();
    drop(lock);
    let run = result(&waiting.wait_with_output().unwrap());
    let after = f.json(b, &["status"])["data"]["session"].clone();
    f.ok(b, &["down"]);
    assert!(stopped, "did not reach restart {run}");
    assert_eq!(run["data"]["stdout"], "schema v1\nLOCAL_ROW\n", "{run}");
    let keep = |v: &Value| json!([v["labels"], v["lease"]["owner_pid"], v["lease"]["ttl_secs"]]);
    assert_eq!(keep(&after), keep(&initial), "{run}");
}

#[test]
fn a_prepared_start_that_starts_over_keeps_its_deadline() {
    let (f, dirs) = worktrees(PROJECT, 3);
    let [a, b, c] = &dirs[..] else { unreachable!() };
    f.ok(a, &["up", "--prepared"]);
    edit(c);
    let second = f.ok(c, &["up", "--prepared"]);
    let name = prepared(&second)["snapshot"].as_str().unwrap();
    let meta: Value = serde_json::from_slice(&fs::read(f.snapshot_dir(name).join("meta.json")).unwrap()).unwrap();
    let key = meta["prepared_key"].as_str().unwrap();
    let id = meta["project"].as_str().unwrap();
    f.ok(c, &["snapshot", "rm", name]);
    let lock = stack::state::FileLock::acquire(&f.sandbox.state().join(format!("snapshots/{id}-{}.lock", &key[..2]))).unwrap();
    let claim = stack::state::FileLock::acquire(&f.sandbox.state().join("data.lock")).unwrap();
    let start = Instant::now();
    let mut child =
        f.command(b, &["--json", "up", "--prepared", "--timeout", "2s"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    wait_for_file(&mut child, &f.data_of(b, "db.stack-checkout"));
    edit(b);
    std::thread::sleep(Duration::from_millis(1100));
    drop(claim);
    let reply = result(&child.wait_with_output().unwrap());
    let elapsed = start.elapsed();
    drop(lock);
    f.ok(a, &["down"]);
    f.ok(c, &["down"]);
    f.ok(b, &["down"]);
    assert_eq!(reply["error"]["code"], "timed_out", "{reply}");
    assert!(elapsed < Duration::from_millis(2850), "{elapsed:?} {reply}");
    assert!(!f.data_dir(b).exists() && !f.journal(b).exists());
}

#[test]
fn an_edit_is_noticed_when_every_target_is_already_there() {
    let project = PROJECT.replace("init = [\"migrate\"]", "setup = 'echo old > used'");
    let (f, dirs) = worktrees(&project, 2);
    let [a, b] = &dirs[..] else { unreachable!() };
    let built = f.ok(a, &["up", "--prepared"]);
    assert_eq!(prepared(&built)["outcome"], "built");
    f.ok(b, &["install"]);
    let id = f.ok(a, &["snapshot", "list"])["project"]["id"].as_str().unwrap().to_owned();
    let lock = stack::state::FileLock::acquire(&f.sandbox.state().join(format!("snapshots/{id}.lock"))).unwrap();
    let mut waiting = spawn_up(&f, b);
    let until = Instant::now() + Duration::from_secs(5);
    while stack::state::project_try_lock(&f.sandbox.state(), b).unwrap().is_some() {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(450));
    assert!(waiting.try_wait().unwrap().is_none());
    fs::create_dir_all(f.data_dir(b)).unwrap();
    f.rewrite_stack(b, &project.replace("echo old", "echo new"));
    drop(lock);
    let up = wait_up(waiting);
    let used = fs::read_to_string(b.join("used")).unwrap();
    let status = f.json(b, &["status"]);
    f.ok(a, &["down"]);
    f.ok(b, &["down"]);
    assert_eq!(
        used,
        "new\n",
        "stale={} prepared={} restore={}",
        status["data"]["stale"],
        prepared(&up),
        up["steps"].as_array().unwrap().iter().find(|s| s["step"] == "restore_snapshot").unwrap_or(&Value::Null)
    );
    assert_eq!(status["data"]["healthy"], true);
    assert_eq!(prepared(&up)["outcome"], "existing");
}

#[test]
fn a_failed_replacement_marks_the_services_it_stopped_as_unverified() {
    use std::os::unix::fs::PermissionsExt;
    let (f, dirs) = worktrees(PROJECT, 2);
    let [a, b] = &dirs[..] else { unreachable!() };
    edit(a);
    f.ok(a, &["up", "--prepared"]);
    let up = f.ok(b, &["up"]);
    let pid = up["checks"][0]["pid"].as_u64().unwrap() as u32;
    write_local(&f, b);
    edit(b);
    let parent = f.data_dir(b).parent().unwrap().to_owned();
    let initial = fs::metadata(&parent).unwrap().permissions();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o555)).unwrap();
    let failed = f.json(b, REPLACE);
    fs::set_permissions(&parent, initial).unwrap();
    let stopped = !stack::state::pid_alive(pid);
    let session = f.json(b, &["status"])["data"]["session"].clone();
    let restarted = f.json(b, &["restart", "db", "--timeout", "6s"]);
    f.ok(a, &["down"]);
    f.ok(b, &["down"]);
    assert_eq!(failed["error"]["code"], "snapshot_failed", "{failed}");
    assert_eq!(f.applied(b), "schema v1\nLOCAL_ROW\n");
    assert!(stopped, "{failed}");
    assert_eq!(
        session["services"]["db"]["verified_at"], 0,
        "restart ok={} digest={} failed={}",
        restarted["ok"], session["config_digest"], failed
    );
    assert_eq!(restarted["error"]["code"], "session_stale", "{restarted}");
    assert!(session["config_digest"].as_str().unwrap().starts_with("partial:"));
}

#[test]
fn a_replacement_that_times_out_after_stopping_says_so_and_can_be_retried() {
    let (f, dirs) = worktrees(PROJECT, 2);
    let [a, b] = &dirs[..] else { unreachable!() };
    edit(a);
    f.ok(a, &["up", "--prepared"]);
    let initial = f.ok(b, &["up", "--label", "lane=timeout", "--ttl", "66m"]);
    let pid = initial["checks"][0]["pid"].as_u64().unwrap() as u32;
    write_local(&f, b);
    edit(b);
    let lock = stack::state::FileLock::acquire(&f.sandbox.state().join("data.lock")).unwrap();
    let failed = f.json(b, &["up", "--prepared", "--replace-stale", "--timeout", "2s"]);
    drop(lock);
    let stopped = !stack::state::pid_alive(pid);
    let restart = f.json(b, &["restart", "db", "--timeout", "6s"]);
    let kept = f.applied(b);
    let retry = f.json(b, REPLACE);
    f.ok(a, &["down"]);
    f.ok(b, &["down"]);
    assert_eq!(restart["error"]["code"], "session_stale", "{restart}");
    assert_eq!(kept, "schema v1\nLOCAL_ROW\n");
    assert!(stopped && failed["error"]["code"] == "timed_out" && retry["ok"] == true);
    assert!(failed["error"]["details"].as_array().unwrap().iter().any(|d| d["changed"] == true));
}

#[test]
fn a_replacement_stops_nothing_when_it_cannot_record_the_session() {
    use std::os::unix::fs::PermissionsExt;
    let (f, dirs) = worktrees(PROJECT, 2);
    let [a, b] = &dirs[..] else { unreachable!() };
    edit(a);
    f.ok(a, &["up", "--prepared"]);
    let initial = f.ok(b, &["up"]);
    let pid = initial["checks"][0]["pid"].as_u64().unwrap() as u32;
    write_local(&f, b);
    edit(b);
    let sessions = f.sandbox.state().join("sessions");
    let perms = fs::metadata(&sessions).unwrap().permissions();
    fs::set_permissions(&sessions, fs::Permissions::from_mode(0o555)).unwrap();
    let failed = f.json(b, REPLACE);
    fs::set_permissions(&sessions, perms).unwrap();
    let stopped = !stack::state::pid_alive(pid);
    let kept = f.applied(b);
    f.ok(a, &["down"]);
    f.ok(b, &["down"]);
    assert!(!stopped && failed["ok"] == false, "{failed}");
    assert_eq!(kept, "schema v1\nLOCAL_ROW\n");
}

#[test]
fn a_replacement_that_times_out_while_stopping_cannot_be_restarted_as_current() {
    let project = PROJECT.to_owned()
        + r#"
[services.app]
run = '''exec python3 -c 'import pathlib,signal,time,socket,os
if pathlib.Path("slow").exists(): signal.signal(signal.SIGTERM,signal.SIG_IGN)
s=socket.socket()
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind(("127.0.0.1",int(os.environ["PORT"])))
s.listen()
time.sleep(600)' '''
"#;
    let (f, dirs) = worktrees(&project, 2);
    let [a, b] = &dirs[..] else { unreachable!() };
    edit(a);
    f.ok(a, &["up", "--prepared"]);
    fs::write(b.join("slow"), "").unwrap();
    let initial = f.ok(b, &["up"]);
    let pid_of =
        |name: &str| initial["checks"].as_array().unwrap().iter().find(|c| c["service"] == name).unwrap()["pid"].as_u64().unwrap() as i32;
    let (db, app) = (pid_of("db"), pid_of("app"));
    write_local(&f, b);
    edit(b);
    let failed = f.json(b, &["up", "--prepared", "--replace-stale", "--timeout", "2s"]);
    let stopped = !stack::state::pid_alive(db as u32);
    if failed["error"]["code"] == "timed_out" {
        unsafe { libc::kill(app, libc::SIGKILL) };
    }
    std::thread::sleep(Duration::from_millis(250));
    fs::remove_file(b.join("slow")).unwrap();
    let restart = f.json(b, &["restart", "--timeout", "6s"]);
    f.ok(a, &["down"]);
    f.ok(b, &["down"]);
    assert!(stopped && failed["error"]["code"] == "timed_out" && restart["error"]["code"] == "session_stale");
}

/// Until `child` has a file named `name` open: with a lock file the test holds, it waits there.
fn wait_until_open(child: &mut Child, name: &str) {
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        let open = if cfg!(target_os = "linux") {
            let fds = fs::read_dir(format!("/proc/{}/fd", child.id())).unwrap();
            fds.flatten().any(|fd| fs::read_link(fd.path()).is_ok_and(|at| at.ends_with(name)))
        } else {
            let out = Command::new("/usr/sbin/lsof").args(["-nP", "-Fn", "-p", &child.id().to_string()]).output().unwrap();
            String::from_utf8_lossy(&out.stdout).lines().any(|line| line.ends_with(&format!("/{name}")))
        };
        if open {
            return;
        }
        assert!(child.try_wait().unwrap().is_none() && Instant::now() < until, "never opened {name}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn spawn_waiting_for_the_store(f: &Fixture, at: &Path, args: &[&str]) -> (stack::state::FileLock, Child) {
    let id = f.ok(at, &["snapshot", "list"])["project"]["id"].as_str().unwrap().to_owned();
    let lock = stack::state::FileLock::acquire(&f.sandbox.state().join(format!("snapshots/{id}.lock"))).unwrap();
    let mut waiting = f.command(at, &["--json"]).args(args).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    while stack::state::project_try_lock(&f.sandbox.state(), at).unwrap().is_some() {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(20));
    }
    wait_until_open(&mut waiting, &format!("{id}.lock"));
    (lock, waiting)
}

/// A stopped database of `at` holding a local file, moved out of its place: where it is now.
fn set_local_data_aside(f: &Fixture, at: &Path) -> PathBuf {
    f.ok(at, &["up", "--no-init"]);
    f.ok(at, &["down"]);
    write_local(f, at);
    let aside = f.root.join("aside");
    fs::rename(f.data_dir(at), &aside).unwrap();
    aside
}

fn local_data_put_back_while_waiting_for_the_store(edited: bool) {
    let (f, dirs) = worktrees(PROJECT, 2);
    let [a, b] = &dirs[..] else { unreachable!() };
    let aside = set_local_data_aside(&f, a);
    let (lock, waiting) = spawn_waiting_for_the_store(&f, a, &["up", "--prepared"]);
    fs::rename(&aside, f.data_dir(a)).unwrap();
    if edited {
        edit(a);
        edit(b);
    }
    drop(lock);
    let first = wait_up(waiting);
    let second = f.ok(b, &["up", "--prepared"]);
    let leaked = f.data_dir(b).join("local").exists();
    f.ok(a, &["down"]);
    f.ok(b, &["down"]);
    assert!(!leaked, "first={} second={}", prepared(&first), prepared(&second));
    assert!(f.data_dir(a).join("local").exists());
    assert_eq!(prepared(&first)["outcome"], "existing");
    assert_eq!(prepared(&second)["outcome"], "built");
}

#[test]
fn local_data_put_back_during_the_wait_for_the_store_is_never_published() {
    local_data_put_back_while_waiting_for_the_store(false);
}

#[test]
fn local_data_put_back_with_an_edit_during_the_wait_for_the_store_is_never_published() {
    local_data_put_back_while_waiting_for_the_store(true);
}

#[test]
fn local_data_put_back_after_the_decision_to_build_is_never_started_or_published() {
    let (f, dirs) = worktrees(PROJECT, 2);
    let [a, b] = &dirs[..] else { unreachable!() };
    let aside = set_local_data_aside(&f, a);
    fs::remove_file(f.data_of(a, "db.stack-checkout")).unwrap();
    let pause = stack::state::FileLock::acquire(&f.sandbox.state().join("data.lock")).unwrap();
    let mut building = spawn_up(&f, a);
    wait_for_file(&mut building, &f.data_of(a, "db.stack-checkout"));
    fs::rename(&aside, f.data_dir(a)).unwrap();
    drop(pause);
    let refused = result(&building.wait_with_output().unwrap());
    let kept = f.applied(a);
    let second = f.ok(b, &["up", "--prepared"]);
    let leaked = f.data_dir(b).join("local").exists();
    let retry = f.ok(a, &["up", "--prepared"]);
    f.ok(a, &["down"]);
    f.ok(b, &["down"]);
    assert!(!leaked && refused["ok"] == false, "first={refused} second={}", prepared(&second));
    assert!(refused.to_string().contains("while a prepared snapshot was being built"), "{refused}");
    assert_eq!(kept, "schema v1\nLOCAL_ROW\n");
    assert_eq!(prepared(&second)["outcome"], "built");
    assert_eq!(prepared(&retry)["outcome"], "existing");
}

/// What `up --prepared --replace-stale` answers when `change` is made to the checkout after its
/// database stopped and before the prepared copy replaces it.
fn replacement_changed_after_the_stop(change: impl FnOnce(&Fixture, &Path)) -> Value {
    let (f, dirs) = worktrees(PROJECT, 2);
    let [a, b] = &dirs[..] else { unreachable!() };
    edit(a);
    f.ok(a, &["up", "--prepared"]);
    let pid = f.ok(b, &["up"])["checks"][0]["pid"].as_u64().unwrap() as u32;
    write_local(&f, b);
    edit(b);
    let pause = stack::state::FileLock::acquire(&f.sandbox.state().join("data.lock")).unwrap();
    let mut replacing = f.command(b, &["--json"]).args(REPLACE).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    while stack::state::pid_alive(pid) && Instant::now() < until {
        assert!(replacing.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!stack::state::pid_alive(pid), "did not reach the stopped replacement");
    change(&f, b);
    drop(pause);
    let failed = result(&replacing.wait_with_output().unwrap());
    assert_eq!(f.applied(b), "schema v1\nLOCAL_ROW\n");
    f.ok(a, &["down"]);
    failed["error"].clone()
}

#[test]
fn a_replacement_whose_last_input_check_fails_says_a_service_was_stopped() {
    let error = replacement_changed_after_the_stop(|_, at| fs::write(at.join("stack.lock"), "this is not a valid lockfile").unwrap());
    assert_eq!(error["code"], "lock_invalid", "{error}");
    assert_eq!(error["details"].as_array().unwrap().last().unwrap()["changed"], true, "{error}");
}

#[test]
fn a_replacement_that_starts_over_and_fails_says_a_service_was_stopped() {
    let error = replacement_changed_after_the_stop(|f, at| f.rewrite_stack(at, &PROJECT.replace("inputs = [\"migrations/**\"]\n", "")));
    assert_eq!(error["code"], "init_invalid", "{error}");
    assert_eq!(error["details"].as_array().unwrap().last().unwrap()["changed"], true, "{error}");
}

#[test]
fn a_launch_recorded_only_in_the_index_is_reported_as_a_change() {
    use std::os::unix::fs::PermissionsExt;
    let (f, dirs) = worktrees(PROJECT, 1);
    let at = &dirs[0];
    f.ok(at, &["up"]);
    f.ok(at, &["down"]);
    let refused = |dir: PathBuf| {
        let mode = fs::metadata(&dir).unwrap().permissions();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        let failed = f.json(at, &["up"]);
        fs::set_permissions(&dir, mode).unwrap();
        let progress = failed["error"]["details"].as_array().unwrap().last().unwrap().clone();
        assert_eq!(progress["steps"].as_array().unwrap().last().unwrap()["step"], "record_launch", "{failed}");
        progress["changed"].clone()
    };
    let without_index = refused(f.sandbox.state().join("sessions"));
    let without_copy = refused(at.join(".stack"));
    f.ok(at, &["down"]);
    assert_eq!(without_index, false);
    assert_eq!(without_copy, true);
}

#[test]
fn a_failed_init_after_a_configuration_change_reports_its_steps_once() {
    let (f, dirs) = worktrees(PROJECT, 1);
    let at = &dirs[0];
    f.ok(at, &["up", "--no-init"]);
    f.rewrite_stack(at, &PROJECT.replace("[env]", "[env]\nRESTART='yes'").replace("set -eu", "exit 4"));
    let failed = f.json(at, &["up"]);
    f.ok(at, &["down"]);
    let error = &failed["error"];
    assert_eq!(error["code"], "init_failed", "{failed}");
    let progress: Vec<&Value> = error["details"].as_array().unwrap().iter().filter(|d| d.get("steps").is_some()).collect();
    assert_eq!(progress.len(), 1, "{failed}");
    assert_eq!(progress[0]["steps"].as_array().unwrap().last().unwrap()["step"], "init", "{failed}");
    assert_eq!(progress[0]["changed"], true, "{failed}");
}

#[test]
fn local_data_put_back_during_the_version_check_is_never_published() {
    for (service, server) in [("db", "postgres"), ("cache", "redis")] {
        let (f, dirs) = worktrees(&(PROJECT.to_owned() + CACHE), 2);
        let [a, b] = &dirs[..] else { unreachable!() };
        f.ok(a, &["up", "--no-init"]);
        f.ok(a, &["down"]);
        let private = f.data_of(a, service).join("local");
        fs::write(&private, "must not be published").unwrap();
        for name in ["db", "cache"] {
            fs::rename(f.data_of(a, name), f.root.join(name)).unwrap();
        }
        let hold = f.root.join(format!("hold-{server}"));
        fs::write(&hold, "").unwrap();
        let mut building = spawn_up(&f, a);
        wait_for_file(&mut building, &f.root.join(format!("holding-{server}")));
        assert!(!f.data_of(a, service).exists());
        fs::rename(f.root.join(service), f.data_of(a, service)).unwrap();
        fs::remove_file(hold).unwrap();
        let first = result(&building.wait_with_output().unwrap());
        let second = f.ok(b, &["up", "--prepared"]);
        let leaked = f.data_of(b, service).join("local").exists();
        let retry = f.ok(a, &["up", "--prepared"]);
        f.ok(a, &["down"]);
        f.ok(b, &["down"]);
        assert!(!leaked && first["ok"] == false, "{service}: first={first} second={}", prepared(&second));
        assert!(first.to_string().contains("while a prepared snapshot was being built"), "{first}");
        assert_eq!(prepared(&second)["outcome"], "built");
        assert_eq!(prepared(&retry)["outcome"], "existing");
        assert!(private.exists());
    }
}

#[test]
fn local_data_swapped_in_while_the_database_becomes_ready_is_never_published() {
    let project = PROJECT.replace("[services.db]", "[services.db]\nready_cmd = 'touch waiting; test -f ready'");
    let (f, dirs) = worktrees(&project, 2);
    let [a, b] = &dirs[..] else { unreachable!() };
    for at in [a, b] {
        fs::write(at.join("ready"), "").unwrap();
    }
    let aside = set_local_data_aside(&f, a);
    for name in ["ready", "waiting"] {
        fs::remove_file(a.join(name)).unwrap();
    }
    let mut building = spawn_up(&f, a);
    wait_for_file(&mut building, &f.data_dir(a).join("postmaster.opts"));
    wait_for_file(&mut building, &a.join("waiting"));
    fs::rename(f.data_dir(a), f.root.join("made")).unwrap();
    fs::rename(aside, f.data_dir(a)).unwrap();
    fs::write(a.join("ready"), "").unwrap();
    let first = result(&building.wait_with_output().unwrap());
    let second = f.ok(b, &["up", "--prepared"]);
    let leaked = f.data_dir(b).join("local").exists();
    f.ok(a, &["down"]);
    f.ok(b, &["down"]);
    assert!(!leaked, "first={first} second={}", prepared(&second));
    assert_eq!(first["error"]["code"], "snapshot_failed", "{first}");
    assert_eq!(prepared(&second)["outcome"], "built");
    assert!(f.data_dir(a).join("local").exists());
}

#[test]
fn the_mark_of_a_build_is_in_no_snapshot_and_no_later_start() {
    let (f, dirs) = worktrees(&(PROJECT.to_owned() + CACHE), 3);
    let [fresh, hit, stale] = &dirs[..] else { unreachable!() };
    f.ok(stale, &["up"]);
    edit(stale);
    let unmarked = |at: &Path| {
        let dir = stack::supervisor::dir(&f.sandbox.state(), at);
        let spec = stack::supervisor::read_spec(&dir).unwrap().unwrap();
        assert!(spec.services.values().all(|s| !s.argv.iter().any(|arg| arg.starts_with("origin="))));
    };
    for (at, args) in [(fresh, &["up", "--prepared"][..]), (stale, REPLACE)] {
        let up = f.ok(at, args);
        assert_eq!(prepared(&up)["outcome"], "built");
        let stored = fs::read_to_string(f.snapshot_dir(prepared(&up)["snapshot"].as_str().unwrap()).join("manifest.json")).unwrap();
        assert_eq!((stored.matches(".stack-daemon-version").count(), stored.matches(".stack-origin").count()), (2, 0), "{stored}");
        unmarked(at);
        f.ok(at, &["restart"]);
        f.ok(at, &["down"]);
        assert_eq!(prepared(&f.ok(at, &["up", "--prepared"]))["outcome"], "existing");
        unmarked(at);
    }
    assert_eq!(prepared(&f.ok(hit, &["up", "--prepared"]))["outcome"], "hit");
    assert!(!f.data_dir(hit).join(".stack-origin").exists());
    for at in [fresh, hit, stale] {
        f.ok(at, &["down"]);
    }
}

#[test]
fn a_hit_never_mixes_the_snapshot_with_local_data_that_came_back() {
    let (f, dirs) = worktrees(&(PROJECT.to_owned() + CACHE), 2);
    let [a, b] = &dirs[..] else { unreachable!() };
    f.ok(a, &["up", "--prepared"]);
    f.ok(b, &["up"]);
    f.ok(b, &["down"]);
    let (db, cache) = (f.data_dir(b), f.data_of(b, "cache"));
    fs::write(cache.join("local"), "private").unwrap();
    fs::rename(&db, f.root.join("away-db")).unwrap();
    fs::rename(&cache, f.root.join("away-cache")).unwrap();
    let markers = format!("{}.markers.lock", stack::state::project_key(b));
    let lock = stack::state::FileLock::acquire(&f.sandbox.state().join("init").join(&markers)).unwrap();
    let mut restoring = spawn_up(&f, b);
    wait_until_open(&mut restoring, &markers);
    fs::rename(f.root.join("away-cache"), &cache).unwrap();
    drop(lock);
    let refused = result(&restoring.wait_with_output().unwrap());
    let restored = db.exists();
    let retry = f.json(b, &["up", "--prepared"]);
    f.ok(a, &["down"]);
    f.ok(b, &["down"]);
    assert_eq!(refused["error"]["code"], "snapshot_failed", "{refused}");
    assert!(!restored && cache.join("local").exists());
    assert_eq!(prepared(&retry["data"])["outcome"], "existing", "{retry}");
}

#[test]
fn a_start_repeated_with_other_ports_says_a_service_was_stopped() {
    let (f, dirs) = worktrees(PROJECT, 1);
    let at = &dirs[0];
    let pid = f.ok(at, &["up"])["checks"][0]["pid"].as_u64().unwrap() as u32;
    f.rewrite_stack(at, &(PROJECT.to_owned() + "\n[services.app]\nrun = 'sleep 99'\n"));
    edit(at);
    let port = f.ok(at, &["compile"])["ports"]["app"].as_u64().unwrap() as u16;
    let _occupied = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    let failed = f.json(at, &["up", "--prepared", "--reassign-ports"]);
    let stopped = !stack::state::pid_alive(pid);
    f.ok(at, &["down"]);
    assert_eq!(failed["error"]["code"], "init_stale", "{failed}");
    assert!(stopped);
    assert_eq!(failed["error"]["details"].as_array().unwrap().last().unwrap()["changed"], true, "{failed}");
}

#[test]
fn a_start_that_ended_an_expired_session_says_a_service_was_stopped() {
    let (f, dirs) = worktrees(PROJECT, 2);
    let [a, b] = &dirs[..] else { unreachable!() };
    let pid = f.ok(b, &["up", "--ttl", "1s"])["checks"][0]["pid"].as_u64().unwrap() as u32;
    f.rewrite_stack(a, &PROJECT.replace("inputs = [\"migrations/**\"]\n", ""));
    std::thread::sleep(Duration::from_millis(2100));
    let failed = f.json(a, &["up", "--prepared"]);
    let stopped = !stack::state::pid_alive(pid);
    f.ok(b, &["down"]);
    let error = &failed["error"];
    assert_eq!(error["code"], "init_invalid", "{failed}");
    assert!(stopped, "{failed}");
    let progress = error["details"].as_array().unwrap().last().unwrap();
    assert_eq!(progress["steps"][0]["detail"]["reaped"], 1, "{failed}");
    assert_eq!(progress["changed"], true, "{failed}");
}

#[test]
fn a_damaged_init_record_fails_with_the_steps_that_ran_even_without_init() {
    let (f, dirs) = worktrees(PROJECT, 1);
    let at = &dirs[0];
    f.ok(at, &["up"]);
    f.ok(at, &["down"]);
    fs::write(f.sandbox.state().join(format!("init/{}.json", stack::state::project_key(at))), "not json").unwrap();
    let failures = [&["up"][..], &["up", "--no-init"]].map(|args| f.json(at, args));
    f.ok(at, &["down"]);
    for failed in failures {
        let progress = failed["error"]["details"].as_array().and_then(|d| d.last()).unwrap_or_else(|| panic!("no steps: {failed}"));
        assert_eq!(progress["steps"].as_array().and_then(|s| s.last()).unwrap()["step"], "init", "{failed}");
        assert_eq!(progress["changed"], true, "{failed}");
    }
}
