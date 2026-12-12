#![cfg(unix)]
//! Stack's own runtime behind the session commands: `compile`,
//! `inspect`, `install`, `env`, `exec`, `run`, `up` and `gc`, on the CLI and over MCP, from a
//! version 4 lock and the store. Every command runs with a failing sentinel for each program of
//! the provider Stack 0.1.x ran first on PATH, which logs any run; no test may leave a log or
//! any of that provider's files (see `support/retired.rs`). Artifacts come from a loopback HTTP fixture that counts what it serves.

#[path = "support/native.rs"]
mod native;
use native::{retired, tree, FixturePorts};

/// A variable of the caller's, named with the retired provider's prefix.
fn caller_mark() -> String {
    format!("{}CALLER_MARK", retired::VARIABLE_PREFIXES[0])
}

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use tempfile::TempDir;

/// The tripwire's stand-in for a provider: any run is logged and fails.
const SENTINEL: &str = "#!/bin/sh\nprintf '%s %s\\n' \"${0##*/}\" \"$*\" >> \"$NATIVE_SENTINEL_LOG\"\necho \"sentinel: ${0##*/} was run\" >&2\nexit 87\n";

/// The one tool the fixture serves: `bin/demo`, which says it ran and with what.
const DEMO: &str = "#!/bin/sh\necho \"demo-ran $*\"\n";

/// The platform this machine's builds are locked under, and the names the generic artifact
/// template gives it.
fn host() -> (String, &'static str, &'static str) {
    let (os, go_os) = if cfg!(target_os = "macos") { ("macos", "darwin") } else { ("linux", "linux") };
    let (arch, go_arch) = if cfg!(target_arch = "aarch64") { ("arm64", "arm64") } else { ("x64", "amd64") };
    (format!("{os}-{arch}"), go_os, go_arch)
}

/// `bin/<name>` running `script`, packed as `.tar.gz`.
fn archive(name: &str, script: &str) -> Vec<u8> {
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default()));
    let mut dir = tar::Header::new_gnu();
    dir.set_entry_type(tar::EntryType::Directory);
    dir.set_mode(0o755);
    dir.set_size(0);
    tar.append_data(&mut dir, "bin/", std::io::empty()).unwrap();
    let mut file = tar::Header::new_gnu();
    file.set_mode(0o755);
    file.set_size(script.len() as u64);
    tar.append_data(&mut file, format!("bin/{name}"), script.as_bytes()).unwrap();
    tar.into_inner().unwrap().finish().unwrap()
}

/// A loopback HTTP server for a few files, counting the requests it answers.
struct Server {
    port: u16,
    served: Arc<AtomicUsize>,
}

impl Server {
    fn start(files: BTreeMap<String, Vec<u8>>) -> Server {
        Server::start_with(files, BTreeMap::new())
    }

    /// [`Server::start`], answering each path of `redirects` with a `302` to its location.
    fn start_with(files: BTreeMap<String, Vec<u8>>, redirects: BTreeMap<String, String>) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let served = Arc::new(AtomicUsize::new(0));
        let count = served.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                count.fetch_add(1, Ordering::SeqCst);
                let _ = answer(stream, &files, &redirects);
            }
        });
        Server { port, served }
    }

    fn served(&self) -> usize {
        self.served.load(Ordering::SeqCst)
    }
}

fn answer(mut stream: TcpStream, files: &BTreeMap<String, Vec<u8>>, redirects: &BTreeMap<String, String>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request = String::new();
    reader.read_line(&mut request)?;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" {
            break;
        }
    }
    let wanted = request.split_whitespace().nth(1).unwrap_or_default();
    if let Some(location) = redirects.get(wanted) {
        write!(stream, "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
    } else if let Some(body) = files.get(wanted) {
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())?;
        stream.write_all(body)
    } else {
        stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
    }
}

struct Fixture {
    dir: TempDir,
    server: Server,
    ports: FixturePorts,
    /// Each tool the stack pins (a verified artifact), with its archive.
    tools: Vec<(String, Vec<u8>)>,
    /// The data directory commands get: tests switch it to start from an empty store.
    data: std::cell::RefCell<PathBuf>,
}

impl Fixture {
    /// A checkout pinning `demo` (a verified artifact) with a version 4 lock, and the given
    /// services and tasks.
    fn new(rest: &str) -> Fixture {
        Fixture::with_tools(rest, &[("demo", DEMO)])
    }

    /// [`Fixture::new`] pinning `tools` (name and script), each a verified artifact.
    fn with_tools(rest: &str, tools: &[(&str, &str)]) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().canonicalize().unwrap();
        for sub in ["bin", "app", "home", "state", "cache", "data"] {
            fs::create_dir_all(work.join(sub)).unwrap();
        }
        for name in retired::PROGRAMS {
            write_exe(&work.join("bin").join(name), SENTINEL);
        }
        let (platform, go_os, go_arch) = host();
        let mut tools: Vec<(String, Vec<u8>)> = tools.iter().map(|(name, script)| (name.to_string(), archive(name, script))).collect();
        tools.sort();
        let server = Server::start(tools.iter().map(|(name, archive)| (format!("/{name}-1.0.0-{go_os}-{go_arch}.tar.gz"), archive.clone())).collect());
        let declared: String = tools
            .iter()
            .map(|(name, _)| format!("{name} = {{ version = \"1.0.0\", url = \"https://fixture.invalid/{name}-{{version}}-{{os}}-{{arch}}.tar.gz\", bin = [\"bin\"] }}\n"))
            .collect();
        fs::write(work.join("app/stack.toml"), format!("[lock]\nplatforms = [\"{platform}\"]\n\n[tools]\n{declared}\n{rest}")).unwrap();
        let fixture = Fixture { data: std::cell::RefCell::new(work.join("data")), dir, server, tools, ports: FixturePorts::default() };
        fs::write(fixture.app().join("stack.lock"), fixture.lock(None)).unwrap();
        fixture
    }

    fn work(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
    }

    fn app(&self) -> PathBuf {
        self.work().join("app")
    }

    /// The version 4 lock pinning every tool at its archive (`demo` at `demo_sha256` when
    /// given).
    fn lock(&self, demo_sha256: Option<&str>) -> String {
        let (platform, go_os, go_arch) = host();
        let mut out = "# Generated by `stack compile`. Commit this file.\nversion = 4\n".to_string();
        for (name, archive) in &self.tools {
            let sha = demo_sha256.filter(|_| name == "demo").map_or_else(|| sha256(archive), String::from);
            out.push_str(&format!(
                "\n[[tool]]\nname = \"{name}\"\nkind = \"artifact\"\nurl = \"https://fixture.invalid/{name}-{{version}}-{{os}}-{{arch}}.tar.gz\"\nstrip = 0\nbin = [\"bin\"]\nrequested = \"1.0.0\"\nresolved = \"1.0.0\"\nplatforms = [\"{platform}\"]\n\n[[tool.target]]\nplatform = \"{platform}\"\nbin = [\"bin\"]\n\n  [[tool.target.artifact]]\n  role = \"main\"\n  url = \"https://fixture.invalid/{name}-1.0.0-{go_os}-{go_arch}.tar.gz\"\n  sha256 = \"{sha}\"\n  size = {}\n  format = \"tar.gz\"\n  strip = 0\n  checksum = \"computed\"\n",
                archive.len()
            ));
        }
        out
    }

    fn command(&self, args: &[&str]) -> Command {
        self.command_at(&self.app(), args)
    }

    fn command_at(&self, dir: &Path, args: &[&str]) -> Command {
        let work = self.work();
        let mut command = Command::new(env!("CARGO_BIN_EXE_stack"));
        command
            .env_clear()
            .args(["-C", dir.to_str().unwrap()])
            .args(args)
            .env("PATH", format!("{}:/usr/bin:/bin", work.join("bin").display()))
            .env("HOME", work.join("home"))
            .env("STACK_STATE_DIR", work.join("state"))
            .env("STACK_CACHE_DIR", work.join("cache"))
            .env("STACK_DATA_DIR", &*self.data.borrow())
            .env("STACK_TEST_ARTIFACT_ORIGIN", format!("http://127.0.0.1:{}", self.server.port))
            .env("NATIVE_SENTINEL_LOG", work.join("sentinel.log"))
            .env("NATIVE_WORK", &work)
            .env("REVIEW_FIXTURE", &work)
            // A variable of the caller's named like the retired provider's: Stack's own runtime
            // neither strips nor reads it.
            .env(caller_mark(), "kept");
        command
    }

    fn output(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> Value {
        let out = self.output(args);
        assert!(out.status.success(), "{args:?}: {} {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        json_of(&out)
    }

    /// The error of a `--json` command that failed.
    fn error(&self, args: &[&str]) -> Value {
        let out = self.output(args);
        assert!(!out.status.success(), "{args:?} succeeded: {}", String::from_utf8_lossy(&out.stdout));
        json_of(&out)["error"].clone()
    }

    /// One `stack mcp` session; each call's tool envelope, in order.
    fn mcp(&self, calls: &[(&str, Value)]) -> Vec<Value> {
        self.mcp_at(&self.app(), calls)
    }

    /// [`Fixture::mcp`] with each call made at `dir`.
    fn mcp_at(&self, dir: &Path, calls: &[(&str, Value)]) -> Vec<Value> {
        let mut input = json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{}}).to_string();
        input.push('\n');
        for (i, (name, args)) in calls.iter().enumerate() {
            let mut args = args.clone();
            args["dir"] = json!(dir);
            input.push_str(&format!("{}\n", json!({"jsonrpc":"2.0","id":i + 1,"method":"tools/call","params":{"name":name,"arguments":args}})));
        }
        let mut child = self.command_at(dir, &["mcp"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "MCP server failed: {}", String::from_utf8_lossy(&out.stderr));
        let responses: Vec<Value> = String::from_utf8_lossy(&out.stdout).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        (1..=calls.len()).map(|id| responses.iter().find(|r| r["id"] == id).unwrap()["result"]["structuredContent"].clone()).collect()
    }

    fn port(&self, service: &str) -> u16 {
        // Reserve before starting the supervisor. The fake listener can
        // only bind after the child writes its start marker.
        let data = self.ports.compile(&self.work().join("state"), || self.ok(&["--json", "compile", "--locked"])["data"].take());
        u16::try_from(data["ports"][service].as_u64().expect("port assigned")).unwrap()
    }

    /// `stack up`, listening on each service's port once it has started; the listeners are the
    /// services' readiness.
    fn up(&self, services: &[&str]) -> BTreeMap<String, TcpListener> {
        let ports: Vec<(String, u16)> = services.iter().map(|s| (s.to_string(), self.port(s))).collect();
        let up = self.command(&["--json", "up"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let mut listeners = BTreeMap::new();
        let deadline = Instant::now() + Duration::from_secs(60);
        while listeners.len() < ports.len() {
            assert!(Instant::now() < deadline, "services never started: {listeners:?}");
            for (service, port) in &ports {
                if !listeners.contains_key(service) && self.work().join(format!("started-{service}")).exists() {
                    listeners.insert(service.clone(), TcpListener::bind(("127.0.0.1", *port)).unwrap());
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        let out = up.wait_with_output().unwrap();
        assert!(out.status.success(), "{} {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        listeners
    }

    /// The store's `demo` entries.
    fn entries(&self) -> Vec<PathBuf> {
        let dir = self.data.borrow().join("store/demo/1.0.0");
        let Ok(listed) = fs::read_dir(&dir) else { return Vec::new() };
        listed.flatten().map(|e| e.path()).filter(|p| !p.file_name().unwrap().to_string_lossy().starts_with('.')).collect()
    }

    /// The lease file of the one `demo` entry.
    fn lease_file(&self) -> PathBuf {
        let entries = self.entries();
        assert_eq!(entries.len(), 1, "{entries:?}");
        let name = entries[0].file_name().unwrap().to_string_lossy().into_owned();
        entries[0].with_file_name(format!(".lease-{name}"))
    }

    /// No retired program ran, and none of the retired provider's files was written anywhere in
    /// the fixture.
    fn assert_untouched(&self) {
        let log = fs::read_to_string(self.work().join("sentinel.log")).unwrap_or_default();
        assert!(log.is_empty(), "a provider ran: {log}");
        let mut found = Vec::new();
        tree::walk(&self.work(), &mut |path, _| {
            if retired::is_retired_file(path, &self.work().join("bin")) {
                found.push(path.to_path_buf());
            }
        });
        assert!(found.is_empty(), "the retired provider's files: {found:?}");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if self.app().join(".stack/session.json").exists() {
            let _ = self.command(&["down"]).output();
        }
        tree::unseal(self.dir.path());
    }
}

fn write_exe(path: &Path, script: &str) {
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn json_of(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {} {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// The error the same call gives on the CLI and over MCP: they must be equal.
fn same_error(fixture: &Fixture, cli: &[&str], mcp: (&str, Value)) -> Value {
    let cli = fixture.error(cli);
    let mcp = fixture.mcp(&[mcp]).remove(0)["error"].clone();
    assert_eq!(cli, mcp, "CLI and MCP disagree");
    cli
}

/// A service that runs until stopped, recording that it started; the test listens on its port.
fn sleeper(name: &str) -> String {
    format!("[services.{name}]\nrun = '''touch \"$NATIVE_WORK/started-{name}\"; exec sleep 600'''\n")
}

const TASKS: &str = "[tasks.hello]\nrun = 'demo hello'\nservices = []\n\n[tasks.web]\nrun = 'demo web; echo \"WEB=$WEB_URL\"'\n";

#[test]
fn compile_and_inspect_use_the_version_4_lock_alone() {
    let f = Fixture::new("");
    let lock = fs::read(f.app().join("stack.lock")).unwrap();
    let compiled = f.ok(&["--json", "compile"]);
    assert_eq!(compiled["data"]["provider"], "native", "{compiled}");
    assert_eq!(fs::read(f.app().join("stack.lock")).unwrap(), lock, "an up-to-date lock is kept as it is");
    let locked = f.ok(&["--json", "compile", "--locked"]);
    assert_eq!(locked["data"]["versions"][0]["resolved"], "1.0.0", "{locked}");
    let inspected = f.ok(&["--json", "inspect"]);
    assert_eq!(inspected["data"]["versions"][0]["name"], "demo", "{inspected}");
    let [compiled, inspected]: [Value; 2] = f.mcp(&[("stack_compile", json!({ "locked": true })), ("stack_inspect", json!({}))]).try_into().unwrap();
    assert_eq!(compiled["data"]["provider"], "native", "{compiled}");
    assert_eq!(inspected["data"]["versions"][0]["resolved"], "1.0.0", "{inspected}");
    assert_eq!(f.server.served(), 0, "compile and inspect download nothing");

    // A stack of local tools only compiles a fresh version 4 lock without the network.
    fs::write(f.app().join("stack.toml"), "[tools]\nsh = \"system\"\n").unwrap();
    fs::remove_file(f.app().join("stack.lock")).unwrap();
    f.ok(&["--json", "compile"]);
    let written = fs::read_to_string(f.app().join("stack.lock")).unwrap();
    assert!(written.contains("version = 4") && written.contains("kind = \"system\""), "{written}");
    f.assert_untouched();
}

/// With the skills directory set to the old provider's configuration directory, compile's
/// cleanup of what Stack 0.1.x generated for that provider removes that file alone (on the CLI and over MCP): the skills directory's live
/// ignore file, which starts with the same header, stays as it is (never removed and written
/// again), so does a `conf.d` the cleanup did not empty, and the warning names only what went.
#[test]
fn compile_keeps_the_skills_ignore_file_and_directories_it_did_not_empty() {
    use std::os::unix::fs::MetadataExt;
    let f = Fixture::new(&format!("[skills]\ndir = \"{}\"\n", retired::CONFIG_DIR));
    assert!(stack::git::command().args(["init", "-q"]).current_dir(f.app()).status().unwrap().success());
    let old = f.app().join(retired::CONFIG_DIR);
    fs::create_dir_all(old.join("conf.d")).unwrap();
    fs::write(old.join(".stack-skills.json"), r#"{"version":1,"links":{},"pending":{}}"#).unwrap();
    let ignore = old.join(".gitignore");
    let live = "# Generated by stack: its generated files in this directory. Do not edit.\n/.gitignore\n/.stack-skills.json\n";
    fs::write(&ignore, live).unwrap();
    let identity = |p: &Path| fs::symlink_metadata(p).map(|m| (m.dev(), m.ino())).unwrap();
    let before = identity(&ignore);
    let generated = format!("{}\n[[tools.demo]]\nversion = \"1.0.0\"\n", retired::GENERATED_LOCK_HEADER);
    for route in ["cli", "mcp"] {
        fs::write(old.join(retired::GENERATED_LOCK), &generated).unwrap();
        let report = match route {
            "cli" => f.ok(&["--json", "compile"]),
            _ => f.mcp(&[("stack_compile", json!({}))]).remove(0),
        };
        assert!(!old.join(retired::GENERATED_LOCK).exists(), "{route}: {report}");
        assert_eq!(fs::read_to_string(&ignore).unwrap(), live, "{route}");
        assert_eq!(identity(&ignore), before, "{route}: the skills ignore file was removed and written again");
        assert!(old.join("conf.d").is_dir(), "{route}: a conf.d the cleanup did not empty was removed");
        let warnings = report["data"]["warnings"].to_string();
        assert!(warnings.contains(&format!("removed {}/{},", retired::CONFIG_DIR, retired::GENERATED_LOCK)), "{route}: {report}");
        assert!(!warnings.contains(".gitignore"), "{route}: {report}");
    }
}

/// A lock of each version Stack 0.1.x wrote (1, 2 and 3), pinning `demo` 1.0.0.
fn older_locks() -> [(u32, String); 3] {
    let tool = "[[tool]]\nname = \"demo\"\nrequested = \"1.0.0\"\nresolved = \"1.0.0\"\n";
    [(1, "version = 1\n".to_string()), (2, format!("version = 2\n{tool}")), (3, format!("version = 3\n{tool}\n[provider_lock]\nprovider = \"mise\"\n"))]
}

/// Every locked command refuses a version 1, 2 or 3 lock (what Stack 0.1.x wrote) with
/// `lock_outdated`, the same on the CLI and over MCP, and leaves the file as it is: only
/// `stack compile` migrates it.
#[test]
fn every_locked_command_refuses_an_older_lock_with_lock_outdated_on_both_routes() {
    let f = Fixture::new(TASKS);
    for (version, text) in older_locks() {
        fs::write(f.app().join("stack.lock"), &text).unwrap();
        let calls: [(&[&str], (&str, Value)); 7] = [
            (&["--json", "compile", "--locked"], ("stack_compile", json!({ "locked": true }))),
            (&["--json", "inspect"], ("stack_inspect", json!({}))),
            (&["--json", "install"], ("stack_install", json!({}))),
            (&["--json", "up"], ("stack_up", json!({}))),
            (&["--json", "exec", "--", "true"], ("stack_exec", json!({ "command": ["true"] }))),
            (&["--json", "run", "hello"], ("stack_run", json!({ "task": "hello" }))),
            (&["--json", "status"], ("stack_status", json!({}))),
        ];
        for (cli, mcp) in calls {
            let cli_error = f.error(cli);
            let mcp_error = f.mcp(std::slice::from_ref(&mcp)).remove(0)["error"].clone();
            assert_eq!(cli_error["code"], "lock_outdated", "v{version} {cli:?}: {cli_error}");
            assert_eq!(mcp_error["code"], "lock_outdated", "v{version} {}: {mcp_error}", mcp.0);
            assert_eq!(cli_error["message"], mcp_error["message"], "v{version} {cli:?}");
            assert!(cli_error["message"].as_str().unwrap().contains(&format!("version {version}")), "v{version} {cli:?}: {cli_error}");
            assert_eq!(fs::read_to_string(f.app().join("stack.lock")).unwrap(), text, "v{version} {cli:?} rewrote the lock");
        }
    }
    assert_eq!(f.server.served(), 0, "nothing was downloaded");
    f.assert_untouched();

    // With a session, `restart` and `logs` too, before anything is stopped or read.
    let f = Fixture::new(&sleeper("web"));
    f.ok(&["--json", "compile"]);
    let current = fs::read_to_string(f.app().join("stack.lock")).unwrap();
    let listeners = f.up(&["web"]);
    let served = f.server.served();
    for (version, text) in older_locks() {
        fs::write(f.app().join("stack.lock"), &text).unwrap();
        let calls: [(&[&str], (&str, Value)); 2] = [
            (&["--json", "restart", "web"], ("stack_restart", json!({ "services": ["web"] }))),
            (&["--json", "logs", "web"], ("stack_logs", json!({ "service": "web" }))),
        ];
        for (cli, mcp) in calls {
            let cli_error = f.error(cli);
            let mcp_error = f.mcp(std::slice::from_ref(&mcp)).remove(0)["error"].clone();
            assert_eq!(cli_error["code"], "lock_outdated", "v{version} {cli:?}: {cli_error}");
            assert_eq!((&mcp_error["code"], &mcp_error["message"]), (&cli_error["code"], &cli_error["message"]), "v{version} {}: {mcp_error}", mcp.0);
            assert!(cli_error["message"].as_str().unwrap().contains(&format!("version {version}")), "v{version} {cli:?}: {cli_error}");
            assert_eq!(fs::read_to_string(f.app().join("stack.lock")).unwrap(), text, "v{version} {cli:?} rewrote the lock");
        }
    }
    assert_eq!(f.server.served(), served, "nothing was downloaded");
    fs::write(f.app().join("stack.lock"), current).unwrap();
    drop(listeners);
    f.ok(&["--json", "down"]);
    f.assert_untouched();
}

#[test]
fn install_downloads_once_and_leases_on_every_run() {
    let f = Fixture::new("");
    let cold = f.ok(&["--json", "install"]);
    let step = cold["data"]["steps"].as_array().unwrap().iter().find(|s| s["step"] == "install").unwrap().clone();
    assert_eq!(step["detail"]["installed"], json!(["demo@1.0.0"]), "{cold}");
    assert_eq!(step["detail"]["cached"], json!([]), "{cold}");
    assert_eq!(f.server.served(), 1);
    let lease = f.lease_file();
    assert!(lease.is_file(), "the cold install leased its entry");

    // Warm: verified, not downloaded, and leased again (the lease file touched).
    let long_ago = SystemTime::now() - Duration::from_secs(3 * 3600);
    fs::OpenOptions::new().write(true).open(&lease).unwrap().set_modified(long_ago).unwrap();
    let [warm]: [Value; 1] = f.mcp(&[("stack_install", json!({}))]).try_into().unwrap();
    let step = warm["data"]["steps"].as_array().unwrap().iter().find(|s| s["step"] == "install").unwrap().clone();
    assert_eq!((step["detail"]["installed"].clone(), step["detail"]["cached"].clone()), (json!([]), json!(["demo@1.0.0"])), "{warm}");
    assert_eq!(f.server.served(), 1, "a warm install downloads nothing");
    assert!(fs::metadata(&lease).unwrap().modified().unwrap() > long_ago, "the warm install touched the lease");
    f.assert_untouched();
}

#[test]
fn env_and_exec_need_the_tools_installed_unless_asked_to_install() {
    let f = Fixture::new("");
    let error = same_error(&f, &["--json", "exec", "--", "demo"], ("stack_exec", json!({ "command": ["demo"] })));
    assert_eq!(error["code"], "tools_not_installed", "{error}");
    assert_eq!(error["details"], json!([{ "tool": "demo", "version": "1.0.0" }]), "{error}");
    let env_error = same_error(&f, &["--json", "env"], ("stack_env", json!({})));
    assert_eq!(env_error["code"], "tools_not_installed", "{env_error}");
    assert_eq!(f.server.served(), 0);

    let script = format!("demo x; echo \"MARK=${}\"", caller_mark());
    let ran = f.ok(&["--json", "exec", "--install", "--", "sh", "-c", &script]);
    let stdout = ran["data"]["stdout"].as_str().unwrap();
    assert!(stdout.contains("demo-ran x") && stdout.contains("MARK=kept"), "{ran}");
    assert_eq!(f.server.served(), 1);

    let env = f.ok(&["--json", "env"]);
    let path = env["data"]["env"]["PATH"].as_str().unwrap();
    assert!(path.starts_with(f.entries()[0].join("bin").to_str().unwrap()), "{path}");
    assert!(env["data"]["skipped"].as_array().unwrap().is_empty(), "{env}");
    let [mcp_env]: [Value; 1] = f.mcp(&[("stack_env", json!({}))]).try_into().unwrap();
    assert_eq!(mcp_env["data"]["env"], env["data"]["env"]);
    f.assert_untouched();
}

#[test]
fn a_caller_path_that_is_not_utf8_keeps_its_other_entries() {
    use std::os::unix::ffi::OsStringExt;
    let f = Fixture::new("");
    f.ok(&["--json", "install"]);
    let mut path = format!("{}:/usr/bin:/bin:", f.work().join("bin").display()).into_bytes();
    path.extend_from_slice(b"/tmp/not-\xff-utf8");
    let out = f.command(&["--json", "exec", "--", "sh", "-c", "demo y"]).env("PATH", std::ffi::OsString::from_vec(path)).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
    assert!(json_of(&out)["data"]["stdout"].as_str().unwrap().contains("demo-ran y"));
    f.assert_untouched();
}

#[test]
fn a_running_command_holds_its_lease_until_it_ends() {
    use fs2::FileExt;
    let f = Fixture::new("");
    f.ok(&["--json", "install"]);
    let lease = f.lease_file();
    let mut child = f.command(&["exec", "--", "sh", "-c", "touch \"$NATIVE_WORK/running\"; sleep 2"]).stdout(Stdio::null()).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !f.work().join("running").exists() {
        assert!(Instant::now() < deadline, "the command never started");
        thread::sleep(Duration::from_millis(10));
    }
    // `stack gc` removes an entry only once it takes its lease exclusively.
    let file = fs::File::open(&lease).unwrap();
    assert!(file.try_lock_exclusive().is_err(), "the lease is held while the command runs");
    let gc = f.ok(&["--json", "gc"]);
    assert_eq!(gc["data"]["store"]["removed"], json!([]), "{gc}");
    assert!(child.wait().unwrap().success());
    assert!(file.try_lock_exclusive().is_ok(), "the lease is released when the command ends");
    f.assert_untouched();
}

#[test]
fn run_uses_the_store_warm_and_cold() {
    let f = Fixture::new(TASKS);
    // Cold: installed before it runs.
    let cold = f.ok(&["--json", "run", "hello"]);
    assert!(cold["data"]["stdout"].as_str().unwrap().contains("demo-ran hello"), "{cold}");
    assert_eq!(f.server.served(), 1);
    // Warm, on both routes.
    let [warm]: [Value; 1] = f.mcp(&[("stack_run", json!({ "task": "hello" }))]).try_into().unwrap();
    assert!(warm["data"]["stdout"].as_str().unwrap().contains("demo-ran hello"), "{warm}");
    assert_eq!(f.server.served(), 1);
    f.assert_untouched();
}

#[test]
fn a_cold_task_whose_required_service_is_down_installs_and_downloads_nothing() {
    let f = Fixture::new(&format!("{}\n{TASKS}", sleeper("web")));
    f.ok(&["--json", "compile"]);
    let error = same_error(&f, &["--json", "run", "web"], ("stack_run", json!({ "task": "web" })));
    assert_eq!(error["code"], "service_unavailable", "{error}");
    assert_eq!(error["details"][0]["service"], "web", "{error}");
    assert_eq!(f.server.served(), 0, "nothing was downloaded");
    assert!(f.entries().is_empty(), "nothing was installed");
    f.assert_untouched();
}

#[test]
fn a_cold_task_with_its_services_up_installs_then_runs_with_their_endpoints() {
    let f = Fixture::new(&format!("{}\n{TASKS}", sleeper("web")));
    f.ok(&["--json", "compile"]);
    let port = f.port("web");
    let _listeners = f.up(&["web"]);
    assert_eq!(f.server.served(), 1, "up installed the tool");
    // A store of its own: the task starts cold.
    *f.data.borrow_mut() = f.work().join("data-cold");
    let ran = f.ok(&["--json", "run", "web"]);
    let stdout = ran["data"]["stdout"].as_str().unwrap();
    assert!(stdout.contains("demo-ran web") && stdout.contains(&format!("WEB=http://127.0.0.1:{port}")), "{ran}");
    assert_eq!(f.server.served(), 2, "the task installed its tool");
    assert_eq!(f.entries().len(), 1);
    f.assert_untouched();
}

#[test]
fn a_session_matches_a_version_4_lock_by_its_content() {
    let f = Fixture::new(&sleeper("web"));
    f.ok(&["--json", "compile"]);
    let listeners = f.up(&["web"]);
    let status = f.ok(&["--json", "status"]);
    assert_eq!(status["data"]["checks"][0]["ready"], true, "{status}");
    // Who last wrote the lock is no part of the configuration.
    let lock = fs::read_to_string(f.app().join("stack.lock")).unwrap();
    fs::write(f.app().join("stack.lock"), lock.replacen("version = 4\n", "version = 4\nwritten_by = \"stack 0.0.1\"\n", 1)).unwrap();
    let status = f.ok(&["--json", "status"]);
    assert_eq!(status["data"]["checks"][0]["ready"], true, "{status}");
    // Another artifact is another configuration.
    fs::write(f.app().join("stack.lock"), f.lock(Some(&"0".repeat(64)))).unwrap();
    let out = f.output(&["--json", "status"]);
    let status = json_of(&out);
    assert_eq!(status["data"]["stale"], true, "{status}");
    // The test's listener stands for the service's port: closed first, as the service's own.
    drop(listeners);
    f.ok(&["--json", "down"]);
    f.assert_untouched();
}

/// The checkout's session records: the machine-wide index entry and `.stack/session.json`.
fn session_records(f: &Fixture) -> Vec<PathBuf> {
    let index: Vec<PathBuf> = fs::read_dir(f.work().join("state/sessions")).unwrap().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "json")).collect();
    assert_eq!(index.len(), 1, "{index:?}");
    vec![index[0].clone(), f.app().join(".stack/session.json")]
}

/// A session Stack 0.1.24 to 0.1.28 started under Stack's own supervisor, in a checkout whose
/// stack.lock is still version 3, is stopped by this Stack's `down` without compiling first.
/// `status` asks for the lock to be migrated (it is a locked command), and says, on the CLI and
/// over MCP, that `down` still stops what runs.
#[test]
fn a_session_of_stack_0_1_24_to_0_1_28_on_a_version_3_lock_is_stopped_by_down() {
    let f = Fixture::new(&sleeper("web"));
    f.ok(&["--json", "compile"]);
    let listeners = f.up(&["web"]);
    // The record is what 0.1.24 to 0.1.28 wrote and read: Stack's supervisor, with the
    // retired supervisor's field they require present and empty.
    for record in session_records(&f) {
        let v: Value = serde_json::from_str(&fs::read_to_string(&record).unwrap()).unwrap();
        assert_eq!((v["provider"]["pitchfork"].clone(), v["provider"]["supervisor"].clone()), (json!(""), json!("stack")), "{}: {v}", record.display());
    }
    fs::write(f.app().join("stack.lock"), "version = 3\n\n[[tool]]\nname = \"demo\"\nrequested = \"1.0.0\"\nresolved = \"1.0.0\"\n\n[provider_lock]\nprovider = \"mise\"\n").unwrap();
    let cli = f.error(&["--json", "status"]);
    let mcp = f.mcp(&[("stack_status", json!({}))]).remove(0)["error"].clone();
    for error in [&cli, &mcp] {
        assert_eq!(error["code"], "lock_outdated", "{error}");
        let hint = error["hint"].as_str().unwrap_or_else(|| panic!("{error}"));
        assert!(hint.contains("`stack down` still stops") && hint.contains("`stack compile`"), "{hint}");
    }
    assert_eq!(cli["hint"], mcp["hint"]);
    let lock = fs::read(f.app().join("stack.lock")).unwrap();
    drop(listeners);
    let down = f.ok(&["--json", "down"]);
    assert_eq!(down["data"]["supervisor"]["stopped"], true, "{down}");
    assert!(!f.app().join(".stack/session.json").exists(), "{down}");
    assert!(fs::read_dir(f.work().join("state/sessions")).unwrap().flatten().all(|e| e.path().extension().is_none_or(|x| x != "json")));
    assert_eq!(fs::read(f.app().join("stack.lock")).unwrap(), lock, "down left the lock as it was");
    // Without a session there is nothing to stop: the hint is only about migrating.
    let after = f.error(&["--json", "status"]);
    assert_eq!(after["code"], "lock_outdated", "{after}");
    assert!(!after["hint"].as_str().unwrap().contains("stack down"), "{after}");
    f.assert_untouched();
}

/// A session Stack 0.1.23 or earlier started under the retired supervisor is still read, and
/// every command that would control it refuses with the same clear message on the CLI and over
/// MCP: nothing is asked of that supervisor and no program is run. `gc` keeps the record, even once the checkout is
/// gone.
#[test]
fn a_session_under_the_retired_supervisor_is_read_and_refused_and_its_record_kept() {
    let f = Fixture::new(&sleeper("web"));
    f.ok(&["--json", "compile"]);
    let listeners = f.up(&["web"]);
    let records = session_records(&f);
    let originals: Vec<String> = records.iter().map(|r| fs::read_to_string(r).unwrap()).collect();
    for (record, text) in records.iter().zip(&originals) {
        let mut v: Value = serde_json::from_str(text).unwrap();
        v["provider"] = json!({ "pitchfork": "/opt/pf/bin/pitchfork", "state_dir": f.work().join("pf-state") });
        fs::write(record, v.to_string()).unwrap();
    }
    let calls: [(&[&str], (&str, Value)); 6] = [
        (&["--json", "snapshot", "save", "s1"], ("stack_snapshot_save", json!({ "name": "s1" }))),
        (&["--json", "down"], ("stack_down", json!({}))),
        (&["--json", "up"], ("stack_up", json!({}))),
        (&["--json", "status"], ("stack_status", json!({}))),
        (&["--json", "logs", "web"], ("stack_logs", json!({ "service": "web" }))),
        (&["--json", "restart", "web"], ("stack_restart", json!({ "services": ["web"] }))),
    ];
    // Refused first, before the lock is read: with a version 4 lock and with the version 3
    // lock the Stack that started it may have left.
    let current = fs::read_to_string(f.app().join("stack.lock")).unwrap();
    let [.., (_, v3)] = older_locks();
    let v3 = v3.as_str();
    for ((cli, mcp), lock) in calls.iter().flat_map(|call| [(call, current.as_str()), (call, v3)]) {
        let (cli, mcp) = (*cli, mcp.clone());
        fs::write(f.app().join("stack.lock"), lock).unwrap();
        let error = f.error(cli);
        assert_eq!(error["code"], "session_stale", "{cli:?} {lock:?}: {error}");
        assert!(error["message"].as_str().unwrap().contains("retired supervisor, which this Stack does not control"), "{cli:?}: {error}");
        let hint = error["hint"].as_str().unwrap();
        assert!(hint.contains("rm -f") && records.iter().all(|r| hint.contains(r.to_str().unwrap())), "{cli:?}: {hint}");
        let mcp_error = f.mcp(std::slice::from_ref(&mcp)).remove(0)["error"].clone();
        assert_eq!((&mcp_error["code"], &mcp_error["message"]), (&error["code"], &error["message"]), "{}: {mcp_error}", mcp.0);
        for (record, text) in records.iter().zip(&originals) {
            assert_ne!(&fs::read_to_string(record).unwrap(), text, "{cli:?}");
            assert!(record.exists(), "{cli:?} dropped {}", record.display());
        }
    }
    fs::write(f.app().join("stack.lock"), &current).unwrap();
    // Once the checkout is gone, gc keeps the record it cannot confirm stopped.
    let moved = f.work().join("app-moved");
    fs::rename(f.app(), &moved).unwrap();
    let gc = f.command_at(&f.work(), &["--json", "gc"]).output().unwrap();
    assert!(records[0].exists(), "gc dropped the record: {}", String::from_utf8_lossy(&gc.stdout));
    fs::rename(&moved, f.app()).unwrap();
    // Stopped through the records 0.2.0 wrote, so the test leaves nothing running.
    for (record, text) in records.iter().zip(&originals) {
        fs::write(record, text).unwrap();
    }
    drop(listeners);
    f.ok(&["--json", "down"]);
    f.assert_untouched();
}

/// `down --keep-supervisor` and `--stop-supervisor`, MCP `stop_supervisor` either way, and
/// `inspect --all-skills` (MCP `all_skills`) are accepted and change nothing until 0.3.0:
/// `down` stops the services and Stack's supervisor exits with them whatever was asked.
#[test]
fn the_retired_supervisor_and_skills_flags_are_accepted_and_change_nothing() {
    let f = Fixture::new(&sleeper("web"));
    f.ok(&["--json", "compile"]);
    let plain = f.ok(&["--json", "inspect"]);
    let all = f.ok(&["--json", "inspect", "--all-skills"]);
    assert_eq!(plain["data"]["skills"], all["data"]["skills"]);
    assert!(all["data"].get("provider_skills").is_none_or(|v| v.as_array().is_none_or(Vec::is_empty)), "{all}");
    let [mcp_all]: [Value; 1] = f.mcp(&[("stack_inspect", json!({ "all_skills": true }))]).try_into().unwrap();
    assert_eq!(mcp_all["data"]["skills"], plain["data"]["skills"]);
    let downs: [&dyn Fn() -> Value; 4] = [
        &|| f.ok(&["--json", "down", "--keep-supervisor"]),
        &|| f.ok(&["--json", "down", "--stop-supervisor"]),
        &|| f.mcp(&[("stack_down", json!({ "stop_supervisor": false }))]).remove(0),
        &|| f.mcp(&[("stack_down", json!({ "stop_supervisor": true }))]).remove(0),
    ];
    for (i, down) in downs.iter().enumerate() {
        let listeners = f.up(&["web"]);
        drop(listeners);
        let report = down();
        assert_eq!(report["ok"], true, "{i}: {report}");
        assert_eq!(report["data"]["supervisor"]["stopped"], true, "{i}: {report}");
        assert!(!f.app().join(".stack/session.json").exists(), "{i}: {report}");
        let supervisors = f.work().join("state/supervisors");
        assert!(fs::read_dir(&supervisors).map_or(true, |d| d.flatten().all(|e| !e.path().join("sock").exists())), "{i}: a supervisor was kept");
        let _ = fs::remove_file(f.work().join("started-web"));
    }
    f.assert_untouched();
}

#[test]
fn a_recorded_miss_is_artifact_unlocked_with_no_download() {
    let f = Fixture::new(TASKS);
    let (platform, _, _) = host();
    let lock = f.lock(None);
    // Resolved for this machine, and the upstream had no build.
    let start = lock.find("\n[[tool.target]]").unwrap();
    fs::write(f.app().join("stack.lock"), &lock[..start + 1]).unwrap();
    assert!(fs::read_to_string(f.app().join("stack.lock")).unwrap().contains(&format!("platforms = [\"{platform}\"]")));
    for (cli, mcp) in [
        (vec!["--json", "install"], ("stack_install", json!({}))),
        (vec!["--json", "exec", "--", "demo"], ("stack_exec", json!({ "command": ["demo"] }))),
        (vec!["--json", "run", "hello"], ("stack_run", json!({ "task": "hello" }))),
        (vec!["--json", "env"], ("stack_env", json!({}))),
    ] {
        let error = same_error(&f, &cli, mcp);
        assert_eq!(error["code"], "artifact_unlocked", "{cli:?}: {error}");
    }
    assert_eq!(f.server.served(), 0);
    f.assert_untouched();
}

#[test]
fn secrets_come_from_the_leased_fnox_in_the_store() {
    let task = "[tasks.deploy]\nrun = 'echo \"KEY=$DEPLOY_KEY\"'\nservices = []\nsecrets = ['DEPLOY_KEY']\n";
    let f = Fixture::with_tools(task, &[("demo", DEMO), ("fnox", include_str!("fakes/fnox.sh"))]);
    let ran = f.ok(&["--json", "run", "deploy"]);
    assert!(ran["data"]["stdout"].as_str().unwrap().contains("KEY=[redacted"), "{ran}");
    let exec = f.ok(&["--json", "exec", "--secret", "DEPLOY_KEY", "--", "sh", "-c", "test -n \"$DEPLOY_KEY\" && echo granted"]);
    assert!(exec["data"]["stdout"].as_str().unwrap().contains("granted"), "{exec}");
    let log = fs::read_to_string(f.work().join("fnox.log")).unwrap();
    assert_eq!(log.lines().count(), 4, "fnox described and resolved for each command: {log}");
    f.assert_untouched();
}

#[test]
fn gc_reads_every_known_checkouts_lock_and_holds_back_when_one_cannot_be_read() {
    let f = Fixture::new("");
    f.ok(&["--json", "install"]);
    let planned = f.ok(&["--json", "gc", "--dry-run"]);
    assert_eq!(planned["data"]["store"]["dry_run"], true, "{planned}");
    assert_eq!(planned["data"]["store"]["removed"], json!([]), "{planned}");
    let collected = f.ok(&["--json", "gc"]);
    assert_eq!(collected["data"]["store"]["removed"], json!([]), "{collected}");
    let [mcp]: [Value; 1] = f.mcp(&[("stack_gc", json!({ "dry_run": true }))]).try_into().unwrap();
    assert_eq!(mcp["data"]["store"], planned["data"]["store"]);
    assert_eq!(f.entries().len(), 1, "an entry used today is kept");

    // A known checkout (it reserved ports) whose lock cannot be read: nothing is removed.
    let other = f.work().join("other");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("stack.toml"), "[services.api]\nrun = 'sleep 1'\n").unwrap();
    let compiled = f.command_at(&other, &["--json", "compile"]).output().unwrap();
    assert!(compiled.status.success(), "{}", String::from_utf8_lossy(&compiled.stdout));
    fs::write(other.join("stack.lock"), "version = 4\nthis is not toml").unwrap();
    let planned = f.ok(&["--json", "gc", "--dry-run"]);
    let held = planned["data"]["store"]["held_back"].as_str().unwrap_or_default();
    assert!(held.contains("other"), "{planned}");
    f.assert_untouched();
}

#[test]
fn native_services_reserve_their_ports_before_waiting_for_the_start_marker() {
    let f = Fixture::new(&sleeper("web"));
    // Model a sibling nextest process that has picked a port but has yet
    // to bind its listener. Both checkouts can see a free TCP port.
    let other = FixturePorts::default();
    let assigned = other.compile(&f.work().join("state"), || f.ok(&["--json", "compile"])["data"].take());
    let occupied = u16::try_from(assigned["ports"]["web"].as_u64().unwrap()).unwrap();
    let port = f.port("web");
    assert_ne!(port, occupied);
    assert_eq!(FixturePorts::default().hold([port]), Err(port));
    let listeners = f.up(&["web"]);
    assert_eq!(listeners["web"].local_addr().unwrap().port(), port);
    drop(listeners);
    f.ok(&["--json", "down"]);
}

#[test]
fn a_warm_up_uses_entries_as_sealed_and_install_checks_them_in_full() {
    let f = Fixture::new(&sleeper("web"));
    f.ok(&["--json", "install"]);
    // The entry's file changed after it was sealed, by the user who owns the store.
    let demo = f.entries()[0].join("bin/demo");
    let mode = fs::metadata(&demo).unwrap().permissions().mode();
    fs::set_permissions(&demo, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(&demo, "#!/bin/sh\necho changed\n").unwrap();
    fs::set_permissions(&demo, fs::Permissions::from_mode(mode)).unwrap();
    let listeners = f.up(&["web"]);
    drop(listeners);
    f.ok(&["--json", "down"]);
    let error = same_error(&f, &["--json", "install"], ("stack_install", json!({})));
    assert_eq!((error["code"].as_str(), error["details"][0]["reason"].as_str()), (Some("artifact_mismatch"), Some("store_corrupted")), "{error}");
    assert_eq!(f.server.served(), 1);
    f.assert_untouched();
}

/// Not a test: the long-running child a fixture's service starts (see below).
#[test]
#[ignore = "a long-running child for the other tests"]
fn a_long_sleep() {
    std::thread::sleep(Duration::from_secs(600));
}

/// `gc` keeps a gone checkout's records while a process carrying its token is alive, as `down`
/// does: here a service's child in a session of its own, which outlives the service when Stack's
/// supervisor stops it. On the CLI and over MCP, the session index, the supervisor's directory
/// and the port stay, and the entry says why; once the child is gone, `gc` reclaims them.
#[test]
fn gc_keeps_a_gone_checkouts_records_while_a_process_carrying_its_token_runs() {
    // The child leaves the service's session, then becomes this test binary (a long sleep):
    // macOS shows no environment for its own platform binaries, perl among them.
    let exe = std::env::current_exe().unwrap();
    let child_run = format!(
        r#"perl -MPOSIX -e 'setsid(); open my $f, ">", "$ENV{{NATIVE_WORK}}/child.tmp" or die; print $f $$; close $f; rename "$ENV{{NATIVE_WORK}}/child.tmp", "$ENV{{NATIVE_WORK}}/child.pid"; exec @ARGV' '{}' --exact a_long_sleep --ignored </dev/null >/dev/null 2>&1 &"#,
        exe.display()
    );
    let f = Fixture::new(&format!("[services.web]\nrun = '''{child_run}\ntouch \"$NATIVE_WORK/started-web\"; exec sleep 600'''\n"));
    f.ok(&["--json", "compile"]);
    let port = f.port("web");
    let state = f.work().join("state");
    let root = f.app();
    let index = state.join(format!("sessions/{}.json", stack::state::project_key(&root)));
    let supervisor = stack::supervisor::dir(&state, &root);
    drop(f.up(&["web"]));
    let pidfile = f.work().join("child.pid");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !pidfile.exists() {
        assert!(Instant::now() < deadline, "the child never started");
        std::thread::sleep(Duration::from_millis(20));
    }
    let child: i32 = fs::read_to_string(&pidfile).unwrap().trim().parse().unwrap();
    struct Reap(i32);
    impl Drop for Reap {
        fn drop(&mut self) {
            // SAFETY: a plain signal to the fixture's own child.
            unsafe { libc::kill(self.0, libc::SIGKILL) };
        }
    }
    // SAFETY: signal 0 only checks that the process exists.
    let alive = |pid: i32| unsafe { libc::kill(pid, 0) } == 0;
    let reap = Reap(child);
    // Its environment is readable once it has become the test binary.
    let deadline = Instant::now() + Duration::from_secs(10);
    while stack::procinfo::environ_value(child as u32, "STACK_CHECKOUT_TOKEN").flatten().is_none() {
        assert!(Instant::now() < deadline, "the child's environment never showed the token");
        std::thread::sleep(Duration::from_millis(20));
    }
    fs::rename(&root, f.work().join("moved")).unwrap();
    let reserved = || fs::read_to_string(state.join("ports.json")).unwrap_or_default().contains(&format!("{port}"));
    assert!(reserved());

    let cli = json_of(&f.command_at(&f.work(), &["--json", "gc"]).output().unwrap());
    let [mcp]: [Value; 1] = f.mcp_at(&f.work(), &[("stack_gc", json!({}))]).try_into().unwrap();
    for (route, report) in [("cli", &cli), ("mcp", &mcp)] {
        // Refused (`gc_incomplete`), the entry in its details; reclaimed, in the data.
        let entries: Vec<Value> = [&report["error"]["details"], &report["data"]["reclaimed"]].iter().filter_map(|v| v.as_array()).flatten().cloned().collect();
        let entry = entries.iter().find(|e| e["project"] == json!(root)).unwrap_or_else(|| panic!("{route}: {report}"));
        assert_eq!((report["error"]["code"].as_str(), &entry["stopped"]), (Some("gc_incomplete"), &json!(false)), "{route}: {report}");
        assert!(entry["error"].as_str().unwrap_or_default().contains(&format!("pid {child}")), "{route}: {report}");
        assert!(index.exists() && supervisor.exists() && reserved(), "{route}: the records went while pid {child} runs: {report}");
        assert!(alive(child), "{route}: the child was signalled");
    }

    drop(reap);
    let deadline = Instant::now() + Duration::from_secs(10);
    while alive(child) {
        assert!(Instant::now() < deadline, "the child did not exit");
        std::thread::sleep(Duration::from_millis(20));
    }
    let reclaimed = json_of(&f.command_at(&f.work(), &["--json", "gc"]).output().unwrap());
    assert!(!index.exists() && !reserved(), "{reclaimed}");
}

/// A checkout `down` confirmed stopped, then deleted: the next `gc` (CLI or MCP, from outside it)
/// reclaims exactly that checkout, `data` being `{"reclaimed": [...], "store": {...}}`, with the
/// reason the deletion and nothing left to stop (the e2e port-isolation scenario checks this).
#[test]
fn gc_reclaims_a_checkout_deleted_after_a_confirmed_down() {
    for route in ["cli", "mcp"] {
        let f = Fixture::new(&sleeper("web"));
        f.ok(&["--json", "compile"]);
        drop(f.up(&["web"]));
        let down = f.ok(&["--json", "down"]);
        assert_eq!(down["data"]["confirmed"], true, "{route}: {down}");
        let root = f.app();
        fs::remove_dir_all(&root).unwrap();
        let gc = match route {
            "cli" => json_of(&f.command_at(&f.work(), &["--json", "gc"]).output().unwrap()),
            _ => f.mcp_at(&f.work(), &[("stack_gc", json!({}))]).remove(0),
        };
        assert_eq!(gc["ok"], true, "{route}: {gc}");
        assert!(gc["data"]["store"].is_object(), "{route}: {gc}");
        let reclaimed = gc["data"]["reclaimed"].as_array().unwrap_or_else(|| panic!("{route}: {gc}"));
        assert_eq!(reclaimed.len(), 1, "{route}: {gc}");
        assert_eq!((&reclaimed[0]["project"], &reclaimed[0]["reason"]), (&json!(root), &json!("project directory deleted")), "{route}: {gc}");
        assert_eq!(reclaimed[0]["stopped"], true, "{route}: {gc}");
    }
}

#[test]
fn gc_holds_back_for_any_lock_or_record_it_cannot_read() {
    let f = Fixture::new("");
    f.ok(&["--json", "install"]);
    let other = f.work().join("other");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("stack.toml"), "[services.api]\nrun = 'sleep 1'\n").unwrap();
    let compiled = f.command_at(&other, &["--json", "compile"]).output().unwrap();
    assert!(compiled.status.success(), "{}", String::from_utf8_lossy(&compiled.stdout));
    let held_back = || f.ok(&["--json", "gc", "--dry-run"])["data"]["store"]["held_back"].as_str().map(String::from);
    // What a valid lock of version 1 to 3 references is known: nothing in the store.
    fs::write(other.join("stack.lock"), "version = 2\n").unwrap();
    assert_eq!(held_back(), None);
    // So is what no lock references.
    fs::remove_file(other.join("stack.lock")).unwrap();
    assert_eq!(held_back(), None);
    // A lock that is not a valid version 1 to 4 lock: not known.
    for text in ["version = \"4\"\n", "version = 5\n", "[tools]\n", "version = 1\n\n[[tool]]\nname = \"x\"\nrequested = \"1\"\nresolved = \"1.0.0\"\n", "version = 2\n\n[[tool]]\nname = 1\n"] {
        fs::write(other.join("stack.lock"), text).unwrap();
        let held = held_back().unwrap_or_else(|| panic!("{text:?} was read as no references"));
        assert!(held.contains("other"), "{text:?}: {held}");
    }
    fs::remove_file(other.join("stack.lock")).unwrap();
    // A record of which checkouts there are that cannot be read.
    let state = f.work().join("state");
    fs::create_dir_all(state.join("sessions")).unwrap();
    for record in ["sessions", "ports.json", "data.json"] {
        let path = state.join(record);
        if !path.exists() {
            fs::write(&path, "{}").unwrap();
        }
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        let held = held_back();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        assert!(held.is_some(), "an unreadable {record} was read as empty");
    }
    f.assert_untouched();
}

#[test]
fn a_test_origin_follows_no_redirect() {
    let f = Fixture::new("");
    let (_, go_os, go_arch) = host();
    let file = format!("/demo-1.0.0-{go_os}-{go_arch}.tar.gz");
    let elsewhere = Server::start([(file.clone(), f.tools[0].1.clone())].into());
    let redirector = Server::start_with(BTreeMap::new(), [(file, format!("http://127.0.0.1:{}/elsewhere", elsewhere.port))].into());
    let out = f.command(&["--json", "install"]).env("STACK_TEST_ARTIFACT_ORIGIN", format!("http://127.0.0.1:{}", redirector.port)).output().unwrap();
    assert!(!out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
    assert_eq!(redirector.served(), 1);
    assert_eq!(elsewhere.served(), 0, "the redirect was followed");
    assert!(f.entries().is_empty());
    f.assert_untouched();
}

#[test]
fn secrets_run_the_leased_fnox_whatever_the_commands_path() {
    let rest = "[env]\nPATH = \"/usr/bin:/bin\"\n";
    let f = Fixture::with_tools(rest, &[("demo", DEMO), ("fnox", include_str!("fakes/fnox.sh"))]);
    f.ok(&["--json", "install"]);
    let exec = f.ok(&["--json", "exec", "--secret", "DEPLOY_KEY", "--", "sh", "-c", "test -n \"$DEPLOY_KEY\" && echo granted"]);
    assert!(exec["data"]["stdout"].as_str().unwrap().contains("granted"), "{exec}");
    f.assert_untouched();
}

#[test]
fn a_caller_path_with_nothing_kept_adds_no_component() {
    use std::os::unix::ffi::OsStringExt;
    let f = Fixture::new("");
    f.ok(&["--json", "install"]);
    let out = f.command(&["--json", "exec", "--", "/bin/sh", "-c", "printf '%s' \"$PATH\""]).env("PATH", std::ffi::OsString::from_vec(b"/tmp/not-\xff-utf8::".to_vec())).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
    let path = json_of(&out)["data"]["stdout"].as_str().unwrap().to_string();
    assert_eq!(path, f.entries()[0].join("bin").to_str().unwrap(), "no caller component, and no empty one");
    f.assert_untouched();
}

#[test]
fn gc_dry_run_says_nothing_to_reclaim_only_when_the_store_has_nothing_either() {
    // A service: compiling reserves its port, so Stack knows this checkout.
    let f = Fixture::new(&sleeper("web"));
    f.ok(&["--json", "install"]);
    let quiet = f.output(&["gc", "--dry-run"]);
    assert_eq!(String::from_utf8_lossy(&quiet.stdout), "nothing to reclaim\n");
    // The store's plan is something to say: here, that nothing would be removed and why.
    fs::write(f.app().join("stack.lock"), "version = \"4\"\n").unwrap();
    for args in [&["gc", "--dry-run"][..], &["gc"][..]] {
        let out = f.output(args);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("store: nothing removed") && !stdout.contains("nothing to reclaim"), "{args:?}: {stdout}");
    }
    f.assert_untouched();
}

/// `STACK_RUNTIME`, the switch of 0.1.24 to 0.1.28, is no longer read: whatever it says
/// (a value 0.1.x refused included), the one runtime runs.
#[test]
fn the_retired_runtime_switch_is_ignored() {
    let f = Fixture::new("");
    for value in ["native", "default", "Native", ""] {
        let out = f.command(&["--json", "inspect"]).env("STACK_RUNTIME", value).output().unwrap();
        let v = json_of(&out);
        assert!(out.status.success(), "{value:?}: {v}");
        assert_eq!(v["data"]["provider"], "native", "{value:?}");
    }
    f.assert_untouched();
}
