//! The `postgres` and `redis` presets on Stack's own runtime, end to end
//! through the CLI and MCP, in the shared native sandbox (`tests/support/native.rs`): a failing
//! sentinel for each retired program first on `PATH`, every artifact served from loopback.
//!
//! The servers are stand-ins packed as `usharma123/stack-binaries` publishes its releases: one
//! top-level directory (stripped), `bin/`, licences under `share/licenses/`, PostgreSQL's
//! `lib/` and `share/` files a template is keyed by, and Valkey's `redis-*` links to its own
//! programs. Each server is a script: `--version` answers as the real one does, and running it
//! listens on its port and answers the identity question Stack asks over the wire
//! (`tests/support/servers.rs`). No PostgreSQL or Valkey on the machine is used.
#![cfg(unix)]

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use native::{json_of, mcp_session, Payload, Sandbox, Tool};
use std::time::{Duration, Instant};

#[path = "support/native.rs"]
mod native;
#[path = "support/python.rs"]
mod python;
#[path = "support/servers.rs"]
mod servers;

const STACK_BINARIES: &str = "https://github.com/usharma123/stack-binaries/releases/download";

/// A `.tar.gz` of `files` (each `(path, contents, mode)`) and `links` (each `(path, target)`),
/// every path under `top/`, with its directories.
fn archive(top: &str, files: &[(&str, String, u32)], links: &[(&str, &str)]) -> Vec<u8> {
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default()));
    let mut dirs = std::collections::BTreeSet::new();
    for path in files.iter().map(|f| f.0).chain(links.iter().map(|l| l.0)) {
        let mut at = Path::new(path).parent();
        while let Some(dir) = at.filter(|d| !d.as_os_str().is_empty()) {
            dirs.insert(format!("{top}/{}/", dir.display()));
            at = dir.parent();
        }
    }
    let dir = |path: &str, tar: &mut tar::Builder<_>| {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Directory);
        header.set_mode(0o755);
        header.set_size(0);
        tar.append_data(&mut header, path, std::io::empty()).unwrap();
    };
    dir(&format!("{top}/"), &mut tar);
    for d in dirs {
        dir(&d, &mut tar);
    }
    for (path, contents, mode) in files {
        let mut header = tar::Header::new_gnu();
        header.set_mode(*mode);
        header.set_size(contents.len() as u64);
        tar.append_data(&mut header, format!("{top}/{path}"), contents.as_bytes()).unwrap();
    }
    for (path, target) in links {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_mode(0o777);
        header.set_size(0);
        tar.append_link(&mut header, format!("{top}/{path}"), target).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

/// A server that answers `--version` with `version` and otherwise listens as `kind` (`postgres`
/// or `redis`) on the port and data directory its arguments give, until stopped (see
/// `tests/support/servers.rs`, whose listener the sandbox keeps as `$NATIVE_WORK/listener.py`).
/// It records the program it ran as (`$0`) in `$NATIVE_WORK/<kind>-<port>.exe`.
fn server(kind: &str, version: &str) -> String {
    let python = python::python().display().to_string();
    let (dir_flag, port_flag) = if kind == "postgres" { ("-D", "-p") } else { ("--dir", "--port") };
    format!(
        "#!/bin/sh\ncase \"$1\" in --version) echo '{version}'; exit 0 ;; esac\nwhile test $# -gt 0; do case \"$1\" in {dir_flag}) dir=$2; shift 2 ;; {port_flag}) port=$2; shift 2 ;; *) shift ;; esac; done\necho \"$0\" >\"$NATIVE_WORK/{kind}-$port.exe\"\nexec '{python}' \"$NATIVE_WORK/listener.py\" {kind} \"$port\" \"$dir\"\n"
    )
}

/// `postgresql-<version>-<platform>.tar.gz` as `stack-binaries` lays it out, its servers stand-ins
/// reporting `version`.
fn postgres_payload(version: &str) -> Payload {
    postgres_payload_without(version, &[])
}

/// [`postgres_payload`] without the files at `missing` (paths under the top directory).
fn postgres_payload_without(version: &str, missing: &[&str]) -> Payload {
    postgres_with_server(version, missing, server("postgres", &format!("postgres (PostgreSQL) {version}")))
}

fn postgres_with_server(version: &str, missing: &[&str], program: String) -> Payload {
    let top = format!("postgresql-{version}-{}", native::platform());
    let initdb = "#!/bin/sh\n# initdb -D <dir> ...\nif test -n \"$WARM_TRACE\"; then echo \"${NATIVE_WORK+inherited}\" >\"$WARM_TRACE\"; fi\nwhile test $# -gt 0; do case \"$1\" in -D) dir=$2; shift 2 ;; *) shift ;; esac; done\nmkdir -p \"$dir\" && chmod 700 \"$dir\" && echo 17 >\"$dir/PG_VERSION\"\n";
    let files = vec![
        ("bin/postgres", program, 0o755),
        ("bin/initdb", initdb.to_string(), 0o755),
        ("bin/psql", "#!/bin/sh\necho 'psql: not in this fixture' >&2\nexit 2\n".to_string(), 0o755),
        ("lib/plpgsql.so", "not a library\n".to_string(), 0o644),
        ("share/postgres.bki", "# bki\n".to_string(), 0o644),
        ("share/extension/plpgsql.control", "# plpgsql\n".to_string(), 0o644),
        ("share/licenses/postgresql/COPYRIGHT", "PostgreSQL licence\n".to_string(), 0o644),
        ("BUILD-INFO.txt", format!("postgresql {version}\n"), 0o644),
    ];
    let files: Vec<_> = files.into_iter().filter(|f| !missing.contains(&f.0)).collect();
    Payload { format: native::Format::TarGz, bytes: archive(&top, &files, &[]), bin: vec!["bin".into()], name: None }
}

/// `valkey-<version>-<platform>.tar.gz` as `stack-binaries` lays it out, with the `redis-*`
/// links.
fn valkey_payload(version: &str) -> Payload {
    valkey_payload_without(version, &[])
}

/// [`valkey_payload`] without the files and links at `missing`.
fn valkey_payload_without(version: &str, missing: &[&str]) -> Payload {
    let top = format!("valkey-{version}-{}", native::platform());
    let files = vec![
        ("bin/valkey-server", server("redis", &format!("Valkey server v={version} sha=00000000:0 malloc=libc bits=64 build=0")), 0o755),
        ("bin/valkey-cli", "#!/bin/sh\necho 'valkey-cli: not in this fixture' >&2\nexit 2\n".to_string(), 0o755),
        ("share/licenses/valkey/COPYING", "Valkey licence\n".to_string(), 0o644),
        ("BUILD-INFO.txt", format!("valkey {version}\n"), 0o644),
    ];
    let files: Vec<_> = files.into_iter().filter(|f| !missing.contains(&f.0)).collect();
    let links: Vec<_> = [("bin/redis-server", "valkey-server"), ("bin/redis-cli", "valkey-cli")].into_iter().filter(|l| !missing.contains(&l.0)).collect();
    Payload { format: native::Format::TarGz, bytes: archive(&top, &files, &links), bin: vec!["bin".into()], name: None }
}

/// The `postgres` release `version` that preset service `service` runs, requested as `requested`.
fn postgres(service: &str, version: &str, requested: &str) -> Tool {
    let url = format!("{STACK_BINARIES}/postgres-{version}/postgresql-{version}-{}.tar.gz", native::platform());
    Tool::service(service, "postgres", version, postgres_payload(version)).requested(requested).published(&url, 1)
}

/// The Valkey release `version` that `redis` preset service `service` runs, requested as
/// `requested`.
fn valkey(service: &str, version: &str, requested: &str) -> Tool {
    let url = format!("{STACK_BINARIES}/valkey-{version}/valkey-{version}-{}.tar.gz", native::platform());
    Tool::service(service, "valkey", version, valkey_payload(version)).requested(requested).published(&url, 1)
}

/// A sandbox serving `tools` with the listener the stand-in servers run, and a checkout `repo`
/// with `stack_toml` and the sandbox's lock, compiled.
struct Fixture {
    sandbox: Sandbox,
    ports: native::FixturePorts,
    repo: PathBuf,
}

impl Fixture {
    fn new(tools: Vec<Tool>, stack_toml: &str) -> Fixture {
        let sandbox = Sandbox::serving(tools);
        fs::create_dir_all(sandbox.work().join("servers")).unwrap();
        servers::install(&sandbox.work().join("servers"));
        fs::copy(sandbox.work().join("servers/listener.py"), sandbox.work().join("listener.py")).unwrap();
        let fixture = Fixture { repo: sandbox.work().join("repo"), sandbox, ports: Default::default() };
        fixture.checkout(&fixture.repo, stack_toml);
        fixture
    }

    /// A checkout at `dir` with `stack_toml` and the sandbox's lock, compiled.
    fn checkout(&self, dir: &Path, stack_toml: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("stack.toml"), format!("{}{stack_toml}", native::lock_table())).unwrap();
        self.sandbox.write_lock(dir);
        self.ports.compile(&self.sandbox.state(), || self.sandbox.ok_at(dir, &["--json", "compile"])["data"].take());
    }

    fn run(&self, args: &[&str]) -> Output {
        self.sandbox.command_at(&self.repo, args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> Value {
        self.sandbox.ok_at(&self.repo, args)
    }

    fn mcp(&self, calls: &[(&str, Value)]) -> Vec<Value> {
        self.sandbox.mcp(&self.repo, calls)
    }
}

/// The step named `name` of a session command's report.
fn step<'a>(report: &'a Value, name: &str) -> &'a Value {
    report["data"]["steps"].as_array().unwrap_or_else(|| panic!("no steps: {report}")).iter().find(|s| s["step"] == name).unwrap_or_else(|| panic!("no {name} step: {report}"))
}


/// The names in `dir`, sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
}


const BOTH: &str = "[services.db]\npreset = \"postgres\"\nversion = \"17\"\n\n[services.cache]\npreset = \"redis\"\nversion = \"8\"\n";
const CACHE: &str = "[services.cache]\npreset = \"redis\"\nversion = \"8\"\n";

fn both() -> Vec<Tool> {
    vec![postgres("db", "17.12", "17"), valkey("cache", "8.1.12", "8")]
}

impl Fixture {
    /// Where `service` of the checkout at `root` keeps its data.
    fn data_dir(&self, root: &Path, service: &str) -> PathBuf {
        stack::supervisor::new_data_dir(&self.sandbox.state(), root, service)
    }

    /// The checkout's supervisor's spec.
    fn spec(&self, root: &Path) -> Value {
        serde_json::from_slice(&fs::read(stack::supervisor::dir(&self.sandbox.state(), root).join("spec.json")).unwrap()).unwrap()
    }

    /// The lease file of the one store entry of `tool` at `version`.
    fn lease_file(&self, tool: &str, version: &str) -> PathBuf {
        let entries = self.sandbox.entries(tool, version);
        assert_eq!(entries.len(), 1, "{entries:?}");
        let name = entries[0].file_name().unwrap().to_string_lossy().into_owned();
        entries[0].with_file_name(format!(".lease-{name}"))
    }

    /// The program the stand-in server of `kind` on `port` ran as.
    fn ran_as(&self, kind: &str, port: u64) -> String {
        fs::read_to_string(self.sandbox.work().join(format!("{kind}-{port}.exe"))).unwrap().trim().to_string()
    }
}

/// The port `up` verified `service` on.
fn port(up: &Value, service: &str) -> u64 {
    up["data"]["checks"].as_array().unwrap().iter().find(|c| c["service"] == service).and_then(|c| c["port"].as_u64()).unwrap_or_else(|| panic!("no check of {service}: {up}"))
}

/// What a session command's report says, without what differs between two checkouts (ports,
/// pids, times, session ids, paths): its steps and their outcomes, the install step's detail and
/// each check's outcome.
fn outcome(report: &Value) -> Value {
    let steps: Vec<Value> = report["data"]["steps"].as_array().map(|s| s.iter().map(|s| json!([s["step"], s["status"]])).collect()).unwrap_or_default();
    let install = report["data"]["steps"].as_array().and_then(|s| s.iter().find(|s| s["step"] == "install")).map(|s| {
        let d = &s["detail"];
        let templates: BTreeMap<String, Value> = d["postgres_template"].as_object().map(|t| t.iter().map(|(k, v)| (k.clone(), v["status"].clone())).collect()).unwrap_or_default();
        json!({ "runtime": d["runtime"], "installed": d["installed"], "cached": d["cached"], "boundary": d["boundary"], "postgres_template": templates })
    });
    let checks: Vec<Value> = report["data"]["checks"].as_array().map(|c| c.iter().map(|c| json!([c["service"], c["ready"], c["identity"]])).collect()).unwrap_or_default();
    json!({ "ok": report["ok"], "steps": steps, "install": install, "checks": checks, "versions": report["data"]["versions"] })
}

/// Waits up to ten seconds for `done`.
fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Every path under `dir` with its contents (a directory's are empty) and modification time.
fn tree(dir: &Path) -> BTreeMap<PathBuf, (Vec<u8>, std::time::SystemTime)> {
    let mut out = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(at) = stack.pop() {
        let meta = fs::symlink_metadata(&at).unwrap();
        let bytes = if meta.is_file() { fs::read(&at).unwrap() } else { Vec::new() };
        out.insert(at.strip_prefix(dir).unwrap().to_path_buf(), (bytes, meta.modified().unwrap()));
        if meta.is_dir() {
            stack.extend(fs::read_dir(&at).unwrap().map(|e| e.unwrap().path()));
        }
    }
    out
}

/// Compile, install and up of both presets through the CLI, and in a second checkout with its
/// own store through MCP, report the same. Each server is its own store entry's: the redis
/// preset runs Valkey's `redis-server` link; fresh data records its version in
/// `.stack-daemon-version` only (Valkey's as `redis:valkey-8`); install warms the Postgres
/// template as it does on the default path (these stand-ins cannot be made into one, so it is
/// skipped, saying why).
#[test]
fn both_presets_compile_install_and_start_the_same_through_cli_and_mcp() {
    let f = Fixture::new(both(), BOTH);
    let cli: Vec<Value> = ["compile", "install", "up"].iter().map(|c| f.ok(&["--json", c])).collect();

    let other = f.sandbox.work().join("repo-mcp");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("stack.toml"), format!("{}{BOTH}", native::lock_table())).unwrap();
    f.sandbox.write_lock(&other);
    f.sandbox.set_data(f.sandbox.work().join("data-mcp"));
    let mcp = f.sandbox.mcp(&other, &[("stack_compile", json!({})), ("stack_install", json!({})), ("stack_up", json!({}))]);
    for (i, command) in ["compile", "install", "up"].iter().enumerate() {
        assert_eq!(outcome(&cli[i]), outcome(&mcp[i]), "{command}: CLI {} MCP {}", cli[i], mcp[i]);
    }
    let install = step(&cli[1], "install");
    assert_eq!(install["detail"]["installed"], json!(["valkey@8.1.12", "postgres@17.12"]), "{}", cli[1]);
    // Native install runs the template warm as the default path does. These stand-ins make no
    // cluster, so the build is discarded where it would give copies their own identity (its
    // `pg_control` missing) and the warm is skipped; a real template build and its reuse are
    // covered only with real PostgreSQL binaries (later, against the published tarballs).
    let warm = &install["detail"]["postgres_template"]["db"];
    assert_eq!(warm["status"], "skipped", "{}", cli[1]);
    let reason = warm["reason"].as_str().unwrap();
    let build = reason
        .strip_prefix("exit status 1: stack: the template build cannot be given its copies\\' own identity, so it was discarded: ")
        .and_then(|r| r.strip_suffix("/data/global/pg_control: No such file or directory (os error 2)"))
        .unwrap_or_else(|| panic!("{reason}"));
    let builds = f.sandbox.state().join("templates/postgres");
    assert!(Path::new(build).parent() == Some(builds.as_path()) && Path::new(build).file_name().unwrap().to_string_lossy().starts_with(".build-"), "{reason}");
    assert_eq!(outcome(&cli[2])["checks"], json!([["db", true, "instance"], ["cache", true, "instance"]]), "{}", cli[2]);

    for (root, data) in [(&f.repo, f.sandbox.work().join("data")), (&other, f.sandbox.work().join("data-mcp"))] {
        let up = if *root == f.repo { &cli[2] } else { &mcp[2] };
        let store = data.join("store");
        assert!(f.ran_as("postgres", port(up, "db")).starts_with(&store.join("postgres/17.12").display().to_string()), "{}", f.ran_as("postgres", port(up, "db")));
        let redis = f.ran_as("redis", port(up, "cache"));
        assert!(redis.starts_with(&store.join("valkey/8.1.12").display().to_string()) && redis.ends_with("/bin/redis-server"), "{redis}");

        let db = f.data_dir(root, "db");
        assert_eq!(names(&db), vec![".stack-daemon-version", "PG_VERSION"], "{}", db.display());
        assert_eq!(fs::read_to_string(db.join(".stack-daemon-version")).unwrap(), "postgres:17");
        let cache = f.data_dir(root, "cache");
        assert_eq!(names(&cache), vec![".stack-daemon-version"]);
        assert_eq!(fs::read_to_string(cache.join(".stack-daemon-version")).unwrap(), "redis:valkey-8");
    }
    f.sandbox.assert_untouched();
}

/// A release whose version probe can be controlled from outside the sealed store entry.
fn cached_postgres() -> (Fixture, PathBuf) {
    use stack::pgtemplate::{self, Env, Recipe, Record};
    let probe = r#"#!/bin/sh
test "$1" = --version || exit 2
echo "$PPID|$PWD|${PATH%%:*}|$LC_ALL|$LANG|$TZ|${STACK_STATE_DIR-unset}" >> "$NATIVE_WORK/probes"
cat version || exit 1
if test -f hold; then
  sleep 20 &
  echo "$$ $!" > probe.pid
  wait "$!"
fi
if test -f fail; then exit 9; fi
"#;
    let mut tool = postgres("db", "17.12", "17");
    tool.payload = postgres_with_server("17.12", &[], probe.into());
    let f = Fixture::new(vec![tool], "[env]\nLANG = 'C'\nTZ = 'Pacific/Honolulu'\n[services.db]\npreset = 'postgres'\nversion = '17'\n");
    let version = f.repo.join("version");
    fs::write(&version, "postgres (PostgreSQL) 17.12\n").unwrap();
    // Install the synthetic release. Its initdb cannot make a real cluster, so provide
    // just the matching record a warm checks. A clone would also check the tree digest.
    f.ok(&["--json", "install"]);
    assert_eq!(fs::read_to_string(f.sandbox.work().join("probes")).unwrap().lines().count(), 1, "a cold install probes only in the helper");
    let bin = f.sandbox.entries("postgres", "17.12")[0].join("bin");
    let env = Env::from([
        ("PATH".into(), bin.as_os_str().into()),
        ("LC_ALL".into(), "C.UTF-8".into()),
        ("LANG".into(), "C".into()),
        ("TZ".into(), "Pacific/Honolulu".into()),
    ]);
    let recipe = Recipe::new(&bin.join("initdb"), &env).unwrap();
    let dir = pgtemplate::root(&f.sandbox.state()).join(&recipe.key);
    fs::create_dir_all(&dir).unwrap();
    let record = Record {
        format: pgtemplate::FORMAT.into(), recipe: recipe.text, digest: String::new(), coarse: false, newest_ms: 0,
        install: recipe.install, install_snapshot: recipe.install_snapshot, built_at: 0, full_flush: true, boot: None,
    };
    fs::write(dir.join("template.json"), serde_json::to_vec(&record).unwrap()).unwrap();
    (f, dir)
}

/// A cache hit runs the release's own version probe. Changing only what it
/// reports must invalidate the hit, even within the same major.
#[test]
fn a_cached_install_probes_the_pinned_server_in_the_service_environment() {
    let (f, dir) = cached_postgres();
    let bin = f.sandbox.entries("postgres", "17.12")[0].join("bin");
    let probes = f.sandbox.work().join("probes");
    fs::write(&probes, "").unwrap();
    let child = f.sandbox.command_at(&f.repo, &["--json", "install"])
        .env("LC_ALL", "C").env("LANG", "POSIX").env("TZ", "UTC")
        .stdout(std::process::Stdio::piped()).spawn().unwrap();
    let pid = child.id();
    let installed = json_of(&child.wait_with_output().unwrap());
    assert_eq!(step(&installed, "install")["detail"]["postgres_template"]["db"], json!({"status": "cached", "dir": dir}), "{installed}");
    let seen = fs::read_to_string(&probes).unwrap();
    let (parent, settings) = seen.split_once('|').unwrap();
    assert_eq!(settings, format!("{}|{}|C.UTF-8|C|Pacific/Honolulu|unset\n", f.repo.display(), bin.display()));
    // macOS can stop the whole group if install dies. A script on Linux must
    // keep the helper for that. The real server takes the direct path on both.
    assert_eq!(parent == pid.to_string(), cfg!(target_os = "macos"), "{seen}");

    #[cfg(target_os = "linux")]
    {
        let changed = f.sandbox.command_at(&f.repo, &["--json", "install"]).env("LOCALE_ARCHIVE_2_27", "/untracked").output().unwrap();
        let changed = json_of(&changed);
        let warm = &step(&changed, "install")["detail"]["postgres_template"]["db"];
        assert_eq!(warm["status"], "skipped", "{changed}");
        assert!(warm["reason"].as_str().unwrap().contains("LOCALE_ARCHIVE_2_27 is set"), "{changed}");
    }
    fs::write(f.repo.join("fail"), "").unwrap();
    let failed = f.ok(&["--json", "install"]);
    let warm = &step(&failed, "install")["detail"]["postgres_template"]["db"];
    assert_eq!(warm["status"], "skipped", "{failed}");
    let reason = warm["reason"].as_str().unwrap();
    assert!(reason.contains("version probe") && reason.contains('9'), "{failed}");
    fs::remove_file(f.repo.join("fail")).unwrap();
    fs::write(f.repo.join("version"), format!("{}postgres (PostgreSQL) 17.12\n", " ".repeat(65536))).unwrap();
    let truncated = f.ok(&["--json", "install"]);
    assert_eq!(step(&truncated, "install")["detail"]["postgres_template"]["db"]["status"], "skipped", "{truncated}");
    fs::write(f.repo.join("version"), "postgres (PostgreSQL) 17.11\n").unwrap();
    let mismatch = f.ok(&["--json", "install"]);
    let warm = &step(&mismatch, "install")["detail"]["postgres_template"]["db"];
    assert_eq!(warm["status"], "skipped", "{mismatch}");
    assert!(warm["reason"].as_str().unwrap().contains("version 17.11, but stack.lock pins 17.12"), "{mismatch}");
    assert_eq!(mismatch["data"]["warnings"].as_array().unwrap().len(), 1);
    assert!(dir.join("template.json").is_file());
}

#[test]
fn a_stalled_version_probe_and_its_worker_die_with_the_install_on_a_cache_hit() {
    let (f, dir) = cached_postgres();
    fs::write(f.repo.join("hold"), "").unwrap();
    let mut install = f.sandbox.command_at(&f.repo, &["--json", "install"]).spawn().unwrap();
    let started = || {
        let pids = fs::read_to_string(f.repo.join("probe.pid")).ok()?;
        let (probe, worker) = pids.trim().split_once(' ')?;
        Some((stack::procinfo::process(probe.parse().ok()?)?, stack::procinfo::process(worker.parse().ok()?)?))
    };
    eventually("the version probe never started", || started().is_some());
    let (probe, worker) = started().unwrap();
    install.kill().unwrap();
    install.wait().unwrap();
    eventually("the version probe or its worker outlived a killed install", || probe.current().is_none() && worker.current().is_none());
    assert_eq!(worker.parent, probe.pid);
    assert!(dir.join("template.json").is_file());
}

#[test]
fn clean_exec_install_filters_the_postgres_warm_too() {
    let f = Fixture::new(both(), &format!("{BOTH}\n[env]\nWARM_TRACE = 'warm-trace'\n"));
    let result = f.ok(&["--json", "exec", "--clean-env", "--install", "--", "true"]);
    assert_eq!(result["data"]["prepared"][0]["step"], "install", "{result}");
    assert_eq!(fs::read_to_string(f.repo.join("warm-trace")).unwrap(), "\n");
}

/// A running service holds a lease on its store entry, which only its supervisor can (the
/// command that started it has exited), also after a restart through the CLI or MCP; `down`
/// releases it. The spec names the entry by store and key.
#[test]
fn a_running_service_holds_its_store_entry_until_it_stops() {
    use fs2::FileExt;
    let f = Fixture::new(both(), BOTH);
    f.ok(&["--json", "up"]);
    let spec = f.spec(&f.repo);
    let store = f.sandbox.data().join("store");
    // Both entries are on both services' PATH (each preset's tools reach the stack's commands
    // and services alike), so each service leases both: every entry left on its PATH.
    let expected: Vec<Value> = [("postgres", "17.12"), ("valkey", "8.1.12")]
        .iter()
        .map(|(tool, version)| {
            let entry = &f.sandbox.entries(tool, version)[0];
            let name = entry.file_name().unwrap().to_str().unwrap();
            json!({ "store": store, "tool": tool, "version": version, "name": name, "key": spec["services"]["db"]["store_leases"].as_array().unwrap().iter().find(|l| l["name"] == name).map(|l| l["key"].clone()) })
        })
        .collect();
    for service in ["db", "cache"] {
        assert_eq!(spec["services"][service]["store_leases"], json!(expected), "{service}: {spec}");
    }
    for lease in &expected {
        let key = lease["key"].as_str().unwrap();
        assert!(key.len() == 64 && lease["name"].as_str().unwrap().ends_with(&key[..16]), "{lease}");
    }
    for (tool, version) in [("postgres", "17.12"), ("valkey", "8.1.12")] {
        let file = fs::File::open(f.lease_file(tool, version)).unwrap();
        assert!(file.try_lock_exclusive().is_err(), "{tool}: the supervisor holds the lease while the services run");
    }
    // A restart hands the entries over again: the new processes' supervisor holds them.
    let cli = f.ok(&["--json", "restart", "cache"]);
    let [mcp]: [Value; 1] = f.mcp(&[("stack_restart", json!({ "services": ["cache"] }))]).try_into().unwrap();
    for (route, report) in [("cli", &cli), ("mcp", &mcp)] {
        assert_eq!(report["data"]["restarted"], json!(["cache"]), "{route}: {report}");
    }
    assert_eq!(f.spec(&f.repo)["services"]["cache"]["store_leases"], json!(expected));
    for (tool, version) in [("postgres", "17.12"), ("valkey", "8.1.12")] {
        let file = fs::File::open(f.lease_file(tool, version)).unwrap();
        assert!(file.try_lock_exclusive().is_err(), "{tool}: still held after the restart");
    }
    f.ok(&["--json", "down"]);
    for (tool, version) in [("postgres", "17.12"), ("valkey", "8.1.12")] {
        let file = fs::File::open(f.lease_file(tool, version)).unwrap();
        eventually(&format!("the lease on {tool} is released once its service stopped"), || file.try_lock_exclusive().is_ok());
        FileExt::unlock(&file).unwrap();
    }
    f.sandbox.assert_untouched();
}

/// A preset service runs its own release: with the stack's `[tools]` pinning another release of
/// PostgreSQL, the service's own store entry is first on its PATH and the other is not on it at
/// all (nor leased for it), while commands get the `[tools]` release.
#[test]
fn a_preset_service_runs_its_own_release_first_on_its_path() {
    let url = format!("{STACK_BINARIES}/postgres-17.11/postgresql-17.11-{}.tar.gz", native::platform());
    let tool = Tool::catalog("postgres", "17.11", postgres_payload("17.11")).published(&url, 1);
    let f = Fixture::new(vec![tool, postgres("db", "17.12", "17.12")], "[tools]\npostgres = \"17.11\"\n\n[services.db]\npreset = \"postgres\"\nversion = \"17.12\"\n");
    let up = f.ok(&["--json", "up"]);
    let own = f.sandbox.entries("postgres", "17.12")[0].join("bin");
    let other = f.sandbox.entries("postgres", "17.11")[0].join("bin");
    let spec = f.spec(&f.repo);
    let path = spec["services"]["db"]["env"]["PATH"].as_str().unwrap();
    let dirs: Vec<&str> = path.split(':').collect();
    assert_eq!(dirs[0], own.to_str().unwrap(), "{path}");
    assert!(!dirs.contains(&other.to_str().unwrap()), "{path}");
    let leased: Vec<&str> = spec["services"]["db"]["store_leases"].as_array().unwrap().iter().map(|l| l["version"].as_str().unwrap()).collect();
    assert_eq!(leased, vec!["17.12"], "{spec}");
    assert_eq!(f.ran_as("postgres", port(&up, "db")), own.join("postgres").display().to_string());

    let exec = f.ok(&["--json", "exec", "--", "sh", "-c", "command -v postgres"]);
    assert_eq!(exec["data"]["stdout"].as_str().unwrap().trim(), other.join("postgres").display().to_string(), "{exec}");
    f.sandbox.assert_untouched();
}

/// Data Redis wrote is refused before Valkey starts, through the CLI and MCP alike, with the
/// hint, and left exactly as it is; `down --purge` then `up` starts with fresh data.
#[test]
fn redis_data_is_refused_untouched_until_purged() {
    let f = Fixture::new(vec![valkey("cache", "8.1.12", "8")], CACHE);
    f.ok(&["--json", "up"]);
    f.ok(&["--json", "down"]);
    let data = f.data_dir(&f.repo, "cache");
    // What Stack 0.1.28's default path left: Redis 7's marker and an append-only file.
    fs::remove_file(data.join(".stack-daemon-version")).unwrap();
    fs::write(data.join(native::retired::DATA_MARKER), "redis:7").unwrap();
    fs::create_dir_all(data.join("appendonlydir")).unwrap();
    fs::write(data.join("appendonlydir/appendonly.aof.1.base.rdb"), b"REDIS0011").unwrap();
    let before = tree(&data);

    let cli = json_of(&f.run(&["--json", "up"]));
    let [mcp]: [Value; 1] = f.mcp(&[("stack_up", json!({}))]).try_into().unwrap();
    for (route, report) in [("cli", &cli), ("mcp", &mcp)] {
        let e = &report["error"];
        assert_eq!(e["code"], "start_failed", "{route}: {report}");
        // The preset's own refusal, as its log has it.
        assert_eq!(e["message"], "cache exited while starting (exit code 1)", "{route}: {report}");
        let said = e["details"][0]["output"].as_str().unwrap();
        assert!(said.contains("written by Redis 7") && said.contains("stack down --purge") && said.contains("Your data has not been changed"), "{route}: {report}");
        assert_eq!(tree(&data), before, "{route}: the data is exactly as it was");
    }
    assert_eq!(cli["error"]["message"], mcp["error"]["message"]);
    let human = String::from_utf8_lossy(&f.run(&["up"]).stderr).into_owned();
    assert!(human.contains("written by Redis 7"), "a person sees why too: {human}");

    f.ok(&["--json", "down", "--purge"]);
    f.ok(&["--json", "up"]);
    assert_eq!(names(&data), vec![".stack-daemon-version"]);
    assert_eq!(fs::read_to_string(data.join(".stack-daemon-version")).unwrap(), "redis:valkey-8");
    f.sandbox.assert_untouched();
}

/// Data a preset left only in the old provider's state directory (here NATS's, and the
/// supervisor never reached) is always refused before anything is claimed or started, through the CLI
/// and MCP, with where it is and where Stack keeps it; nothing there or in Stack's own data
/// directory is written.
#[test]
fn data_only_in_the_old_state_directory_is_refused_and_left_alone() {
    let nats = Tool::service("bus", "nats-server", "2.11.0", Payload::tar_gz("nats-server", "#!/bin/sh\nexit 9\n"));
    let f = Fixture::new(vec![nats], "[services.bus]\npreset = \"nats\"\n");
    let old_state = f.sandbox.work().join("old-state");
    let old = old_state.join("daemons/0123abcd");
    fs::create_dir_all(old.join("data/bus/jetstream")).unwrap();
    fs::write(old.join("state.json"), json!({ "root": f.repo }).to_string()).unwrap();
    fs::write(old.join("data/bus/jetstream/meta.inf"), b"stream").unwrap();
    let before = tree(&old_state);

    let up = |command: &mut std::process::Command| command.env(native::retired::STATE_DIR_VAR, &old_state).output().unwrap();
    let cli = json_of(&up(&mut f.sandbox.command_at(&f.repo, &["--json", "up"])));
    // The rule holds unconditionally: with the switch set as Stack 0.1.x read its default path,
    // under which this data was writable, the refusal is the same.
    let switched = json_of(&up(f.sandbox.command_at(&f.repo, &["--json", "up"]).env("STACK_RUNTIME", "")));
    for field in ["code", "message", "hint"] {
        assert_eq!(switched["error"][field], cli["error"][field], "{field}: {switched}");
    }
    assert_eq!(switched["error"]["details"][0], cli["error"]["details"][0], "{switched}");
    let mut mcp_command = f.sandbox.command_at(&f.repo, &["mcp"]);
    mcp_command.env(native::retired::STATE_DIR_VAR, &old_state);
    let [mcp]: [Value; 1] = mcp_session(mcp_command, &f.repo, &[("stack_up", json!({}))]).try_into().unwrap();
    let new = f.data_dir(&f.repo, "bus");
    for (route, report) in [("cli", &cli), ("mcp", &mcp)] {
        let e = &report["error"];
        assert_eq!(e["code"], "start_failed", "{route}: {report}");
        let data = old.join("data/bus");
        assert_eq!(e["details"][0], json!({ "service": "bus", "data": data, "expected": new }), "{route}: {report}");
        let hint = format!("`mkdir -p '{}' && mv '{}' '{}'`", new.parent().unwrap().display(), data.display(), new.display());
        assert!(e["hint"].as_str().unwrap().contains(&hint), "{route}: {report}");
        assert_eq!(tree(&old_state), before, "{route}: nothing in the old state directory changed");
        assert!(!new.exists() && !new.with_file_name("bus.stack-checkout").exists(), "{route}: nothing was claimed");
    }
    for field in ["code", "message", "hint"] {
        assert_eq!(cli["error"][field], mcp["error"][field], "{field}");
    }
    assert_eq!(cli["error"]["details"][0], mcp["error"]["details"][0]);

    // With an empty directory where Stack keeps it, the move replaces it rather than nesting
    // the data inside it.
    fs::create_dir_all(&new).unwrap();
    let report = json_of(&up(&mut f.sandbox.command_at(&f.repo, &["--json", "up"])));
    let hint = format!("`rmdir '{}' && mv '{}' '{}'`", new.display(), old.join("data/bus").display(), new.display());
    assert!(report["error"]["hint"].as_str().unwrap().contains(&hint), "{report}");
    assert_eq!(tree(&old_state), before);

    // Moved where Stack keeps it, as the hint says, the data is Stack's.
    fs::remove_dir(&new).unwrap();
    fs::rename(old.join("data/bus"), &new).unwrap();
    let after = json_of(&up(&mut f.sandbox.command_at(&f.repo, &["--json", "up"])));
    // Past the guard: the stand-in has no server, so the preset's own version probe of the
    // entry's server, by absolute path, fails.
    assert_eq!(after["error"]["message"], "bus exited while starting (exit code 1)", "{after}");
    let server = f.sandbox.entries("nats-server", "2.11.0")[0].join("bin/nats-server");
    assert!(after["error"]["details"][0]["output"].as_str().unwrap().contains(&format!("cannot read a version from `{} --version`", server.display())), "{after}");
    assert!(new.join("jetstream/meta.inf").is_file());
    f.sandbox.assert_untouched();
}

/// Fleet commands run each checkout on the runtime the command was given: status by `--all`,
/// `--project` and `--label`, and logs by `--label`, of a natively compiled checkout, through
/// the CLI and MCP.
#[test]
fn fleet_commands_read_a_native_checkout() {
    let f = Fixture::new(vec![valkey("cache", "8.1.12", "8")], CACHE);
    f.ok(&["--json", "up", "--label", "team=presets"]);
    let selections: [(&[&str], Value); 3] =
        [(&["--all"], json!({ "all": true })), (&["--project"], json!({ "project": true })), (&["--label", "team=presets"], json!({ "labels": { "team": "presets" } }))];
    for (flags, args) in selections {
        let mut cli_args = vec!["--json", "status"];
        cli_args.extend_from_slice(flags);
        let cli = f.ok(&cli_args);
        let [mcp]: [Value; 1] = f.mcp(&[("stack_status", args.clone())]).try_into().unwrap();
        for (route, report) in [("cli", &cli), ("mcp", &mcp)] {
            let checkouts = report["data"]["checkouts"].as_array().unwrap_or_else(|| panic!("{route} {flags:?}: {report}"));
            assert_eq!(checkouts.len(), 1, "{route} {flags:?}: {report}");
            assert!(checkouts[0]["error"].is_null(), "{route} {flags:?}: {report}");
            assert_eq!((checkouts[0]["status"]["started"].clone(), checkouts[0]["status"]["healthy"].clone()), (json!(true), json!(true)), "{route} {flags:?}: {report}");
            assert_eq!(report["data"]["passed"], true, "{route} {flags:?}: {report}");
        }
    }
    let cli = f.ok(&["--json", "logs", "--label", "team=presets"]);
    let [mcp]: [Value; 1] = f.mcp(&[("stack_logs", json!({ "labels": { "team": "presets" } }))]).try_into().unwrap();
    for (route, report) in [("cli", &cli), ("mcp", &mcp)] {
        let checkouts = report["data"]["checkouts"].as_array().unwrap_or_else(|| panic!("{route}: {report}"));
        assert_eq!(checkouts.len(), 1, "{route}: {report}");
        assert!(checkouts[0]["error"].is_null() && checkouts[0]["logs"].is_object(), "{route}: {report}");
    }
    let down = f.ok(&["--json", "down", "--label", "team=presets"]);
    assert_eq!(down["data"]["confirmed"], 1, "{down}");
    f.sandbox.assert_untouched();
}

#[test]
fn an_invalid_local_tool_in_a_new_generation_cannot_stop_a_healthy_service() {
    let f = Fixture::new(vec![valkey("cache", "8.1.12", "8")], CACHE);
    let up = f.ok(&["--json", "up"]);
    let pid = &up["data"]["checks"][0]["pid"];
    let manifest = f.repo.join("stack.toml");
    let old = fs::read_to_string(&manifest).unwrap();
    fs::write(&manifest, format!("{old}\n[tools]\nhelper='path:missing'\n")).unwrap();
    f.ok(&["--json", "compile"]);
    let changed = f.run(&["--json", "up"]);
    f.checkout(&f.repo, CACHE);
    let status = f.run(&["--json", "status"]);
    f.ok(&["--json", "down"]);
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    let result: Value = serde_json::from_slice(&changed.stdout).unwrap();
    assert_eq!(result["error"]["code"], "missing_path", "{result}");
    assert_eq!(status["data"]["healthy"], true, "{status}");
    assert!(pid.is_number(), "{up}");
    assert_eq!(&status["data"]["checks"][0]["pid"], pid);
}

#[test]
fn a_missing_release_leaves_a_running_service_alone_during_restart_and_snapshot() {
    for args in [&["--json", "restart", "cache"][..], &["--json", "snapshot", "save", "keep"]] {
        let f = Fixture::new(vec![valkey("cache", "8.1.12", "8")], CACHE);
        let up = f.ok(&["--json", "up"]);
        let pid = &up["data"]["checks"][0]["pid"];
        let changed = f.sandbox.command_at(&f.repo, args)
            .env("STACK_DATA_DIR", f.sandbox.work().join("empty"))
            .output().unwrap();
        let status = f.run(&["--json", "status"]);
        f.ok(&["--json", "down"]);
        let status: Value = serde_json::from_slice(&status.stdout).unwrap();
        let result: Value = serde_json::from_slice(&changed.stdout).unwrap();
        assert_eq!(result["error"]["code"], "tools_not_installed", "{args:?}: {result}");
        assert_eq!(status["data"]["healthy"], true, "{args:?}: {status}");
        assert!(pid.is_number(), "{up}");
        assert_eq!(&status["data"]["checks"][0]["pid"], pid);
        f.sandbox.assert_untouched();
    }
}

/// Snapshots of a native checkout's data are saved and restored through the CLI and MCP.
#[test]
fn snapshots_of_a_native_checkout_save_and_restore() {
    let f = Fixture::new(vec![valkey("cache", "8.1.12", "8")], CACHE);
    f.ok(&["--json", "up"]);
    let data = f.data_dir(&f.repo, "cache");
    fs::write(data.join("dump.rdb"), b"seeded").unwrap();
    let saved = f.ok(&["--json", "snapshot", "save", "seeded"]);
    assert_eq!(saved["data"]["services"], json!(["cache"]), "{saved}");
    fs::write(data.join("dump.rdb"), b"changed").unwrap();
    let restored = f.ok(&["--json", "snapshot", "restore", "seeded"]);
    assert!(restored["ok"] == true, "{restored}");
    assert_eq!(fs::read(data.join("dump.rdb")).unwrap(), b"seeded");

    // Through MCP the same, from data changed again since.
    fs::write(data.join("dump.rdb"), b"changed again").unwrap();
    let [saved, restored]: [Value; 2] =
        f.mcp(&[("stack_snapshot_save", json!({ "name": "again", "force": true, "packed": true })), ("stack_snapshot_restore", json!({ "name": "seeded" }))]).try_into().unwrap();
    assert_eq!(saved["ok"], true, "{saved}");
    assert_eq!(restored["ok"], true, "{restored}");
    assert_eq!(fs::read(data.join("dump.rdb")).unwrap(), b"seeded");
    assert_eq!(fs::read_to_string(data.join(".stack-daemon-version")).unwrap(), "redis:valkey-8");

    // `up --from-snapshot` restores a data directory that is gone (its marker kept) before the
    // service starts, through the CLI and MCP, and leaves one that exists alone.
    for (route, name) in [("cli", "seeded"), ("mcp", "again")] {
        f.ok(&["--json", "down"]);
        fs::remove_dir_all(&data).unwrap();
        let up = if route == "cli" {
            f.ok(&["--json", "up", "--from-snapshot", name])
        } else {
            let [up]: [Value; 1] = f.mcp(&[("stack_up", json!({ "from_snapshot": name }))]).try_into().unwrap();
            up
        };
        assert_eq!(up["ok"], true, "{route}: {up}");
        let restore = step(&up, "restore_snapshot");
        assert_eq!(restore["detail"]["restored"].as_array().map(Vec::len), Some(1), "{route}: {up}");
        let expected: &[u8] = if name == "seeded" { b"seeded" } else { b"changed again" };
        assert_eq!(fs::read(data.join("dump.rdb")).unwrap(), expected, "{route}");
    }
    let up = f.ok(&["--json", "up", "--from-snapshot", "seeded"]);
    assert_eq!(fs::read(data.join("dump.rdb")).unwrap(), b"changed again", "existing data is kept: {up}");
    f.ok(&["--json", "down"]);
    f.sandbox.assert_untouched();
}

/// A relative `STACK_DATA_DIR` names the store from the directory the command runs in, through
/// the CLI and MCP alike: the supervisor is told that store as an absolute path, the spec names
/// its entries there, and the running supervisor holds their leases.
#[test]
fn a_relative_data_directory_still_runs_and_leases_the_store() {
    use fs2::FileExt;
    let f = Fixture::new(vec![valkey("cache", "8.1.12", "8")], CACHE);
    let work = f.sandbox.work().to_path_buf();
    let store = work.join("data-rel/store");
    let relative = |args: &[&str]| {
        let mut command = f.sandbox.command_at(&f.repo, args);
        command.current_dir(&work).env("STACK_DATA_DIR", "data-rel");
        command
    };
    let up = json_of(&relative(&["--json", "up"]).output().unwrap());
    assert_eq!(up["ok"], true, "{up}");
    let entries: Vec<PathBuf> = fs::read_dir(store.join("valkey/8.1.12")).unwrap().map(|e| e.unwrap().path()).filter(|p| !p.file_name().unwrap().to_string_lossy().starts_with('.')).collect();
    assert_eq!(entries.len(), 1, "installed under the relative directory: {entries:?}");
    let leases = f.spec(&f.repo)["services"]["cache"]["store_leases"].clone();
    assert_eq!(leases[0]["store"], json!(store), "{leases}");
    let name = entries[0].file_name().unwrap().to_string_lossy().into_owned();
    let file = fs::File::open(entries[0].with_file_name(format!(".lease-{name}"))).unwrap();
    assert!(file.try_lock_exclusive().is_err(), "the supervisor holds the lease");
    assert!(f.ran_as("redis", port(&up, "cache")).starts_with(&entries[0].display().to_string()));

    let [restarted]: [Value; 1] = mcp_session(relative(&["mcp"]), &f.repo, &[("stack_restart", json!({ "services": ["cache"] }))]).try_into().unwrap();
    assert_eq!(restarted["data"]["restarted"], json!(["cache"]), "{restarted}");
    assert!(file.try_lock_exclusive().is_err(), "held after a restart through MCP");
    assert!(relative(&["--json", "down"]).output().unwrap().status.success());
    eventually("the lease is released once the service stopped", || file.try_lock_exclusive().is_ok());
    f.sandbox.assert_untouched();
}

/// `restart` leases the entries its services run from before it stops the old processes, so a
/// service's setup, run between the stop and the new start, runs while they are leased: the
/// setup here tries to take the lease exclusively, as `stack gc` would, and records whether it
/// could.
#[test]
fn a_restart_keeps_the_entries_leased_while_the_old_service_is_down() {
    const PROBE: &str = "import fcntl, glob, os\nw = os.environ['NATIVE_WORK']\nf = open(glob.glob(w + '/data/store/valkey/8.1.12/.lease-*')[0])\ntry:\n    fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)\n    r = 'free'\nexcept OSError:\n    r = 'held'\nopen(w + '/setup.log', 'a').write(r + '\\n')\n";
    let setup = format!("setup = \"'{}' \\\"$NATIVE_WORK/probe.py\\\"\"\n", python::python().display());
    let f = Fixture::new(vec![valkey("cache", "8.1.12", "8")], &format!("{CACHE}{setup}"));
    fs::write(f.sandbox.work().join("probe.py"), PROBE).unwrap();
    f.ok(&["--json", "up"]);
    let cli = f.ok(&["--json", "restart", "cache"]);
    assert_eq!(cli["data"]["restarted"], json!(["cache"]), "{cli}");
    let [mcp]: [Value; 1] = f.mcp(&[("stack_restart", json!({ "services": ["cache"] }))]).try_into().unwrap();
    assert_eq!(mcp["data"]["restarted"], json!(["cache"]), "{mcp}");
    let log = fs::read_to_string(f.sandbox.work().join("setup.log")).unwrap();
    assert_eq!(log, "held\nheld\nheld\n", "up, then a restart through the CLI and through MCP");
    f.sandbox.assert_untouched();
}

/// A preset runs its server and helpers from its own store entry by absolute path, never by name
/// from the caller's PATH: an entry lacking one is refused, naming the entry and the file, even
/// with a program of that name and the pinned version first on the caller's PATH (which a test
/// sees run by the record it leaves).
#[test]
fn a_preset_runs_only_programs_from_its_own_store_entry() {
    let url = |version: &str| format!("{STACK_BINARIES}/valkey-{version}/valkey-{version}-{}.tar.gz", native::platform());
    let pg_url = format!("{STACK_BINARIES}/postgres-17.12/postgresql-17.12-{}.tar.gz", native::platform());
    let cases: [(Tool, &str, &str); 2] = [
        (Tool::service("cache", "valkey", "8.1.12", valkey_payload_without("8.1.12", &["bin/redis-server"])).requested("8").published(&url("8.1.12"), 1), CACHE, "bin/redis-server"),
        (
            Tool::service("db", "postgres", "17.12", postgres_payload_without("17.12", &["bin/initdb"])).requested("17").published(&pg_url, 1),
            "[services.db]\npreset = \"postgres\"\nversion = \"17\"\n",
            "bin/initdb",
        ),
    ];
    for (tool, stack_toml, missing) in cases {
        let service = if missing == "bin/initdb" { "db" } else { "cache" };
        let f = Fixture::new(vec![tool], stack_toml);
        // The same programs, reporting the pinned versions, first on the caller's PATH.
        let caller = f.sandbox.bin();
        native::write_exe(&caller.join("redis-server"), &server("redis", "Valkey server v=8.1.12 sha=00000000:0 malloc=libc bits=64 build=0"));
        native::write_exe(&caller.join("initdb"), "#!/bin/sh\necho ran >\"$NATIVE_WORK/caller-initdb\"\nexit 1\n");
        let cli = json_of(&f.run(&["--json", "up"]));
        let [mcp]: [Value; 1] = f.mcp(&[("stack_up", json!({}))]).try_into().unwrap();
        let entry = f.sandbox.entries(if service == "db" { "postgres" } else { "valkey" }, if service == "db" { "17.12" } else { "8.1.12" })[0].clone();
        for (route, report) in [("cli", &cli), ("mcp", &mcp)] {
            assert_eq!(report["error"]["code"], "start_failed", "{route}: {report}");
            let output = report["error"]["details"][0]["output"].as_str().unwrap_or_else(|| panic!("{route}: {report}"));
            assert!(output.contains(&format!("the store entry {} has no {missing}", entry.display())), "{route}: {report}");
        }
        assert!(fs::read_dir(f.sandbox.work()).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().ends_with(".exe")), "no server ran");
        assert!(!f.sandbox.work().join("caller-initdb").exists(), "the caller's initdb never ran");
        assert!(!f.data_dir(&f.repo, service).join(".stack-daemon-version").exists(), "no data was initialised");
    }
}

/// When the identity question must go to the preset's client (a variable the wire cannot honour
/// is set), the client is the service's own entry's: one missing there leaves the service
/// unverified, naming the entry and the file, however a client of that name on the caller's PATH
/// would answer.
#[test]
fn a_presets_identity_client_comes_from_its_own_store_entry() {
    let url = format!("{STACK_BINARIES}/valkey-8.1.12/valkey-8.1.12-{}.tar.gz", native::platform());
    let tool = Tool::service("cache", "valkey", "8.1.12", valkey_payload_without("8.1.12", &["bin/redis-cli", "bin/valkey-cli"])).requested("8").published(&url, 1);
    let f = Fixture::new(vec![tool], &format!("{CACHE}\n[env]\nREDISCLI_AUTH = \"secret\"\n"));
    // A redis-cli that would answer with the service's data directory, first on the caller's PATH.
    servers::install(&f.sandbox.bin());
    for program in ["postgres", "initdb", "psql", "redis-server"] {
        fs::remove_file(f.sandbox.bin().join(program)).unwrap();
    }
    let cli = json_of(&f.run(&["--json", "up", "--timeout", "3s"]));
    let entry = f.sandbox.entries("valkey", "8.1.12")[0].clone();
    let said = cli["error"].to_string();
    assert!(said.contains(&format!("the store entry {} that cache runs has no bin/redis-cli", entry.display())), "{cli}");
    f.ok(&["--json", "down"]);
}

impl Fixture {
    /// `args` run with `old` as the old provider's state directory.
    fn with_old_state(&self, old: &Path, args: &[&str]) -> Value {
        json_of(&self.sandbox.command_at(&self.repo, args).env(native::retired::STATE_DIR_VAR, old).output().unwrap())
    }
}

/// The old-state-directory cases below: a checkout whose `up` recorded its data directory, with
/// a file in it, and the directory to give as the old provider's state directory so that the
/// data is inside it.
fn recorded_in_old_state() -> (Fixture, PathBuf, PathBuf) {
    let f = Fixture::new(vec![valkey("cache", "8.1.12", "8")], CACHE);
    f.ok(&["--json", "up"]);
    let data = f.data_dir(&f.repo, "cache");
    fs::write(data.join("dump.rdb"), b"seeded").unwrap();
    let old = f.sandbox.state().join("data");
    (f, data, old)
}

/// The refusal for data in the old provider's state directory at `data`.
fn refused_old_state(report: &Value, code: &str, data: &Path) {
    assert_eq!(report["error"]["code"], code, "{report}");
    assert!(report["error"]["message"].as_str().unwrap().contains(&format!("its existing data is in {}, the old provider's state directory", data.display())), "{report}");
}

const KEPT_OLD_STATE: &str = "it is in the old provider's state directory, which Stack does not write to";

/// `restart` stops the service, then refuses to start it on a data directory inside the old
/// provider's state directory, which it leaves as it is.
#[test]
fn restart_leaves_data_in_the_old_state_directory_alone() {
    let (f, data, old) = recorded_in_old_state();
    let before = tree(&data);
    refused_old_state(&f.with_old_state(&old, &["--json", "restart"]), "start_failed", &data);
    assert_eq!(tree(&data), before);
    f.sandbox.assert_untouched();
}

/// `snapshot restore` replaces nothing inside the old provider's state directory.
#[test]
fn snapshot_restore_leaves_data_in_the_old_state_directory_alone() {
    let (f, data, old) = recorded_in_old_state();
    f.ok(&["--json", "snapshot", "save", "seeded"]);
    fs::write(data.join("dump.rdb"), b"changed").unwrap();
    refused_old_state(&f.with_old_state(&old, &["--json", "snapshot", "restore", "seeded"]), "snapshot_failed", &data);
    assert_eq!(fs::read(data.join("dump.rdb")).unwrap(), b"changed");
    f.sandbox.assert_untouched();
}

/// A committed restore journal whose data is inside the old provider's state directory is not
/// recovered: neither a new restore (CLI or MCP) nor `up` finishes it, which would remove the
/// prior data it set aside there. Each refuses as the other writers do, before anything changes.
#[test]
fn restore_recovery_leaves_data_in_the_old_state_directory_alone() {
    use std::os::unix::fs::MetadataExt;
    let (f, data, old) = recorded_in_old_state();
    f.ok(&["--json", "snapshot", "save", "seeded"]);
    f.ok(&["--json", "down"]);
    // As a restore that committed and then crashed leaves it: the restored copy at the data
    // directory, the prior data beside it, and the journal.
    let id = |p: &Path| {
        let m = fs::symlink_metadata(p).unwrap();
        [m.dev(), m.ino()]
    };
    let aside = data.with_file_name(".cache.stack-old-1-1");
    fs::create_dir(&aside).unwrap();
    fs::write(aside.join("dump.rdb"), b"prior").unwrap();
    let state = f.sandbox.state();
    let root = f.repo.canonicalize().unwrap();
    let journal = state.join("init").join(format!("{}.restore.json", stack::state::project_key(&root)));
    let location = data.canonicalize().unwrap();
    let swap = json!({
        "service": "cache", "dir": data, "target": location, "fresh": data.with_file_name(".cache.stack-restore-1-1"),
        "aside": aside, "old": id(&aside), "new": id(&data),
    });
    let token = stack::checkout::token(&root).unwrap();
    fs::create_dir_all(journal.parent().unwrap()).unwrap();
    fs::write(&journal, json!({ "snapshot": "seeded", "phase": "committed", "token": token, "swaps": [swap], "markers": {} }).to_string()).unwrap();
    let (before, prior) = (tree(&data), tree(&aside));

    let cli = f.with_old_state(&old, &["--json", "snapshot", "restore", "seeded"]);
    let mut command = f.sandbox.command_at(&f.repo, &["mcp"]);
    command.env(native::retired::STATE_DIR_VAR, &old);
    let [mcp]: [Value; 1] = mcp_session(command, &f.repo, &[("stack_snapshot_restore", json!({ "name": "seeded" }))]).try_into().unwrap();
    for (route, report) in [("cli", &cli), ("mcp", &mcp)] {
        refused_old_state(report, "snapshot_failed", &data);
        assert_eq!(report["error"]["details"][0]["data"], json!(data), "{route}: {report}");
        assert_eq!(report["error"]["hint"], cli["error"]["hint"], "{route}");
    }
    assert!(aside.exists(), "the prior data was removed: {cli} {mcp}");
    let up = f.with_old_state(&old, &["--json", "up"]);
    assert!(aside.exists(), "the prior data was removed: {up}");
    assert!(up.to_string().contains(&format!("its existing data is in {}, the old provider's state directory", data.display())), "{up}");
    assert_eq!((tree(&data), tree(&aside)), (before, prior), "the prior data was removed");
    assert!(journal.exists(), "the journal was removed");
    f.sandbox.assert_untouched();
}

/// `up --from-snapshot` restores nothing into a missing data directory (its marker kept) inside
/// the old provider's state directory.
#[test]
fn up_from_snapshot_leaves_the_old_state_directory_alone() {
    let (f, data, old) = recorded_in_old_state();
    f.ok(&["--json", "snapshot", "save", "seeded"]);
    f.ok(&["--json", "down"]);
    fs::remove_dir_all(&data).unwrap();
    let report = f.with_old_state(&old, &["--json", "up", "--from-snapshot", "seeded"]);
    refused_old_state(&report, "start_failed", &data);
    assert!(!data.exists(), "{report}");
    f.sandbox.assert_untouched();
}

/// `stack mv` moves nothing out of the old provider's state directory: a checkout whose recorded
/// data is there is refused, on the CLI and over MCP, as `up` and the other writers refuse it,
/// and every record stays at the old path.
#[test]
fn mv_leaves_data_in_the_old_state_directory_alone() {
    let (f, data, old) = recorded_in_old_state();
    f.ok(&["--json", "down"]);
    let before = tree(&data);
    let moved = f.sandbox.work().join("moved");
    fs::rename(&f.repo, &moved).unwrap();
    let mv = |args: &[&str]| json_of(&f.sandbox.command_at(f.sandbox.work(), args).env(native::retired::STATE_DIR_VAR, &old).output().unwrap());
    let cli = mv(&["--json", "mv", f.repo.to_str().unwrap(), moved.to_str().unwrap()]);
    let mut command = f.sandbox.command_at(f.sandbox.work(), &["mcp"]);
    command.env(native::retired::STATE_DIR_VAR, &old);
    let [mcp]: [Value; 1] = mcp_session(command, f.sandbox.work(), &[("stack_mv", json!({ "from": f.repo, "to": moved }))]).try_into().unwrap();
    for (route, report) in [("cli", &cli), ("mcp", &mcp)] {
        refused_old_state(report, "mv_data_unmovable", &data);
        let expected = stack::supervisor::new_data_dir(&f.sandbox.state(), &moved.canonicalize().unwrap(), "cache");
        assert_eq!(report["error"]["details"][0], json!({ "service": "cache", "data": data, "expected": expected }), "{route}: {report}");
        assert_eq!(report["error"]["hint"], cli["error"]["hint"], "{route}");
        assert_eq!(tree(&data), before, "{route}: the data was moved");
        assert!(!expected.exists(), "{route}: {report}");
    }
    // Nothing was carried over: the old path still has its records.
    let ps = json_of(&f.sandbox.command_at(f.sandbox.work(), &["--json", "ps"]).output().unwrap());
    assert!(ps.to_string().contains(f.repo.to_str().unwrap()), "{ps}");
    f.sandbox.assert_untouched();
}

/// `down --purge` stops the services and keeps a data directory inside the old provider's state
/// directory, saying why.
#[test]
fn down_purge_keeps_data_in_the_old_state_directory() {
    let (f, data, old) = recorded_in_old_state();
    let before = tree(&data);
    let report = f.with_old_state(&old, &["--json", "down", "--purge"]);
    assert!(report.to_string().contains(KEPT_OLD_STATE), "{report}");
    assert_eq!(tree(&data), before);
    f.sandbox.assert_untouched();
}

/// `gc --reclaim-data` keeps a deleted checkout's data directory inside the old provider's
/// state directory, saying why.
#[test]
fn gc_reclaim_data_keeps_data_in_the_old_state_directory() {
    let (f, data, old) = recorded_in_old_state();
    f.ok(&["--json", "down"]);
    let before = tree(&data);
    fs::remove_dir_all(&f.repo).unwrap();
    let report = json_of(&f.sandbox.command_at(f.sandbox.work(), &["--json", "gc", "--reclaim-data"]).env(native::retired::STATE_DIR_VAR, &old).output().unwrap());
    assert!(report.to_string().contains(KEPT_OLD_STATE), "{report}");
    assert_eq!(tree(&data), before);
    f.sandbox.assert_untouched();
}

/// A supervisor record naming a directory in the old provider's state directory, once the data
/// is where Stack keeps it, is not claimed: `up` runs on Stack's directory and writes nothing
/// beside the old one.
#[test]
fn a_record_naming_the_old_state_directory_is_not_claimed() {
    let f = Fixture::new(vec![valkey("cache", "8.1.12", "8")], CACHE);
    f.ok(&["--json", "up"]);
    f.ok(&["--json", "down"]);
    let data = f.data_dir(&f.repo, "cache");
    let old_state = f.sandbox.work().join("old-state");
    let old = old_state.join("daemons/0123abcd/data/cache");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("dump.rdb"), b"old").unwrap();
    let state_file = stack::supervisor::dir(&f.sandbox.state(), &f.repo).join("state.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&state_file).unwrap()).unwrap();
    state["services"]["cache"]["data_dir"] = json!(old);
    fs::write(&state_file, state.to_string()).unwrap();
    let before = tree(&old_state);

    let up = f.with_old_state(&old_state, &["--json", "up"]);
    assert_eq!(up["ok"], true, "{up}");
    assert_eq!(tree(&old_state), before, "nothing in the old state directory changed");
    assert_eq!(fs::read_to_string(data.join(".stack-daemon-version")).unwrap(), "redis:valkey-8");
    f.ok(&["--json", "down"]);
}

/// The old state directory is compared by where paths lead, not how they are spelled: with
/// Stack's data directory a link into it, `up` refuses, names the link, and writes nothing there.
#[test]
fn a_data_directory_linked_into_the_old_state_directory_is_refused() {
    let f = Fixture::new(vec![valkey("cache", "8.1.12", "8")], CACHE);
    let old_state = f.sandbox.work().join("old-state");
    fs::create_dir_all(old_state.join("elsewhere")).unwrap();
    let _ = fs::remove_dir_all(f.sandbox.state().join("data"));
    std::os::unix::fs::symlink(old_state.join("elsewhere"), f.sandbox.state().join("data")).unwrap();
    let before = tree(&old_state);
    let up = f.with_old_state(&old_state, &["--json", "up"]);
    assert_eq!(up["error"]["code"], "start_failed", "{up}");
    let expected = f.data_dir(&f.repo, "cache");
    assert!(up["error"]["hint"].as_str().unwrap().contains(&format!("'{}' resolves into the old provider's state directory", expected.display())), "{up}");
    assert_eq!(tree(&old_state), before, "nothing in the old state directory changed");
    f.sandbox.assert_untouched();
}

/// `stack gc` keeps a store entry while the restarted service running from it holds its lease,
/// and only for that: the one service using the entry is restarted, then nothing else keeps the
/// entry (no lock references it, its lease file was last touched long ago, and it is unsealed,
/// which counts as idle at once). Once the service is down, the same `gc` removes it.
#[test]
fn gc_keeps_an_entry_only_its_running_service_leases() {
    let f = Fixture::new(vec![valkey("cache", "8.1.12", "8")], CACHE);
    f.ok(&["--json", "up"]);
    let restarted = f.ok(&["--json", "restart", "cache"]);
    assert_eq!(restarted["data"]["restarted"], json!(["cache"]), "{restarted}");

    let entry = f.sandbox.entries("valkey", "8.1.12")[0].clone();
    fs::remove_file(f.repo.join("stack.lock")).unwrap();
    let lease = f.lease_file("valkey", "8.1.12");
    let long_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(400 * 24 * 3600);
    fs::File::options().write(true).open(&lease).unwrap().set_modified(long_ago).unwrap();
    fs::set_permissions(&entry, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();

    let gc = f.ok(&["--json", "gc"]);
    assert_eq!(gc["data"]["store"]["removed"], json!([]), "{gc}");
    assert!(entry.is_dir(), "{gc}");

    f.ok(&["--json", "down"]);
    let name = format!("valkey/8.1.12/{}", entry.file_name().unwrap().to_string_lossy());
    eventually("gc removes the entry once its service is down", || f.ok(&["--json", "gc"])["data"]["store"]["removed"] == json!([name.clone()]));
    assert!(!entry.exists());
    f.sandbox.assert_untouched();
}
