#![cfg(unix)]
//! The README's claim, as one test: several worktrees of one repository, each with its own real
//! Postgres and Redis, started at once, never see each other's data, ports or services, and stop
//! completely at once.
//!
//! The real releases, Postgres 17 and Valkey 8 (which the `redis` preset runs), are found as
//! `support/releases.rs` says, under `STACK_TEST_RELEASES` (skipped when there is no such
//! release, unless `STACK_REQUIRE_WORKTREE_ISOLATION` is set); nothing is run to find them. They
//! are packed as `usharma123/stack-binaries` publishes its releases, served from loopback and
//! pinned in each checkout's version 4 `stack.lock`, so Stack installs them into its own store.
//!
//! The commands are this build's: only a debug build reads `STACK_TEST_ARTIFACT_ORIGIN`, the
//! loopback origin the releases are served from.

use serde_json::Value;
use std::io::{Read, Seek};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

#[path = "support/native.rs"]
mod native;

const WORKTREES: usize = 5;

const MANIFEST: &str = "[services.postgres]\npreset = 'postgres'\nversion = '17'\n\n[services.redis]\npreset = 'redis'\nversion = '8'\n";

#[path = "support/releases.rs"]
mod releases;

/// The directory holding a Postgres 17 and a Valkey 8 (see the module documentation).
fn installs() -> Option<PathBuf> {
    let installs = releases::root_here()?;
    (release(&installs, "postgres", 17, PG_BINS).is_some() && release(&installs, "valkey", 8, VALKEY_BINS).is_some()).then_some(installs)
}

const PG_BINS: &[&str] = &["postgres", "psql"];
const VALKEY_BINS: &[&str] = &["valkey-server", "valkey-cli"];

/// The newest release of `tool` at `major` in `installs` with every one of `bins` in its `bin`:
/// its version and directory.
fn release(installs: &Path, tool: &str, major: u64, bins: &[&str]) -> Option<(String, PathBuf)> {
    releases::newest(installs, tool, major, bins)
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

/// The real Postgres 17 and Valkey 8 in `installs` as the `postgres` and
/// `redis` services' releases (see the module documentation), packed once per test process.
fn releases(installs: &Path) -> &'static [native::Tool] {
    static RELEASES: std::sync::OnceLock<Vec<native::Tool>> = std::sync::OnceLock::new();
    RELEASES.get_or_init(|| {
        let platform = native::platform();
        let at = "https://github.com/usharma123/stack-binaries/releases/download";
        let (pg, pg_dir) = release(installs, "postgres", 17, PG_BINS).unwrap();
        let top = format!("postgresql-{pg}-{platform}");
        let payload = native::Payload { format: native::Format::TarGz, bytes: pack(&pg_dir, &top, &["bin", "lib", "share"]), bin: vec!["bin".into()], name: None };
        let postgres = native::Tool::service("postgres", "postgres", &pg, payload).requested("17").published(&format!("{at}/postgres-{pg}/{top}.tar.gz"), 1);
        let (valkey, valkey_dir) = release(installs, "valkey", 8, VALKEY_BINS).unwrap();
        let top = format!("valkey-{valkey}-{platform}");
        let payload = native::Payload { format: native::Format::TarGz, bytes: pack(&valkey_dir, &top, &["bin", "lib", "share"]), bin: vec!["bin".into()], name: None };
        let valkey = native::Tool::service("redis", "valkey", &valkey, payload).requested("8").published(&format!("{at}/valkey-{valkey}/{top}.tar.gz"), 1);
        vec![postgres, valkey]
    })
}

/// Where downloads come from, the lock each checkout starts with, and the data directory (the
/// store) commands get.
struct Native {
    server: native::ArtifactServer,
    lock: String,
    data: PathBuf,
}

struct Fleet {
    dir: tempfile::TempDir,
    worktrees: Vec<PathBuf>,
    native: Native,
    ports: native::FixturePorts,
}

impl Fleet {
    /// A fleet in `dir` with no worktrees yet, serving the releases in `installs` that
    /// `services` (of `postgres` and `redis`) run.
    fn new(dir: tempfile::TempDir, installs: &Path, services: &[&str]) -> Fleet {
        let tools: Vec<native::Tool> = releases(installs).iter().filter(|t| services.contains(&t.row())).cloned().collect();
        let lock = native::Sandbox::serving(tools.clone()).lock();
        let data = dir.path().join("data");
        let native = Native { server: native::ArtifactServer::start(tools.iter().map(|t| (t.path(), t.payload.bytes.clone())).collect()), lock, data };
        Fleet { dir, worktrees: Vec::new(), native, ports: Default::default() }
    }

    /// Give commands `other`'s store from now on.
    fn share_store(&mut self, other: &Fleet) {
        self.native.data = other.native.data.clone();
    }

    /// Write the checkout at `dir`'s stack.toml (`manifest`, with `[lock] platforms` naming this
    /// machine when the defaults do not) and its lock pinning the served releases, so its first
    /// compile reaches no network.
    fn checkout(&self, dir: &Path, manifest: &str) {
        std::fs::write(dir.join("stack.toml"), format!("{}{manifest}", native::lock_table())).unwrap();
        std::fs::write(dir.join("stack.lock"), &self.native.lock).unwrap();
    }

    /// What a `stack` command needs: a data directory of the fleet's own (the store) and the
    /// loopback origin of the releases.
    fn runtime_env<'a>(&self, command: &'a mut Command) -> &'a mut Command {
        command.env("STACK_DATA_DIR", &self.native.data).env("STACK_TEST_ARTIFACT_ORIGIN", self.native.server.origin())
    }
}

fn stack_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_stack"))
}

fn require_installs() -> Option<PathBuf> {
    let found = installs();
    if found.is_none() && std::env::var_os("STACK_REQUIRE_WORKTREE_ISOLATION").is_some() {
        panic!("STACK_REQUIRE_WORKTREE_ISOLATION is set, but STACK_TEST_RELEASES holds no Postgres 17 and Valkey 8");
    }
    found
}

impl Fleet {
    fn stack(&self, dir: &Path, args: &[&str]) -> Output {
        self.stack_with(dir, args, |_| {})
    }

    /// [`Fleet::stack`] with a command-specific environment.
    fn stack_with(&self, dir: &Path, args: &[&str], configure: fn(&mut Command)) -> Output {
        let mut stdout = tempfile::tempfile().unwrap();
        let mut stderr = tempfile::tempfile().unwrap();
        let mut command = Command::new(stack_bin());
        self.runtime_env(&mut command);
        configure(&mut command);
        let mut child = command
            .args(["-C", dir.to_str().unwrap()])
            .args(args)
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
        let run = || self.ok_with(dir, args, |_| {});
        if args.starts_with(&["compile"]) { self.ports.compile(&self.dir.path().join("state"), run) } else { run() }
    }

    /// [`Fleet::ok`] with a command-specific environment.
    fn ok_with(&self, dir: &Path, args: &[&str], configure: fn(&mut Command)) -> Value {
        let out = self.stack_with(dir, &[&["--json"], args].concat(), configure);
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
        self.in_parallel(|w| self.ok(w, args))
    }

    fn in_parallel(&self, run: impl Fn(&Path) -> Value + Sync) -> Vec<Value> {
        std::thread::scope(|s| {
            let handles: Vec<_> = self.worktrees.iter().map(|w| s.spawn(|| run(w))).collect();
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
        native::tree::unseal(self.dir.path());
    }
}

fn git(dir: &Path, args: &[&str]) {
    let out = stack::git::command().args(args).current_dir(dir).env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn accepting(port: u64) -> bool {
    std::net::TcpStream::connect_timeout(&std::net::SocketAddr::from(([127, 0, 0, 1], port as u16)), Duration::from_millis(200)).is_ok()
}

/// Only calls that assert a template was built or cloned need system locale data.
/// Other commands may need a locale provided solely by the runner's LOCPATH.
fn template_env(command: &mut Command) {
    if cfg!(target_os = "linux") {
        for (name, value) in std::env::vars_os() {
            if !value.is_empty() && (name == "LOCPATH" || name == "LOCALE_ARCHIVE" || name.as_encoded_bytes().starts_with(b"LOCALE_ARCHIVE_")) {
                command.env_remove(name).env("LC_ALL", "C");
            }
        }
    }
}

/// Each worktree's marker: written through `stack exec` with only `DATABASE_URL` and
/// `REDIS_URL`, read back the same way.
const WRITE: &str = r#"psql "$DATABASE_URL" -X -q -v ON_ERROR_STOP=1 -c "create table marker (name text); insert into marker values ('$MARK')" && redis-cli -u "$REDIS_URL" set marker "$MARK" >/dev/null"#;
const READ: &str = r#"printf '%s|%s|%s\n' "$(psql "$DATABASE_URL" -X -Atc "select string_agg(name, ',') from marker")" "$(redis-cli -u "$REDIS_URL" get marker)" "$(redis-cli -u "$REDIS_URL" dbsize)""#;

#[test]
fn worktrees_started_together_never_touch_each_others_services_or_data() {
    let Some(installs) = require_installs() else {
        eprintln!("skipping: STACK_TEST_RELEASES holds no Postgres 17 and Valkey 8");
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
    fleet.in_parallel(|w| fleet.ok_with(w, &["up", "--timeout", "2m"], template_env));
    // This is the very first install. Only one worktree should pay for initdb.
    let mut built = 0;
    let mut identifiers = std::collections::HashSet::new();
    for w in &fleet.worktrees {
        let lines = stack_lines(&fleet, w);
        let source = lines.iter().find(|l| l.starts_with("stack: initialised from the template in "))
            .unwrap_or_else(|| panic!("{} did not clone the shared template: {lines:?}", w.display()));
        built += usize::from(source.contains("(built now, "));
        let id = fleet.exec(w, r#"psql "$DATABASE_URL" -X -Atc "select system_identifier from pg_control_system()""#);
        assert!(identifiers.insert(id.parse::<u64>().unwrap()), "worktrees share a database identifier");
    }
    assert_eq!(built, 1);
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
        eprintln!("skipping: STACK_TEST_RELEASES holds no Postgres 17 and Valkey 8");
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
fn install_env(command: &mut Command) {
    template_env(command);
    command.env("LC_ALL", "C").env("LANG", "C").env("TZ", "UTC");
}
/// The cluster settings `initdb` chose, as the server reports them.
const SETTINGS: &str = r#"psql "$DATABASE_URL" -X -Atc "select current_setting('server_encoding'), current_setting('TimeZone'), datcollate, datctype from pg_database where datname = current_database()""#;

/// A fleet of one fresh checkout of `manifest` (whose one service is `postgres`), compiled,
/// with state of its own, and the store of `store` when given.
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
        eprintln!("skipping: STACK_TEST_RELEASES holds no Postgres 17 and Valkey 8");
        return;
    };
    let (fleet, repo) = one_checkout(&installs, PG_ENV_MANIFEST, None);
    let template = |data: &Value| data["steps"].as_array().unwrap().iter().find(|s| s["step"] == "install").unwrap()["detail"]["postgres_template"]["postgres"].clone();

    let first = fleet.ok_with(&repo, &["install"], install_env);
    assert_eq!(template(&first)["status"], "built", "{first}");
    let built = PathBuf::from(template(&first)["dir"].as_str().unwrap());
    assert!(built.join("template.json").is_file() && built.starts_with(fleet.dir.path().join("state/templates/postgres")), "{first}");
    assert!(first.get("warnings").is_none(), "{first}");
    let again = fleet.ok_with(&repo, &["install"], install_env);
    assert_eq!(template(&again), serde_json::json!({ "status": "cached", "dir": built }), "{again}");
    // The real server takes install's direct path. Human output says cached too.
    let hit = fleet.stack_with(&repo, &["install"], |command| {
        install_env(command);
        command.env("STACK_TIMINGS", "1").env("LD_PRELOAD", "").env("LD_AUDIT", "");
    });
    let timings = String::from_utf8_lossy(&hit.stderr);
    assert!(timings.contains("stack: timing postgres_template.lookup.hit "), "{timings}");
    let human = String::from_utf8_lossy(&hit.stdout);
    assert!(human.contains("postgres     postgres template cached"), "{human}");

    // Same key and real cluster, but not durable across boots. Install must rebuild
    // through the preset and the next lookup must accept the replacement.
    let path = built.join("template.json");
    let mut stale: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    stale["full_flush"] = Value::Bool(false);
    stale["boot"] = Value::String("previous boot".into());
    std::fs::write(&path, serde_json::to_vec(&stale).unwrap()).unwrap();
    let rebuilt = fleet.ok_with(&repo, &["install"], install_env);
    assert_eq!(template(&rebuilt), serde_json::json!({ "status": "built", "dir": built }), "{rebuilt}");
    assert_eq!(template(&fleet.ok_with(&repo, &["install"], install_env)), template(&again));

    fleet.ok_with(&repo, &["up", "--timeout", "2m"], template_env);
    let lines = stack_lines(&fleet, &repo);
    let cloned = format!("stack: initialised from the template in {} (", built.display());
    assert!(lines.iter().any(|l| l.starts_with(&cloned) && !l.contains("built now, ")), "the first start cloned the template install built: {lines:?}");
    let warmed = fleet.exec(&repo, SETTINGS);
    assert_eq!(fleet.ok(&repo, &["down"])["confirmed"], true);

    // A cold start, with state of its own: it builds the template, under the same key, and
    // its cluster has the same settings. Both checkouts share the sealed release.
    let (cold, cold_repo) = one_checkout(&installs, PG_ENV_MANIFEST, Some(&fleet));
    cold.ok_with(&cold_repo, &["up", "--timeout", "2m"], template_env);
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
    let warned = fleet.ok_with(&repo, &["install"], template_env);
    assert_eq!(template(&warned)["status"], "skipped", "{warned}");
    let warnings = warned["warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|w| w.as_str().unwrap().starts_with("postgres template for postgres: not built (exit status 1: stack: cannot create ")
            && w.as_str().unwrap().ends_with("the first `stack up` that makes its data directory uses a template already there or builds one if it can, and otherwise initialises the directory with initdb")),
        "{warned}"
    );
}
