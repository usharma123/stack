#![cfg(unix)]
//! The README's claim, as one test: several worktrees of one repository, each with its own real
//! Postgres and Redis (the presets, through the real mise on PATH and the releases already in its
//! installs; skipped when there is no mise or no such release), started at once, never see each
//! other's data, ports or services, and stop completely at once.

use serde_json::Value;
use std::ffi::OsString;
use std::io::{Read, Seek};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const WORKTREES: usize = 5;

const MANIFEST: &str = "[services.postgres]\npreset = 'postgres'\nversion = '17'\n\n[services.redis]\npreset = 'redis'\nversion = '8'\n";

/// mise's data directory, as mise finds it from the variables `var` gives: a nonempty
/// `MISE_DATA_DIR`, else a nonempty `XDG_DATA_HOME`'s `mise`, else `~/.local/share/mise`.
fn mise_data_dir(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let set = |name: &str| var(name).filter(|v| !v.is_empty());
    set("MISE_DATA_DIR")
        .map(PathBuf::from)
        .or_else(|| set("XDG_DATA_HOME").map(|d| PathBuf::from(d).join("mise")))
        .or_else(|| set("HOME").map(|h| PathBuf::from(h).join(".local/share/mise")))
}

#[test]
fn mise_data_dir_is_found_as_mise_finds_it() {
    let from = |vars: &[(&str, &str)]| {
        let vars: Vec<(String, OsString)> = vars.iter().map(|(k, v)| (k.to_string(), OsString::from(v))).collect();
        mise_data_dir(|name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()))
    };
    assert_eq!(from(&[("MISE_DATA_DIR", "/m"), ("XDG_DATA_HOME", "/x"), ("HOME", "/h")]), Some(PathBuf::from("/m")));
    assert_eq!(from(&[("MISE_DATA_DIR", ""), ("XDG_DATA_HOME", "/x"), ("HOME", "/h")]), Some(PathBuf::from("/x/mise")));
    assert_eq!(from(&[("MISE_DATA_DIR", ""), ("XDG_DATA_HOME", ""), ("HOME", "/h")]), Some(PathBuf::from("/h/.local/share/mise")));
    assert_eq!(from(&[("HOME", "")]), None);
}

/// mise's installs directory, when mise is on PATH and it holds a Postgres 17 and a Redis 8.
fn installs() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join("mise")).find(|m| m.is_file())?;
    let installs = mise_data_dir(|name| std::env::var_os(name))?.join("installs");
    let has = |tool: &str, major: &str, bin: &str| {
        std::fs::read_dir(installs.join(tool)).into_iter().flatten().flatten().any(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            (name == major || name.starts_with(&format!("{major}."))) && e.path().join("bin").join(bin).is_file()
        })
    };
    (has("postgres", "17", "postgres") && has("postgres", "17", "psql") && has("redis", "8", "redis-server") && has("redis", "8", "redis-cli")).then_some(installs)
}

struct Fleet {
    dir: tempfile::TempDir,
    worktrees: Vec<PathBuf>,
}

fn stack_bin() -> PathBuf {
    std::env::var_os("STACK_TEST_BINARY").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_stack")))
}

fn require_installs() -> Option<PathBuf> {
    let found = installs();
    if found.is_none() && std::env::var_os("STACK_REQUIRE_WORKTREE_ISOLATION").is_some() {
        panic!("STACK_REQUIRE_WORKTREE_ISOLATION is set, but mise with Postgres 17 and Redis 8 was not found");
    }
    found
}

impl Fleet {
    fn stack(&self, dir: &Path, args: &[&str]) -> Output {
        self.stack_with(dir, args, &[])
    }

    /// [`Fleet::stack`] with `env` set over this process's environment.
    fn stack_with(&self, dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut stdout = tempfile::tempfile().unwrap();
        let mut stderr = tempfile::tempfile().unwrap();
        let mut command = Command::new(stack_bin());
        // Services inherit it, and a non-empty LOCPATH or LOCALE_ARCHIVE* means no template on Linux.
        for (key, _) in std::env::vars_os().filter(|(k, _)| k == "LOCPATH" || k == "LOCALE_ARCHIVE" || k.as_encoded_bytes().starts_with(b"LOCALE_ARCHIVE_")) {
            command.env_remove(key);
        }
        let mut child = command
            .args(["-C", dir.to_str().unwrap()])
            .args(args)
            .envs(env.iter().copied())
            .env("STACK_STATE_DIR", self.dir.path().join("state"))
            .env("STACK_CACHE_DIR", self.dir.path().join("cache"))
            .env_remove("STACK_COMMAND_MARK")
            .env_remove("STACK_SESSION")
            .env_remove("DATABASE_URL")
            .env_remove("REDIS_URL")
            .stdin(Stdio::null())
            .stdout(stdout.try_clone().unwrap())
            .stderr(stderr.try_clone().unwrap())
            .process_group(0)
            .spawn()
            .unwrap();
        // A descendant can inherit a capture pipe on macOS during concurrent spawns, keeping
        // `Command::output` blocked even after the CLI exits. Files need no writer to close.
        let timeout = Duration::from_secs(if args.contains(&"up") { 150 } else { 90 });
        let started = Instant::now();
        let (status, timed_out) = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break (status, false);
            }
            if started.elapsed() >= timeout {
                // SAFETY: this is our still-unreaped child, which leads its own process group.
                unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                let _ = child.kill();
                break (child.wait().unwrap(), true);
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let read = |file: &mut std::fs::File| {
            let mut bytes = Vec::new();
            file.rewind().unwrap();
            file.read_to_end(&mut bytes).unwrap();
            bytes
        };
        let out = Output { status, stdout: read(&mut stdout), stderr: read(&mut stderr) };
        if timed_out {
            eprintln!("{} {args:?} timed out after {timeout:?}\nstdout: {}\nstderr: {}", dir.display(), String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        }
        out
    }

    /// `--json <args>` in `dir`, which must succeed; its `data`.
    fn ok(&self, dir: &Path, args: &[&str]) -> Value {
        self.ok_with(dir, args, &[])
    }

    /// [`Fleet::ok`] with `env` set over this process's environment.
    fn ok_with(&self, dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Value {
        let out = self.stack_with(dir, &[&["--json"], args].concat(), env);
        let result: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{args:?}: {e}: {}", String::from_utf8_lossy(&out.stdout)));
        assert!(out.status.success() && result["ok"] == true, "{} {args:?}: {result}", dir.display());
        result["data"].clone()
    }

    /// A shell command run through `stack exec` in `dir`, with only the environment Stack gives
    /// it; its standard output, trimmed.
    fn exec(&self, dir: &Path, script: &str) -> String {
        let data = self.ok(dir, &["exec", "--require-all", "--", "sh", "-c", script]);
        assert_eq!(data["exit_code"], 0, "{script}: {data}");
        data["stdout"].as_str().unwrap().trim().to_string()
    }

    /// `args` in every worktree at once.
    fn each(&self, args: &[&str]) -> Vec<Value> {
        std::thread::scope(|s| {
            let handles: Vec<_> = self.worktrees.iter().map(|w| s.spawn(move || self.ok(w, args))).collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        })
    }
}

impl Drop for Fleet {
    /// Nothing is left running, whatever failed.
    fn drop(&mut self) {
        for w in &self.worktrees {
            let _ = self.stack(w, &["down"]);
        }
    }
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git").args(args).current_dir(dir).env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn accepting(port: u64) -> bool {
    std::net::TcpStream::connect_timeout(&std::net::SocketAddr::from(([127, 0, 0, 1], port as u16)), Duration::from_millis(200)).is_ok()
}

/// Each worktree's marker: written through `stack exec` with only `DATABASE_URL` and
/// `REDIS_URL`, read back the same way.
const WRITE: &str = r#"psql "$DATABASE_URL" -X -q -v ON_ERROR_STOP=1 -c "create table marker (name text); insert into marker values ('$MARK')" && redis-cli -u "$REDIS_URL" set marker "$MARK" >/dev/null"#;
const READ: &str = r#"printf '%s|%s|%s\n' "$(psql "$DATABASE_URL" -X -Atc "select string_agg(name, ',') from marker")" "$(redis-cli -u "$REDIS_URL" get marker)" "$(redis-cli -u "$REDIS_URL" dbsize)""#;

#[test]
fn worktrees_started_together_never_touch_each_others_services_or_data() {
    let Some(_installs) = require_installs() else {
        eprintln!("skipping: no mise on PATH with Postgres 17 and Redis 8 installed");
        return;
    };
    let started = Instant::now();
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap().join("repo");
    std::fs::create_dir(&repo).unwrap();
    std::fs::write(repo.join("stack.toml"), MANIFEST).unwrap();
    let mut fleet = Fleet { dir, worktrees: Vec::new() };
    git(&repo, &["init", "-q", "-b", "main"]);
    fleet.ok(&repo, &["compile"]);
    git(&repo, &["add", "stack.toml", "stack.lock"]);
    git(&repo, &["-c", "user.email=a@b", "-c", "user.name=a", "commit", "-qm", "stack"]);
    for i in 0..WORKTREES {
        let w = repo.parent().unwrap().join(format!("wt{i}"));
        git(&repo, &["worktree", "add", "-q", w.to_str().unwrap()]);
        fleet.worktrees.push(w);
    }
    let fleet = fleet;
    fleet.each(&["compile", "--locked"]);

    // Started together, each writes its own marker using only the environment Stack gives it.
    fleet.each(&["up", "--timeout", "2m"]);
    std::thread::scope(|s| {
        for (i, w) in fleet.worktrees.iter().enumerate() {
            let fleet = &fleet;
            s.spawn(move || fleet.exec(w, &WRITE.replace("$MARK", &format!("wt{i}"))));
        }
    });
    let seen = |fleet: &Fleet| {
        for (i, w) in fleet.worktrees.iter().enumerate() {
            assert_eq!(fleet.exec(w, READ), format!("wt{i}|wt{i}|1"), "{} sees exactly its own data", w.display());
        }
    };
    seen(&fleet);

    // Distinct ports and data directories; each `status` names only its own services, verified
    // as its own instance on its own ports.
    let statuses = fleet.each(&["status"]);
    let mut ports = Vec::new();
    let mut pids = Vec::new();
    let mut data_dirs = Vec::new();
    for (w, status) in fleet.worktrees.iter().zip(&statuses) {
        assert_eq!(status["healthy"], true, "{status}");
        assert_eq!(status["session"]["project"], w.to_str().unwrap(), "{status}");
        let checks = status["checks"].as_array().unwrap();
        let names: Vec<&str> = checks.iter().map(|c| c["service"].as_str().unwrap()).collect();
        assert_eq!(names, ["postgres", "redis"], "{status}");
        let reserved = fleet.ok(w, &["inspect"])["ports"].clone();
        for c in checks {
            assert_eq!(c["identity"], "instance", "{status}");
            assert_eq!(c["port"], reserved[c["service"].as_str().unwrap()], "{status}");
            ports.push(c["port"].as_u64().unwrap());
            pids.push(c["pid"].as_u64().unwrap() as u32);
        }
        for record in status["session"]["services"].as_object().unwrap().values() {
            let data = PathBuf::from(record["data_dir"].as_str().unwrap());
            assert!(data.is_dir() && data.canonicalize().unwrap().starts_with(fleet.dir.path().canonicalize().unwrap()), "{status}");
            data_dirs.push(data);
        }
        assert_eq!(status["commands"], serde_json::json!([]), "{status}");
    }
    assert_eq!(ports.len(), 2 * WORKTREES);
    assert_eq!(ports.iter().collect::<std::collections::BTreeSet<_>>().len(), ports.len(), "a port is shared: {ports:?}");
    assert_eq!(data_dirs.len(), 2 * WORKTREES);
    assert_eq!(data_dirs.iter().collect::<std::collections::BTreeSet<_>>().len(), data_dirs.len(), "a data directory is shared: {data_dirs:?}");

    // Stopped together: confirmed, every process gone, every port free, nothing carrying a
    // worktree's token left.
    for down in fleet.each(&["down"]) {
        assert_eq!(down["confirmed"], true, "{down}");
    }
    for pid in &pids {
        assert!(stack::procinfo::process(*pid).is_none(), "service process {pid} survived down");
    }
    for port in &ports {
        assert!(!accepting(*port), "port {port} still answers after down");
    }
    for w in &fleet.worktrees {
        let token = stack::checkout::token(w).unwrap();
        assert!(stack::procinfo::carrying(stack::checkout::TOKEN_VAR, &token).is_empty(), "{} left a process", w.display());
        let status: Value = serde_json::from_slice(&fleet.stack(w, &["--json", "status"]).stdout).unwrap();
        assert!(status["data"]["session"].is_null() && status["data"]["healthy"] == false, "{status}");
    }

    // Started again, each finds its own data where it left it.
    fleet.each(&["up", "--timeout", "2m"]);
    seen(&fleet);
    for down in fleet.each(&["down"]) {
        assert_eq!(down["confirmed"], true, "{down}");
    }
    eprintln!("fleet of {WORKTREES} worktrees: {:.1}s", started.elapsed().as_secs_f64());
}

/// With real services: a command still running keeps `down --purge` unconfirmed, yet every
/// service is stopped and its data kept; a shell that runs `stack down --purge` and carries on
/// counts as such a command. Once it ends, `down --purge` confirms and removes the data.
#[test]
fn a_running_command_keeps_down_purge_from_removing_data_while_services_stop() {
    if require_installs().is_none() {
        eprintln!("skipping: no mise on PATH with Postgres 17 and Redis 8 installed");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().canonicalize().unwrap().join("app");
    std::fs::create_dir(&app).unwrap();
    std::fs::write(app.join("stack.toml"), MANIFEST).unwrap();
    let mut fleet = Fleet { dir, worktrees: Vec::new() };
    git(&app, &["init", "-q", "-b", "main"]);
    fleet.ok(&app, &["compile"]);
    fleet.worktrees.push(app.clone());
    let fleet = fleet;

    let up = |fleet: &Fleet| {
        fleet.ok(&app, &["up", "--timeout", "2m"]);
        let status = fleet.ok(&app, &["status"]);
        let pids: Vec<u32> = status["checks"].as_array().unwrap().iter().map(|c| c["pid"].as_u64().unwrap() as u32).collect();
        let ports: Vec<u64> = status["checks"].as_array().unwrap().iter().map(|c| c["port"].as_u64().unwrap()).collect();
        let data: Vec<PathBuf> = status["session"]["services"].as_object().unwrap().values().map(|r| PathBuf::from(r["data_dir"].as_str().unwrap())).collect();
        assert_eq!(data.len(), 2, "{status}");
        (pids, ports, data)
    };
    let stopped_and_kept = |pids: &[u32], ports: &[u64], data: &[PathBuf]| {
        assert!(pids.iter().all(|p| stack::procinfo::process(*p).is_none()), "a service survived down");
        assert!(ports.iter().all(|p| !accepting(*p)), "a port still answers");
        assert!(data.iter().all(|d| d.is_dir()), "data was removed while a command ran: {data:?}");
    };

    // A command started with `stack exec` still running.
    let (pids, ports, data) = up(&fleet);
    let mut exec = Command::new(stack_bin())
        .args(["-C", app.to_str().unwrap(), "exec", "--", "/bin/sleep", "60"])
        .env("STACK_STATE_DIR", fleet.dir.path().join("state"))
        .env("STACK_CACHE_DIR", fleet.dir.path().join("cache"))
        .env_remove("STACK_COMMAND_MARK")
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let sleep = loop {
        if let Some(pid) = fleet.ok(&app, &["status"])["commands"][0]["pid"].as_u64() {
            break pid as u32;
        }
        assert!(Instant::now() < deadline, "the command was never listed");
        std::thread::sleep(Duration::from_millis(20));
    };
    let out = fleet.stack(&app, &["--json", "down", "--purge"]);
    let down: Value = serde_json::from_slice(&out.stdout).unwrap();
    // SAFETY: kill only sends a signal, to the command this test started through Stack.
    let ended = |pid: u32| unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    if down["error"]["code"] != "stop_unconfirmed" {
        ended(sleep);
        let _ = exec.wait();
        panic!("{down}");
    }
    assert_eq!(down["error"]["details"][0]["pid"], sleep, "{down}");
    stopped_and_kept(&pids, &ports, &data);
    ended(sleep);
    let _ = exec.wait();

    // A shell that runs `stack down --purge` and carries on.
    let (pids, ports, data) = up(&fleet);
    let script = format!("'{}' -C '{}' --json down --purge; echo; echo carried-on", stack_bin().display(), app.display());
    let out = fleet.ok(&app, &["exec", "--", "/bin/sh", "-c", &script]);
    let text = out["stdout"].as_str().unwrap();
    let inner: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert_eq!(inner["error"]["code"], "stop_unconfirmed", "{text}");
    assert!(text.contains("carried-on"), "{text}");
    stopped_and_kept(&pids, &ports, &data);

    // Nothing runs: confirmed, and the data goes.
    let down = fleet.ok(&app, &["down", "--purge"]);
    assert_eq!((&down["confirmed"], &down["purge"]["complete"]), (&Value::Bool(true), &Value::Bool(true)), "{down}");
    assert!(data.iter().all(|d| !d.exists()), "{down}");
}

/// A project whose Postgres gets a locale and time zone of its own (`[env]`), unlike those the
/// tests run `stack install` with.
const PG_ENV_MANIFEST: &str = "[env]\nLANG = 'C.UTF-8'\nLC_ALL = 'C.UTF-8'\nTZ = 'Pacific/Honolulu'\n\n[services.postgres]\npreset = 'postgres'\nversion = '17'\n";
/// The caller's own locale and time zone, which must not reach the template.
const AMBIENT: &[(&str, &str)] = &[("LC_ALL", "C"), ("LANG", "C"), ("TZ", "UTC")];
/// The cluster settings `initdb` chose, as the server reports them.
const SETTINGS: &str = r#"psql "$DATABASE_URL" -X -Atc "select current_setting('server_encoding'), current_setting('TimeZone'), datcollate, datctype from pg_database where datname = current_database()""#;

/// A fleet of one fresh checkout of `manifest`, compiled, with state of its own.
fn one_checkout(manifest: &str) -> (Fleet, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap().join("repo");
    std::fs::create_dir(&repo).unwrap();
    std::fs::write(repo.join("stack.toml"), manifest).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    let fleet = Fleet { dir, worktrees: vec![repo.clone()] };
    fleet.ok(&repo, &["compile"]);
    (fleet, repo)
}

/// The `stack:` lines of the service's log.
fn stack_lines(fleet: &Fleet, repo: &Path) -> Vec<String> {
    let logs = fleet.ok(repo, &["logs", "postgres", "--grep", "stack: "]);
    logs["lines"].as_array().unwrap().iter().filter_map(|l| l.as_str().map(str::to_string)).collect()
}

/// `stack install` builds the Postgres template the first `up` then clones (no build at the
/// start), and says so: `built`, then `cached` once it exists. It is built as the service's own
/// start builds it, whatever locale and time zone `install` runs with: the cloned cluster has
/// the encoding, collation and time zone of one a cold `up` makes. Where no template can be
/// kept, install still succeeds, with a warning.
#[test]
fn install_builds_the_postgres_template_the_first_up_clones() {
    if require_installs().is_none() {
        eprintln!("skipping: no mise on PATH with Postgres 17 and Redis 8 installed");
        return;
    }
    let (fleet, repo) = one_checkout(PG_ENV_MANIFEST);
    let template = |data: &Value| data["steps"].as_array().unwrap().iter().find(|s| s["step"] == "install").unwrap()["detail"]["postgres_template"]["postgres"].clone();

    let first = fleet.ok_with(&repo, &["install"], AMBIENT);
    assert_eq!(template(&first)["status"], "built", "{first}");
    let built = PathBuf::from(template(&first)["dir"].as_str().unwrap());
    assert!(built.join("template.json").is_file() && built.starts_with(fleet.dir.path().join("state/templates/postgres")), "{first}");
    assert!(first.get("warnings").is_none(), "{first}");
    let again = fleet.ok_with(&repo, &["install"], AMBIENT);
    assert_eq!(template(&again), serde_json::json!({ "status": "cached", "dir": built }), "{again}");
    // Human output says it too.
    let human = String::from_utf8_lossy(&fleet.stack_with(&repo, &["install"], AMBIENT).stdout).into_owned();
    assert!(human.contains("postgres     postgres template cached"), "{human}");

    fleet.ok(&repo, &["up", "--timeout", "2m"]);
    let lines = stack_lines(&fleet, &repo);
    let cloned = format!("stack: initialised from the template in {} (", built.display());
    assert!(lines.iter().any(|l| l.starts_with(&cloned) && !l.contains("built now, ")), "the first start cloned the template install built: {lines:?}");
    let warmed = fleet.exec(&repo, SETTINGS);
    assert_eq!(fleet.ok(&repo, &["down"])["confirmed"], true);

    // A cold start, with state of its own: it builds the template, under the same key, and
    // its cluster has the same settings.
    let (cold, cold_repo) = one_checkout(PG_ENV_MANIFEST);
    cold.ok(&cold_repo, &["up", "--timeout", "2m"]);
    let lines = stack_lines(&cold, &cold_repo);
    let cold_built = cold.dir.path().join("state/templates/postgres").join(built.file_name().unwrap());
    assert!(lines.iter().any(|l| l.starts_with(&format!("stack: initialised from the template in {} (built now, ", cold_built.display()))), "the cold start built the same key: {lines:?}");
    let fresh = cold.exec(&cold_repo, SETTINGS);
    assert_eq!(cold.ok(&cold_repo, &["down"])["confirmed"], true);
    assert_eq!(warmed, fresh, "a clone of the template install built has the settings of a cold start's");
    assert_eq!(fresh, "UTF8|Pacific/Honolulu|C.UTF-8|C.UTF-8", "the project's locale and time zone, not the caller's");

    // Where templates cannot be kept, install warns and succeeds; nothing else changes.
    let templates = fleet.dir.path().join("state/templates");
    std::fs::remove_dir_all(&templates).unwrap();
    std::fs::write(&templates, "").unwrap();
    let warned = fleet.ok(&repo, &["install"]);
    assert_eq!(template(&warned)["status"], "skipped", "{warned}");
    let warnings = warned["warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|w| w.as_str().unwrap().starts_with("postgres template for postgres: not built (exit status 1: stack: cannot create ")
            && w.as_str().unwrap().ends_with("the first `stack up` that makes its data directory uses a template already there or builds one if it can, and otherwise initialises the directory with initdb")),
        "{warned}"
    );
}
