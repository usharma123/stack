//! Init tasks and snapshots, Stack running the init tasks' bodies itself, and a fake `psql` that
//! reports the data directory the supervisor started the server with (as Postgres reports `-D`).
//!
//! The `postgres` and `redis` presets run from Stack's store: stand-in servers, packed as
//! `usharma123/stack-binaries` publishes PostgreSQL 17.11 and Valkey 8.1.12
//! (`tests/support/servers.rs`), served from loopback and pinned in the committed version 4
//! `stack.lock`. An init task finds its data directory by asking the server.
#![cfg(unix)]

use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use native::Sandbox;

#[path = "support/native.rs"]
mod native;
#[path = "support/python.rs"]
mod python;
#[path = "support/servers.rs"]
mod servers;

const STACK: &str = r#"[services.db]
preset = "postgres"
version = "17"
init = ["migrate", "seed"]

[tasks.migrate]
run = 'D=$(psql "$DATABASE_URL" -Atc "show data_directory"); echo "$D migrate" >> "$REVIEW_FIXTURE/tasks.log"; echo migrate >> "$D/applied"'
services = ["db"]

[tasks.seed]
run = 'D=$(psql "$DATABASE_URL" -Atc "show data_directory"); test ! -f "$REVIEW_FIXTURE/fail-seed" || exit 4; echo "$D seed" >> "$REVIEW_FIXTURE/tasks.log"; echo seed >> "$D/applied"'
services = ["db"]
"#;

struct Fixture {
    /// The sandbox, which holds the directory.
    sandbox: Sandbox,
    ports: native::FixturePorts,
    /// Everything the fixture writes is under it: `repo/`, `state/`, `tasks.log`.
    root: PathBuf,
    /// The pins [`Fixture::write_stack`] last locked in each directory.
    pins: std::cell::RefCell<std::collections::HashMap<PathBuf, String>>,
}

fn git(dir: &Path, args: &[&str]) {
    // No global or system configuration and no hooks: nothing of the developer's runs or
    // writes outside the fixture.
    let out = stack::git::command()
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("-C")
        .arg(dir)
        .args(["-c", "core.hooksPath=/dev/null", "-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "init.defaultBranch=main"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn result(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {} {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
}

impl Fixture {
    /// A Git repository at `repo/` whose committed stack.toml is `stack`, in a [`Sandbox`].
    fn on(stack: &str) -> Self {
        Self::finish(Sandbox::new(), stack)
    }

    /// [`Fixture::on`] whose presets run: the sandbox serves PostgreSQL 17.11 and Valkey 8.1.12
    /// (the stand-in servers) and the committed stack.lock pins them.
    fn with_presets(stack: &str) -> Self {
        Self::with_presets_in(stack, None)
    }

    /// [`Fixture::with_presets`], everything (state, data, snapshots) under `parent` when given.
    fn with_presets_in(stack: &str, parent: Option<&Path>) -> Self {
        Self::finish(Sandbox::serving_in(preset_releases(), parent), stack)
    }

    fn finish(sandbox: Sandbox, stack: &str) -> Self {
        let root = sandbox.work().to_path_buf();
        fs::create_dir(root.join("repo")).unwrap();
        fs::write(root.join("repo/stack.toml"), stack).unwrap();
        git(&root.join("repo"), &["init", "-q"]);
        git(&root.join("repo"), &["add", "stack.toml"]);
        // The pins of the releases the sandbox serves, committed: compile, here and in every
        // worktree, then reaches no network.
        if !sandbox.tools().is_empty() {
            let mut pins = vec![("db", "17")];
            if stack.contains("[services.cache]") {
                pins.push(("cache", "8"));
            }
            fs::write(root.join("repo/stack.toml"), format!("{}{stack}", native::lock_table())).unwrap();
            fs::write(root.join("repo/stack.lock"), lock_of(&pins)).unwrap();
            git(&root.join("repo"), &["add", "stack.toml", "stack.lock"]);
        }
        git(&root.join("repo"), &["commit", "-q", "-m", "stack"]);
        Self { sandbox, root, ports: Default::default(), pins: Default::default() }
    }

    fn repo(&self) -> PathBuf {
        self.root.join("repo")
    }

    /// Write `dir`'s stack.toml. When `pins` (each preset service `text` composes, as it
    /// requests it) changed, also its lock, then compile it (offline: everything is
    /// pinned) to record its bundles; that compile's own result is not the question. Unchanged
    /// pins keep the lock, so a stack that does not compile still meets its bundles recorded.
    fn write_stack(&self, dir: &Path, text: &str, pins: &[(&str, &str)]) {
        fs::write(dir.join("stack.toml"), format!("{}{text}", native::lock_table())).unwrap();
        let lock = lock_of(pins);
        if self.pins.borrow().get(dir) != Some(&lock) {
            fs::write(dir.join("stack.lock"), &lock).unwrap();
            let _ = self.command(dir, &["compile"]).output().unwrap();
            self.pins.borrow_mut().insert(dir.to_path_buf(), lock);
        }
    }

    /// Rewrite `dir`'s stack.toml as `text` without changing what it pins: it keeps the
    /// `[lock] platforms` table [`Fixture::write_stack`] gave it on a machine outside the default
    /// platforms, so the pinned lock still covers it and nothing is resolved again.
    fn rewrite_stack(&self, dir: &Path, text: &str) {
        fs::write(dir.join("stack.toml"), format!("{}{text}", native::lock_table())).unwrap();
    }

    /// No provider ran and nothing of Stack 0.1's provider files was written.
    fn assert_untouched(&self) {
        self.sandbox.assert_untouched();
    }

    fn command(&self, at: &Path, args: &[&str]) -> Command {
        let mut command = self.sandbox.command_at(at, args);
        command.env("REVIEW_PYTHON", python::python());
        command
    }

    fn json(&self, at: &Path, args: &[&str]) -> Value {
        let mut args = args.to_vec();
        args.push("--json");
        result(&self.command(at, &args).output().unwrap())
    }

    fn ok(&self, at: &Path, args: &[&str]) -> Value {
        let v = self.json(at, args);
        assert_eq!(v["ok"], true, "{args:?}: {v}");
        v["data"].clone()
    }

    fn data_dir(&self, checkout: &Path) -> PathBuf {
        self.root.join("state/data").join(stack::state::project_key(checkout)).join("db")
    }

    fn compile(&self, at: &Path) -> Value {
        self.ports.compile(&self.sandbox.state(), || self.ok(at, &["compile"]))
    }

    fn tasks_log(&self) -> String {
        fs::read_to_string(self.root.join("tasks.log")).unwrap_or_default()
    }

    fn applied(&self, checkout: &Path) -> String {
        fs::read_to_string(self.data_dir(checkout).join("applied")).unwrap_or_default()
    }
}

#[test]
fn command_up_completes_pending_and_failed_init_before_running_the_command() {
    let f = Fixture::with_presets(STACK);
    let a = f.repo();
    f.compile(&a);

    f.ok(&a, &["up", "--no-init"]);
    assert!(f.command(&a, &["exec", "--", "true"]).status().unwrap().success());
    assert_eq!(f.ok(&a, &["status"])["init"]["db"], "pending");
    assert!(f.applied(&a).is_empty());

    let fail = f.root.join("fail-seed");
    fs::write(&fail, "").unwrap();
    let run = || result(&f.command(&a, &["--json", "exec", "--up", "--", "touch", "ran"]).output().unwrap());
    assert_eq!(run()["error"]["code"], "init_failed");
    assert_eq!(f.ok(&a, &["status"])["init"]["db"], "failed");
    assert_eq!(run()["error"]["code"], "init_failed");
    assert!(!a.join("ran").exists());

    fs::remove_file(fail).unwrap();
    let retry = run();
    assert_eq!(retry["passed"], true, "{retry}");
    assert_eq!(retry["data"]["prepared"][0]["step"], "up");
    assert_eq!(f.applied(&a), "migrate\nseed\n");
    assert!(a.join("ran").exists());
    assert_eq!(f.ok(&a, &["status"])["init"]["db"], "done");
    assert!(run()["data"].get("prepared").is_none());
    f.ok(&a, &["down"]);
}

#[test]
fn reinit_withdraws_the_old_completion_before_the_first_task_runs() {
    let f = Fixture::with_presets(r#"
[services.db]
preset = "postgres"
version = "17"
init = ["observe"]

[tasks.observe]
run = '"$REVIEW_STACK" --json status > during.json'
"#);
    let a = f.repo();
    f.compile(&a);

    for args in [&["--json", "up"][..], &["--json", "up", "--reinit", "db"]] {
        let out = f.command(&a, args).env("REVIEW_STACK", env!("CARGO_BIN_EXE_stack")).output().unwrap();
        let up = result(&out);
        assert_eq!(up["passed"], true, "{up}");
        let during: Value = serde_json::from_slice(&fs::read(a.join("during.json")).unwrap()).unwrap();
        assert_eq!(during["data"]["init"]["db"], "pending", "{args:?}: {during}");
        assert_eq!(f.ok(&a, &["status"])["init"]["db"], "done");
        fs::remove_file(a.join("during.json")).unwrap();
    }
    f.ok(&a, &["down"]);
}

#[test]
fn init_runs_once_per_data_directory_and_resumes_after_a_failure() {
    let f = Fixture::with_presets(STACK);
    let a = f.repo();
    f.compile(&a);

    // A failing init task fails `up`, leaves the services running and records where it stopped.
    fs::write(f.root.join("fail-seed"), "").unwrap();
    let failed = f.json(&a, &["up"]);
    let error = &failed["error"];
    assert_eq!(error["code"], "init_failed", "{failed}");
    assert!(error["hint"].as_str().unwrap().contains("resumes from 'seed'"), "{error}");
    let progress = error["details"].as_array().unwrap().last().unwrap();
    let steps: Vec<(String, String)> = progress["steps"].as_array().unwrap().iter().map(|s| (s["step"].as_str().unwrap().into(), s["status"].as_str().unwrap().into())).collect();
    assert!(steps.contains(&("verify".into(), "ok".into())) && steps.ends_with(&[("init".into(), "ok".into()), ("init".into(), "failed".into())]), "{steps:?}");
    assert!(error["details"].as_array().unwrap().iter().any(|d| d["task"] == "seed" && d["completed"] == json!(["migrate"])), "{error}");
    let status = f.ok(&a, &["status"]);
    assert_eq!((status["healthy"].clone(), status["init"]["db"].clone()), (json!(true), json!("failed")), "{status}");
    assert_eq!(f.applied(&a), "migrate\n");

    // The retry resumes from the failed task.
    fs::remove_file(f.root.join("fail-seed")).unwrap();
    let up = f.ok(&a, &["up"]);
    assert_eq!(up["init"]["db"], json!({ "status": "done", "ran": ["seed"], "resumed_after": ["migrate"] }), "{up}");
    assert_eq!(f.applied(&a), "migrate\nseed\n");
    // And an initialised database is never initialised again.
    let log = f.tasks_log();
    let up = f.ok(&a, &["up"]);
    assert_eq!(up["init"]["db"]["status"], "done");
    assert!(up["init"]["db"].get("ran").is_none(), "{up}");
    assert_eq!(f.tasks_log(), log);
    assert_eq!(f.ok(&a, &["status"])["init"]["db"], "done");

    // A changed task makes init stale: reported, not re-run, until --reinit.
    f.rewrite_stack(&a, &STACK.replace("echo seed >>", "echo seed2 >>"));
    f.compile(&a);
    assert_eq!(f.ok(&a, &["status"])["init"]["db"], "stale");
    let up = f.ok(&a, &["up"]);
    assert_eq!(up["init"]["db"]["status"], "stale", "{up}");
    assert!(up["warnings"].as_array().unwrap().iter().any(|w| w.as_str().unwrap().contains("--reinit db")), "{up}");
    assert_eq!(f.applied(&a), "migrate\nseed\n");
    let up = f.ok(&a, &["up", "--reinit", "db"]);
    assert_eq!(up["init"]["db"]["ran"], json!(["migrate", "seed"]), "{up}");
    assert_eq!(f.applied(&a), "migrate\nseed\nmigrate\nseed2\n");
    assert_eq!(f.ok(&a, &["status"])["init"]["db"], "done");

    // A recreated data directory is a new database: init is pending again; --no-init skips it.
    f.ok(&a, &["down"]);
    // The init state outlives the session: a checkout not started still shows it.
    let out = f.command(&a, &["status"]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(out.status.code(), Some(0), "{text}");
    assert!(text.starts_with("not started; run `stack up`\n") && text.contains("db           init done"), "{text}");
    fs::remove_dir_all(f.data_dir(&a)).unwrap();
    let up = f.ok(&a, &["up", "--no-init"]);
    assert_eq!(up["init"]["db"]["status"], "pending", "{up}");
    assert_eq!(f.ok(&a, &["status"])["init"]["db"], "pending");
    let up = f.ok(&a, &["up"]);
    assert_eq!(up["init"]["db"]["ran"], json!(["migrate", "seed"]), "{up}");

    // A purge removes the data, and with it the record that it was initialised.
    let down = f.ok(&a, &["down", "--purge"]);
    assert_eq!(down["purge"]["complete"], true, "{down}");
    assert!(!f.data_dir(&a).exists());
    assert_eq!(f.ok(&a, &["status"])["init"]["db"], "pending");
}

#[test]
fn snapshot_fixtures_avoid_reserved_ports_even_before_bind() {
    const RESERVED: &str = "STACK_TEST_RESERVED_DB_PORT";
    let f = Fixture::with_presets(STACK);
    let repo = f.repo();
    if let Ok(first) = std::env::var(RESERVED) {
        // Start this independent registry on the parent's unbound port.
        let first = first.parse::<u16>().unwrap();
        let db = stack::ports::Request { service: "db".into(), fixed: Some(first) };
        stack::ports::assign(&f.sandbox.state(), &repo, &[db], false).unwrap();
        let chosen = f.compile(&repo)["ports"]["db"].as_u64().unwrap() as u16;
        assert_ne!(chosen, first);
        assert_eq!(native::FixturePorts::default().hold([chosen]), Err(chosen));
        assert_eq!(f.compile(&repo)["ports"]["db"], chosen);
        return;
    }

    // Nextest runs tests in separate processes. A process-local mutex cannot
    // keep the second fixture off the first one's port between compile and up.
    let port = f.compile(&repo)["ports"]["db"].as_u64().unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap());
    child.args(["--exact", "snapshot_fixtures_avoid_reserved_ports_even_before_bind", "--test-threads=1", "--nocapture"]);
    child.env(RESERVED, port.to_string());
    let result = stack::process::capture(&mut child, std::time::Duration::from_secs(30), 64 * 1024).unwrap();
    assert!(!result.timed_out && result.exit_code == Some(0) && result.stdout.contains("1 passed"), "{}\n{}", result.stdout, result.stderr);
    assert_eq!(f.compile(&repo)["ports"]["db"], port);
}

#[test]
fn a_new_service_avoids_several_unbound_reservations_without_moving_the_first() {
    let f = Fixture::with_presets(STACK);
    let repo = f.repo();
    // Obtain both candidates through the guard, so this test can itself run
    // alongside other fixtures. Neither reservation has a listener yet.
    let owners = [native::FixturePorts::default(), native::FixturePorts::default()];
    let [first, second] = owners.each_ref().map(|owner| {
        let data = owner.compile(&f.sandbox.state(), || f.ok(&repo, &["compile"]));
        data["ports"]["db"].as_u64().unwrap()
    });
    assert_ne!(first, second);

    f.write_stack(&repo, "[services.cache]\npreset = \"redis\"\nversion = \"8\"\n", &[("cache", "8")]);
    let cache = f.compile(&repo)["ports"]["cache"].clone();
    f.write_stack(&repo, &two_services(), &[("db", "17"), ("cache", "8")]);
    let ports = f.compile(&repo)["ports"].clone();
    assert_eq!(ports["cache"], cache);
    assert_ne!(ports["db"], first);
    assert_ne!(ports["db"], second);
    assert_eq!(f.compile(&repo)["ports"], ports);
    assert_eq!(stack::ports::all(&f.sandbox.state()).unwrap().len(), 2);
    f.ok(&repo, &["up"]);
    f.ok(&repo, &["down"]);
}

#[test]
fn independent_state_directories_refuse_to_take_over_a_published_port() {
    let waiting = Fixture::with_presets(STACK);
    let a = waiting.repo();
    let port = waiting.compile(&a)["ports"]["db"].as_u64().unwrap() as u16;

    // Force two separate registries to choose the same number without depending
    // on a hash collision. Both checkouts use automatic allocation by startup.
    let running = Fixture::with_presets(&STACK.replace("[services.db]", &format!("[services.db]\nport = {port}")));
    let b = running.repo();
    assert_eq!(running.ok(&b, &["compile"])["ports"]["db"], port);
    running.rewrite_stack(&b, STACK);
    assert_eq!(running.ok(&b, &["compile"])["ports"]["db"], port);
    let started = running.ok(&b, &["up"]);
    let pid = started["checks"][0]["pid"].as_u64().unwrap();
    assert_eq!(started["checks"][0]["port"], port);

    let refused = waiting.json(&a, &["up"]);
    assert_eq!(refused["error"]["code"], "port_conflict", "{refused}");
    let conflict = &refused["error"]["details"][0];
    assert_eq!(conflict["service"], "db");
    assert_eq!(conflict["port"], port);
    assert_eq!(conflict["pinned"], false);
    assert!(!a.join(".stack/session.json").exists());
    assert!(!waiting.data_dir(&a).exists());
    assert_eq!(waiting.ok(&a, &["inspect"])["ports"]["db"], port);
    assert_eq!(waiting.ok(&a, &["compile"])["ports"]["db"], port);
    assert_eq!(waiting.ok(&a, &["down"])["conflicts"][0]["port"], port);
    let status = running.ok(&b, &["status"]);
    assert_eq!(status["healthy"], true, "{status}");
    assert_eq!(status["checks"][0]["pid"], pid);
    assert_eq!(status["checks"][0]["port"], port);
    assert_eq!(status["checks"][0]["identity"], "instance");

    running.ok(&b, &["down"]);
    assert_eq!(waiting.ok(&a, &["up"])["checks"][0]["port"], port);
    waiting.ok(&a, &["down"]);
}

/// How snapshot `save` and `restore` copied the data, and the warning a plain copy gets.
/// `STACK_SNAPSHOT_TEST_DIR` puts the fixture (state, data and store) on the filesystem under
/// test; `STACK_SNAPSHOT_CLONE` names the path the copies must take (`clonefile` on APFS,
/// `reflink` on XFS with reflink=1 or Btrfs, `copy` elsewhere). Without it, any path passes,
/// provided a `copy` is warned of and a clone is not.
#[test]
fn snapshot_copies_say_how_they_were_made_and_warn_of_a_full_copy() {
    let parent = std::env::var_os("STACK_SNAPSHOT_TEST_DIR").filter(|v| !v.is_empty()).map(PathBuf::from);
    let expected = std::env::var("STACK_SNAPSHOT_CLONE").ok().filter(|v| !v.is_empty());
    if let Some(e) = &expected {
        assert!(["clonefile", "reflink", "copy"].contains(&e.as_str()), "STACK_SNAPSHOT_CLONE={e} names no copy path");
    }
    let f = Fixture::with_presets_in(STACK, parent.as_deref());
    let a = f.repo();
    f.compile(&a);
    f.ok(&a, &["up"]);
    let check = |data: &Value, entries: &Value| {
        let how = entries[0]["copy"].as_str().unwrap_or_else(|| panic!("{data}"));
        eprintln!("snapshot copy path: {how}");
        if let Some(e) = &expected {
            assert_eq!(how, e, "{data}");
        }
        let warnings = data["warnings"].as_array().cloned().unwrap_or_default();
        if how == "copy" {
            assert_eq!(warnings.len(), 1, "{data}");
            let w = warnings[0].as_str().unwrap();
            assert!(w.starts_with("db: copied ") && w.contains(" bytes (their logical size)"), "{w}");
        } else {
            assert!(["clonefile", "reflink"].contains(&how), "{data}");
            assert!(data.get("warnings").is_none(), "a clone is not warned of: {data}");
        }
        how.to_string()
    };
    let saved = f.ok(&a, &["snapshot", "save", "base"]);
    let copy = saved["steps"].as_array().unwrap().iter().find(|s| s["step"] == "copy").unwrap();
    let how = check(&saved, &copy["detail"]["copied"]);
    let restored = f.ok(&a, &["snapshot", "restore", "base"]);
    let copy = restored["steps"].as_array().unwrap().iter().find(|s| s["step"] == "copy").unwrap();
    assert_eq!(check(&restored, &copy["detail"]["restored"]), how, "save and restore copy the same way on one filesystem");
    assert_eq!(f.applied(&a), "migrate\nseed\n");
    // The human output carries the warning on stderr.
    let out = f.command(&a, &["snapshot", "restore", "base"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stderr).contains("warning: db: copied "), how == "copy", "{}", String::from_utf8_lossy(&out.stderr));
    f.ok(&a, &["down"]);
}

#[test]
fn snapshots_seed_a_worktree_without_running_init() {
    let f = Fixture::with_presets(STACK);
    let a = f.repo();
    f.compile(&a);
    assert_eq!(f.ok(&a, &["up"])["init"]["db"]["ran"], json!(["migrate", "seed"]));

    // Save the migrated, seeded state; the running service is stopped for the copy and
    // started and verified again.
    let saved = f.ok(&a, &["snapshot", "save", "base"]);
    assert_eq!(saved["restarted"], json!(["db"]), "{saved}");
    assert_eq!(saved["checks"][0]["identity"], "instance", "{saved}");
    assert_eq!(saved["meta"]["services"]["db"]["init"], "done");
    assert_eq!(saved["meta"]["services"]["db"]["version"], "17.11");
    let steps: Vec<&str> = saved["steps"].as_array().unwrap().iter().map(|s| s["step"].as_str().unwrap()).collect();
    assert_eq!(steps, ["stop", "copy", "start", "verify"]);
    assert_eq!(f.json(&a, &["snapshot", "save", "base"])["error"]["code"], "snapshot_exists");
    // --force replaces it whole: an exchange where the filesystem has one, never an empty name.
    let forced = f.ok(&a, &["snapshot", "save", "base", "--force"]);
    let copy = forced["steps"].as_array().unwrap().iter().find(|s| s["step"] == "copy").unwrap();
    let publish = copy["detail"]["publish"].as_str().unwrap();
    assert!(publish == "exchange" || publish == "rename", "{forced}");
    #[cfg(target_os = "macos")]
    assert_eq!(publish, "exchange", "APFS swaps directories: {forced}");
    let store: Vec<String> = fs::read_dir(f.root.join("state/snapshots")).unwrap().flatten().filter(|e| e.path().is_dir()).flat_map(|e| fs::read_dir(e.path()).unwrap().flatten().map(|e| e.file_name().into_string().unwrap())).collect();
    assert_eq!(store, ["base"], "nothing staged is left: {store:?}");
    f.ok(&a, &["down"]);

    // A new worktree of the same repository starts from it instead of running init.
    let b = f.root.join("wt");
    git(&a, &["worktree", "add", "-q", b.to_str().unwrap()]);
    f.compile(&b);
    let list = f.ok(&b, &["snapshot", "list"]);
    assert_eq!(list["snapshots"][0]["name"], "base", "worktrees share snapshots: {list}");
    let missing = f.json(&b, &["up", "--from-snapshot", "nope"]);
    assert_eq!(missing["error"]["code"], "snapshot_not_found", "{missing}");
    assert!(!f.data_dir(&b).exists(), "nothing started before the snapshot was checked");
    let log = f.tasks_log();
    let up = f.ok(&b, &["up", "--from-snapshot", "base"]);
    let restore = up["steps"].as_array().unwrap().iter().find(|s| s["step"] == "restore_snapshot").unwrap();
    assert_eq!(restore["detail"]["restored"][0]["service"], "db", "{up}");
    // A plain copy adds a warning to up.
    let copy_warning = |v: &Value| v["warnings"].as_array().is_some_and(|w| w.iter().any(|w| w.as_str().is_some_and(|w| w.starts_with("db: copied "))));
    assert_eq!(copy_warning(&up), restore["detail"]["restored"][0]["copy"] == "copy", "{up}");
    assert_eq!(up["init"]["db"]["status"], "done", "{up}");
    assert_eq!(f.tasks_log(), log, "no init task ran in the restored worktree");
    assert_eq!(f.applied(&b), "migrate\nseed\n");

    // The restored data verifies as B's own instance, and carries nothing naming A's.
    let status = f.ok(&b, &["status"]);
    assert_eq!(status["checks"][0]["identity"], "instance", "{status}");
    assert_eq!(status["session"]["services"]["db"]["data_dir"], json!(f.data_dir(&b)));
    assert_eq!(status["init"]["db"], "done");
    let a_path = f.data_dir(&a).to_string_lossy().into_owned();
    for entry in walk(&f.data_dir(&b)) {
        let text = fs::read(&entry).unwrap();
        assert!(!String::from_utf8_lossy(&text).contains(&a_path), "{} names A's data directory", entry.display());
    }

    // Running it again on existing data keeps that data.
    let again = f.ok(&b, &["up", "--from-snapshot", "base"]);
    let restore = again["steps"].as_array().unwrap().iter().find(|s| s["step"] == "restore_snapshot").unwrap();
    assert_eq!(restore["detail"]["skipped"][0]["reason"], "data directory exists", "{again}");
    assert!(!copy_warning(&again), "nothing copied, nothing warned of: {again}");

    // Restoring explicitly replaces the data of a running checkout and restarts it.
    f.ok(&b, &["up", "--reinit", "db"]);
    assert_eq!(f.applied(&b), "migrate\nseed\nmigrate\nseed\n");
    let restored = f.ok(&b, &["snapshot", "restore", "base"]);
    assert_eq!(restored["restarted"], json!(["db"]), "{restored}");
    assert_eq!(f.applied(&b), "migrate\nseed\n");
    assert_eq!(f.ok(&b, &["status"])["init"]["db"], "done");
    // Its init digest is the one the snapshot satisfied: an edited task makes it stale.
    f.rewrite_stack(&b, &STACK.replace("echo seed >>", "echo seed2 >>"));
    f.compile(&b);
    assert_eq!(f.ok(&b, &["status"])["init"]["db"], "stale");
    // The record names the restored directory, so a purge removes it, and with it its init.
    let down = f.ok(&b, &["down", "--purge"]);
    assert_eq!(down["purge"]["complete"], true, "{down}");
    assert!(!f.data_dir(&b).exists());
    assert_eq!(f.ok(&b, &["status"])["init"]["db"], "pending");
    f.ok(&b, &["snapshot", "rm", "base"]);
    assert_eq!(f.ok(&a, &["snapshot", "list"])["snapshots"], json!([]));
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else {
            out.push(path);
        }
    }
    out
}

#[test]
fn packed_snapshots_survive_publication_and_refuse_changes_before_stopping_a_service() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::with_presets(STACK);
    let a = f.repo();
    f.compile(&a);
    f.ok(&a, &["up"]);
    f.ok(&a, &["snapshot", "save", "base"]);
    let saved = f.ok(&a, &["snapshot", "save", "base", "--force", "--packed"]);
    assert_eq!(saved["meta"]["format"], 2, "{saved}");
    let dir = f.snapshot_dir("base");
    assert!(!dir.join("data").exists());
    let image = dir.join("image");
    assert_eq!(image.metadata().unwrap().permissions().mode() & 0o7777, 0o400);
    let b = f.root.join("wt");
    git(&a, &["worktree", "add", "-q", b.to_str().unwrap()]);
    f.compile(&b);
    let log = f.tasks_log();
    let up = f.ok(&b, &["up", "--from-snapshot", "base"]);
    assert_eq!(f.tasks_log(), log);
    assert_eq!(f.applied(&b), "migrate\nseed\n");
    assert_eq!(up["checks"][0]["identity"], "instance", "{up}");
    assert!(up["steps"].as_array().unwrap().iter().any(|step| step["detail"]["restored"][0]["copy"] == "copy"));
    fs::write(f.data_dir(&b).join("applied"), b"my edits").unwrap();
    f.ok(&b, &["up", "--from-snapshot", "base"]);
    assert_eq!(f.applied(&b), "my edits");
    f.ok(&b, &["snapshot", "restore", "base"]);
    assert_eq!(f.applied(&b), "migrate\nseed\n");

    let before = f.ok(&b, &["status"])["checks"][0].clone();
    let bytes = fs::read(&image).unwrap();
    fs::set_permissions(&image, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&image, vec![0; bytes.len()]).unwrap();
    fs::set_permissions(&image, fs::Permissions::from_mode(0o400)).unwrap();
    for verb in [&["snapshot", "restore", "base"][..], &["up", "--from-snapshot", "base"]] {
        let refused = f.json(&b, verb);
        assert_eq!(refused["error"]["code"], "snapshot_invalid", "{refused}");
        assert_eq!(f.applied(&b), "migrate\nseed\n");
        assert!(!f.journal(&b).exists());
    }
    let after = f.ok(&b, &["status"])["checks"][0].clone();
    assert_eq!(after["identity"], "instance");
    assert_eq!(after["pid"], before["pid"]);
    f.ok(&a, &["snapshot", "save", "base", "--force"]);
    assert!(dir.join("data").is_dir() && !image.exists());
    f.ok(&a, &["down"]);
    f.ok(&b, &["down"]);
}

#[test]
fn snapshots_refuse_another_major_version_and_unsupported_services() {
    let f = Fixture::with_presets(STACK);
    let a = f.repo();
    f.compile(&a);
    // Data Stack never recorded for this checkout is never copied.
    fs::create_dir_all(f.data_dir(&a)).unwrap();
    let unrecorded = f.json(&a, &["snapshot", "save", "early", "--service", "db"]);
    assert_eq!(unrecorded["error"]["code"], "snapshot_failed", "{unrecorded}");
    fs::remove_dir_all(f.data_dir(&a)).unwrap();
    // `up` records it; once stopped, the data is copied without starting anything.
    f.ok(&a, &["up", "--no-init"]);
    f.ok(&a, &["down"]);
    f.write_stack(&a, &format!("{STACK}\n[services.web]\nrun = 'true'\n"), &[("db", "17")]);
    f.compile(&a);
    let saved = f.ok(&a, &["snapshot", "save", "v17", "--service", "db"]);
    assert_eq!(saved["restarted"], json!([]), "{saved}");
    assert_eq!(saved["meta"]["services"]["db"]["init"], "pending");
    assert_eq!(f.json(&a, &["snapshot", "save", "w", "--service", "web"])["error"]["code"], "snapshot_unsupported");
    assert_eq!(f.json(&a, &["snapshot", "save", "../x"])["error"]["code"], "usage");

    f.write_stack(&a, &STACK.replace("version = \"17\"", "version = \"18.1\""), &[("db", "18.1")]);
    f.compile(&a);
    let refused = f.json(&a, &["snapshot", "restore", "v17"]);
    assert_eq!(refused["error"]["code"], "snapshot_incompatible", "{refused}");
    assert_eq!(fs::read_to_string(f.data_dir(&a).join("PG_VERSION")).unwrap(), "17\n", "nothing was replaced");
    let up = f.json(&a, &["up", "--from-snapshot", "v17"]);
    assert_eq!(up["error"]["code"], "snapshot_incompatible", "{up}");
}

#[test]
fn init_lists_are_validated_composed_and_shown_with_their_origin() {
    let f = Fixture::with_presets("[services.db]\npreset = 'postgres'\ninit = ['nope']\n");
    f.write_stack(&f.repo(), "[services.db]\npreset = 'postgres'\ninit = ['nope']\n", &[("db", "latest")]);
    let e = f.json(&f.repo(), &["inspect"]);
    assert_eq!(e["error"]["code"], "init_invalid", "{e}");
    assert!(e["error"]["message"].as_str().unwrap().contains("'nope'"), "{e}");

    let excluded = "[services.db]\npreset = 'postgres'\ninit = ['m']\n[services.cache]\npreset = 'redis'\n[tasks.m]\nrun = 'true'\nservices = ['cache']\n";
    f.write_stack(&f.repo(), excluded, &[("db", "latest"), ("cache", "latest")]);
    let e = f.json(&f.repo(), &["inspect"]);
    assert_eq!(e["error"]["code"], "init_invalid", "{e}");
    assert!(e["error"]["hint"].as_str().unwrap().contains("add \"db\" to [tasks.m] services"), "{e}");

    // An init task that requires nothing would run without the service it initializes; one
    // that omits `services` requires every service, this one included.
    let none = "[services.db]\npreset = 'postgres'\ninit = ['m']\n[tasks.m]\nrun = 'true'\nservices = []\n";
    f.write_stack(&f.repo(), none, &[("db", "latest")]);
    let e = f.json(&f.repo(), &["inspect"]);
    assert_eq!(e["error"]["code"], "init_invalid", "{e}");
    f.write_stack(&f.repo(), "[services.db]\npreset = 'postgres'\ninit = ['m']\n[tasks.m]\nrun = 'true'\n", &[("db", "latest")]);
    let inspect = f.ok(&f.repo(), &["inspect"]);
    assert!(inspect["stack"]["tasks"]["m"]["value"].get("services").is_none(), "{inspect}");

    // A bundle declares a service with its init; the project adds nothing but an init-only
    // table for another service, and must override to change the bundle's list.
    fs::create_dir(f.root.join("bundle")).unwrap();
    fs::write(
        f.root.join("bundle/bundle.toml"),
        "[bundle]\nname = 'pg'\n[services.db]\npreset = 'postgres'\nversion = '17'\ninit = ['migrate']\n[services.cache]\npreset = 'redis'\n[tasks.migrate]\nrun = 'true'\nservices = ['db']\n[tasks.warm]\nrun = 'true'\n",
    )
    .unwrap();
    let base = "[[use]]\nbundle = 'path:../bundle'\n[services.cache]\ninit = ['warm']\n";
    let both = [("db", "17"), ("cache", "latest")];
    f.write_stack(&f.repo(), base, &both);
    let inspect = f.ok(&f.repo(), &["inspect"]);
    assert_eq!(inspect["init"]["db"], json!({ "value": ["migrate"], "origin": "bundle:pg" }), "{inspect}");
    assert_eq!(inspect["init"]["cache"], json!({ "value": ["warm"], "origin": "project" }));
    assert!(inspect["stack"]["services"]["cache"]["value"].get("init").is_none(), "init stays out of the service definition");

    f.write_stack(&f.repo(), &format!("{base}[services.db]\ninit = ['migrate', 'warm']\n"), &both);
    let e = f.json(&f.repo(), &["inspect"]);
    assert_eq!(e["error"]["code"], "conflict", "{e}");
    assert!(e["error"]["hint"].as_str().unwrap().contains("[override.services.db] init"), "{e}");
    f.write_stack(&f.repo(), &format!("{base}[override.services.db]\ninit = ['migrate', 'warm']\n"), &both);
    let inspect = f.ok(&f.repo(), &["inspect"]);
    assert_eq!(inspect["init"]["db"], json!({ "value": ["migrate", "warm"], "origin": "override" }), "{inspect}");
    assert_eq!(inspect["stack"]["services"]["db"]["value"]["preset"], "postgres", "an init-only override keeps the definition");

    f.write_stack(&f.repo(), "[services.ghost]\ninit = ['x']\n[tasks.x]\nrun = 'true'\n", &[]);
    assert_eq!(f.json(&f.repo(), &["inspect"])["error"]["code"], "init_invalid");
}

#[test]
fn a_service_without_a_data_directory_runs_init_once_per_checkout() {
    let listen = r#"exec "$REVIEW_PYTHON" -c 'import os,socket,time; s=socket.socket(); s.bind(("127.0.0.1", int(os.environ["PORT"]))); s.listen(); time.sleep(600)'"#;
    let f = Fixture::on(&format!("[services.web]\nrun = '''{listen}'''\ninit = ['setup']\n[tasks.setup]\nrun = 'echo setup >> \"$REVIEW_FIXTURE/tasks.log\"'\n"));
    let a = f.repo();
    f.compile(&a);
    assert_eq!(f.ok(&a, &["up"])["init"]["web"]["ran"], json!(["setup"]));
    assert_eq!(f.ok(&a, &["up"])["init"]["web"]["status"], "done");
    assert_eq!(f.tasks_log(), "setup\n");
    let e = f.json(&a, &["up", "--reinit", "nope"]);
    assert_eq!(e["error"]["code"], "unknown_service", "{e}");
    let e = f.json(&a, &["up", "--no-init", "--reinit", "web"]);
    assert_eq!(e["error"]["code"], "usage", "{e}");
    assert_eq!(f.ok(&a, &["up", "--reinit", "web"])["init"]["web"]["ran"], json!(["setup"]));
    assert_eq!(f.tasks_log(), "setup\nsetup\n");
    f.ok(&a, &["down"]);
    f.assert_untouched();
}

#[test]
fn mcp_exposes_snapshots_and_init_options() {
    let f = Fixture::on(STACK);
    let repo = f.repo();
    // A second checkout with no presets and no tools, compiled through the same session.
    let plain = f.root.join("plain");
    fs::create_dir(&plain).unwrap();
    fs::write(plain.join("stack.toml"), "[tasks.t]\nrun = 'true'\nservices = []\n").unwrap();
    let calls = [
        json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{}}),
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"stack_snapshot_list","arguments":{"dir":repo}}}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"stack_up","arguments":{"dir":repo,"no_init":true,"reinit":["db"]}}}),
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"stack_snapshot_restore","arguments":{"dir":repo,"name":"none"}}}),
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"stack_compile","arguments":{"dir":plain}}}),
    ];
    let input: String = calls.iter().map(|c| format!("{c}\n")).collect();
    let mut child = f.command(&repo, &["mcp"]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
    use std::io::Write;
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    let replies: Vec<Value> = String::from_utf8_lossy(&out.stdout).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let by_id = |id: u64| replies.iter().find(|r| r["id"] == id).unwrap()["result"].clone();
    let names: Vec<String> = by_id(1)["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect();
    for tool in ["stack_snapshot_save", "stack_snapshot_restore", "stack_snapshot_list", "stack_snapshot_rm"] {
        assert!(names.iter().any(|n| n == tool), "{tool}: {names:?}");
    }
    assert_eq!(by_id(2)["structuredContent"]["data"]["snapshots"], json!([]));
    assert_eq!(by_id(2)["structuredContent"]["data"]["project"]["kind"], "git");
    assert_eq!(by_id(3)["structuredContent"]["error"]["code"], "usage");
    assert_eq!(by_id(4)["structuredContent"]["error"]["code"], "snapshot_not_found");
    // The session compiles on Stack's own runtime: it reports the `native` provider and writes
    // a version 4 lock.
    let compiled = by_id(5)["structuredContent"].clone();
    assert_eq!(compiled["ok"], true, "{compiled}");
    let lock = fs::read_to_string(plain.join("stack.lock")).unwrap();
    assert_eq!(compiled["data"]["provider"], "native", "{compiled}");
    assert!(lock.lines().any(|l| l.trim() == "version = 4"), "{lock}");
    f.assert_untouched();
}

/// The releases the native presets run: the stand-in servers packed as `stack-binaries`
/// publishes PostgreSQL 17.11 and 18.1 (`db`) and Valkey 8.1.12 (`cache`).
fn preset_releases() -> Vec<native::Tool> {
    let (platform, python) = (native::platform(), python::python());
    let at = "https://github.com/usharma123/stack-binaries/releases/download";
    let tar = |bytes| native::Payload { format: native::Format::TarGz, bytes, bin: vec!["bin".into()], name: None };
    let postgres = |v: &str| native::Tool::service("db", "postgres", v, tar(servers::postgres_archive(v, &platform, python))).published(&format!("{at}/postgres-{v}/postgresql-{v}-{platform}.tar.gz"), 1);
    vec![
        postgres("17.11"),
        postgres("18.1"),
        native::Tool::service("cache", "valkey", "8.1.12", tar(servers::valkey_archive("8.1.12", &platform, python))).published(&format!("{at}/valkey-8.1.12/valkey-8.1.12-{platform}.tar.gz"), 1),
    ]
}

/// A version 4 lock pinning, for each `(service, requested)`, the release of
/// [`preset_releases`] it selects (`db` at 18 requested `18…`, else at 17).
fn lock_of(pins: &[(&str, &str)]) -> String {
    let tools: Vec<native::Tool> = pins
        .iter()
        .map(|(service, requested)| {
            let version = match *service {
                "db" if requested.starts_with("18") => "18.1",
                "db" => "17.11",
                _ => "8.1.12",
            };
            preset_releases().into_iter().find(|t| t.row() == *service && t.version == version).unwrap().requested(requested)
        })
        .collect();
    Sandbox::serving(tools).lock()
}

/// `STACK` with a Redis service beside Postgres: two snapshotted services.
fn two_services() -> String {
    format!("{STACK}\n[services.cache]\npreset = \"redis\"\nversion = \"8\"\n")
}

#[test]
fn a_fresh_database_cannot_inherit_init_from_an_earlier_one_at_the_same_inode() {
    let f = Fixture::with_presets(&format!("{}init = ['warm']\n[tasks.warm]\nrun = 'echo warm >> warms'\n", two_services()));
    let a = f.repo();
    f.compile(&a);
    f.ok(&a, &["up"]);
    f.ok(&a, &["down"]);
    let cache = f.data_of(&a, "cache");
    let original = ino(&cache);
    // Valkey bootstraps an empty directory in place. This exercises the same identity
    // collision as a deleted directory whose inode the filesystem immediately reuses.
    for entry in fs::read_dir(&cache).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            fs::remove_dir_all(path).unwrap();
        } else {
            fs::remove_file(path).unwrap();
        }
    }
    let up = f.ok(&a, &["up", "--no-init"]);
    assert_eq!(ino(&cache), original);
    assert_eq!(up["init"]["db"]["status"], "done", "{up}");
    assert_eq!(up["init"]["cache"]["status"], "pending", "{up}");
    let up = f.ok(&a, &["up"]);
    assert_eq!(up["init"]["cache"]["ran"], json!(["warm"]), "{up}");
    assert_eq!(fs::read_to_string(a.join("warms")).unwrap(), "warm\nwarm\n");
    assert_eq!(f.applied(&a), "migrate\nseed\n");
    f.ok(&a, &["down"]);
}

impl Fixture {
    /// Where Stack keeps `service`'s data for `checkout`.
    fn data_of(&self, checkout: &Path, service: &str) -> PathBuf {
        self.data_dir(checkout).with_file_name(service)
    }

    /// The restore journal of `checkout` (see `snapshot::restore_services`).
    fn journal(&self, checkout: &Path) -> PathBuf {
        self.root.join("state/init").join(format!("{}.restore.json", stack::state::project_key(checkout)))
    }

    fn snapshot_dir(&self, name: &str) -> PathBuf {
        let store = self.root.join("state/snapshots");
        fs::read_dir(&store).unwrap().flatten().map(|e| e.path()).find(|p| p.is_dir()).unwrap().join(name)
    }

    /// A format-1 snapshot from before the index was introduced.
    fn without_manifest(&self, name: &str) {
        let dir = self.snapshot_dir(name);
        let mut meta: Value = serde_json::from_slice(&fs::read(dir.join("meta.json")).unwrap()).unwrap();
        assert!(meta.as_object_mut().unwrap().remove("manifest_digest").is_some());
        fs::write(dir.join("meta.json"), meta.to_string()).unwrap();
        fs::remove_file(dir.join("manifest.json")).unwrap();
    }
}

fn ino(path: &Path) -> [u64; 2] {
    use std::os::unix::fs::MetadataExt;
    let m = fs::symlink_metadata(path).unwrap();
    [m.dev(), m.ino()]
}

#[test]
fn intermittent_git_failure_does_not_split_the_snapshot_store() {
    let f = Fixture::with_presets(STACK);
    let a = f.repo();
    f.compile(&a);
    f.ok(&a, &["up"]);
    f.ok(&a, &["down"]);
    let project = f.ok(&a, &["snapshot", "list"])["project"].clone();
    assert_eq!(project["kind"], "git");

    // Only the identity query fails, only on the selected commands. The
    // repository and the rest of Git are available throughout.
    native::write_exe(&f.sandbox.bin().join("git"), r#"#!/bin/sh
if [ "$FAIL_IDENTITY" = yes ] && [ "$3 $4 $5 $6" = "rev-parse --path-format=absolute --git-common-dir --show-toplevel" ]; then
  echo failed >> "$REVIEW_FIXTURE/failed-query"
  exit 128
fi
PATH=/usr/bin:/bin exec git "$@"
"#);
    let failing = |at: &Path, args: &[&str]| {
        let out = f.command(at, args).arg("--json").env("FAIL_IDENTITY", "yes").output().unwrap();
        let response = result(&out);
        assert_eq!(response["ok"], true, "{args:?}: {response}");
        response["data"].clone()
    };
    let during = failing(&a, &["snapshot", "list"]);
    let after = f.ok(&a, &["snapshot", "list"]);
    assert!(f.root.join("failed-query").exists());
    assert_eq!(during["project"], project);
    assert_eq!(after["project"], project);

    assert_eq!(failing(&a, &["snapshot", "save", "both"])["project"], project);
    f.ok(&a, &["snapshot", "save", "spare"]);
    let listed = f.ok(&a, &["snapshot", "list"]);
    assert_eq!(listed["snapshots"].as_array().unwrap().len(), 2, "{listed}");
    assert_eq!(failing(&a, &["snapshot", "list"]), listed);
    fs::write(f.data_dir(&a).join("applied"), "original").unwrap();
    assert_eq!(failing(&a, &["snapshot", "restore", "spare"])["project"], project);
    assert_eq!(f.applied(&a), "migrate\nseed\n");

    let b = f.root.join("wt");
    git(&a, &["worktree", "add", "-q", b.to_str().unwrap()]);
    f.compile(&b);
    assert_eq!(failing(&b, &["snapshot", "list"]), listed);
    for root in [&a, &b] {
        let sub = root.join("sub project");
        fs::create_dir(&sub).unwrap();
        let distinct = failing(&sub, &["snapshot", "list"]);
        assert_eq!(distinct, f.ok(&sub, &["snapshot", "list"]));
        assert_eq!(distinct["project"]["subdir"], "sub project");
        assert_ne!(distinct["project"]["id"], project["id"]);
        assert_eq!(distinct["snapshots"], json!([]));
    }
    let plain = f.root.join("plain");
    fs::create_dir(&plain).unwrap();
    let outside = failing(&plain, &["snapshot", "list"]);
    assert_eq!(outside["project"]["kind"], "checkout");
    assert_eq!(outside, f.ok(&plain, &["snapshot", "list"]));
    failing(&b, &["up", "--from-snapshot", "both"]);
    assert_eq!(f.applied(&b), "migrate\nseed\n");
    f.ok(&b, &["down"]);
}

#[test]
fn a_changed_snapshot_is_refused_before_stopping_claiming_or_restoring_any_service() {
    let f = Fixture::with_presets(&two_services());
    let a = f.repo();
    f.compile(&a);
    f.ok(&a, &["up"]);
    fs::write(f.data_of(&a, "cache").join("example"), "saved").unwrap();
    f.ok(&a, &["snapshot", "save", "both"]);
    let session = f.ok(&a, &["status"])["session"]["services"].clone();
    let ids = || [ino(&f.data_of(&a, "db")), ino(&f.data_of(&a, "cache"))];
    let before = ids();
    fs::write(f.data_dir(&a).join("applied"), "checkout only").unwrap();
    fs::write(f.snapshot_dir("both").join("data/cache/example"), "damaged").unwrap();

    let restore = f.json(&a, &["snapshot", "restore", "both"]);
    // Existing data would normally be skipped. The entire snapshot is still checked.
    let skipped = f.json(&a, &["up", "--from-snapshot", "both"]);
    let after = f.ok(&a, &["status"]);
    f.ok(&a, &["down"]);

    let b = f.root.join("wt");
    git(&a, &["worktree", "add", "-q", b.to_str().unwrap()]);
    f.compile(&b);
    let up = f.json(&b, &["up", "--from-snapshot", "both"]);
    for response in [&restore, &skipped, &up] {
        assert_eq!(response["error"]["code"], "snapshot_invalid", "{response}");
        let message = response["error"]["message"].as_str().unwrap();
        assert!(message.contains("cache") && message.contains("example") && message.contains("size"), "{response}");
    }
    assert_eq!(ids(), before);
    assert_eq!(f.applied(&a), "checkout only");
    assert_eq!(after["healthy"], true, "{after}");
    for service in ["db", "cache"] {
        let pid = &session[service]["pid"];
        assert!(pid.is_number(), "{session}");
        assert_eq!(&after["session"]["services"][service]["pid"], pid, "{after}");
        assert!(!f.data_of(&b, service).exists());
        assert!(!f.data_of(&b, service).with_file_name(format!("{service}.stack-checkout")).exists());
    }
    assert!(!f.journal(&a).exists() && !f.journal(&b).exists());
}

#[test]
fn a_snapshot_changed_after_preflight_cannot_recover_or_restart_on_a_pending_swap() {
    use std::time::{Duration, Instant};
    let f = Fixture::with_presets(STACK);
    let a = f.repo();
    f.compile(&a);
    f.ok(&a, &["up"]);
    f.ok(&a, &["snapshot", "save", "base"]);
    let target = f.data_dir(&a).canonicalize().unwrap();
    let before = ino(&target);
    let fresh = target.with_file_name(".db.stack-restore-99-1");
    fs::create_dir(&fresh).unwrap();
    let journal = json!({
        "snapshot": "previous", "phase": "swapping", "token": "t", "markers": {},
        "swaps": [{ "service": "db", "dir": f.data_dir(&a), "target": target, "fresh": fresh,
            "aside": target.with_file_name(".db.stack-old-99-1"), "old": before, "new": ino(&fresh) }],
    }).to_string();
    fs::write(f.journal(&a), &journal).unwrap();

    // After preflight, the restore takes the gate and waits for our shared
    // project lock. Change the snapshot between its two checks without a race.
    let state = f.sandbox.state();
    let project = stack::state::project_lock_shared(&state, &a, false).unwrap();
    let gate = state.join("projects").join(format!("{}.gate.lock", stack::state::project_key(&a)));
    let mut child = f.command(&a, &["--json", "snapshot", "restore", "base"])
        .stdout(std::process::Stdio::piped()).spawn().unwrap();
    let until = Instant::now() + Duration::from_secs(30);
    let queued = loop {
        if stack::state::FileLock::try_acquire(&gate).unwrap().is_none() {
            break true;
        }
        if child.try_wait().unwrap().is_some() || Instant::now() >= until {
            break false;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    fs::write(f.snapshot_dir("base").join("data/db/applied"), "damage").unwrap();
    drop(project);
    let refused = result(&child.wait_with_output().unwrap());
    assert!(queued, "restore did not reach its project lock: {refused}");
    assert_eq!(refused["error"]["code"], "snapshot_invalid", "{refused}");
    let details = refused["error"]["details"].as_array().unwrap();
    assert!(details.iter().any(|step| step["left_stopped"] == json!(["db"])), "{refused}");
    assert_eq!(ino(&target), before);
    assert_eq!(fs::read_to_string(f.journal(&a)).unwrap(), journal);
    assert!(fresh.exists());
    assert_ne!(f.ok(&a, &["status"])["healthy"], true, "no restart on a pending swap");
    f.ok(&a, &["up"]);
    assert!(!fresh.exists() && !f.journal(&a).exists());
    assert_eq!(f.applied(&a), "migrate\nseed\n");
    f.ok(&a, &["down"]);
}

#[test]
fn both_restore_paths_accept_unindexed_snapshots_and_refuse_future_formats() {
    let f = Fixture::with_presets(STACK);
    let a = f.repo();
    f.compile(&a);
    f.ok(&a, &["up"]);
    let saved = f.ok(&a, &["snapshot", "save", "base"]);
    f.ok(&a, &["down", "--purge"]);
    let dir = f.snapshot_dir("base");
    let bytes = fs::read(dir.join("manifest.json")).unwrap();
    let digest = format!("sha256:{}", stack::hash::sha256_hex(&bytes));
    assert_eq!(saved["meta"]["manifest_digest"], digest);
    assert_eq!(saved["meta"]["format"], 1);
    // Listing reads only meta.json and never includes the entries.
    fs::rename(dir.join("manifest.json"), dir.join("aside")).unwrap();
    let listed = f.ok(&a, &["snapshot", "list"]);
    assert_eq!(listed["snapshots"][0], saved["meta"]);
    assert!(!listed.to_string().contains("applied"));
    assert_eq!(f.json(&a, &["up", "--from-snapshot", "base"])["error"]["code"], "snapshot_invalid");
    fs::rename(dir.join("aside"), dir.join("manifest.json")).unwrap();

    f.without_manifest("base");
    let meta = dir.join("meta.json");
    let old = fs::read(&meta).unwrap();
    let mut future: Value = serde_json::from_slice(&old).unwrap();
    future["format"] = json!(2);
    fs::write(&meta, future.to_string()).unwrap();
    for args in [&["snapshot", "restore", "base"][..], &["up", "--from-snapshot", "base"], &["snapshot", "list"]] {
        let refused = f.json(&a, args);
        assert_eq!(refused["error"]["code"], "snapshot_invalid", "{refused}");
        assert!(refused["error"]["message"].as_str().unwrap().contains("format 2"), "{refused}");
        assert!(!f.data_dir(&a).exists() && !f.journal(&a).exists());
    }
    fs::write(&meta, old).unwrap();
    f.ok(&a, &["up", "--from-snapshot", "base"]);
    assert_eq!(f.applied(&a), "migrate\nseed\n");
    fs::write(f.data_dir(&a).join("applied"), "new").unwrap();
    f.ok(&a, &["snapshot", "restore", "base"]);
    assert_eq!(f.applied(&a), "migrate\nseed\n");
    f.ok(&a, &["down"]);
}

#[cfg(target_os = "linux")]
#[test]
fn snapshot_paths_round_trip_non_utf8_bytes_without_aliasing_text_names() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let f = Fixture::with_presets(STACK);
    let a = f.repo();
    f.compile(&a);
    f.ok(&a, &["up"]);
    let names = [b"hex:ff".as_slice(), "\u{fffd}".as_bytes(), b"\xfe", b"\xff"];
    let data = f.data_dir(&a);
    for name in names {
        fs::write(data.join(OsStr::from_bytes(name)), name).unwrap();
    }
    f.ok(&a, &["snapshot", "save", "base"]);
    let dir = f.snapshot_dir("base");
    let manifest: Value = serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    let entries = manifest["services"]["db"].as_array().unwrap();
    let paths: Vec<_> = entries.iter().map(|e| e["path"].clone()).collect();
    assert!(paths.contains(&json!("hex:ff")));
    assert!(paths.ends_with(&[json!("\u{fffd}"), json!({"hex": "fe"}), json!({"hex": "ff"})]), "{paths:?}");
    for name in names {
        fs::remove_file(data.join(OsStr::from_bytes(name))).unwrap();
    }
    f.ok(&a, &["snapshot", "restore", "base"]);
    for name in names {
        assert_eq!(fs::read(data.join(OsStr::from_bytes(name))).unwrap(), name);
    }
    fs::write(dir.join("data/db").join(OsStr::from_bytes(b"\xfe")), "changed").unwrap();
    let refused = f.json(&a, &["snapshot", "restore", "base"]);
    assert_eq!(refused["error"]["code"], "snapshot_invalid", "{refused}");
    assert!(refused["error"]["message"].as_str().unwrap().contains("hex:fe"), "{refused}");
    f.ok(&a, &["down"]);
}

#[test]
fn restored_data_resumes_init_where_the_snapshot_stopped() {
    let f = Fixture::with_presets(STACK);
    let a = f.repo();
    f.compile(&a);
    fs::write(f.root.join("fail-seed"), "").unwrap();
    assert_eq!(f.json(&a, &["up"])["error"]["code"], "init_failed");
    assert_eq!(f.applied(&a), "migrate\n");
    // Saved with init failed after `migrate`: the snapshot records where it stopped.
    let saved = f.ok(&a, &["snapshot", "save", "half"]);
    let db = &saved["meta"]["services"]["db"];
    assert_eq!(db["init"], "failed", "{saved}");
    assert!(db.get("init_digest").is_none(), "never counted as done: {saved}");
    assert_eq!(db["init_resume"]["completed"][0]["task"], "migrate", "{saved}");
    assert_eq!(db["init_resume"]["failed_task"], "seed", "{saved}");
    f.ok(&a, &["down"]);
    fs::remove_file(f.root.join("fail-seed")).unwrap();

    // Restored, `up` resumes from the failed task, exactly as the source checkout would.
    let b = f.root.join("wt");
    git(&a, &["worktree", "add", "-q", b.to_str().unwrap()]);
    f.compile(&b);
    let log = f.tasks_log();
    let up = f.ok(&b, &["up", "--from-snapshot", "half"]);
    assert_eq!(up["init"]["db"], json!({ "status": "done", "ran": ["seed"], "resumed_after": ["migrate"] }), "{up}");
    assert_eq!(f.applied(&b), "migrate\nseed\n");
    assert_eq!(f.tasks_log(), format!("{log}{} seed\n", f.data_dir(&b).display()), "only the failed task ran, once");
    // Restored again over it: the same replay, from the same point.
    let restored = f.ok(&b, &["snapshot", "restore", "half"]);
    assert_eq!(restored["restarted"], json!(["db"]), "{restored}");
    assert_eq!(f.ok(&b, &["status"])["init"]["db"], "failed");
    let up = f.ok(&b, &["up"]);
    assert_eq!(up["init"]["db"]["ran"], json!(["seed"]), "{up}");
    f.ok(&b, &["down"]);
}

#[test]
fn a_restore_of_several_services_changes_all_or_none() {
    let f = Fixture::with_presets(&two_services());
    let a = f.repo();
    f.compile(&a);
    f.ok(&a, &["up"]);
    let saved = f.ok(&a, &["snapshot", "save", "both"]);
    assert_eq!(saved["meta"]["services"].as_object().unwrap().keys().collect::<Vec<_>>(), ["db", "cache"], "{saved}");
    f.ok(&a, &["snapshot", "save", "spare"]);
    for service in ["db", "cache"] {
        fs::write(f.data_of(&a, service).join("since"), "written after the snapshot").unwrap();
    }
    let before = [ino(&f.data_of(&a, "db")), ino(&f.data_of(&a, "cache"))];

    // A missing service is caught by the index. Without an index the second
    // service's copy fails as before: the first is not replaced either.
    fs::remove_dir_all(f.snapshot_dir("both").join("data/cache")).unwrap();
    let invalid = f.json(&a, &["snapshot", "restore", "both"]);
    assert_eq!(invalid["error"]["code"], "snapshot_invalid", "{invalid}");
    assert_eq!([ino(&f.data_of(&a, "db")), ino(&f.data_of(&a, "cache"))], before);
    f.without_manifest("both");
    let failed = f.json(&a, &["snapshot", "restore", "both"]);
    let error = &failed["error"];
    assert_eq!(error["code"], "snapshot_failed", "{failed}");
    let services = error["details"].as_array().unwrap().iter().find_map(|d| d["services"].as_array()).unwrap();
    let outcomes: Vec<(&str, &str)> = services.iter().map(|s| (s["service"].as_str().unwrap(), s["outcome"].as_str().unwrap())).collect();
    assert_eq!(outcomes, [("db", "unchanged"), ("cache", "unchanged")], "{failed}");
    assert_eq!([ino(&f.data_of(&a, "db")), ino(&f.data_of(&a, "cache"))], before);
    assert!(f.data_of(&a, "db").join("since").exists() && f.data_of(&a, "cache").join("since").exists());
    let status = f.ok(&a, &["status"]);
    assert_eq!(status["healthy"], true, "the services were started again on their data: {status}");
    assert!(!f.journal(&a).exists());

    // A whole snapshot replaces both, and the init state of the restored data is recorded.
    let restored = f.ok(&a, &["snapshot", "restore", "spare"]);
    let mut restarted: Vec<&str> = restored["restarted"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    restarted.sort();
    assert_eq!(restarted, ["cache", "db"], "{restored}");
    assert!(!f.data_of(&a, "db").join("since").exists() && !f.data_of(&a, "cache").join("since").exists());
    assert_eq!(f.applied(&a), "migrate\nseed\n");
    assert_eq!(f.ok(&a, &["status"])["init"]["db"], "done");
    let parent: Vec<String> = fs::read_dir(f.data_dir(&a).parent().unwrap()).unwrap().flatten().map(|e| e.file_name().into_string().unwrap()).filter(|n| n.contains(".stack-restore") || n.contains(".stack-old")).collect();
    assert!(parent.is_empty(), "no copy or old data is left: {parent:?}");
    f.ok(&a, &["down"]);
}

#[test]
fn up_finishes_or_refuses_a_restore_that_was_interrupted() {
    let f = Fixture::with_presets(&two_services());
    let a = f.repo();
    f.compile(&a);
    f.ok(&a, &["up"]);
    f.ok(&a, &["snapshot", "save", "broken"]);
    fs::remove_file(f.snapshot_dir("broken").join("manifest.json")).unwrap();
    f.ok(&a, &["down"]);
    let log = f.tasks_log();

    // As a crash leaves it: db exchanged with its restored copy, the journal not committed.
    let data = f.data_dir(&a);
    let target = data.canonicalize().unwrap();
    let old = ino(&target);
    let fresh = target.with_file_name(".db.stack-restore-99-1");
    let copy = target.with_file_name("copy");
    fs::create_dir(&copy).unwrap();
    fs::write(copy.join("applied"), "restored\n").unwrap();
    fs::rename(&target, &fresh).unwrap();
    fs::rename(&copy, &target).unwrap();
    let journal = json!({
        "snapshot": "x", "phase": "swapping", "token": "t", "markers": { "db": null },
        "swaps": [{ "service": "db", "dir": data, "target": target, "fresh": fresh, "aside": target.with_file_name(".db.stack-old-99-1"), "old": old, "new": ino(&target) }],
    });
    fs::create_dir_all(f.journal(&a).parent().unwrap()).unwrap();
    fs::write(f.journal(&a), journal.to_string()).unwrap();

    // A refused snapshot must not even roll back the earlier interrupted swap.
    for args in [["snapshot", "restore", "broken"], ["up", "--from-snapshot", "broken"]] {
        let refused = f.json(&a, &args);
        assert_eq!(refused["error"]["code"], "snapshot_invalid", "{refused}");
        assert_eq!(ino(&fresh), old);
        assert_eq!(f.applied(&a), "restored\n");
        assert_eq!(fs::read_to_string(f.journal(&a)).unwrap(), journal.to_string());
    }

    let up = f.ok(&a, &["up"]);
    let step = up["steps"].as_array().unwrap().iter().find(|s| s["step"] == "recover_restore").unwrap_or_else(|| panic!("{up}"));
    assert_eq!(step["detail"]["interrupted_restore"], "rolled_back", "{up}");
    assert_eq!(ino(&target), old, "the very directory that was there is back");
    assert_eq!(f.applied(&a), "migrate\nseed\n");
    assert_eq!(up["init"]["db"]["status"], "done", "{up}");
    assert_eq!(f.tasks_log(), log, "no init task ran: the data is the one init ran against");
    assert!(!fresh.exists() && !f.journal(&a).exists());

    // One that cannot be undone (the old data is nowhere to be found): nothing starts on it,
    // and nothing copies it.
    f.ok(&a, &["up"]);
    f.ok(&a, &["snapshot", "save", "now"]);
    let journal = json!({
        "snapshot": "x", "phase": "swapping", "token": "t", "markers": {},
        "swaps": [{ "service": "db", "dir": data, "target": target, "fresh": fresh, "aside": target.with_file_name(".db.stack-old-99-1"), "old": [1, 2], "new": [3, 4] }],
    });
    fs::write(f.journal(&a), journal.to_string()).unwrap();
    let restore = f.json(&a, &["snapshot", "restore", "x"]);
    assert_eq!(restore["error"]["code"], "snapshot_not_found", "checked before anything stops: {restore}");
    let restore = f.json(&a, &["snapshot", "restore", "now"]);
    assert_eq!(restore["error"]["code"], "restore_incomplete", "{restore}");
    let services = restore["error"]["details"].as_array().unwrap().iter().find_map(|d| d["services"].as_array()).unwrap();
    assert_eq!(services[0]["outcome"], "manual_recovery", "{restore}");
    let progress = restore["error"]["details"].as_array().unwrap().iter().find(|d| d.get("left_stopped").is_some()).unwrap_or_else(|| panic!("{restore}"));
    let mut left: Vec<&str> = progress["left_stopped"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    left.sort();
    assert_eq!(left, ["cache", "db"], "{restore}");
    let status = f.json(&a, &["status"]);
    assert_ne!(status["data"]["healthy"], true, "nothing was started on that data: {status}");
    assert_eq!(f.json(&a, &["snapshot", "save", "later"])["error"]["code"], "restore_incomplete");
    let up = f.json(&a, &["up"]);
    assert_eq!(up["error"]["code"], "restore_incomplete", "{up}");
    // Resolved by hand, as the hint says: the journal removed, `up` starts again.
    fs::remove_file(f.journal(&a)).unwrap();
    f.ok(&a, &["up"]);
    f.ok(&a, &["down"]);
}

#[test]
fn an_interrupted_restore_is_finished_only_with_every_service_it_covers_stopped() {
    let f = Fixture::with_presets(&two_services());
    let a = f.repo();
    f.compile(&a);
    f.ok(&a, &["up"]);
    // As a crash leaves it before any swap: cache's restored copy made, nothing replaced yet.
    let cache = f.data_of(&a, "cache").canonicalize().unwrap();
    let before = ino(&cache);
    let fresh = cache.with_file_name(".cache.stack-restore-99-1");
    fs::create_dir(&fresh).unwrap();
    let journal = |service: &str, target: &Path| {
        json!({
            "snapshot": "x", "phase": "swapping", "token": "t", "markers": {},
            "swaps": [{ "service": service, "dir": f.data_of(&a, "cache"), "target": target, "fresh": fresh, "aside": target.with_file_name(".cache.stack-old-99-1"), "old": ino(target), "new": ino(&fresh) }],
        })
        .to_string()
    };
    fs::create_dir_all(f.journal(&a).parent().unwrap()).unwrap();
    fs::write(f.journal(&a), journal("cache", &cache)).unwrap();

    // `restart` neither starts services on that data nor rebinds it; it changes nothing.
    let restart = f.json(&a, &["restart", "db"]);
    assert_eq!(restart["error"]["code"], "restore_incomplete", "{restart}");
    assert!(f.journal(&a).exists() && fresh.exists());
    assert_eq!(f.ok(&a, &["status"])["healthy"], true, "nothing was stopped");

    // A save of db alone also stops cache, which the restore covers, before finishing it, and
    // starts both again after.
    let saved = f.ok(&a, &["snapshot", "save", "db-only", "--service", "db"]);
    let mut restarted: Vec<&str> = saved["restarted"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    restarted.sort();
    assert_eq!(restarted, ["cache", "db"], "{saved}");
    let copy = saved["steps"].as_array().unwrap().iter().find(|s| s["step"] == "copy").unwrap_or_else(|| panic!("{saved}"));
    assert_eq!(copy["detail"]["interrupted_restore"]["interrupted_restore"], "rolled_back", "{saved}");
    assert_eq!(ino(&cache), before);
    assert!(!fresh.exists() && !f.journal(&a).exists());
    assert_eq!(f.ok(&a, &["status"])["healthy"], true);
    f.ok(&a, &["restart", "db"]);

    // A journaled service stack.toml no longer defines is checked all the same. Still running,
    // it cannot be stopped from here: the save is refused before anything stops or any data is
    // touched (SnapshotAtomicity's StopRefused).
    f.rewrite_stack(&a, STACK);
    git(&a, &["commit", "-qam", "drop cache"]);
    f.compile(&a);
    fs::create_dir(&fresh).unwrap();
    fs::write(f.journal(&a), journal("cache", &cache)).unwrap();
    let refused = f.json(&a, &["snapshot", "save", "after", "--service", "db"]);
    assert_eq!(refused["error"]["code"], "stop_unconfirmed", "{refused}");
    assert!(refused["error"]["message"].as_str().unwrap().contains("no data was touched"), "{refused}");
    assert!(f.journal(&a).exists() && fresh.exists(), "the restore is left as it was");
    assert_eq!(ino(&cache), before);
    assert_eq!(f.json(&a, &["snapshot", "list"])["data"]["snapshots"].as_array().unwrap().iter().filter(|s| s["name"] == "after").count(), 0, "nothing saved");

    // Not running, the restore is finished.
    f.ok(&a, &["down"]);
    let saved = f.ok(&a, &["snapshot", "save", "after", "--service", "db"]);
    let copy = saved["steps"].as_array().unwrap().iter().find(|s| s["step"] == "copy").unwrap_or_else(|| panic!("{saved}"));
    assert_eq!(copy["detail"]["interrupted_restore"]["interrupted_restore"], "rolled_back", "{saved}");
    assert!(!fresh.exists() && !f.journal(&a).exists());
}

#[test]
fn a_committed_restore_whose_copy_vanished_is_never_recorded() {
    let f = Fixture::with_presets(STACK);
    let a = f.repo();
    f.compile(&a);
    f.ok(&a, &["up"]);
    f.ok(&a, &["down"]);
    let markers = || fs::read_to_string(f.root.join("state/init").join(format!("{}.json", stack::state::project_key(&a)))).unwrap_or_default();
    let ledger = || fs::read_to_string(f.root.join("state/data.json")).unwrap();
    let (markers_before, ledger_before) = (markers(), ledger());
    // As a committed restore whose recording was interrupted leaves it, but the restored copy
    // is no longer at db's place: what is there is the data that was there before the restore.
    let data = f.data_dir(&a);
    let target = data.canonicalize().unwrap();
    let aside = target.with_file_name(".db.stack-old-99-1");
    fs::create_dir(&aside).unwrap();
    fs::write(aside.join("applied"), "old data\n").unwrap();
    let token = stack::checkout::token(&a).unwrap();
    let journal = json!({
        "snapshot": "x", "phase": "committed", "token": token, "markers": { "db": null },
        "swaps": [{ "service": "db", "dir": data, "target": target, "fresh": target.with_file_name(".db.stack-restore-99-1"), "aside": aside, "old": ino(&aside), "new": [1, 2] }],
    });
    fs::create_dir_all(f.journal(&a).parent().unwrap()).unwrap();
    fs::write(f.journal(&a), journal.to_string()).unwrap();

    for args in [&["up"][..], &["snapshot", "save", "y"][..]] {
        let out = f.json(&a, args);
        assert_eq!(out["error"]["code"], "restore_incomplete", "{args:?}: {out}");
        assert!(out["error"]["message"].as_str().unwrap().contains("is no longer the restored copy"), "{out}");
        let services = out["error"]["details"].as_array().unwrap().iter().find_map(|d| d["services"].as_array()).unwrap();
        assert_eq!(services[0]["outcome"], "manual_recovery", "{out}");
        assert_eq!(services[0]["old_data"], json!(aside), "{out}");
        // Nothing recorded, rebound or removed.
        assert!(f.journal(&a).exists() && aside.join("applied").exists(), "{args:?}");
        assert_eq!((markers(), ledger()), (markers_before.clone(), ledger_before.clone()), "{args:?}");
    }
    // Resolved by hand, as the hint says.
    fs::remove_file(f.journal(&a)).unwrap();
    fs::remove_dir_all(&aside).unwrap();
    f.ok(&a, &["up"]);
    f.ok(&a, &["down"]);
}

#[test]
fn no_init_reports_a_migration_changed_by_setup_as_stale() {
    let manifest = STACK.replace("[tasks.migrate]", "[tasks.migrate]\ninputs = ['migration.sql']")
        .replace("[services.db]", "[services.db]\nsetup = 'if test -f update; then echo new > migration.sql; fi'");
    let f = Fixture::with_presets(&manifest);
    let a = f.repo();
    fs::write(a.join("migration.sql"), "old").unwrap();
    f.compile(&a);
    f.ok(&a, &["up"]);
    f.ok(&a, &["down"]);
    fs::write(a.join("update"), "").unwrap();
    let skipped = f.ok(&a, &["up", "--no-init"]);
    assert_eq!(fs::read_to_string(a.join("migration.sql")).unwrap(), "new\n");
    assert_eq!(skipped["init"]["db"]["status"], "stale", "{skipped}");
    assert_eq!(f.ok(&a, &["status"])["init"]["db"], "stale");
    assert_eq!(f.applied(&a), "migrate\nseed\n");
}

#[test]
fn edited_migration_makes_live_and_restored_init_stale_until_reinit() {
    let manifest = STACK.replace("[tasks.migrate]", "[tasks.migrate]\ninputs = ['migrations/**']")
        .replace("echo migrate >>", "cat migrations/*.sql >>");
    let f = Fixture::with_presets(&manifest);
    let a = f.repo();
    let file = "migrations/001.sql";
    let empty = f.json(&a, &["compile"]);
    assert_eq!(empty["error"]["code"], "init_invalid", "{empty}");
    assert!(empty["error"]["message"].as_str().unwrap().contains("migrations/**"));
    fs::create_dir(a.join("migrations")).unwrap();
    fs::write(a.join(file), "v1\n").unwrap();
    git(&a, &["add", file]);
    git(&a, &["commit", "-qm", "v1"]);
    f.compile(&a);
    f.ok(&a, &["up"]);
    assert_eq!(f.applied(&a), "v1\nseed\n");
    f.ok(&a, &["snapshot", "save", "base"]);
    use std::os::unix::fs::PermissionsExt;
    let renamed = a.join("migrations/renamed.sql");
    fs::rename(a.join(file), &renamed).unwrap();
    assert_eq!(f.ok(&a, &["status"])["init"]["db"], "stale");
    fs::rename(&renamed, a.join(file)).unwrap();
    fs::set_permissions(a.join(file), fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(f.ok(&a, &["status"])["init"]["db"], "stale");
    fs::set_permissions(a.join(file), fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(f.ok(&a, &["status"])["init"]["db"], "done");
    fs::write(a.join("migrations/002.sql"), "added\n").unwrap();
    assert_eq!(f.ok(&a, &["status"])["init"]["db"], "stale");
    assert_eq!(f.ok(&a, &["up"])["init"]["db"]["status"], "stale");
    assert_eq!(f.ok(&a, &["snapshot", "save", "old"])["meta"]["services"]["db"]["init"], "stale");
    assert_eq!(f.applied(&a), "v1\nseed\n");
    f.ok(&a, &["down"]);

    for (name, restore) in [("restored", true), ("fresh", false)] {
        let b = f.root.join(name);
        git(&a, &["worktree", "add", "-q", b.to_str().unwrap()]);
        fs::write(b.join(file), "v2\n").unwrap();
        f.compile(&b);
        if restore {
            let up = f.ok(&b, &["up", "--from-snapshot", "base"]);
            assert_eq!(up["init"]["db"]["status"], "stale", "{up}");
            assert!(up["init"]["db"].get("ran").is_none());
            assert_eq!(f.ok(&b, &["status"])["init"]["db"], "stale");
            assert_eq!(f.applied(&b), "v1\nseed\n");
            f.ok(&b, &["up", "--reinit", "db"]);
            assert_eq!(f.applied(&b), "v1\nseed\nv2\nseed\n");
            f.ok(&b, &["snapshot", "restore", "old"]);
            assert_eq!(f.ok(&b, &["status"])["init"]["db"], "stale");
        } else {
            assert_eq!(f.ok(&b, &["up"])["init"]["db"]["status"], "done");
            assert_eq!(f.applied(&b), "v2\nseed\n");
            fs::write(b.join("migrations/002.sql"), "added\n").unwrap();
            f.ok(&b, &["up", "--reinit", "db"]);
            fs::remove_file(b.join("migrations/002.sql")).unwrap();
            assert_eq!(f.ok(&b, &["status"])["init"]["db"], "stale");
        }
        f.ok(&b, &["down", "--purge"]);
    }
}

#[test]
fn changed_inputs_invalidate_a_completed_prefix_after_init_fails() {
    let f = Fixture::with_presets(&STACK.replace("[tasks.migrate]", "[tasks.migrate]\ninputs = ['migration.txt']"));
    let a = f.repo();
    fs::write(a.join("migration.txt"), "before").unwrap();
    f.compile(&a);
    fs::write(f.root.join("fail-seed"), "").unwrap();
    assert_eq!(f.json(&a, &["up"])["error"]["code"], "init_failed");
    fs::remove_file(f.root.join("fail-seed")).unwrap();
    fs::write(a.join("migration.txt"), "after").unwrap();
    assert_eq!(f.ok(&a, &["up"])["init"]["db"]["ran"], json!(["migrate", "seed"]));
    assert_eq!(f.applied(&a), "migrate\nmigrate\nseed\n");
    f.ok(&a, &["down"]);
}

#[path = "data_lifecycle/prepared.rs"]
mod prepared;
