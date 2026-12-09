#![cfg(unix)]
//! The README's claim, as one test: several worktrees of one repository, each with its own real
//! Postgres and Redis (the presets, through the real mise on PATH and the releases already in its
//! installs; skipped when there is no mise or no such release), started at once, never see each
//! other's data, ports or services, and stop completely at once.
//!
//! With `STACK_TEST_RUNTIME=native` the same scenarios run on Stack's own runtime: no mise is run
//! or needed, and the same real releases (still found in mise's installs) are packed as
//! `usharma123/stack-binaries` publishes its releases, served from loopback and pinned in each
//! checkout's version 4 `stack.lock`, so Stack installs them into its own store. Valkey, which
//! the native `redis` preset runs, is not in those installs: its release is a stand-in, Valkey
//! 8.1.12 by its name and version output, whose `valkey-server` and `valkey-cli` (and their
//! `redis-*` names) run the real Redis 8's programs, which keep the data.

use serde_json::Value;
use std::ffi::OsString;
use std::io::{Read, Seek};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

#[path = "support/native.rs"]
mod native;

// TEMPORARY: the switch goes at the 0.2.0 cutover, when the native runtime is the only one.
/// Whether this run is the native runtime's (`STACK_TEST_RUNTIME=native`); unset, the default
/// path's.
fn on_native() -> bool {
    match std::env::var("STACK_TEST_RUNTIME").as_deref() {
        Err(_) | Ok("") => false,
        Ok("native") => true,
        Ok(other) => panic!("STACK_TEST_RUNTIME={other} is not a runtime; use `native` or leave it unset"),
    }
}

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

/// mise's installs directory, when it holds a Postgres 17 and a Redis 8 (and, on the default
/// path, mise is on PATH; the native runtime runs no mise).
fn installs() -> Option<PathBuf> {
    if !on_native() {
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path).map(|d| d.join("mise")).find(|m| m.is_file())?;
    }
    let installs = mise_data_dir(|name| std::env::var_os(name))?.join("installs");
    (release(&installs, "postgres", "17", &["postgres", "psql"]).is_some() && release(&installs, "redis", "8", &["redis-server", "redis-cli"]).is_some()).then_some(installs)
}

/// The newest release of `tool` at `major` in `installs` (a directory, not a link) with every
/// one of `bins` in its `bin`: its version and directory.
fn release(installs: &Path, tool: &str, major: &str, bins: &[&str]) -> Option<(String, PathBuf)> {
    let mut found: Vec<(Vec<u64>, String, PathBuf)> = std::fs::read_dir(installs.join(tool))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .filter(|(name, path)| name.starts_with(&format!("{major}.")) && bins.iter().all(|b| path.join("bin").join(b).is_file()))
        .map(|(name, path)| (name.split('.').map(|p| p.parse().unwrap_or(0)).collect(), name, path))
        .collect();
    found.sort();
    found.pop().map(|(_, name, path)| (name, path))
}

/// `dir`'s `subdirs` as a `.tar.gz` under `top/`, links kept as links.
fn pack(dir: &Path, top: &str, subdirs: &[&str]) -> Vec<u8> {
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
    tar.follow_symlinks(false);
    for sub in subdirs.iter().filter(|s| dir.join(s).is_dir()) {
        tar.append_dir_all(format!("{top}/{sub}"), dir.join(sub)).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

/// On the native runtime, the real Postgres 17 and Redis 8 in `installs` as the `postgres` and
/// `redis` services' releases (see the module documentation), packed once per test process.
fn releases(installs: &Path) -> &'static [native::Tool] {
    static RELEASES: std::sync::OnceLock<Vec<native::Tool>> = std::sync::OnceLock::new();
    RELEASES.get_or_init(|| {
        let platform = native::platform();
        let at = "https://github.com/usharma123/stack-binaries/releases/download";
        let (pg, pg_dir) = release(installs, "postgres", "17", &["postgres", "psql"]).unwrap();
        let top = format!("postgresql-{pg}-{platform}");
        let payload = native::Payload { format: native::Format::TarGz, bytes: pack(&pg_dir, &top, &["bin", "lib", "share"]), bin: vec!["bin".into()], name: None };
        let postgres = native::Tool::service("postgres", "postgres", &pg, payload).requested("17").published(&format!("{at}/postgres-{pg}/{top}.tar.gz"), 1);
        let (_, redis_dir) = release(installs, "redis", "8", &["redis-server", "redis-cli"]).unwrap();
        let valkey = "8.1.12";
        let top = format!("valkey-{valkey}-{platform}");
        let wrap = |program: &str| format!("#!/bin/sh
case \"$1\" in --version) echo 'Valkey server v={valkey} sha=00000000:0 malloc=libc bits=64 build=0'; exit 0 ;; esac\nexec '{}' \"$@\"\n", redis_dir.join("bin").join(program).display());
        let (server, cli) = (wrap("redis-server"), wrap("redis-cli"));
        let files: Vec<(String, &str)> = [("valkey-server", &server), ("redis-server", &server), ("valkey-cli", &cli), ("redis-cli", &cli)].iter().map(|(name, script)| (format!("{top}/bin/{name}"), script.as_str())).collect();
        let files: Vec<(&str, &str)> = files.iter().map(|(path, script)| (path.as_str(), *script)).collect();
        let payload = native::Payload { format: native::Format::TarGz, bytes: native::tar_gz(&files), bin: vec!["bin".into()], name: None };
        let valkey = native::Tool::service("redis", "valkey", valkey, payload).requested("8").published(&format!("{at}/valkey-{valkey}/{top}.tar.gz"), 1);
        vec![postgres, valkey]
    })
}

/// On the native runtime: where downloads come from, the lock each checkout starts with, and
/// the data directory (the store) commands get.
struct Native {
    server: native::ArtifactServer,
    lock: String,
    data: PathBuf,
}

struct Fleet {
    dir: tempfile::TempDir,
    worktrees: Vec<PathBuf>,
    native: Option<Native>,
}

impl Fleet {
    /// A fleet in `dir` with no worktrees yet; on the native runtime serving the releases in
    /// `installs` that `services` (of `postgres` and `redis`) run.
    fn new(dir: tempfile::TempDir, installs: &Path, services: &[&str]) -> Fleet {
        let native = on_native().then(|| {
            let tools: Vec<native::Tool> = releases(installs).iter().filter(|t| services.contains(&t.row())).cloned().collect();
            let lock = native::Sandbox::serving(tools.clone()).lock();
            let data = dir.path().join("data");
            Native { server: native::ArtifactServer::start(tools.iter().map(|t| (t.path(), t.payload.bytes.clone())).collect()), lock, data }
        });
        Fleet { dir, worktrees: Vec::new(), native }
    }

    /// On the native runtime, give commands `other`'s store from now on, as checkouts on the
    /// default path share mise's installs.
    fn share_store(&mut self, other: &Fleet) {
        if let (Some(mine), Some(theirs)) = (&mut self.native, &other.native) {
            mine.data = theirs.data.clone();
        }
    }

    /// Write the checkout at `dir`'s stack.toml (`manifest`) and, on the native runtime, its
    /// lock pinning the served releases, so its first compile reaches no network.
    fn checkout(&self, dir: &Path, manifest: &str) {
        match &self.native {
            Some(n) => {
                std::fs::write(dir.join("stack.toml"), format!("{}{manifest}", native::lock_table())).unwrap();
                std::fs::write(dir.join("stack.lock"), &n.lock).unwrap();
            }
            None => std::fs::write(dir.join("stack.toml"), manifest).unwrap(),
        }
    }

    /// What a `stack` command needs on the native runtime: the switch, a data directory of the
    /// fleet's own (the store) and the loopback origin of the releases.
    fn runtime_env<'a>(&self, command: &'a mut Command) -> &'a mut Command {
        if let Some(n) = &self.native {
            command.env("STACK_RUNTIME", "native").env("STACK_DATA_DIR", &n.data).env("STACK_TEST_ARTIFACT_ORIGIN", n.server.origin());
        }
        command
    }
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
        self.runtime_env(&mut command);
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
    let Some(installs) = require_installs() else {
        eprintln!("skipping: no mise on PATH with Postgres 17 and Redis 8 installed");
        return;
    };
    let started = Instant::now();
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let mut fleet = Fleet::new(dir, &installs, &["postgres", "redis"]);
    fleet.checkout(&repo, MANIFEST);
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
    let Some(installs) = require_installs() else {
        eprintln!("skipping: no mise on PATH with Postgres 17 and Redis 8 installed");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().canonicalize().unwrap().join("app");
    std::fs::create_dir(&app).unwrap();
    let mut fleet = Fleet::new(dir, &installs, &["postgres", "redis"]);
    fleet.checkout(&app, MANIFEST);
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
    let mut exec = Command::new(stack_bin());
    let mut exec = fleet
        .runtime_env(&mut exec)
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

/// A fleet of one fresh checkout of `manifest` (whose one service is `postgres`), compiled,
/// with state of its own; on the native runtime with the store of `store` when given.
fn one_checkout(installs: &Path, manifest: &str, store: Option<&Fleet>) -> (Fleet, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let mut fleet = Fleet::new(dir, installs, &["postgres"]);
    if let Some(store) = store {
        fleet.share_store(store);
    }
    fleet.checkout(&repo, manifest);
    git(&repo, &["init", "-q", "-b", "main"]);
    fleet.worktrees.push(repo.clone());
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
    let Some(installs) = require_installs() else {
        eprintln!("skipping: no mise on PATH with Postgres 17 and Redis 8 installed");
        return;
    };
    let (fleet, repo) = one_checkout(&installs, PG_ENV_MANIFEST, None);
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
    // its cluster has the same settings. Its releases are installed already, as mise's were on
    // the default path: on the native runtime it shares the first store. (A start right after
    // its install unpacked the release builds no template: the install "changed in the last
    // 2s", and initdb runs instead.)
    let (cold, cold_repo) = one_checkout(&installs, PG_ENV_MANIFEST, Some(&fleet));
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
