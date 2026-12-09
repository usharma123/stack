//! Init tasks and snapshots, against the fake mise (tests/fakes/mise.sh), Stack running the
//! init tasks' bodies itself, and a fake `psql` that reports the data directory the supervisor started the server with (as
//! Postgres reports `-D`).
//!
//! Every scenario runs on both runtimes (`both_runtimes!`, see `tests/support/native.rs`).
//! Natively the `postgres` and `redis` presets run from Stack's store: the same stand-in
//! servers, packed as `usharma123/stack-binaries` publishes PostgreSQL 17.11 and Valkey 8.1.12
//! (`tests/support/servers.rs`), served from loopback and pinned in the committed version 4
//! `stack.lock`. With no provider to export it, an init task finds its data directory by asking
//! the server (`$DB_DATA` is the provider's answer on the default path).
#![cfg(unix)]

use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

use native::{Runtime, Sandbox};

#[path = "support/native.rs"]
mod native;
#[path = "support/python.rs"]
mod python;
#[path = "support/servers.rs"]
mod servers;

const FAKE_MISE: &str = include_str!("fakes/mise.sh");



const STACK: &str = r#"[services.db]
preset = "postgres"
version = "17"
init = ["migrate", "seed"]

[tasks.migrate]
run = 'D=${DB_DATA:-$(psql "$DATABASE_URL" -Atc "show data_directory")}; echo "$D migrate" >> "$REVIEW_FIXTURE/tasks.log"; echo migrate >> "$D/applied"'
services = ["db"]

[tasks.seed]
run = 'D=${DB_DATA:-$(psql "$DATABASE_URL" -Atc "show data_directory")}; test ! -f "$REVIEW_FIXTURE/fail-seed" || exit 4; echo "$D seed" >> "$REVIEW_FIXTURE/tasks.log"; echo seed >> "$D/applied"'
services = ["db"]
"#;

struct Fixture {
    /// The default path's directory, removed with the fixture.
    _dir: Option<TempDir>,
    /// The native path's sandbox (which holds the directory).
    sandbox: Option<Sandbox>,
    /// Everything the fixture writes is under it: `repo/`, `state/`, `tasks.log`.
    root: PathBuf,
    /// Each checkout's directory, by the name a test gives it (see `env_for`).
    roots: std::cell::RefCell<std::collections::HashMap<String, PathBuf>>,
    /// Natively, the pins [`Fixture::write_stack`] last locked in each directory.
    pins: std::cell::RefCell<std::collections::HashMap<PathBuf, String>>,
}

fn write_exe(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn git(dir: &Path, args: &[&str]) {
    // No global or system configuration and no hooks: nothing of the developer's runs or
    // writes outside the fixture.
    let out = Command::new("git")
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
    /// A Git repository at `repo/` whose committed stack.toml is `stack`.
    fn new(stack: &str) -> Self {
        Self::new_in(stack, None)
    }

    /// [`Fixture::new`] on `runtime`: natively, a [`Sandbox`] in place of the fake provider and
    /// servers.
    fn on(runtime: Runtime, stack: &str) -> Self {
        match runtime {
            Runtime::Default => Self::new(stack),
            Runtime::Native => {
                let sandbox = Sandbox::new();
                let root = sandbox.work().to_path_buf();
                Self::finish(None, Some(sandbox), root, stack)
            }
        }
    }

    /// [`Fixture::on`] whose presets run: natively the sandbox serves PostgreSQL 17.11 and
    /// Valkey 8.1.12 (the stand-in servers) and the committed stack.lock pins them.
    fn with_presets(runtime: Runtime, stack: &str) -> Self {
        Self::with_presets_in(runtime, stack, None)
    }

    /// [`Fixture::with_presets`], everything under `parent` when given (see [`Fixture::new_in`]).
    fn with_presets_in(runtime: Runtime, stack: &str, parent: Option<&Path>) -> Self {
        match runtime {
            Runtime::Default => Self::new_in(stack, parent),
            Runtime::Native => {
                let sandbox = Sandbox::serving(preset_releases());
                let root = sandbox.work().to_path_buf();
                if let Some(parent) = parent {
                    panic!("a native fixture cannot be put under {}: its sandbox is a temporary directory of its own", parent.display());
                }
                Self::finish(None, Some(sandbox), root, stack)
            }
        }
    }

    /// As [`Fixture::new`], with everything (state, data, snapshots) under `parent` when given.
    fn new_in(stack: &str, parent: Option<&Path>) -> Self {
        let dir = match parent {
            Some(parent) => tempfile::tempdir_in(parent).unwrap(),
            None => tempfile::tempdir().unwrap(),
        };
        let root = dir.path().to_path_buf();
        fs::create_dir(root.join("bin")).unwrap();
        write_exe(&root.join("bin/mise"), FAKE_MISE);
        servers::install(&root.join("bin"));
        // Knows no daemon by id, as once the fake supervisor stopped it.
        write_exe(&root.join("bin/pitchfork"), "#!/bin/sh\ncase \"$1 $2\" in 'status --json') echo 'daemon not found' >&2; exit 1 ;; esac\nexit 0\n");
        fs::write(root.join("daemons.json"), "[]").unwrap();
        Self::finish(Some(dir), None, root, stack)
    }

    fn finish(dir: Option<TempDir>, sandbox: Option<Sandbox>, root: PathBuf, stack: &str) -> Self {
        fs::create_dir(root.join("repo")).unwrap();
        fs::write(root.join("repo/stack.toml"), stack).unwrap();
        git(&root.join("repo"), &["init", "-q"]);
        git(&root.join("repo"), &["add", "stack.toml"]);
        // Natively, the pins of the releases the sandbox serves, committed: compile, here and in
        // every worktree, then reaches no network.
        if sandbox.as_ref().is_some_and(|s| !s.tools().is_empty()) {
            let mut pins = vec![("db", "17")];
            if stack.contains("[services.cache]") {
                pins.push(("cache", "8"));
            }
            fs::write(root.join("repo/stack.toml"), format!("{}{stack}", native::lock_table())).unwrap();
            fs::write(root.join("repo/stack.lock"), lock_of(&pins)).unwrap();
            git(&root.join("repo"), &["add", "stack.toml", "stack.lock"]);
        }
        git(&root.join("repo"), &["commit", "-q", "-m", "stack"]);
        let fixture = Self { _dir: dir, sandbox, root, roots: Default::default(), pins: Default::default() };
        fixture.env_for(&fixture.repo(), None);
        fixture
    }

    fn repo(&self) -> PathBuf {
        self.root.join("repo")
    }

    /// Write `dir`'s stack.toml. Natively, when `pins` (each preset service `text` composes,
    /// as it requests it) changed, also its lock, then compile it (offline: everything is
    /// pinned) to record its bundles; that compile's own result is not the question. Unchanged
    /// pins keep the lock, so a stack that does not compile still meets its bundles recorded.
    fn write_stack(&self, dir: &Path, text: &str, pins: &[(&str, &str)]) {
        if self.sandbox.is_none() {
            fs::write(dir.join("stack.toml"), text).unwrap();
            return;
        }
        fs::write(dir.join("stack.toml"), format!("{}{text}", native::lock_table())).unwrap();
        let lock = lock_of(pins);
        if self.pins.borrow().get(dir) != Some(&lock) {
            fs::write(dir.join("stack.lock"), &lock).unwrap();
            let _ = self.command(dir, &["compile"]).output().unwrap();
            self.pins.borrow_mut().insert(dir.to_path_buf(), lock);
        }
    }

    /// Rewrite `dir`'s stack.toml as `text` without changing what it pins: natively it keeps
    /// the `[lock] platforms` table [`Fixture::write_stack`] gave it on a machine outside the
    /// default platforms, so the pinned lock still covers it and nothing is resolved again.
    fn rewrite_stack(&self, dir: &Path, text: &str) {
        let table = if self.sandbox.is_some() { native::lock_table() } else { String::new() };
        fs::write(dir.join("stack.toml"), format!("{table}{text}")).unwrap();
    }

    /// Natively, nothing of the default path's ran or was written.
    fn assert_untouched(&self) {
        if let Some(sandbox) = &self.sandbox {
            sandbox.assert_untouched();
        }
    }

    fn command(&self, at: &Path, args: &[&str]) -> Command {
        if let Some(sandbox) = &self.sandbox {
            let mut command = sandbox.command_at(at, args);
            command.env("REVIEW_PYTHON", python::python());
            return command;
        }
        // `STACK_TEST_BINARY` runs a packaged binary in place of this build's.
        let binary = std::env::var_os("STACK_TEST_BINARY").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_stack")));
        let mut command = Command::new(binary);
        command
            .args(["-C", at.to_str().unwrap()])
            .args(args)
            .env("PATH", format!("{}:{}", self.root.join("bin").display(), std::env::var("PATH").unwrap()))
            .env("REVIEW_FIXTURE", &self.root)
            .env("REVIEW_PYTHON", python::python())
            .env("STACK_STATE_DIR", self.root.join("state"))
            .env("STACK_CACHE_DIR", self.root.join("cache"));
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

    /// Where Stack keeps `db`'s data for `checkout` (see `env_for`).
    fn data_dir(&self, checkout: &str) -> PathBuf {
        let root = self.roots.borrow()[checkout].clone();
        self.root.join("state/data").join(stack::state::project_key(&root)).join("db")
    }

    /// What the provider reports for `checkout`: its data directory, its port, its env.
    /// Natively there is no provider to answer: only the checkout's directory is recorded.
    fn env_for(&self, at: &Path, checkout: Option<&str>) {
        if self.sandbox.is_some() {
            if let Some(checkout) = checkout {
                self.roots.borrow_mut().insert(checkout.to_string(), at.canonicalize().unwrap());
            }
            return;
        }
        let mut env = json!({ "PATH": format!("{}:{}", self.root.join("bin").display(), std::env::var("PATH").unwrap()) });
        if let Some(checkout) = checkout {
            let ports = self.ok(at, &["inspect"])["ports"].clone();
            let port = ports["db"].as_u64().unwrap();
            if let Some(cache) = ports["cache"].as_u64() {
                env["REDIS_URL"] = json!(format!("redis://127.0.0.1:{cache}"));
            }
            self.roots.borrow_mut().insert(checkout.to_string(), at.canonicalize().unwrap());
            let data = self.data_dir(checkout);
            env["DATABASE_URL"] = json!(format!("postgresql://postgres@127.0.0.1:{port}/postgres"));
            env["DB_DATA"] = json!(data);
        }
        fs::write(self.root.join("env.json"), env.to_string()).unwrap();
    }

    fn tasks_log(&self) -> String {
        fs::read_to_string(self.root.join("tasks.log")).unwrap_or_default()
    }

    fn applied(&self, checkout: &str) -> String {
        fs::read_to_string(self.data_dir(checkout).join("applied")).unwrap_or_default()
    }
}

fn init_runs_once_per_data_directory_and_resumes_after_a_failure(runtime: Runtime) {
    let f = Fixture::with_presets(runtime, STACK);
    let a = f.repo();
    f.ok(&a, &["compile"]);
    f.env_for(&a, Some("A"));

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
    assert_eq!(f.applied("A"), "migrate\n");

    // The retry resumes from the failed task.
    fs::remove_file(f.root.join("fail-seed")).unwrap();
    let up = f.ok(&a, &["up"]);
    assert_eq!(up["init"]["db"], json!({ "status": "done", "ran": ["seed"], "resumed_after": ["migrate"] }), "{up}");
    assert_eq!(f.applied("A"), "migrate\nseed\n");
    // And an initialised database is never initialised again.
    let log = f.tasks_log();
    let up = f.ok(&a, &["up"]);
    assert_eq!(up["init"]["db"]["status"], "done");
    assert!(up["init"]["db"].get("ran").is_none(), "{up}");
    assert_eq!(f.tasks_log(), log);
    assert_eq!(f.ok(&a, &["status"])["init"]["db"], "done");

    // A changed task makes init stale: reported, not re-run, until --reinit.
    f.rewrite_stack(&a, &STACK.replace("echo seed >>", "echo seed2 >>"));
    f.ok(&a, &["compile"]);
    assert_eq!(f.ok(&a, &["status"])["init"]["db"], "stale");
    let up = f.ok(&a, &["up"]);
    assert_eq!(up["init"]["db"]["status"], "stale", "{up}");
    assert!(up["warnings"].as_array().unwrap().iter().any(|w| w.as_str().unwrap().contains("--reinit db")), "{up}");
    assert_eq!(f.applied("A"), "migrate\nseed\n");
    let up = f.ok(&a, &["up", "--reinit", "db"]);
    assert_eq!(up["init"]["db"]["ran"], json!(["migrate", "seed"]), "{up}");
    assert_eq!(f.applied("A"), "migrate\nseed\nmigrate\nseed2\n");
    assert_eq!(f.ok(&a, &["status"])["init"]["db"], "done");

    // A recreated data directory is a new database: init is pending again; --no-init skips it.
    f.ok(&a, &["down"]);
    // The init state outlives the session: a checkout not started still shows it.
    let out = f.command(&a, &["status"]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(out.status.code(), Some(0), "{text}");
    assert!(text.starts_with("not started; run `stack up`\n") && text.contains("db           init done"), "{text}");
    fs::remove_dir_all(f.data_dir("A")).unwrap();
    f.env_for(&a, Some("A"));
    let up = f.ok(&a, &["up", "--no-init"]);
    assert_eq!(up["init"]["db"]["status"], "pending", "{up}");
    assert_eq!(f.ok(&a, &["status"])["init"]["db"], "pending");
    let up = f.ok(&a, &["up"]);
    assert_eq!(up["init"]["db"]["ran"], json!(["migrate", "seed"]), "{up}");

    // A purge removes the data, and with it the record that it was initialised.
    let down = f.ok(&a, &["down", "--purge"]);
    assert_eq!(down["purge"]["complete"], true, "{down}");
    assert!(!f.data_dir("A").exists());
    assert_eq!(f.ok(&a, &["status"])["init"]["db"], "pending");
}

/// How snapshot `save` and `restore` copied the data, and the warning a full copy gets.
/// `STACK_SNAPSHOT_TEST_DIR` puts the fixture (state, data and store) on the filesystem under
/// test; `STACK_SNAPSHOT_CLONE` names the path the copies must take (`clonefile` on APFS,
/// `reflink` on XFS with reflink=1 or Btrfs, `copy` elsewhere). Without it, any path passes,
/// provided a `copy` is warned of and a clone is not.
fn snapshot_copies_say_how_they_were_made_and_warn_of_a_full_copy(runtime: Runtime) {
    let parent = std::env::var_os("STACK_SNAPSHOT_TEST_DIR").filter(|v| !v.is_empty()).map(PathBuf::from);
    let expected = std::env::var("STACK_SNAPSHOT_CLONE").ok().filter(|v| !v.is_empty());
    if let Some(e) = &expected {
        assert!(["clonefile", "reflink", "copy"].contains(&e.as_str()), "STACK_SNAPSHOT_CLONE={e} names no copy path");
    }
    let f = Fixture::with_presets_in(runtime, STACK, parent.as_deref());
    let a = f.repo();
    f.ok(&a, &["compile"]);
    f.env_for(&a, Some("A"));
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
            assert!(w.starts_with("db: copied ") && w.contains(" bytes in full"), "{w}");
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
    assert_eq!(f.applied("A"), "migrate\nseed\n");
    // The human output carries the warning on stderr.
    let out = f.command(&a, &["snapshot", "restore", "base"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stderr).contains("warning: db: copied "), how == "copy", "{}", String::from_utf8_lossy(&out.stderr));
    f.ok(&a, &["down"]);
}

fn snapshots_seed_a_worktree_without_running_init(runtime: Runtime) {
    let f = Fixture::with_presets(runtime, STACK);
    let a = f.repo();
    f.ok(&a, &["compile"]);
    f.env_for(&a, Some("A"));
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
    f.ok(&b, &["compile"]);
    let list = f.ok(&b, &["snapshot", "list"]);
    assert_eq!(list["snapshots"][0]["name"], "base", "worktrees share snapshots: {list}");
    f.env_for(&b, Some("B"));
    let missing = f.json(&b, &["up", "--from-snapshot", "nope"]);
    assert_eq!(missing["error"]["code"], "snapshot_not_found", "{missing}");
    assert!(!f.data_dir("B").exists(), "nothing started before the snapshot was checked");
    let log = f.tasks_log();
    let up = f.ok(&b, &["up", "--from-snapshot", "base"]);
    let restore = up["steps"].as_array().unwrap().iter().find(|s| s["step"] == "restore_snapshot").unwrap();
    assert_eq!(restore["detail"]["restored"][0]["service"], "db", "{up}");
    // A full copy is warned of among up's warnings, a clone not.
    let copied_in_full = |v: &Value| v["warnings"].as_array().is_some_and(|w| w.iter().any(|w| w.as_str().is_some_and(|w| w.starts_with("db: copied "))));
    assert_eq!(copied_in_full(&up), restore["detail"]["restored"][0]["copy"] == "copy", "{up}");
    assert_eq!(up["init"]["db"]["status"], "done", "{up}");
    assert_eq!(f.tasks_log(), log, "no init task ran in the restored worktree");
    assert_eq!(f.applied("B"), "migrate\nseed\n");

    // The restored data verifies as B's own instance, and carries nothing naming A's.
    let status = f.ok(&b, &["status"]);
    assert_eq!(status["checks"][0]["identity"], "instance", "{status}");
    assert_eq!(status["session"]["services"]["db"]["data_dir"], json!(f.data_dir("B")));
    assert_eq!(status["init"]["db"], "done");
    let a_path = f.data_dir("A").to_string_lossy().into_owned();
    for entry in walk(&f.data_dir("B")) {
        let text = fs::read(&entry).unwrap();
        assert!(!String::from_utf8_lossy(&text).contains(&a_path), "{} names A's data directory", entry.display());
    }

    // Running it again on existing data keeps that data.
    let again = f.ok(&b, &["up", "--from-snapshot", "base"]);
    let restore = again["steps"].as_array().unwrap().iter().find(|s| s["step"] == "restore_snapshot").unwrap();
    assert_eq!(restore["detail"]["skipped"][0]["reason"], "data directory exists", "{again}");
    assert!(!copied_in_full(&again), "nothing copied, nothing warned of: {again}");

    // Restoring explicitly replaces the data of a running checkout and restarts it.
    f.ok(&b, &["up", "--reinit", "db"]);
    assert_eq!(f.applied("B"), "migrate\nseed\nmigrate\nseed\n");
    let restored = f.ok(&b, &["snapshot", "restore", "base"]);
    assert_eq!(restored["restarted"], json!(["db"]), "{restored}");
    assert_eq!(f.applied("B"), "migrate\nseed\n");
    assert_eq!(f.ok(&b, &["status"])["init"]["db"], "done");
    // Its init digest is the one the snapshot satisfied: an edited task makes it stale.
    f.rewrite_stack(&b, &STACK.replace("echo seed >>", "echo seed2 >>"));
    f.ok(&b, &["compile"]);
    assert_eq!(f.ok(&b, &["status"])["init"]["db"], "stale");
    // The record names the restored directory, so a purge removes it, and with it its init.
    let down = f.ok(&b, &["down", "--purge"]);
    assert_eq!(down["purge"]["complete"], true, "{down}");
    assert!(!f.data_dir("B").exists());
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

fn snapshots_refuse_another_major_version_and_unsupported_services(runtime: Runtime) {
    let f = Fixture::with_presets(runtime, STACK);
    let a = f.repo();
    f.ok(&a, &["compile"]);
    f.env_for(&a, Some("A"));
    // Data Stack never recorded for this checkout is never copied.
    fs::create_dir_all(f.data_dir("A")).unwrap();
    let unrecorded = f.json(&a, &["snapshot", "save", "early", "--service", "db"]);
    assert_eq!(unrecorded["error"]["code"], "snapshot_failed", "{unrecorded}");
    fs::remove_dir_all(f.data_dir("A")).unwrap();
    // `up` records it; once stopped, the data is copied without starting anything.
    f.ok(&a, &["up", "--no-init"]);
    f.ok(&a, &["down"]);
    f.write_stack(&a, &format!("{STACK}\n[services.web]\nrun = 'true'\n"), &[("db", "17")]);
    f.ok(&a, &["compile"]);
    let saved = f.ok(&a, &["snapshot", "save", "v17", "--service", "db"]);
    assert_eq!(saved["restarted"], json!([]), "{saved}");
    assert_eq!(saved["meta"]["services"]["db"]["init"], "pending");
    assert_eq!(f.json(&a, &["snapshot", "save", "w", "--service", "web"])["error"]["code"], "snapshot_unsupported");
    assert_eq!(f.json(&a, &["snapshot", "save", "../x"])["error"]["code"], "usage");

    f.write_stack(&a, &STACK.replace("version = \"17\"", "version = \"18.1\""), &[("db", "18.1")]);
    f.ok(&a, &["compile"]);
    let refused = f.json(&a, &["snapshot", "restore", "v17"]);
    assert_eq!(refused["error"]["code"], "snapshot_incompatible", "{refused}");
    assert_eq!(fs::read_to_string(f.data_dir("A").join("PG_VERSION")).unwrap(), "17\n", "nothing was replaced");
    let up = f.json(&a, &["up", "--from-snapshot", "v17"]);
    assert_eq!(up["error"]["code"], "snapshot_incompatible", "{up}");
}

fn init_lists_are_validated_composed_and_shown_with_their_origin(runtime: Runtime) {
    let f = Fixture::with_presets(runtime, "[services.db]\npreset = 'postgres'\ninit = ['nope']\n");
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

both_runtimes! {
    a_service_without_a_data_directory_runs_init_once_per_checkout,
    mcp_exposes_snapshots_and_init_options,
    init_runs_once_per_data_directory_and_resumes_after_a_failure,
    snapshot_copies_say_how_they_were_made_and_warn_of_a_full_copy,
    snapshots_seed_a_worktree_without_running_init,
    snapshots_refuse_another_major_version_and_unsupported_services,
    init_lists_are_validated_composed_and_shown_with_their_origin,
    restored_data_resumes_init_where_the_snapshot_stopped,
    a_restore_of_several_services_changes_all_or_none,
    up_finishes_or_refuses_a_restore_that_was_interrupted,
    an_interrupted_restore_is_finished_only_with_every_service_it_covers_stopped,
    a_committed_restore_whose_copy_vanished_is_never_recorded,
}

fn a_service_without_a_data_directory_runs_init_once_per_checkout(runtime: Runtime) {
    let listen = r#"exec "$REVIEW_PYTHON" -c 'import os,socket,time; s=socket.socket(); s.bind(("127.0.0.1", int(os.environ["PORT"]))); s.listen(); time.sleep(600)'"#;
    let f = Fixture::on(runtime, &format!("[services.web]\nrun = '''{listen}'''\ninit = ['setup']\n[tasks.setup]\nrun = 'echo setup >> \"$REVIEW_FIXTURE/tasks.log\"'\n"));
    let a = f.repo();
    f.ok(&a, &["compile"]);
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

fn mcp_exposes_snapshots_and_init_options(runtime: Runtime) {
    let f = Fixture::on(runtime, STACK);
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
    // The session runs on the runtime the variant names: only the native path reports the
    // `native` provider and writes a version 4 lock, so a lost `STACK_RUNTIME` fails here.
    let compiled = by_id(5)["structuredContent"].clone();
    assert_eq!(compiled["ok"], true, "{compiled}");
    let lock = fs::read_to_string(plain.join("stack.lock")).unwrap();
    let version_4 = lock.lines().any(|l| l.trim() == "version = 4");
    if runtime.is_native() {
        assert_eq!(compiled["data"]["provider"], "native", "{compiled}");
        assert!(version_4, "{lock}");
    } else {
        assert_ne!(compiled["data"]["provider"], "native", "{compiled}");
        assert!(!version_4, "{lock}");
    }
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

impl Fixture {
    /// Where Stack keeps `service`'s data for `checkout`.
    fn data_of(&self, checkout: &str, service: &str) -> PathBuf {
        self.data_dir(checkout).with_file_name(service)
    }

    /// The restore journal of `checkout` (see `snapshot::restore_services`).
    fn journal(&self, checkout: &str) -> PathBuf {
        let root = self.roots.borrow()[checkout].clone();
        self.root.join("state/init").join(format!("{}.restore.json", stack::state::project_key(&root)))
    }

    fn snapshot_dir(&self, name: &str) -> PathBuf {
        let store = self.root.join("state/snapshots");
        fs::read_dir(&store).unwrap().flatten().map(|e| e.path()).find(|p| p.is_dir()).unwrap().join(name)
    }
}

fn ino(path: &Path) -> [u64; 2] {
    use std::os::unix::fs::MetadataExt;
    let m = fs::symlink_metadata(path).unwrap();
    [m.dev(), m.ino()]
}

fn restored_data_resumes_init_where_the_snapshot_stopped(runtime: Runtime) {
    let f = Fixture::with_presets(runtime, STACK);
    let a = f.repo();
    f.ok(&a, &["compile"]);
    f.env_for(&a, Some("A"));
    fs::write(f.root.join("fail-seed"), "").unwrap();
    assert_eq!(f.json(&a, &["up"])["error"]["code"], "init_failed");
    assert_eq!(f.applied("A"), "migrate\n");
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
    f.ok(&b, &["compile"]);
    f.env_for(&b, Some("B"));
    let log = f.tasks_log();
    let up = f.ok(&b, &["up", "--from-snapshot", "half"]);
    assert_eq!(up["init"]["db"], json!({ "status": "done", "ran": ["seed"], "resumed_after": ["migrate"] }), "{up}");
    assert_eq!(f.applied("B"), "migrate\nseed\n");
    assert_eq!(f.tasks_log(), format!("{log}{} seed\n", f.data_dir("B").display()), "only the failed task ran, once");
    // Restored again over it: the same replay, from the same point.
    let restored = f.ok(&b, &["snapshot", "restore", "half"]);
    assert_eq!(restored["restarted"], json!(["db"]), "{restored}");
    assert_eq!(f.ok(&b, &["status"])["init"]["db"], "failed");
    let up = f.ok(&b, &["up"]);
    assert_eq!(up["init"]["db"]["ran"], json!(["seed"]), "{up}");
    f.ok(&b, &["down"]);
}

fn a_restore_of_several_services_changes_all_or_none(runtime: Runtime) {
    let f = Fixture::with_presets(runtime, &two_services());
    let a = f.repo();
    f.ok(&a, &["compile"]);
    f.env_for(&a, Some("A"));
    f.ok(&a, &["up"]);
    let saved = f.ok(&a, &["snapshot", "save", "both"]);
    assert_eq!(saved["meta"]["services"].as_object().unwrap().keys().collect::<Vec<_>>(), ["db", "cache"], "{saved}");
    f.ok(&a, &["snapshot", "save", "spare"]);
    for service in ["db", "cache"] {
        fs::write(f.data_of("A", service).join("since"), "written after the snapshot").unwrap();
    }
    let before = [ino(&f.data_of("A", "db")), ino(&f.data_of("A", "cache"))];

    // The second service's copy fails: the first is not replaced either.
    fs::remove_dir_all(f.snapshot_dir("both").join("data/cache")).unwrap();
    let failed = f.json(&a, &["snapshot", "restore", "both"]);
    let error = &failed["error"];
    assert_eq!(error["code"], "snapshot_failed", "{failed}");
    let services = error["details"].as_array().unwrap().iter().find_map(|d| d["services"].as_array()).unwrap();
    let outcomes: Vec<(&str, &str)> = services.iter().map(|s| (s["service"].as_str().unwrap(), s["outcome"].as_str().unwrap())).collect();
    assert_eq!(outcomes, [("db", "unchanged"), ("cache", "unchanged")], "{failed}");
    assert_eq!([ino(&f.data_of("A", "db")), ino(&f.data_of("A", "cache"))], before);
    assert!(f.data_of("A", "db").join("since").exists() && f.data_of("A", "cache").join("since").exists());
    let status = f.ok(&a, &["status"]);
    assert_eq!(status["healthy"], true, "the services were started again on their data: {status}");
    assert!(!f.journal("A").exists());

    // A whole snapshot replaces both, and the init state of the restored data is recorded.
    let restored = f.ok(&a, &["snapshot", "restore", "spare"]);
    let mut restarted: Vec<&str> = restored["restarted"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    restarted.sort();
    assert_eq!(restarted, ["cache", "db"], "{restored}");
    assert!(!f.data_of("A", "db").join("since").exists() && !f.data_of("A", "cache").join("since").exists());
    assert_eq!(f.applied("A"), "migrate\nseed\n");
    assert_eq!(f.ok(&a, &["status"])["init"]["db"], "done");
    let parent: Vec<String> = fs::read_dir(f.data_dir("A").parent().unwrap()).unwrap().flatten().map(|e| e.file_name().into_string().unwrap()).filter(|n| n.contains(".stack-restore") || n.contains(".stack-old")).collect();
    assert!(parent.is_empty(), "no copy or old data is left: {parent:?}");
    f.ok(&a, &["down"]);
}

fn up_finishes_or_refuses_a_restore_that_was_interrupted(runtime: Runtime) {
    let f = Fixture::with_presets(runtime, &two_services());
    let a = f.repo();
    f.ok(&a, &["compile"]);
    f.env_for(&a, Some("A"));
    f.ok(&a, &["up"]);
    f.ok(&a, &["down"]);
    let log = f.tasks_log();

    // As a crash leaves it: db exchanged with its restored copy, the journal not committed.
    let data = f.data_dir("A");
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
    fs::create_dir_all(f.journal("A").parent().unwrap()).unwrap();
    fs::write(f.journal("A"), journal.to_string()).unwrap();

    let up = f.ok(&a, &["up"]);
    let step = up["steps"].as_array().unwrap().iter().find(|s| s["step"] == "recover_restore").unwrap_or_else(|| panic!("{up}"));
    assert_eq!(step["detail"]["interrupted_restore"], "rolled_back", "{up}");
    assert_eq!(ino(&target), old, "the very directory that was there is back");
    assert_eq!(f.applied("A"), "migrate\nseed\n");
    assert_eq!(up["init"]["db"]["status"], "done", "{up}");
    assert_eq!(f.tasks_log(), log, "no init task ran: the data is the one init ran against");
    assert!(!fresh.exists() && !f.journal("A").exists());

    // One that cannot be undone (the old data is nowhere to be found): nothing starts on it,
    // and nothing copies it.
    f.ok(&a, &["up"]);
    f.ok(&a, &["snapshot", "save", "now"]);
    let journal = json!({
        "snapshot": "x", "phase": "swapping", "token": "t", "markers": {},
        "swaps": [{ "service": "db", "dir": data, "target": target, "fresh": fresh, "aside": target.with_file_name(".db.stack-old-99-1"), "old": [1, 2], "new": [3, 4] }],
    });
    fs::write(f.journal("A"), journal.to_string()).unwrap();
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
    fs::remove_file(f.journal("A")).unwrap();
    f.ok(&a, &["up"]);
    f.ok(&a, &["down"]);
}

fn an_interrupted_restore_is_finished_only_with_every_service_it_covers_stopped(runtime: Runtime) {
    let f = Fixture::with_presets(runtime, &two_services());
    let a = f.repo();
    f.ok(&a, &["compile"]);
    f.env_for(&a, Some("A"));
    f.ok(&a, &["up"]);
    // As a crash leaves it before any swap: cache's restored copy made, nothing replaced yet.
    let cache = f.data_of("A", "cache").canonicalize().unwrap();
    let before = ino(&cache);
    let fresh = cache.with_file_name(".cache.stack-restore-99-1");
    fs::create_dir(&fresh).unwrap();
    let journal = |service: &str, target: &Path| {
        json!({
            "snapshot": "x", "phase": "swapping", "token": "t", "markers": {},
            "swaps": [{ "service": service, "dir": f.data_of("A", "cache"), "target": target, "fresh": fresh, "aside": target.with_file_name(".cache.stack-old-99-1"), "old": ino(target), "new": ino(&fresh) }],
        })
        .to_string()
    };
    fs::create_dir_all(f.journal("A").parent().unwrap()).unwrap();
    fs::write(f.journal("A"), journal("cache", &cache)).unwrap();

    // `restart` neither starts services on that data nor rebinds it; it changes nothing.
    let restart = f.json(&a, &["restart", "db"]);
    assert_eq!(restart["error"]["code"], "restore_incomplete", "{restart}");
    assert!(f.journal("A").exists() && fresh.exists());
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
    assert!(!fresh.exists() && !f.journal("A").exists());
    assert_eq!(f.ok(&a, &["status"])["healthy"], true);
    f.ok(&a, &["restart", "db"]);

    // A journaled service stack.toml no longer defines is checked all the same. Still running,
    // it cannot be stopped from here: the save is refused before anything stops or any data is
    // touched (SnapshotAtomicity's StopRefused).
    f.rewrite_stack(&a, STACK);
    git(&a, &["commit", "-qam", "drop cache"]);
    f.ok(&a, &["compile"]);
    fs::create_dir(&fresh).unwrap();
    fs::write(f.journal("A"), journal("cache", &cache)).unwrap();
    let refused = f.json(&a, &["snapshot", "save", "after", "--service", "db"]);
    assert_eq!(refused["error"]["code"], "stop_unconfirmed", "{refused}");
    assert!(refused["error"]["message"].as_str().unwrap().contains("no data was touched"), "{refused}");
    assert!(f.journal("A").exists() && fresh.exists(), "the restore is left as it was");
    assert_eq!(ino(&cache), before);
    assert_eq!(f.json(&a, &["snapshot", "list"])["data"]["snapshots"].as_array().unwrap().iter().filter(|s| s["name"] == "after").count(), 0, "nothing saved");

    // Not running, the restore is finished.
    f.ok(&a, &["down"]);
    let saved = f.ok(&a, &["snapshot", "save", "after", "--service", "db"]);
    let copy = saved["steps"].as_array().unwrap().iter().find(|s| s["step"] == "copy").unwrap_or_else(|| panic!("{saved}"));
    assert_eq!(copy["detail"]["interrupted_restore"]["interrupted_restore"], "rolled_back", "{saved}");
    assert!(!fresh.exists() && !f.journal("A").exists());
}

fn a_committed_restore_whose_copy_vanished_is_never_recorded(runtime: Runtime) {
    let f = Fixture::with_presets(runtime, STACK);
    let a = f.repo();
    f.ok(&a, &["compile"]);
    f.env_for(&a, Some("A"));
    f.ok(&a, &["up"]);
    f.ok(&a, &["down"]);
    let markers = || fs::read_to_string(f.root.join("state/init").join(format!("{}.json", stack::state::project_key(&f.roots.borrow()["A"])))).unwrap_or_default();
    let ledger = || fs::read_to_string(f.root.join("state/data.json")).unwrap();
    let (markers_before, ledger_before) = (markers(), ledger());
    // As a committed restore whose recording was interrupted leaves it, but the restored copy
    // is no longer at db's place: what is there is the data that was there before the restore.
    let data = f.data_dir("A");
    let target = data.canonicalize().unwrap();
    let aside = target.with_file_name(".db.stack-old-99-1");
    fs::create_dir(&aside).unwrap();
    fs::write(aside.join("applied"), "old data\n").unwrap();
    let token = stack::checkout::token(&f.roots.borrow()["A"]).unwrap();
    let journal = json!({
        "snapshot": "x", "phase": "committed", "token": token, "markers": { "db": null },
        "swaps": [{ "service": "db", "dir": data, "target": target, "fresh": target.with_file_name(".db.stack-restore-99-1"), "aside": aside, "old": ino(&aside), "new": [1, 2] }],
    });
    fs::create_dir_all(f.journal("A").parent().unwrap()).unwrap();
    fs::write(f.journal("A"), journal.to_string()).unwrap();

    for args in [&["up"][..], &["snapshot", "save", "y"][..]] {
        let out = f.json(&a, args);
        assert_eq!(out["error"]["code"], "restore_incomplete", "{args:?}: {out}");
        assert!(out["error"]["message"].as_str().unwrap().contains("is no longer the restored copy"), "{out}");
        let services = out["error"]["details"].as_array().unwrap().iter().find_map(|d| d["services"].as_array()).unwrap();
        assert_eq!(services[0]["outcome"], "manual_recovery", "{out}");
        assert_eq!(services[0]["old_data"], json!(aside), "{out}");
        // Nothing recorded, rebound or removed.
        assert!(f.journal("A").exists() && aside.join("applied").exists(), "{args:?}");
        assert_eq!((markers(), ledger()), (markers_before.clone(), ledger_before.clone()), "{args:?}");
    }
    // Resolved by hand, as the hint says.
    fs::remove_file(f.journal("A")).unwrap();
    fs::remove_dir_all(&aside).unwrap();
    f.ok(&a, &["up"]);
    f.ok(&a, &["down"]);
}
