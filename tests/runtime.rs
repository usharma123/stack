
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

#[path = "support/child.rs"]
mod child;
#[path = "runtime/interrupted.rs"]
mod interrupted;

#[path = "support/python.rs"]
mod python;
#[path = "support/servers.rs"]
mod servers;
/// The shared native sandbox, for its pinned tools, version 4 lock rows and loopback server.
#[path = "support/native.rs"]
mod sandbox;

/// The native path's stand-in for a provider: any run is logged to `log` and fails. The log's
/// path is written into the script, so a command whose environment was replaced still logs.
fn sentinel(log: &Path) -> String {
    let log = log.display().to_string().replace('\'', "'\\''");
    format!("#!/bin/sh\nprintf '%s %s\\n' \"${{0##*/}}\" \"$*\" >> '{log}'\necho \"sentinel: ${{0##*/}} was run\" >&2\nexit 87\n")
}

/// The sessions a `gc --json` result reclaimed: `data` is `{"reclaimed": [...], "store": {...}}`,
/// the store pass beside the sessions (see `session::GcReport`).
fn reclaimed(result: &Value) -> Value {
    let data = result["data"].as_object().unwrap_or_else(|| panic!("gc data is not an object: {result}"));
    assert!(data.len() == 2 && data.get("store").is_some_and(Value::is_object), "{result}");
    assert!(data["reclaimed"].is_array(), "{result}");
    data["reclaimed"].clone()
}

/// The environment compile derived for commands: what `stack env` gives.
fn compiled_env(fixture: &Fixture) -> serde_json::Map<String, Value> {
    let env = json_result(&fixture.ok(&["env", "--json"]));
    env["data"]["env"].as_object().unwrap_or_else(|| panic!("{env}")).clone()
}

/// A version 4 lock pinning `tools`, as the shared sandbox writes it: each built for this
/// machine and served by [`Fixture::serve`].
fn lock_of(tools: &[sandbox::Tool]) -> String {
    sandbox::Sandbox::serving(tools.to_vec()).lock()
}

#[test]
fn dropping_a_fixture_removes_sealed_entries_without_following_links() {
    let outside = tempfile::tempdir().unwrap();
    let file = outside.path().join("cached");
    fs::write(&file, "original").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();

    let fixture = Fixture::new();
    let root = fixture.dir.path().to_owned();
    let entry = root.join("data/store/tool");
    fs::create_dir_all(&entry).unwrap();
    fs::hard_link(&file, entry.join("tool")).unwrap();
    std::os::unix::fs::symlink(outside.path(), entry.join("link")).unwrap();
    fs::set_permissions(&entry, fs::Permissions::from_mode(0o555)).unwrap();
    fs::set_permissions(outside.path(), fs::Permissions::from_mode(0o555)).unwrap();
    drop(fixture);

    let mode = fs::metadata(outside.path()).unwrap().permissions().mode() & 0o777;
    fs::set_permissions(outside.path(), fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(mode, 0o555);
    assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o444);
    assert_eq!(fs::read_to_string(file).unwrap(), "original");
    assert!(!root.try_exists().unwrap(), "fixture left behind {}", root.display());
}

#[test]
fn fixture_ports_cannot_overlap_before_the_services_bind() {
    let fixture = Fixture::with_pins("[bundle]\nname='test'\n[services.queue]\npreset='nats'\nversion='2.10.1'\n", &[nats_pin("queue", "2.10.1")]);
    let (client, monitor) = nats_ports(&json_result(&fixture.ok(&["compile", "--json"])));
    for port in [client, monitor] {
        assert_eq!(sandbox::FixturePorts::default().hold([port]), Err(port));
    }
}

/// The other target directory is a copy of this test binary elsewhere, asking for the same port.
#[test]
fn a_fixture_port_is_not_given_out_again_by_another_target_directory() {
    if let Ok(port) = std::env::var("STACK_TEST_HELD_PORT") {
        let port = port.parse().unwrap();
        assert_eq!(sandbox::FixturePorts::default().hold([port]), Err(port));
        return;
    }
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let ports = sandbox::FixturePorts::default();
    ports.hold([port]).unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let copy = elsewhere.path().join("runtime");
    fs::copy(std::env::current_exe().unwrap(), &copy).unwrap();
    let out = Command::new(copy)
        .args(["--exact", "a_fixture_port_is_not_given_out_again_by_another_target_directory"])
        .env("STACK_TEST_HELD_PORT", port.to_string())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
}

struct Fixture {
    dir: TempDir,
    server: std::sync::OnceLock<sandbox::ArtifactServer>,
    /// A proxy that counts any attempt to reach the network.
    trap: sandbox::ArtifactServer,
    ports: sandbox::FixturePorts,
    data: std::sync::Mutex<std::path::PathBuf>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        sandbox::tree::unseal(self.dir.path());
        if thread::panicking() {
            return;
        }
        let log = match fs::read(self.dir.path().join("sentinel.log")) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => panic!("the sentinel log cannot be read: {e}"),
        };
        assert!(log.is_empty(), "a provider ran on the native runtime: {}", String::from_utf8_lossy(&log));
        assert_eq!(self.trap.served(), 0, "a command reached for the network through the proxy");
    }
}

impl Fixture {
    fn new() -> Self {
        Self::with_bundle("[bundle]\nname='test'\n")
    }

    fn with_bundle(bundle: &str) -> Self {
        Self::with_pins(bundle, &[])
    }

    fn with_pins(bundle: &str, pins: &[sandbox::Tool]) -> Self {
        let fixture = Self::checkout(bundle);
        if !pins.is_empty() {
            lock_tools(&fixture, pins);
        }
        fixture.compile();
        fixture
    }

    /// The report of a compile whose ports are all claimed for this fixture.
    fn compile(&self) -> Value {
        json!({ "data": self.ports.compile(&self.dir.path().join("state"), || json_result(&self.ok(&["compile", "--json"]))["data"].take()) })
    }

    /// [`Fixture::compile`] with other ports than before.
    fn reassign_ports(&self) -> Value {
        self.ok(&["compile", "--reassign-ports"]);
        self.compile()
    }

    fn checkout(bundle: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        for name in ["bin", "bundle", "app"] {
            fs::create_dir(dir.path().join(name)).unwrap();
        }
        fs::write(dir.path().join("bundle/bundle.toml"), bundle).unwrap();
        fs::write(dir.path().join("app/stack.toml"), format!("{}[[use]]\nbundle='path:../bundle'\n", sandbox::lock_table())).unwrap();
        let log = dir.path().canonicalize().unwrap().join("sentinel.log");
        for name in sandbox::retired::PROGRAMS {
            let path = dir.path().join("bin").join(name);
            fs::write(&path, sentinel(&log)).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let data = std::sync::Mutex::new(dir.path().join("data"));
        let trap = sandbox::ArtifactServer::start(Default::default());
        Self { dir, server: Default::default(), trap, data, ports: Default::default() }
    }

    fn command(&self, args: &[&str]) -> Command {
        self.command_at(&self.dir.path().join("app"), args)
    }

    fn command_at(&self, dir: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(std::env::var("STACK_TEST_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_stack").to_string()));
        command
            .args(["-C", dir.to_str().unwrap()])
            .args(args)
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.dir.path().join("bin").display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .env("REVIEW_FIXTURE", self.dir.path())
            .env("REVIEW_PYTHON", python::python())
            .env("STACK_STATE_DIR", self.dir.path().join("state"))
            .env("STACK_CACHE_DIR", self.dir.path().join("cache"))
            .env(sandbox::retired::STATE_DIR_VAR, self.dir.path().join("old-state"));
        command.env("STACK_DATA_DIR", &*self.data.lock().unwrap());
        for proxy in ["ALL_PROXY", "all_proxy", "HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] {
            command.env(proxy, self.trap.origin());
        }
        command.env("NO_PROXY", "127.0.0.1").env("no_proxy", "127.0.0.1");
        if let Some(server) = self.server.get() {
            command.env("STACK_TEST_ARTIFACT_ORIGIN", server.origin());
        }

        command
    }

    /// Serve `tools` from loopback for the rest of the test.
    fn serve(&self, tools: &[sandbox::Tool]) {
        let files = tools.iter().map(|t| (t.path(), t.payload.bytes.clone())).collect();
        assert!(self.server.set(sandbox::ArtifactServer::start(files)).is_ok(), "already serving");
    }

    /// Downloads the fixture's server has answered.
    fn served(&self) -> usize {
        self.server.get().map_or(0, sandbox::ArtifactServer::served)
    }

    /// The data directory commands get from now on (a fresh one starts with an empty store).
    fn set_data(&self, data: std::path::PathBuf) {
        *self.data.lock().unwrap() = data;
    }

    fn ok(&self, args: &[&str]) -> Output {
        let out = self.command(args).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {} {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    /// The project's session record, with what `up` and `restart` leave out of their results.
    fn session(&self) -> Value {
        serde_json::from_slice(&fs::read(self.dir.path().join("app/.stack/session.json")).unwrap()).unwrap()
    }

    fn session_paths(&self) -> Vec<std::path::PathBuf> {
        let mut paths = vec![self.dir.path().join("app/.stack/session.json")];
        paths.extend(
            fs::read_dir(self.dir.path().join("state/sessions"))
                .unwrap()
                .map(|e| e.unwrap().path()),
        );
        paths
    }

    /// Date the last renewal back until the lease has been expired for two seconds.
    fn expire_lease(&self) {
        let mut session = read_value(self.session_paths().last().unwrap());
        session["lease"]["renewed_at"] = json!(unix_now() - session["lease"]["ttl_secs"].as_u64().unwrap() - 2);
        for path in self.session_paths() {
            let staged = self.dir.path().join("session.staged");
            fs::write(&staged, session.to_string()).unwrap();
            fs::rename(staged, path).unwrap();
        }
    }
}

#[test]
fn a_comma_list_given_to_require_is_answered_with_one_flag_per_service() {
    let fixture = Fixture::with_bundle("[bundle]\nname='test'\n[services.web]\nrun='true'\n[services.api]\nrun='true'\n");
    let out = fixture.command(&["--json", "exec", "--require", "web,api", "--", "true"]).output().unwrap();
    let error = json_result(&out)["error"].clone();
    assert_eq!(error["code"], "unknown_service", "{error}");
    assert_eq!(error["hint"], "name one service per flag: --require web --require api (services: web, api)", "{error}");
}

#[test]
fn init_writes_a_project_that_compiles_and_never_replaces_one() {
    let fixture = Fixture::new();
    let fresh = fixture.dir.path().join("fresh");
    fs::create_dir(&fresh).unwrap();
    let out = fixture.command_at(&fresh, &["--json", "init", "--tool", "jq=1.7.1", "--service", "db=postgres@17"]).output().unwrap();
    let result = json_result(&out);
    assert!(out.status.success(), "{result}");
    assert_eq!((result["data"]["tools"].clone(), result["data"]["services"].clone()), (json!(["jq"]), json!(["db"])), "{result}");
    let pins = [
        sandbox::Tool::catalog("jq", "1.7.1", sandbox::Payload::tar_gz("jq", "#!/bin/sh\n")),
        sandbox::Tool::service("db", "postgres", "17.11", sandbox::Payload::tar_gz("postgres", "#!/bin/sh\n")).requested("17"),
    ];
    fixture.serve(&pins);
    let release = format!("https://github.com/usharma123/stack-binaries/releases/download/postgres-17.11/postgresql-17.11-{}.tar.gz", sandbox::platform());
    fs::write(fresh.join("stack.lock"), lock_of(&pins).replace(&pins[1].url(), &release)).unwrap();
    let written = fs::read_to_string(fresh.join("stack.toml")).unwrap();
    fs::write(fresh.join("stack.toml"), format!("{}{written}", sandbox::lock_table())).unwrap();

    let compiled = fixture.command_at(&fresh, &["--json", "compile"]).output().unwrap();
    assert!(compiled.status.success(), "{}", String::from_utf8_lossy(&compiled.stdout));
    let again = fixture.command_at(&fresh, &["--json", "init"]).output().unwrap();
    assert_eq!(json_result(&again)["error"]["code"], "project_exists");
    let bad = fixture.command_at(&fresh, &["--json", "init", "--service", "web=nginx"]).output().unwrap();
    assert_eq!(json_result(&bad)["error"]["code"], "project_exists", "an existing file is checked first");
}

#[test]
fn cli_exec_runs_in_the_selected_project_directory() {
    let fixture = Fixture::new();
    let out = fixture.ok(&["exec", "--", "pwd"]);
    let actual = Path::new(String::from_utf8_lossy(&out.stdout).trim())
        .canonicalize()
        .unwrap();
    assert_eq!(
        actual,
        fixture.dir.path().join("app").canonicalize().unwrap()
    );
}

#[test]
fn exec_refuses_a_pin_that_is_not_installed_instead_of_running_another_release_on_path() {
    let fixture = Fixture::new();
    let root = fixture.dir.path();
    let jq = sandbox::Tool::artifact("jq", "1.8.2", sandbox::Payload::tar_gz("jq", "#!/bin/sh\necho jq-1.8.2\n"));
    fs::write(root.join("bundle/bundle.toml"), format!("[bundle]\nname='test'\n[tools]\n{}[tasks.q]\nrun='echo task-ran'\n", jq.declaration())).unwrap();
    fs::write(root.join("app/stack.toml"), format!("[[use]]\nbundle='path:../bundle'\n{}", sandbox::lock_table())).unwrap();
    lock_tools(&fixture, &[jq]);
    fixture.ok(&["compile"]);

    write_exe(&fixture.dir.path().join("bin/jq"), "#!/bin/sh\ntouch \"$REVIEW_FIXTURE/fallback-ran\"\necho jq-1.7.1\n");
    let ran = fixture.dir.path().join("fallback-ran");
    for cmd in [&["jq", "--version"][..], &["sh", "-c", "jq --version"]] {
        let mut args = vec!["--json", "exec", "--"];
        args.extend_from_slice(cmd);
        let out = fixture.command(&args).output().unwrap();
        let error = &json_result(&out)["error"];
        assert_eq!(error["code"], "tools_not_installed", "{cmd:?}: {error}");
        assert_eq!(error["details"], json!([{ "tool": "jq", "version": "1.8.2" }]), "{cmd:?}");
        assert!(error["hint"].as_str().unwrap().contains("stack install"), "{error}");
        assert!(!ran.exists(), "{cmd:?}: the unpinned jq ran");
    }
    let results = fixture.mcp(&[("stack_exec", json!({ "command": ["sh", "-c", "jq --version"] }))], &[]);
    assert_eq!(results[0]["structuredContent"]["error"]["code"], "tools_not_installed", "{}", results[0]);
    assert!(!ran.exists(), "MCP: the unpinned jq ran");
    assert_eq!(String::from_utf8_lossy(&fixture.ok(&["run", "q"]).stdout), "task-ran\n");
    assert!(fixture.dir.path().join("data/store/jq/1.8.2").is_dir());


    fixture.ok(&["install"]);
    let out = fixture.ok(&["--json", "exec", "--", "sh", "-c", "jq --version"]);
    assert_eq!(json_result(&out)["data"]["exit_code"], 0);
}

/// `git <args>` in `dir`, which must succeed; its stdout.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = stack::git::command()
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "init.defaultBranch=main"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

/// Untracked paths git reports under `dir`, ignored ones left out.
fn untracked(dir: &Path, under: &str) -> Vec<String> {
    git(dir, &["status", "--porcelain", "--untracked-files=all"])
        .lines()
        .filter_map(|l| l.strip_prefix("?? "))
        .filter(|p| p.starts_with(under))
        .map(String::from)
        .collect()
}

#[test]
fn generated_files_are_ignored_by_each_checkouts_own_gitignore_and_user_files_are_not() {
    let fixture = Fixture::new();
    let top = fixture.dir.path();
    git(top, &["init", "-q"]);
    let exclude = top.join(".git/info/exclude");
    fs::create_dir_all(exclude.parent().unwrap()).unwrap();
    let mine = "# mine\n*.log\n";
    fs::write(&exclude, format!("{mine}\n# stack: generated files of /elsewhere/app\n/app/.claude/skills/mine/\n/app/.config/tool/config.toml\n# stack: end of /elsewhere/app\n")).unwrap();
    fs::create_dir_all(top.join("app/.config/tool")).unwrap();
    fs::write(top.join("app/.config/tool/config.toml"), "[tools]\n").unwrap();
    fs::create_dir_all(top.join("app/.claude/skills/mine")).unwrap();
    fs::write(top.join("app/.claude/skills/mine/SKILL.md"), "mine\n").unwrap();
    fs::write(top.join("app/stack.toml"), "[[use]]\nbundle='path:../bundle'\n[skills]\ndir='.claude/skills'\n").unwrap();
    fixture.ok(&["up"]);
    assert!(top.join("app/.stack/.gitignore").is_file());

    assert_eq!(
        untracked(top, "app/"),
        ["app/.claude/skills/mine/SKILL.md", "app/.config/tool/config.toml", "app/stack.lock", "app/stack.toml"],
    );
    assert_eq!(fs::read_to_string(&exclude).unwrap(), mine);
    assert!(!top.join(".git/info/exclude.lock").exists());
    let config: Vec<_> = fs::read_dir(top.join("app/.config/tool")).unwrap().flatten().map(|e| e.file_name()).collect();
    assert_eq!(config, ["config.toml"], "nothing of Stack's is there to ignore");


    git(top, &["add", "bundle", "app/stack.toml", "app/stack.lock"]);
    git(top, &["commit", "-qm", "stack"]);
    let wt = top.join("wt");
    git(top, &["worktree", "add", "-q", wt.to_str().unwrap()]);
    let out = fixture.command_at(&wt.join("app"), &["compile"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(untracked(&wt, "app/"), Vec::<String>::new());
    assert_eq!(fs::read_to_string(&exclude).unwrap(), mine);
    fs::write(top.join("app/.stack/.gitignore"), "# mine\n/session.json\n").unwrap();
    fixture.ok(&["--json", "compile"]);
    assert_eq!(fs::read_to_string(top.join("app/.stack/.gitignore")).unwrap(), "# mine\n/session.json\n");
    fs::remove_dir_all(top.join(".git")).unwrap();
    fs::remove_dir_all(wt.join("app/.stack")).ok();
    let out = fixture.command_at(&wt.join("app"), &["compile"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!top.join(".git").exists() && !wt.join("app/.stack/.gitignore").exists());
    fixture.ok(&["down"]);
}

#[test]
fn stacks_own_directory_stays_ignored_after_up_and_through_the_old_exclude_migration() {
    let fixture = Fixture::new();
    let top = fixture.dir.path();
    git(top, &["init", "-q"]);
    fixture.ok(&["up"]);
    let stack_warning = |out: &Output| json_result(out)["data"].get("warnings").filter(|w| w.to_string().contains(".stack")).cloned();
    assert_eq!(stack_warning(&fixture.ok(&["--json", "compile"])), None);
    assert_eq!(untracked(top, "app/.stack"), Vec::<String>::new());
    let app = fixture.dir.path().join("app").canonicalize().unwrap();
    fs::remove_file(app.join(".stack/.gitignore")).unwrap();
    let exclude = top.join(".git/info/exclude");
    fs::write(&exclude, format!("# mine\n\n# stack: generated files of {a}\n/app/.stack/\n# stack: end of {a}\n", a = app.display())).unwrap();
    assert_eq!(untracked(top, "app/.stack"), Vec::<String>::new());
    assert_eq!(stack_warning(&fixture.ok(&["--json", "compile"])), None);
    assert_eq!(fs::read_to_string(&exclude).unwrap(), "# mine\n");
    assert!(app.join(".stack/.gitignore").is_file());
    assert_eq!(untracked(top, "app/.stack"), Vec::<String>::new(), "the session shows in git");
    fixture.ok(&["down"]);
}

#[test]
fn concurrent_compiles_of_many_projects_in_one_repository_each_keep_their_files_ignored() {
    let fixture = Fixture::new();
    let top = fixture.dir.path();
    git(top, &["init", "-q"]);
    let exclude = top.join(".git/info/exclude");
    fs::create_dir_all(exclude.parent().unwrap()).unwrap();
    let mine = "# mine\n*.log\n";
    let mut text = mine.to_string();
    for i in 0..32 {
        text.push_str(&format!("\n# stack: generated files of {top}/p{i}\n/p{i}/.stack/\n# stack: end of {top}/p{i}\n", top = top.display()));
    }
    fs::write(&exclude, text).unwrap();
    let projects: Vec<std::path::PathBuf> = (0..32).map(|i| top.join(format!("p{i}"))).collect();
    for p in &projects {
        fs::create_dir_all(p).unwrap();
        fs::write(p.join("stack.toml"), "[[use]]\nbundle='path:../bundle'\n").unwrap();
    }
    let outs: Vec<Output> = thread::scope(|scope| {
        let handles: Vec<_> = projects.iter().map(|p| scope.spawn(|| fixture.command_at(p, &["--json", "compile"]).output().unwrap())).collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for out in &outs {
        let result = json_result(out);
        assert_eq!(result["ok"], true, "{result}");
        assert!(result["data"].get("warnings").is_none_or(|w| !w.to_string().contains("exclude")), "{result}");
    }
    assert_eq!(fs::read_to_string(&exclude).unwrap(), mine);
    assert!(!top.join(".git/info/exclude.lock").exists());
    for i in 0..projects.len() {
        let left = untracked(top, &format!("p{i}/"));
        assert!(left.iter().all(|f| f.ends_with("stack.toml") && !f.contains(".config") || f.ends_with("stack.lock")), "p{i}: {left:?}");
    }
}

#[test]
fn a_contended_old_exclude_migration_ends_with_the_calls_deadline_and_changes_nothing() {
    let fixture = Fixture::new();
    fixture.ok(&["compile"]);
    let top = fixture.dir.path();
    git(top, &["init", "-q"]);
    let exclude = top.join(".git/info/exclude");
    fs::create_dir_all(exclude.parent().unwrap()).unwrap();
    let old = "# mine\n\n# stack: generated files of /elsewhere/app\n/app/.stack/\n# stack: end of /elsewhere/app\n";
    fs::write(&exclude, old).unwrap();
    let lock = top.join(".git/info/exclude.lock");
    fs::write(&lock, "another writer's\n").unwrap();
    let marker = top.join("ran");
    let cmd = format!("touch '{}'", marker.display());
    let check = |route: &str, error: &Value, elapsed: Duration| {
        assert_eq!(error["code"], "timed_out", "{route}: {error}");
        assert!(elapsed < Duration::from_secs(5), "{route}: the 5s migration wait outlived the 1s call: {elapsed:?}");
        assert!(!marker.exists(), "{route}: the command ran");
        assert_eq!(fs::read_to_string(&exclude).unwrap(), old, "{route}");
        assert_eq!(fs::read_to_string(&lock).unwrap(), "another writer's\n", "{route}");
    };
    let started = Instant::now();
    let out = fixture.command(&["--json", "exec", "--timeout", "1s", "--", "sh", "-c", &cmd]).output().unwrap();
    check("cli", &json_result(&out)["error"], started.elapsed());
    let started = Instant::now();
    let results = fixture.mcp(&[("stack_exec", json!({ "command": ["sh", "-c", cmd], "timeout_secs": 1 }))], &[]);
    check("mcp", &results[0]["structuredContent"]["error"], started.elapsed());
    let release = thread::spawn(move || {
        thread::sleep(Duration::from_millis(1500));
        fs::remove_file(&lock).unwrap();
    });
    fixture.ok(&["compile"]);
    release.join().unwrap();
    assert_eq!(fs::read_to_string(&exclude).unwrap(), "# mine\n");
}

#[test]
fn install_prints_only_the_kinds_of_install_that_ran() {
    let jq = sandbox::Tool::artifact("jq", "1.7.1", sandbox::Payload::tar_gz("jq", "#!/bin/sh\n"));
    let fixture = Fixture::with_pins(&format!("[bundle]\nname='test'\n[tools]\n{}", jq.declaration()), std::slice::from_ref(&jq));
    let text = String::from_utf8(fixture.ok(&["install"]).stdout).unwrap();
    assert!(text.contains("installed (store): jq@1.7.1\n") && !text.contains("cached"), "{text}");
    let text = String::from_utf8(fixture.ok(&["install"]).stdout).unwrap();
    assert!(!text.contains("installed (store)"), "nothing was installed again: {text}");
    let text = String::from_utf8(Fixture::new().ok(&["install"]).stdout).unwrap();
    assert!(!text.contains("installed (store)") && !text.contains("cached"), "nothing was installed: {text}");
}

#[test]
fn project_overrides_change_the_session_generation_even_when_bundle_pins_do_not() {
    let fixture = Fixture::new();
    fixture.ok(&["up"]);
    let lock = fs::read(fixture.dir.path().join("app/stack.lock")).unwrap();
    fs::write(
        fixture.dir.path().join("app/stack.toml"),
        "[[use]]\nbundle='path:../bundle'\n[env]\nMODE='changed'\n",
    )
    .unwrap();
    fixture.ok(&["compile"]);
    assert_eq!(
        fs::read(fixture.dir.path().join("app/stack.lock")).unwrap(),
        lock
    );
    let out = fixture.command(&["status", "--json"]).output().unwrap();
    assert!(!out.status.success());
    let status: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(status["data"]["stale"], true);
    let inspect = || {
        let cli = json_result(&fixture.ok(&["inspect", "--json"]));
        let mcp = fixture.mcp(&[("stack_inspect", json!({}))], &[]);
        assert_eq!(mcp[0]["structuredContent"]["data"], cli["data"]);
        cli["data"]["warnings"].as_array().is_some_and(|warnings| {
            warnings.iter().any(|w| w.as_str().is_some_and(|s| s.contains("different configuration")))
        })
    };
    assert!(inspect(), "both surfaces should warn before the restart");
    fixture.ok(&["up"]);
    assert!(!inspect(), "the restarted session now matches");
    let out = fixture.ok(&["status", "--json"]);
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["data"]["stale"],
        false
    );
}

#[test]
fn supervisor_failure_preserves_ownership_instead_of_confirming_cleanup() {
    let fixture = Fixture::new();
    fixture.ok(&["up"]);
    let paths = fixture.session_paths();
    let mut session: Value = serde_json::from_slice(&fs::read(&paths[0]).unwrap()).unwrap();
    session["services"] = json!({ "worker": { "port":0, "pid":std::process::id(), "identity":"liveness", "verified_at":0 } });
    for path in &paths {
        fs::write(path, session.to_string()).unwrap();
    }
    let out = fixture.command(&["down", "--json"]).output().unwrap();
    assert!(!out.status.success());
    assert_eq!(serde_json::from_slice::<Value>(&out.stdout).unwrap()["error"]["code"], "stop_unconfirmed");
    for path in paths {
        assert_eq!(serde_json::from_slice::<Value>(&fs::read(path).unwrap()).unwrap(), session);
    }
}

#[test]
fn concurrent_renewals_keep_both_records_valid_and_consistent() {
    let fixture = Fixture::new();
    fixture.ok(&["up", "--ttl", "10m"]);
    thread::scope(|scope| {
        let handles: Vec<_> = (0..32)
            .map(|_| scope.spawn(|| fixture.ok(&["renew", "--json"])))
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
    });
    let records: Vec<Value> = fixture
        .session_paths()
        .iter()
        .map(|p| serde_json::from_slice(&fs::read(p).unwrap()).unwrap())
        .collect();
    assert_eq!(records[0], records[1]);
}

#[test]
fn a_timed_out_command_releases_its_execution_even_while_the_project_is_locked() {
    let fixture = Fixture::new();
    fixture.ok(&["up"]);
    let app = fixture.dir.path().join("app").canonicalize().unwrap();
    let state = fixture.dir.path().join("state");
    let session_file = app.join(".stack/session.json");
    let holder = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !fs::read_to_string(&session_file).is_ok_and(|s| s.contains("active_executions\": {\n    \"")) {
            assert!(Instant::now() < deadline, "execution never registered");
            thread::sleep(Duration::from_millis(10));
        }
        let _lock = stack::state::project_lock(&state, &app).unwrap();
        thread::sleep(Duration::from_millis(2500));
    });
    let results = fixture.mcp(&[("stack_exec", json!({ "command": ["sleep", "5"], "timeout_secs": 1 })), ("stack_up", json!({}))], &[]);
    holder.join().unwrap();
    assert_eq!(results[0]["structuredContent"]["error"]["code"], "timed_out", "{}", results[0]);
    assert_eq!(results[1]["structuredContent"]["ok"], true, "{}", results[1]);
}

/// One interactive `stack mcp` server: each call is answered before the next is sent.
struct Server {
    child: std::process::Child,
    input: std::process::ChildStdin,
    output: std::io::BufReader<std::process::ChildStdout>,
    app: std::path::PathBuf,
    id: u32,
}

impl Server {
    fn start(fixture: &Fixture) -> Self {
        let mut child = fixture.command(&["mcp"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        let input = child.stdin.take().unwrap();
        let output = std::io::BufReader::new(child.stdout.take().unwrap());
        Server { child, input, output, app: fixture.dir.path().join("app"), id: 0 }
    }

    fn call(&mut self, name: &str, mut args: Value) -> Value {
        use std::io::{BufRead, Write};
        self.id += 1;
        args["dir"] = json!(self.app);
        writeln!(self.input, "{}", json!({"jsonrpc":"2.0","id":self.id,"method":"tools/call","params":{"name":name,"arguments":args}})).unwrap();
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()["result"]["structuredContent"].clone()
    }

    fn close(self) {
        let Server { mut child, input, .. } = self;
        drop(input);
        assert!(child.wait().unwrap().success());
    }
}

fn read_value(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

/// A command that ends once `file` exists, the fixture's directory `dir` is gone, or 20 seconds
/// passed.
fn until_exists(file: &str, dir: &Path) -> String {
    format!("n=0; until test -e '{file}' || ! test -d '{}' || test $n -ge 2000; do n=$((n+1)); sleep 0.01; done", dir.display())
}

/// Wait until `session_file` records an execution.
fn wait_until_executing(session_file: &Path) {
    let executing = || read_value(session_file)["active_executions"].as_object().is_some_and(|e| !e.is_empty());
    wait_until("an execution is registered", executing, String::new);
}

/// Once `session_file` records an execution, hold the project lock and say so in the file `held`
/// of `app`, until the returned function is called (or a minute passed, so that a command that
/// waits for the lock ends, too late).
fn hold_project_lock_once_executing(state: &Path, app: &Path, session_file: &Path) -> impl FnOnce() + use<> {
    let (state, app, session_file) = (state.to_path_buf(), app.to_path_buf(), session_file.to_path_buf());
    let (release, released) = std::sync::mpsc::channel::<()>();
    let holder = thread::spawn(move || {
        wait_until_executing(&session_file);
        let _lock = stack::state::project_lock(&state, &app).unwrap();
        fs::write(app.join("held"), "").unwrap();
        let _ = released.recv_timeout(Duration::from_secs(60));
    });
    move || {
        drop(release);
        holder.join().unwrap();
    }
}

/// This fixture's completion records: `state/completed/<project key>/`.
fn completions(fixture: &Fixture) -> std::path::PathBuf {
    let index = fixture.session_paths().pop().unwrap();
    fixture.dir.path().join("state/completed").join(index.file_stem().unwrap())
}

#[test]
fn a_timed_out_command_whose_release_outwaits_its_grace_still_frees_the_session() {
    let fixture = Fixture::new();
    fixture.ok(&["up"]);
    let app = fixture.dir.path().join("app").canonicalize().unwrap();
    let state = fixture.dir.path().join("state");
    let session_file = app.join(".stack/session.json");
    let records = completions(&fixture);
    let release = hold_project_lock_once_executing(&state, &app, &session_file);
    let mut server = Server::start(&fixture);
    let started = Instant::now();
    let result = server.call("stack_exec", json!({ "command": ["sleep", "30"], "timeout_secs": 3 }));
    let elapsed = started.elapsed();
    assert_eq!(result["error"]["code"], "timed_out", "{result}");
    assert!(elapsed < Duration::from_secs(8), "waited for the lock: {elapsed:?}");
    let recorded = read_value(&session_file)["active_executions"].clone();
    let (token, pid) = recorded.as_object().unwrap().iter().next().unwrap_or_else(|| panic!("{recorded}"));
    let completion = read_value(&records.join(format!("{token}.json")));
    assert_eq!(completion["token"], json!(token));
    assert_eq!(completion["pid"], *pid);
    assert_eq!(completion["pid"], server.child.id());
    assert_eq!(completion["session"], read_value(&session_file)["id"]);
    release();
    let out = fixture.command(&["--json", "up"]).output().unwrap();
    assert_eq!(json_result(&out)["ok"], true, "another process: {}", String::from_utf8_lossy(&out.stdout));
    let result = server.call("stack_up", json!({}));
    assert_eq!(result["ok"], true, "the same server: {result}");
    assert_eq!(read_value(&session_file)["active_executions"], json!({}));
    assert_eq!(fs::read_dir(&records).unwrap().count(), 0, "the applied record is removed");
    server.close();
    fixture.ok(&["down"]);
    assert!(!records.exists(), "down removes the project's completion records");
}

#[test]
fn a_command_without_a_timeout_does_not_wait_unbounded_to_finish_its_record() {
    let fixture = Fixture::new();
    fixture.ok(&["up"]);
    let app = fixture.dir.path().join("app").canonicalize().unwrap();
    let state = fixture.dir.path().join("state");
    let session_file = app.join(".stack/session.json");
    let release = hold_project_lock_once_executing(&state, &app, &session_file);
    let out = fixture.command(&["--json", "exec", "--", "sh", "-c", &until_exists("held", &app)]).output().unwrap();
    let waited = fs::metadata(app.join("held")).unwrap().modified().unwrap().elapsed().unwrap();
    assert_eq!(json_result(&out)["ok"], true, "{}", String::from_utf8_lossy(&out.stdout));
    assert!(waited < Duration::from_secs(5), "waited for the lock: {waited:?}");
    assert_eq!(fs::read_dir(completions(&fixture)).unwrap().count(), 1);
    release();
    fixture.ok(&["up"]);
    assert_eq!(read_value(&session_file)["active_executions"], json!({}));
    assert_eq!(fs::read_dir(completions(&fixture)).unwrap().count(), 0);
}

#[test]
fn an_expired_lease_is_not_healthy_until_it_is_renewed() {
    let fixture = Fixture::new();
    fixture.ok(&["up", "--ttl", "1h"]);
    fixture.expire_lease();
    let out = fixture.command(&["status", "--json"]).output().unwrap();
    let status = json_result(&out);
    assert_eq!(out.status.code(), Some(1), "{status}");
    assert_eq!(status["data"]["healthy"], false, "{status}");
    let why = status["data"]["lease_expired"].as_str().unwrap();
    assert!(why.starts_with("lease expired") && why.contains("the next `stack gc` or `stack up` stops") && why.contains("stack renew"), "{why}");
    fixture.ok(&["renew"]);
    let status = json_result(&fixture.ok(&["status", "--json"]));
    assert_eq!((status["data"]["healthy"].clone(), status["data"].get("lease_expired")), (json!(true), None), "{status}");
}

#[test]
fn env_renews_the_lease_as_status_does_and_registers_nothing_as_running() {
    let fixture = Fixture::new();
    fixture.ok(&["up", "--ttl", "30s"]);
    let app = fixture.dir.path().join("app").canonicalize().unwrap();
    let session_file = app.join(".stack/session.json");
    let before = read_value(&session_file);
    let renewed = before["lease"]["renewed_at"].as_u64().unwrap();
    while unix_now() <= renewed {
        thread::sleep(Duration::from_millis(20));
    }
    let out = fixture.ok(&["env"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains(&format!("STACK_SESSION='{}'", before["id"].as_str().unwrap())));
    let after = read_value(&session_file);
    assert!(after["lease"]["renewed_at"].as_u64().unwrap() > renewed, "{after}");
    assert_eq!(after["active_executions"], json!({}));
    assert!(fs::read_dir(completions(&fixture)).map_or(true, |d| d.count() == 0));
    assert_eq!(after["id"], before["id"]);
    fixture.ok(&["down"]);
}

#[test]
fn a_renewal_made_while_a_finished_command_waits_for_the_lock_is_kept() {
    let fixture = Fixture::new();
    fixture.ok(&["up", "--ttl", "1h"]);
    let app = fixture.dir.path().join("app").canonicalize().unwrap();
    let state = fixture.dir.path().join("state");
    let session_file = app.join(".stack/session.json");
    let exec = fixture
        .command(&["--json", "exec", "--", "sh", "-c", "while test ! -e finish; do sleep 0.01; done"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    wait_until_executing(&session_file);
    let renewed = unix_now() + 60;
    {
        let _lock = stack::state::project_lock(&state, &app).unwrap();
        fs::write(app.join("finish"), "").unwrap();
        let mut session = read_value(&session_file);
        session["lease"]["renewed_at"] = json!(renewed);
        for path in fixture.session_paths() {
            fs::write(path, session.to_string()).unwrap();
        }
    }
    let out = exec.wait_with_output().unwrap();
    assert_eq!(json_result(&out)["ok"], true, "{}", String::from_utf8_lossy(&out.stdout));
    let session = read_value(&session_file);
    assert_eq!((&session["active_executions"], &session["lease"]["renewed_at"]), (&json!({}), &json!(renewed)), "{session}");
    fixture.ok(&["down"]);
}

#[test]
fn a_finished_command_that_cannot_be_recorded_says_so_and_keeps_the_session_busy() {
    let fixture = Fixture::new();
    fixture.ok(&["up"]);
    let app = fixture.dir.path().join("app").canonicalize().unwrap();
    let state = fixture.dir.path().join("state");
    let session_file = app.join(".stack/session.json");
    fs::write(state.join("completed"), "").unwrap();
    let exits = format!("{}; exit 3", until_exists("held", &app));
    let release = hold_project_lock_once_executing(&state, &app, &session_file);
    let mut server = Server::start(&fixture);
    let result = server.call("stack_exec", json!({ "command": ["sh", "-c", &exits] }));
    release();
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["data"]["exit_code"], 3, "{result}");
    let warning = result["data"]["warnings"][0].as_str().unwrap_or_else(|| panic!("{result}"));
    assert!(warning.contains("still recorded as running") && warning.contains("stack down"), "{warning}");
    assert_eq!(read_value(&session_file)["active_executions"].as_object().unwrap().len(), 1);
    let result = server.call("stack_up", json!({}));
    assert_eq!(result["error"]["code"], "session_busy", "{result}");
    server.close();
    fs::remove_file(app.join("held")).unwrap();
    let mut session = read_value(&session_file);
    session["active_executions"] = json!({});
    for path in fixture.session_paths() {
        fs::write(&path, session.to_string()).unwrap();
    }
    let release = hold_project_lock_once_executing(&state, &app, &session_file);
    let out = fixture.command(&["--json", "exec", "--", "sh", "-c", &exits]).output().unwrap();
    release();
    assert_eq!(out.status.code(), Some(3));
    let result = json_result(&out);
    assert!(result["data"]["warnings"][0].as_str().is_some_and(|w| w.contains("still recorded as running")), "{result}");
    fixture.ok(&["down"]);
}

fn output_within(command: &mut Command, input: Option<&str>, what: &str, limit: Duration) -> Output {
    child::output(command, input, limit).unwrap_or_else(|e| panic!("{what}: {e}"))
}

/// A command that cannot start releases its execution at once. The lock is held by the process that
/// runs the command, between planning it (which registers the execution) and running it, through
/// what both `exec --json` and the MCP server's `stack_exec` call to do so. That process is
/// [`cannot_start_cannot_record_holder`], in the fixture's environment.
#[test]
fn a_command_that_cannot_start_and_cannot_be_recorded_says_so_with_its_error() {
    let fixture = Fixture::checkout("[bundle]\nname='test'\n");
    let limit = Duration::from_secs(60);
    let ok = |action| {
        let out = output_within(&mut fixture.command(&[action]), None, action, limit);
        assert!(out.status.success(), "{action}: {} {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    };
    ok("compile");
    ok("up");
    let index = fixture.session_paths().pop().unwrap();
    fs::write(fixture.dir.path().join("state/completed"), "").unwrap();
    let missing = "/nonexistent/stack-review-command";
    let scratch = fixture.dir.path();
    let out = output_within(&mut fixture.command(&["--json", "exec", "--", missing]), None, "cli-exec", limit);
    let error = json_result(&out)["error"].clone();
    assert!(!out.status.success() && error["code"] == "exec_failed" && error["message"].as_str().unwrap().contains(missing), "cli: {error}");
    let call = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"stack_exec","arguments":{
        "dir": scratch.join("app"), "command": [missing]}}});
    let out = output_within(&mut fixture.command(&["mcp"]), Some(&format!("{call}\n")), "mcp-exec", limit);
    let answers = String::from_utf8_lossy(&out.stdout).into_owned();
    let answer = answers.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok()).find(|answer| answer["id"] == 1);
    let error = answer.unwrap_or_else(|| panic!("the server never answered: {answers}"))["result"]["structuredContent"]["error"].clone();
    assert!(out.status.success() && error["code"] == "exec_failed" && error["message"].as_str().unwrap().contains(missing), "mcp: {error}");
    assert_eq!(read_value(&index)["active_executions"], json!({}), "an uncontended release forgets the execution");

    let report = fixture.dir.path().join("holder-report.json");
    let mut holder = Command::new(std::env::current_exe().unwrap());
    holder.args(["--exact", "cannot_start_cannot_record_holder", "--ignored", "--test-threads", "1", "--nocapture"]);
    for (name, value) in fixture.command(&[]).get_envs() {
        match value {
            Some(value) => holder.env(name, value),
            None => holder.env_remove(name),
        };
    }
    holder
        .env("CANNOT_RECORD_APP", fixture.dir.path().join("app").canonicalize().unwrap())
        .env("CANNOT_RECORD_COMMAND", missing)
        .env("CANNOT_RECORD_REPORT", &report);
    let mut holder = child::Group::spawn(holder.stdin(Stdio::piped()).stdout(Stdio::null())).unwrap();
    child::poll(Instant::now() + limit, || {
        assert!(!holder.exited().unwrap(), "the lock holder exited before the up check");
        report.is_file().then_some(())
    }).expect("the holder did not report its error");
    let reported = read_value(&report);
    let up = output_within(&mut fixture.command(&["--json", "up"]), None, "up while recorded", limit);
    assert!(!holder.exited().unwrap(), "the lock holder exited during up");
    assert!(!up.status.success());
    assert_eq!(json_result(&up)["error"]["code"], "session_busy", "{}", String::from_utf8_lossy(&up.stdout));
    holder.close_stdin();
    assert!(holder.wait_until(Instant::now() + limit).unwrap().success());
    let error = &reported["error"];
    assert_eq!(error["code"], "exec_failed", "{reported}");
    assert!(error["message"].as_str().unwrap().contains(missing), "{reported}");
    let warning = error["details"][0]["warnings"][0].as_str().unwrap_or_else(|| panic!("{reported}"));
    assert!(warning.contains("still recorded as running") && warning.contains("stack down"), "{warning}");
    assert_eq!(read_value(&index)["active_executions"].as_object().unwrap().len(), 1);
    ok("down");
}

/// The process of the test above that plans the command, takes the project lock and only then
/// runs the command: its release cannot have the lock, whatever the scheduler does. It reports
/// the command's error atomically, then stays alive until the test closes the gate.
#[test]
#[ignore = "a helper process of a_command_that_cannot_start_and_cannot_be_recorded_says_so_with_its_error"]
fn cannot_start_cannot_record_holder() {
    let Some(app) = std::env::var_os("CANNOT_RECORD_APP").map(std::path::PathBuf::from) else { return };
    let var = |name: &str| std::env::var_os(name).unwrap_or_else(|| panic!("{name} is not set"));
    let ctx = stack::project::Ctx { root: app.clone(), state: var("STACK_STATE_DIR").into(), cache: var("STACK_CACHE_DIR").into(), data: stack::runtime::data_dir() };
    let command = [var("CANNOT_RECORD_COMMAND").into_string().unwrap()];
    let mut plan = stack::session::Prepare::default().exec(&ctx, &command, &stack::session::Require::Nothing, &Default::default()).unwrap();
    let lock = stack::state::project_lock(&ctx.state, &ctx.root).unwrap();
    let error = stack::run::run_and_finish(&ctx, &mut plan, Duration::from_secs(30), "raise timeout_secs").unwrap_err();
    drop(lock);
    let report = json!({ "error": { "code": error.code, "message": error.message, "details": error.details } });
    let path = std::path::PathBuf::from(var("CANNOT_RECORD_REPORT"));
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, report.to_string()).unwrap();
    fs::rename(tmp, path).unwrap();
    assert_eq!(std::io::Read::read(&mut std::io::stdin(), &mut [0]).unwrap(), 0);
}

/// Record `token` as executing for this (live) test process, in both session files.
fn record_execution(fixture: &Fixture, token: &str, renewed_at: Option<u64>) -> Value {
    let mut session = read_value(&fixture.session_paths().pop().unwrap());
    session["active_executions"][token] = json!(std::process::id());
    if let Some(at) = renewed_at {
        session["lease"]["renewed_at"] = json!(at);
    }
    for path in fixture.session_paths() {
        if path.parent().unwrap().exists() {
            fs::write(&path, session.to_string()).unwrap();
        }
    }
    session
}

/// The completion record that execution would have left.
fn complete(fixture: &Fixture, session: &Value, token: &str, completed_at: u64) -> std::path::PathBuf {
    let dir = completions(fixture);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{token}.json"));
    let record = json!({ "session": session["id"], "token": token, "pid": std::process::id(), "completed_at": completed_at });
    fs::write(&path, record.to_string()).unwrap();
    path
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

#[test]
fn a_finished_execution_is_settled_and_a_running_one_still_keeps_the_session_busy() {
    let fixture = Fixture::new();
    fixture.ok(&["up"]);
    let session_file = fixture.dir.path().join("app/.stack/session.json");
    let mut running = fixture.command(&["exec", "--", "sleep", "4"]).stdout(Stdio::null()).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while read_value(&session_file)["active_executions"].as_object().is_none_or(|e| e.is_empty()) {
        assert!(Instant::now() < deadline, "execution never registered");
        thread::sleep(Duration::from_millis(10));
    }
    let other = read_value(&session_file)["active_executions"].as_object().unwrap().keys().next().unwrap().clone();
    let done = "d".repeat(64);
    let session = record_execution(&fixture, &done, None);
    let record = complete(&fixture, &session, &done, unix_now());
    let out = fixture.command(&["--json", "up"]).output().unwrap();
    let error = json_result(&out)["error"].clone();
    assert_eq!(error["code"], "session_busy", "{}", String::from_utf8_lossy(&out.stdout));
    assert!(error["hint"].as_str().unwrap().contains(&format!("pid {}", running.id())), "{error}");
    assert!(error["hint"].as_str().unwrap().contains("stack down"), "{error}");
    assert_eq!(error["details"][0]["pid"], running.id(), "{error}");
    assert!(error["details"][0]["command"].as_str().unwrap().contains("exec"), "{error}");
    let restart = json_result(&fixture.command(&["--json", "restart"]).output().unwrap())["error"].clone();
    assert_eq!((restart["code"].clone(), restart["details"][0]["pid"].clone()), (json!("session_busy"), json!(running.id())), "{restart}");
    assert_eq!(read_value(&session_file)["active_executions"], json!({ other.clone(): running.id() }), "only the finished one is forgotten");
    assert!(!record.exists());
    assert!(running.wait().unwrap().success());
    fixture.ok(&["up"]);
}

#[test]
fn gc_applies_a_completion_renewing_the_lease_and_reclaims_a_deleted_project_it_unblocks() {
    let fixture = Fixture::new();
    fixture.ok(&["up", "--ttl", "30s"]);
    let index = fixture.session_paths().pop().unwrap();
    let token = "e".repeat(64);
    let session = record_execution(&fixture, &token, Some(unix_now() - 120));
    let finished = unix_now();
    let record = complete(&fixture, &session, &token, finished);
    let out = fixture.ok(&["gc", "--json"]);
    assert_eq!(reclaimed(&json_result(&out)), json!([]), "the lease counts from when the command finished");
    let saved = read_value(&index);
    assert_eq!(saved["active_executions"], json!({}));
    assert!(saved["lease"]["renewed_at"].as_u64().unwrap() >= finished, "{saved}");
    assert!(!record.exists());

    let session = record_execution(&fixture, &token, None);
    let record = complete(&fixture, &session, &token, unix_now());
    let app = fixture.dir.path().join("app");
    fs::remove_dir_all(&app).unwrap();
    let (ok, result) = fixture.gc(&[]);
    assert!(ok, "{result}");
    let reclaimed = reclaimed(&result);
    assert_eq!(reclaimed[0]["reason"], "project directory deleted", "{reclaimed}");
    assert_eq!(reclaimed[0]["stopped"], true, "{reclaimed}");
    assert!(!index.exists() && !record.parent().unwrap().exists());
    assert!(!app.exists(), "gc recreated the deleted project");
}

#[test]
fn a_completion_left_by_a_command_that_has_exited_still_renews_the_lease() {
    let fixture = Fixture::new();
    fixture.ok(&["up", "--ttl", "1h"]);
    let app = fixture.dir.path().join("app").canonicalize().unwrap();
    let state = fixture.dir.path().join("state");
    let session_file = app.join(".stack/session.json");
    let index = fixture.session_paths().pop().unwrap();
    let release = hold_project_lock_once_executing(&state, &app, &session_file);
    let command = format!("{}; sleep 2; date +%s > ended", until_exists("held", &app));
    let exec = fixture.command(&["--json", "exec", "--", "sh", "-c", &command]).stdout(Stdio::piped()).spawn().unwrap();
    let pid = exec.id();
    let out = exec.wait_with_output().unwrap();
    assert_eq!(json_result(&out)["ok"], true, "{}", String::from_utf8_lossy(&out.stdout));
    let session = read_value(&session_file);
    let (token, recorded) = session["active_executions"].as_object().unwrap().iter().next().unwrap_or_else(|| panic!("{session}"));
    assert_eq!(*recorded, json!(pid), "recorded for the coordinator, which has exited");
    let record = completions(&fixture).join(format!("{token}.json"));
    let completed_at = read_value(&record)["completed_at"].as_u64().unwrap();
    let ended: u64 = fs::read_to_string(app.join("ended")).unwrap().trim().parse().unwrap();
    assert!(completed_at >= ended, "{completed_at} is before the command ended, {ended}");
    fixture.expire_lease();
    release();
    let out = fixture.ok(&["gc", "--json"]);
    assert_eq!(reclaimed(&json_result(&out)), json!([]), "the lease counts from when the command finished");
    let saved = read_value(&index);
    assert_eq!(saved["active_executions"], json!({}));
    assert_eq!(saved["lease"]["renewed_at"], json!(completed_at));
    assert_eq!(read_value(&session_file)["lease"]["renewed_at"], json!(completed_at));
    assert!(!record.exists(), "removed once the renewal is saved");
    fixture.ok(&["down"]);
}

#[test]
fn active_exec_protects_ttl_until_completion_then_the_session_can_expire() {
    let fixture = Fixture::new();
    fixture.ok(&["up", "--ttl", "1h"]);
    let app = fixture.dir.path().join("app");
    let mut child = fixture
        .command(&["exec", "--", "sh", "-c", &until_exists("finish", &app)])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let session_file = app.join(".stack/session.json");
    wait_until_executing(&session_file);
    fixture.expire_lease();
    let out = fixture.ok(&["gc", "--json"]);
    assert_eq!(reclaimed(&serde_json::from_slice::<Value>(&out.stdout).unwrap()), json!([]));
    assert!(session_file.exists());
    assert!(child.try_wait().unwrap().is_none());
    fs::write(app.join("finish"), "").unwrap();
    assert!(child.wait().unwrap().success());
    let session: Value = serde_json::from_slice(&fs::read(&session_file).unwrap()).unwrap();
    assert_eq!(session["active_executions"], json!({}));
    fixture.expire_lease();
    let out = fixture.ok(&["gc", "--json"]);
    assert_eq!(reclaimed(&serde_json::from_slice::<Value>(&out.stdout).unwrap())[0]["stopped"], true);
    assert!(!session_file.exists());
}

#[test]
fn container_mcp_scenario_rejects_a_server_that_only_returns_an_error() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.dir.path().join("appA")).unwrap();
    let fake = fixture.dir.path().join("bin/stack");
    fs::write(&fake, "#!/bin/sh\nprintf '%s\\n' '{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"structuredContent\":{\"ok\":false,\"error\":{\"code\":\"exec_failed\"}}}}'\nexit 1\n").unwrap();
    fs::set_permissions(fake, fs::Permissions::from_mode(0o755)).unwrap();
    let e2e = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/e2e");
    let out = Command::new("bash")
        .arg(e2e.join("4-mcp.sh"))
        .env("STACK_E2E_ASSERT", e2e.join("assert.sh"))
        .env("STACK_E2E_TMP", fixture.dir.path())
        .env("STACK_E2E_WORK", fixture.dir.path())
        .env("STACK_E2E_BIN", fixture.dir.path().join("bin"))
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "broken MCP passed: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

impl Fixture {
    /// What commands get from the project's `[env]` besides `PATH`: the project's own `[env]`,
    /// compiled again.
    fn set_env(&self, vars: &[(&str, String)]) {
        const MARK: &str = "\n# set_env\n";
        let path = self.dir.path().join("app/stack.toml");
        let manifest = fs::read_to_string(&path).unwrap();
        let mut manifest = manifest.split(MARK).next().unwrap().to_string();
        manifest.push_str(MARK);
        manifest.push_str("[env]\n");
        for (k, v) in vars {
            manifest.push_str(&format!("{k} = {}\n", json!(v)));
        }
        fs::write(&path, manifest).unwrap();
        self.ok(&["compile"]);
    }

    /// Run one `stack mcp` session and return each response's tool envelope by request id.
    fn mcp(&self, calls: &[(&str, Value)], caller: &[(&str, &str)]) -> Vec<Value> {
        let mut command = self.command(&["mcp"]);
        command.envs(caller.iter().copied());
        self.mcp_with(command, calls)
    }

    /// `mcp` with a prepared server command; the server must exit cleanly at end of input.
    fn mcp_with(&self, mut command: Command, calls: &[(&str, Value)]) -> Vec<Value> {
        let mut input =
            json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{}}).to_string();
        input.push('\n');
        let app = self.dir.path().join("app");
        for (i, (name, args)) in calls.iter().enumerate() {
            let mut args = args.clone();
            args["dir"] = json!(app);
            let call = json!({"jsonrpc":"2.0","id":i + 1,"method":"tools/call","params":{"name":name,"arguments":args}});
            input.push_str(&format!("{call}\n"));
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "MCP server failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let responses: Vec<Value> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        (1..=calls.len())
            .map(|id| {
                let r = responses.iter().find(|r| r["id"] == id).unwrap();
                r["result"].clone()
            })
            .collect()
    }
}

const PRINT_ENDPOINTS: &str = r#"for v in DATABASE_URL PGHOST PGPORT PGUSER REDIS_URL WEB_URL STACK_UNVERIFIED; do eval "printf '%s=%s\n' $v \"\${$v-ABSENT}\""; done"#;

fn printed(stdout: &str) -> std::collections::BTreeMap<String, String> {
    stdout
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn unverified_endpoints_keep_an_unresolvable_host_for_every_host_form() {
    let fixture = Fixture::with_pins(
        "[bundle]\nname='test'\n[services.postgres]\npreset='postgres'\n[services.redis]\npreset='redis'\n",
        &[postgres_pin("postgres"), valkey_pin("redis")],
    );
    fixture.ok(&["install"]);
    let caller = [
        ("DATABASE_URL", "postgresql://caller@localhost:5432/caller"),
        ("PGHOST", "localhost"),
        ("PGPORT", "5432"),
        ("PGUSER", "caller"),
        ("REDIS_URL", "redis://localhost:6379"),
    ];
    for (url_host, bare_host) in [
        ("127.0.0.1", "127.0.0.1"),
        ("[::1]", "::1"),
        ("db.internal", "db.internal"),
    ] {
        fixture.set_env(&[
            (
                "DATABASE_URL",
                format!("postgresql://app:pw@{url_host}:5432/db?sslmode=disable"),
            ),
            ("PGHOST", bare_host.into()),
            ("PGPORT", "5432".into()),
            ("PGUSER", "app".into()),
            ("REDIS_URL", format!("redis://:pw@{url_host}:6379/0")),
        ]);
        let expected: std::collections::BTreeMap<String, String> = [
            (
                "DATABASE_URL",
                "postgresql://app:pw@unverified.stack.invalid:5432/db?sslmode=disable",
            ),
            ("PGHOST", "unverified.stack.invalid"),
            ("PGPORT", "ABSENT"),
            ("PGUSER", "ABSENT"),
            ("REDIS_URL", "redis://:pw@unverified.stack.invalid:6379/0"),
            ("WEB_URL", "ABSENT"),
            ("STACK_UNVERIFIED", "postgres,redis"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();

        let out = fixture
            .command(&["exec", "--", "sh", "-c", PRINT_ENDPOINTS])
            .envs(caller)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            printed(&String::from_utf8_lossy(&out.stdout)),
            expected,
            "CLI, {url_host}"
        );

        let results = fixture.mcp(
            &[
                (
                    "stack_exec",
                    json!({ "command": ["sh", "-c", PRINT_ENDPOINTS] }),
                ),
                (
                    "stack_exec",
                    json!({ "command": ["true"], "require": ["postgres"] }),
                ),
            ],
            &caller,
        );
        let data = &results[0]["structuredContent"]["data"];
        assert_eq!(data["exit_code"], 0, "{data}");
        assert_eq!(
            printed(data["stdout"].as_str().unwrap()),
            expected,
            "MCP, {url_host}"
        );
        assert_eq!(
            results[1]["structuredContent"]["error"]["code"],
            "service_unavailable"
        );

        let out = fixture
            .command(&["exec", "--json", "--require", "postgres", "--", "true"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert_eq!(
            serde_json::from_slice::<Value>(&out.stdout).unwrap()["error"]["code"],
            "service_unavailable"
        );
    }
}

#[test]
fn verified_endpoints_pass_through_and_are_poisoned_once_verification_fails() {
    let fixture = Fixture::with_bundle("[bundle]\nname='test'\n[services.web]\nrun='true'\n");
    let inspect: Value =
        serde_json::from_slice(&fixture.ok(&["inspect", "--json"]).stdout).unwrap();
    let port = inspect["data"]["ports"]["web"].as_u64().unwrap();
    fixture.set_env(&[("WEB_URL", format!("http://[::1]:{port}/health"))]);
    fixture.sleepers();

    let up = fixture
        .command(&["up", "--json"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !fixture.dir.path().join("started").exists() {
        assert!(Instant::now() < deadline, "provider start never ran");
        thread::sleep(Duration::from_millis(10));
    }
    let listener = std::net::TcpListener::bind(("127.0.0.1", port as u16)).unwrap();
    let out = up.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );

    let verified = format!("http://[::1]:{port}/health");
    let out = fixture.ok(&[
        "exec",
        "--require",
        "web",
        "--",
        "sh",
        "-c",
        PRINT_ENDPOINTS,
    ]);
    let seen = printed(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(seen["WEB_URL"], verified);
    assert_eq!(seen["STACK_UNVERIFIED"], "ABSENT");
    let results = fixture.mcp(
        &[(
            "stack_exec",
            json!({ "command": ["sh", "-c", PRINT_ENDPOINTS] }),
        )],
        &[],
    );
    let seen = printed(
        results[0]["structuredContent"]["data"]["stdout"]
            .as_str()
            .unwrap(),
    );
    assert_eq!(seen["WEB_URL"], verified);

    drop(listener);
    let out = fixture.ok(&["exec", "--", "sh", "-c", PRINT_ENDPOINTS]);
    let seen = printed(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(
        seen["WEB_URL"],
        format!("http://unverified.stack.invalid:{port}/health")
    );
    assert_eq!(seen["STACK_UNVERIFIED"], "web");
}

/// `STACK_UNVERIFIED` names the services this plan withheld, never what the caller carried: a
/// shell that loaded `stack env` while a service was unverified keeps the list it got, and once
/// every service verifies, neither `exec` (CLI or MCP) nor a new `stack env` passes it on.
#[test]
fn a_callers_stale_unverified_list_never_reaches_a_command_once_every_service_verifies() {
    let fixture = Fixture::with_bundle("[bundle]\nname='test'\n[services.web]\nrun='true'\n");
    let inspect: Value = serde_json::from_slice(&fixture.ok(&["inspect", "--json"]).stdout).unwrap();
    let port = inspect["data"]["ports"]["web"].as_u64().unwrap();
    fixture.set_env(&[("WEB_URL", format!("http://127.0.0.1:{port}/"))]);
    fixture.sleepers();
    let caller = [("STACK_UNVERIFIED", "web")];

    let out = fixture.command(&["exec", "--", "sh", "-c", PRINT_ENDPOINTS]).envs(caller).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(printed(&String::from_utf8_lossy(&out.stdout))["STACK_UNVERIFIED"], "web");

    let up = fixture.command(&["up", "--json"]).stdout(Stdio::piped()).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !fixture.dir.path().join("started").exists() {
        assert!(Instant::now() < deadline, "provider start never ran");
        thread::sleep(Duration::from_millis(10));
    }
    let _listener = std::net::TcpListener::bind(("127.0.0.1", port as u16)).unwrap();
    let out = up.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));

    let out = fixture.command(&["exec", "--require", "web", "--", "sh", "-c", PRINT_ENDPOINTS]).envs(caller).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let seen = printed(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(seen["WEB_URL"], format!("http://127.0.0.1:{port}/"), "CLI exec");
    assert_eq!(seen["STACK_UNVERIFIED"], "ABSENT", "CLI exec");

    let results = fixture.mcp(&[("stack_exec", json!({ "command": ["sh", "-c", PRINT_ENDPOINTS], "require_all": true }))], &caller);
    let data = &results[0]["structuredContent"]["data"];
    assert_eq!(data["exit_code"], 0, "{data}");
    assert_eq!(printed(data["stdout"].as_str().unwrap())["STACK_UNVERIFIED"], "ABSENT", "MCP exec");

    let env: Value = serde_json::from_slice(&fixture.command(&["env", "--json"]).envs(caller).output().unwrap().stdout).unwrap();
    assert!(env["data"]["env"].get("STACK_UNVERIFIED").is_none(), "{env}");
    assert!(env["data"]["unset"].as_array().unwrap().contains(&json!("STACK_UNVERIFIED")), "{env}");
}

/// A service whose live check passes is still withheld once the evidence of its launch is lost:
/// a launch record still `launching`, a process other than the one recorded, a configuration
/// changed since `up`. `status` then lists no endpoints and the reason, and exec (CLI or MCP)
/// gets the unresolvable host, or is refused when it requires the service.
#[test]
fn a_verified_service_is_withheld_once_its_launch_evidence_is_lost() {
    let fixture = Fixture::with_bundle("[bundle]\nname='test'\n[services.web]\nrun='true'\n");
    let inspect: Value = serde_json::from_slice(&fixture.ok(&["inspect", "--json"]).stdout).unwrap();
    let port = inspect["data"]["ports"]["web"].as_u64().unwrap();
    let verified = format!("http://127.0.0.1:{port}/");
    fixture.set_env(&[("WEB_URL", verified.clone())]);
    fixture.sleepers();
    let up = fixture.command(&["up", "--json"]).stdout(Stdio::piped()).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !fixture.dir.path().join("started").exists() {
        assert!(Instant::now() < deadline, "provider start never ran");
        thread::sleep(Duration::from_millis(10));
    }
    let _listener = std::net::TcpListener::bind(("127.0.0.1", port as u16)).unwrap();
    let out = up.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));

    let check = |when: &str, ready: bool, code: Option<&str>| {
        let out = fixture.command(&["status", "--json"]).output().unwrap();
        let status: Value = serde_json::from_slice(&out.stdout).unwrap();
        let web = &status["data"]["checks"][0];
        assert_eq!(web["ready"], ready, "{when}: {status}");
        assert_eq!(web["reason_code"].as_str(), code, "{when}: {status}");
        assert_eq!(web.get("endpoints").is_some(), ready, "{when}: {status}");
        let seen = printed(&String::from_utf8_lossy(&fixture.ok(&["exec", "--", "sh", "-c", PRINT_ENDPOINTS]).stdout));
        let results = fixture.mcp(
            &[
                ("stack_exec", json!({ "command": ["sh", "-c", PRINT_ENDPOINTS] })),
                ("stack_exec", json!({ "command": ["true"], "require": ["web"] })),
            ],
            &[],
        );
        let mcp = printed(results[0]["structuredContent"]["data"]["stdout"].as_str().unwrap());
        if ready {
            assert_eq!((seen["WEB_URL"].as_str(), seen["STACK_UNVERIFIED"].as_str()), (verified.as_str(), "ABSENT"), "{when}: CLI");
            assert_eq!(mcp["WEB_URL"], verified, "{when}: MCP");
            assert_eq!(results[1]["structuredContent"]["data"]["exit_code"], 0, "{when}: MCP --require");
        } else {
            let withheld = format!("http://unverified.stack.invalid:{port}/");
            assert_eq!((seen["WEB_URL"].as_str(), seen["STACK_UNVERIFIED"].as_str()), (withheld.as_str(), "web"), "{when}: CLI");
            assert_eq!(mcp["WEB_URL"], withheld, "{when}: MCP");
            assert_eq!(results[1]["structuredContent"]["error"]["code"], "service_unavailable", "{when}: MCP --require");
        }
    };
    check("as launched", true, None);

    let records: Vec<(std::path::PathBuf, Vec<u8>)> = fixture.session_paths().into_iter().map(|p| { let b = fs::read(&p).unwrap(); (p, b) }).collect();
    let rewrite = |edit: &dyn Fn(&mut Value)| {
        for (path, bytes) in &records {
            let mut record: Value = serde_json::from_slice(bytes).unwrap();
            edit(&mut record);
            fs::write(path, record.to_string()).unwrap();
        }
    };
    let restore = || records.iter().for_each(|(path, bytes)| fs::write(path, bytes).unwrap());

    rewrite(&|r| r["launching"] = json!(true));
    check("launching", false, Some("launch_incomplete"));
    restore();
    rewrite(&|r| {
        let pid = r["services"]["web"]["pid"].as_u64().unwrap();
        r["services"]["web"]["pid"] = json!(pid + 1);
    });
    check("another process", false, Some("process_changed"));
    restore();
    check("restored", true, None);
    fs::write(fixture.dir.path().join("app/stack.toml"), "[[use]]\nbundle='path:../bundle'\n[env]\nMODE='changed'\n").unwrap();
    check("configuration changed", false, Some("config_changed"));
}

/// `up` over this configuration's verified launch writes no launch record (EndpointWithholding's
/// partial launch): a service that died is started again while the record stays `launching:
/// false` and names the process that died, so a failed `up` leaves the new process withheld
/// (`process_changed`). The next `up` that verifies it records the process its check saw.
#[test]
fn an_up_that_restarts_a_dead_service_of_a_verified_launch_records_only_the_process_its_check_saw() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    fixture.ok(&["up", "--json"]);
    let recorded = |when: &str| {
        let pids: Vec<(bool, u64)> = fixture
            .session_paths()
            .iter()
            .map(|p| {
                let record: Value = serde_json::from_slice(&fs::read(p).unwrap()).unwrap();
                (record["launching"].as_bool().unwrap_or(false), record["services"]["web"]["pid"].as_u64().unwrap())
            })
            .collect();
        assert!(pids.windows(2).all(|w| w[0] == w[1]), "{when}: {pids:?}");
        pids[0]
    };
    let tracked = || {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(pid) = fs::read_to_string(fixture.dir.path().join("pf-tracked-pid")).ok().and_then(|s| s.trim().parse::<u64>().ok()) {
                return pid;
            }
            assert!(Instant::now() < deadline, "the service never recorded its pid");
            thread::sleep(Duration::from_millis(20));
        }
    };
    let first = tracked();
    assert_eq!(recorded("verified"), (false, first));

    fs::remove_file(fixture.dir.path().join("pf-tracked-pid")).unwrap();
    unsafe { libc::kill(first as i32, libc::SIGKILL) };
    let deadline = Instant::now() + Duration::from_secs(10);
    while pid_alive(first as u32) {
        assert!(Instant::now() < deadline, "the service never died");
        thread::sleep(Duration::from_millis(10));
    }
    fs::write(fixture.dir.path().join("slow-start"), "4").unwrap();
    let out = fixture.command(&["up", "--timeout", "2s", "--json"]).output().unwrap();
    assert!(!out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
    assert_eq!(recorded("after the failed up"), (false, first), "no launch record, and the dead process still named");

    let second = tracked();
    assert_ne!(second, first);
    let mut status = Value::Null;
    wait_until(
        "the restarted service listens",
        || {
            status = json_result(&fixture.command(&["status", "--json"]).output().unwrap());
            status["data"]["checks"][0]["reason_code"] != "port_closed"
        },
        String::new,
    );
    assert_eq!(status["data"]["checks"][0]["ready"], false, "{status}");
    assert_eq!(status["data"]["checks"][0]["reason_code"], "process_changed", "{status}");

    let up = json_result(&fixture.ok(&["up", "--json"]));
    assert_eq!(up["data"]["checks"][0]["pid"], second, "{up}");
    assert_eq!(recorded("verified again"), (false, second), "the process the check saw");
    let status = json_result(&fixture.ok(&["status", "--json"]));
    assert_eq!(status["data"]["checks"][0]["ready"], true, "{status}");
    fixture.ok(&["down"]);
}

/// Counts connections to a TCP port and a Unix socket that a libpq client would use for it,
/// closing each at once so the client fails fast.
/// Each named variable's raw bytes as the command saw them, or `None` when unset.
const DUMP_RAW: &str = r#"for v in UNRELATED_RAW DATABASE_URL PGHOST PGHOSTADDR PGPASSWORD; do eval "if test \"\${$v+set}\"; then printf '%s=%s\n' $v \"\$$v\"; fi"; done >"$REVIEW_FIXTURE/raw.out""#;

fn dumped(fixture: &Fixture) -> std::collections::BTreeMap<String, Vec<u8>> {
    let raw = fs::read(fixture.dir.path().join("raw.out")).unwrap();
    fs::remove_file(fixture.dir.path().join("raw.out")).unwrap();
    raw.split(|b| *b == b'\n')
        .filter_map(|line| {
            let eq = line.iter().position(|b| *b == b'=')?;
            Some((
                String::from_utf8(line[..eq].to_vec()).unwrap(),
                line[eq + 1..].to_vec(),
            ))
        })
        .collect()
}

#[test]
fn non_unicode_caller_variables_are_inherited_raw_or_withheld_without_crashing() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let unrelated: &[u8] = b"raw\xff\xfebytes";
    let raw_url: &[u8] = b"postgresql://u@127.0.0.1:5432/db\xff";
    let caller: [(&str, &[u8]); 5] = [
        ("UNRELATED_RAW", unrelated),
        ("DATABASE_URL", raw_url),
        ("PGHOST", b"localhost\xff"),
        ("PGHOSTADDR", b"127.0.0.1\xff"),
        ("PGPASSWORD", b"secret\xff"),
    ];
    let with_caller = |fixture: &Fixture, args: &[&str], vars: &[(&str, &[u8])]| {
        let mut command = fixture.command(args);
        for (k, v) in vars {
            command.env(k, OsStr::from_bytes(v));
        }
        command
    };
    let exec = ["exec", "--", "sh", "-c", DUMP_RAW];
    let mcp_exec = ("stack_exec", json!({ "command": ["sh", "-c", DUMP_RAW] }));

    let fixture = Fixture::new();
    let out = with_caller(&fixture, &exec, &caller[..1]).output().unwrap();
    assert!(
        out.status.success(),
        "CLI exec: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(dumped(&fixture)["UNRELATED_RAW"], unrelated, "CLI exec");
    let results = fixture.mcp_with(
        with_caller(&fixture, &["mcp"], &caller[..1]),
        std::slice::from_ref(&mcp_exec),
    );
    assert_eq!(results[0]["structuredContent"]["data"]["exit_code"], 0);
    assert_eq!(dumped(&fixture)["UNRELATED_RAW"], unrelated, "MCP exec");

    let fixture = Fixture::with_pins("[bundle]\nname='test'\n[services.postgres]\npreset='postgres'\n", &[postgres_pin("postgres")]);
    fixture.ok(&["install"]);
    let withheld_url = format!("postgresql://postgres@{UNVERIFIED}:{}/", assigned_port(&fixture, "postgres"));
    let check_withheld = |context: &str| {
        let seen = dumped(&fixture);
        assert_eq!(seen["UNRELATED_RAW"], unrelated, "{context}");
        let url = String::from_utf8(seen["DATABASE_URL"].clone())
            .unwrap_or_else(|_| panic!("{context}: raw DATABASE_URL passed through"));
        assert!(url.starts_with(&withheld_url), "{context}: {url}");
        assert_eq!(seen["PGHOST"], UNVERIFIED.as_bytes(), "{context}");
        assert_eq!(seen["PGHOSTADDR"], UNVERIFIED.as_bytes(), "{context}");
        assert!(!seen.contains_key("PGPASSWORD"), "{context}");
    };
    let out = with_caller(&fixture, &exec, &caller).output().unwrap();
    assert!(
        out.status.success(),
        "CLI exec: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    check_withheld("CLI exec");

    let out = with_caller(&fixture, &["status", "--json"], &caller)
        .output()
        .unwrap();
    let status: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|_| panic!("CLI status: {}", String::from_utf8_lossy(&out.stderr)));
    let withheld = &status["data"]["checks"][0]["withheld"];
    assert!(status["data"]["checks"][0].get("endpoints").is_none(), "CLI status: {status}");
    for var in ["DATABASE_URL", "PGHOST", "PGHOSTADDR", "PGPASSWORD"] {
        assert!(
            withheld.as_array().unwrap().contains(&json!(var)),
            "CLI status: {status}"
        );
    }
    let out = with_caller(&fixture, &["status"], &caller).output().unwrap();
    let human = String::from_utf8_lossy(&out.stdout);
    assert!(!human.contains("DATABASE_URL=") && !human.contains("port 0"), "CLI status: {human}");

    let results = fixture.mcp_with(
        with_caller(&fixture, &["mcp"], &caller),
        &[("stack_status", json!({})), mcp_exec],
    );
    assert_eq!(
        results[0]["structuredContent"]["data"]["checks"][0]["withheld"], *withheld,
        "MCP status"
    );
    assert_eq!(results[1]["structuredContent"]["data"]["exit_code"], 0);
    check_withheld("MCP exec");
}

struct Listeners {
    port: u16,
    socket_dir: TempDir,
    seen: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl Listeners {
    fn start() -> Self {
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::Ordering;
        let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = tcp.local_addr().unwrap().port();
        let socket_dir = tempfile::Builder::new()
            .prefix("pg")
            .tempdir_in("/tmp")
            .unwrap();
        let unix = UnixListener::bind(socket_dir.path().join(format!(".s.PGSQL.{port}"))).unwrap();
        tcp.set_nonblocking(true).unwrap();
        unix.set_nonblocking(true).unwrap();
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = seen.clone();
        thread::spawn(move || loop {
            if tcp.accept().is_ok() || unix.accept().is_ok() {
                counter.fetch_add(1, Ordering::SeqCst);
            }
            thread::sleep(Duration::from_millis(5));
        });
        Self {
            port,
            socket_dir,
            seen,
        }
    }

    fn seen(&self) -> usize {
        thread::sleep(Duration::from_millis(50));
        self.seen.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Connect once with the URL and once from libpq's environment variables alone.
const PSQL: &str = r#"psql -w -Atc 'select 1' "${DATABASE_URL-}" 2>&1; echo "status=$?"; psql -w -Atc 'select 1' 2>&1; echo "status=$?""#;

fn assert_refused(output: &str, context: &str) {
    assert_eq!(
        output.matches("status=2").count(),
        2,
        "{context}: psql did not fail to connect: {output}"
    );
    assert!(
        output.matches(UNVERIFIED).count() >= 2,
        "{context}: psql did not try the invalid host: {output}"
    );
}

const UNVERIFIED: &str = "unverified.stack.invalid";

#[test]
fn libpq_never_reaches_a_listener_through_a_withheld_postgres_endpoint() {
    let Some(psql) = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join("psql"))
        .find(|p| p.is_file())
    else {
        assert!(std::env::var_os("STACK_REQUIRE_PSQL").is_none(), "STACK_REQUIRE_PSQL is set, but psql is not on PATH");
        eprintln!("skipping: psql is not on PATH");
        return;
    };
    let fixture = Fixture::with_pins("[bundle]\nname='test'\n[services.postgres]\npreset='postgres'\n", &[postgres_release_pin("postgres", "17.12", "latest", &["bin/psql"])]);
    let listeners = Listeners::start();
    fixture.ok(&["install"]);
    let (port, dir) = (
        listeners.port.to_string(),
        listeners.socket_dir.path().display().to_string(),
    );
    let at = |url: &str| url.replace("PORT", &port).replace("DIR", &dir);
    type Vars = Vec<(&'static str, String)>;
    let cases: Vec<(&str, Vars, Vars)> = vec![
        (
            "host parameter after #",
            vec![(
                "DATABASE_URL",
                at("postgresql://u@localhost:PORT/db#x?host=127.0.0.1"),
            )],
            vec![],
        ),
        (
            "hostaddr parameter after #",
            vec![(
                "DATABASE_URL",
                at("postgresql://u@localhost:PORT/db#x?hostaddr=127.0.0.1"),
            )],
            vec![],
        ),
        (
            "socket host parameter",
            vec![(
                "DATABASE_URL",
                at("postgresql://u@localhost:PORT/db?host=DIR"),
            )],
            vec![],
        ),
        (
            "provider PGHOSTADDR",
            vec![
                ("DATABASE_URL", at("postgresql://u@db.invalid:PORT/db")),
                ("PGHOSTADDR", "127.0.0.1".into()),
            ],
            vec![],
        ),
        (
            "caller PGHOSTADDR",
            vec![("DATABASE_URL", at("postgresql://u@db.invalid:PORT/db"))],
            vec![("PGHOSTADDR", "127.0.0.1".into())],
        ),
        (
            "keywords with spaces around =",
            vec![("DATABASE_URL", at("host = DIR port = PORT dbname = app"))],
            vec![],
        ),
        (
            "keywords with a quoted value",
            vec![(
                "DATABASE_URL",
                at("host=DIR password='has space' port=PORT dbname=app"),
            )],
            vec![],
        ),
        (
            "empty URL with caller defaults",
            vec![("DATABASE_URL", String::new())],
            vec![("PGHOST", dir.clone()), ("PGPORT", port.clone())],
        ),
        (
            "caller-only endpoints",
            vec![],
            vec![
                ("DATABASE_URL", at("postgresql://u@127.0.0.1:PORT/db")),
                ("PGHOST", dir.clone()),
                ("PGPORT", port.clone()),
            ],
        ),
    ];
    for (name, provider, caller) in cases {
        let mut caller = caller;
        caller.push(("PGCONNECT_TIMEOUT", "3".into()));
        let before = listeners.seen();
        Command::new(&psql)
            .args(["-w", "-Atc", "select 1"])
            .args(
                caller
                    .iter()
                    .chain(&provider)
                    .rfind(|(k, _)| *k == "DATABASE_URL")
                    .map(|(_, v)| v),
            )
            .envs(caller.iter().cloned())
            .envs(provider.iter().cloned())
            .output()
            .unwrap();
        assert!(listeners.seen() > before, "{name}: control never connected");

        fixture.set_env(&provider);
        let before = listeners.seen();
        let out = fixture
            .command(&["exec", "--", "sh", "-c", PSQL])
            .envs(caller.iter().cloned())
            .output()
            .unwrap();
        assert_refused(
            &String::from_utf8_lossy(&out.stdout),
            &format!("CLI, {name}"),
        );
        let caller_refs: Vec<(&str, &str)> = caller.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let results = fixture.mcp(
            &[("stack_exec", json!({ "command": ["sh", "-c", PSQL] }))],
            &caller_refs,
        );
        let data = &results[0]["structuredContent"]["data"];
        assert_refused(data["stdout"].as_str().unwrap(), &format!("MCP, {name}"));
        assert_eq!(
            listeners.seen(),
            before,
            "{name}: a withheld endpoint was reached"
        );
    }
}

#[test]
fn cli_and_mcp_report_each_rejected_request_before_fetching_or_writing() {
    let fixture = Fixture::new();
    let app = fixture.dir.path().join("app");
    let lock = fs::read(app.join("stack.lock")).unwrap();
    fs::write(app.join("stack.toml"), r#"
[tools]
python = "3.13"
missing = "1"
jq = "ref:main"
[services.cache]
preset = "redis"
version = "6"
"#).unwrap();
    let cli = json_result(&fixture.command(&["compile", "--json"]).output().unwrap());
    let mcp = fixture.mcp(&[("stack_compile", json!({}))], &[]);
    let error = &cli["error"];
    assert_eq!(error, &mcp[0]["structuredContent"]["error"], "{mcp:?}");
    assert_eq!(error["code"], "tool_unsupported");
    let details = error["details"].as_array().unwrap();
    assert_eq!(details.len(), 3, "{error}");
    assert_eq!(details[0]["tool"], "missing");
    assert_eq!(details[1]["code"], "invalid_tool");
    assert_eq!(details[2]["service"], "cache");
    assert_eq!(details[2]["accepted"], json!(["latest", "7", "8"]));
    for item in details {
        assert_eq!(item["origin"], "project");
        assert!(item["hint"].is_string() && item["error"].is_string());
    }
    let human = fixture.command(&["compile"]).output().unwrap();
    let message = String::from_utf8(human.stderr).unwrap();
    for name in ["tools.missing", "tools.jq", "services.cache"] {
        assert!(message.contains(name), "{message}");
    }
    assert_eq!(fs::read(app.join("stack.lock")).unwrap(), lock);
}

#[test]
fn mcp_rejects_malformed_arguments_before_any_work() {
    let fixture = Fixture::with_bundle("[bundle]\nname='test'\n[tasks.t]\nrun='true'\n");
    let root = fixture.dir.path();
    let _ = fs::remove_file(root.join("sentinel.log"));
    let ran = ["sh", "-c", "touch \"$REVIEW_FIXTURE/ran\""];
    let cases: Vec<(&str, Value, &str, &str)> = vec![
        ("stack_exec", json!({ "command": ran, "secret": ["DEPLOY_KEY"] }), "unknown argument `secret`", "did you mean `secrets`?"),
        ("stack_exec", json!({ "command": ran, "timeout": "1s", "timeout_secs": 1 }), "`timeout` and `timeout_secs` cannot be given together", ""),
        ("stack_exec", json!({ "command": ran, "timeout_sec": 1 }), "unknown argument `timeout_sec`", "did you mean `timeout_secs`?"),
        ("stack_exec", json!({ "command": "echo hi" }), "`command` must be an array", r#"["sh", "-c", "echo hi"]"#),
        ("stack_exec", json!({ "command": ["echo", 1] }), "`command` item 1: must be a string", ""),
        ("stack_exec", json!({ "command": [] }), "`command` must not be empty", ""),
        ("stack_exec", json!({}), "`command` is required", ""),
        ("stack_exec", json!({ "command": null }), "`command` is required", ""),
        ("stack_exec", json!({ "command": ran, "timeout_secs": "1s" }), "`timeout_secs` must be a whole number", ""),
        ("stack_exec", json!({ "command": ran, "timeout_secs": 0 }), "`timeout_secs` must be at least 1", ""),
        ("stack_exec", json!({ "command": ran, "timeout_secs": 1.5 }), "`timeout_secs` must be a whole number", ""),
        ("stack_exec", json!({ "command": ran, "require": "db" }), "`require` must be an array", ""),
        ("stack_exec", json!({ "command": ran, "require": [null] }), "`require` item null", ""),
        ("stack_exec", json!({ "command": ran, "require": ["db"], "require_all": true }), "`require` and `require_all` cannot be given together", ""),
        ("stack_exec", json!({ "command": ran, "require_all": "yes" }), "`require_all` must be true or false", ""),
        ("stack_exec", json!({ "command": ran, "secrets": "DEPLOY_KEY" }), "`secrets` must be an array", ""),
        ("stack_run", json!({ "task": "t", "secrets": ["A"] }), "unknown argument `secrets`", "secrets the task declares"),
        ("stack_run", json!({ "task": "t", "args": "a b" }), "`args` must be an array", ""),
        ("stack_run", json!({ "task": "t", "args": ["a", false] }), "`args` item false", ""),
        ("stack_run", json!({ "task": 5 }), "`task` must be a string", ""),
        ("stack_run", json!({ "task": "t", "timeout": 5 }), "`timeout` must be a string", ""),
        ("stack_compile", json!({ "update": true, "locked": true }), "`update` and `locked` cannot be given together", ""),
        ("stack_compile", json!({ "update": "yes" }), "`update` must be true or false", ""),
        ("stack_up", json!({ "ttl": 30 }), "`ttl` must be a string", ""),
        ("stack_up", json!({ "owner": 1 }), "unknown argument `owner`", "did you mean `owner_pid`?"),
        ("stack_restart", json!({ "services": "web" }), "`services` must be an array", ""),
        ("stack_logs", json!({ "service": "web", "tail": 0 }), "`tail` must be from 1 to 10000", ""),
        ("stack_logs", json!({ "grep": 5 }), "`grep` must be a string", ""),
        ("stack_inspect", json!({ "all_skills": true }), "unknown argument `all_skills`", ""),
        ("stack_down", json!({ "stop_supervisor": true }), "unknown argument `stop_supervisor`", ""),
        ("stack_gc", json!({ "stop_orphans": true }), "unknown argument `stop_orphans`", ""),
        ("stack_skill", json!({ "tool": "jq", "name": 3 }), "`name` must be a string", ""),
        ("stack_status", json!({ "verbose": true }), "unknown argument `verbose`", "stack_status accepts: project, labels, all, dir"),
        ("stack_gc", json!({ "force": true }), "unknown argument `force`", ""),
        ("stack_down", json!({ "dir_": "x" }), "unknown argument `dir_`", "did you mean `dir`?"),
    ];
    let calls: Vec<(&str, Value)> = cases.iter().map(|(tool, args, _, _)| (*tool, args.clone())).collect();
    for (result, (tool, args, message, hint)) in fixture.mcp(&calls, &[]).iter().zip(&cases) {
        let error = &result["structuredContent"]["error"];
        assert_eq!((result["isError"].as_bool(), error["code"].as_str()), (Some(true), Some("usage")), "{tool} {args}: {result}");
        assert!(error["message"].as_str().unwrap().contains(message), "{tool} {args}: {error}");
        assert!(error["hint"].as_str().unwrap_or_default().contains(hint), "{tool} {args}: {error}");
    }
    let malformed = fixture.mcp(&[("stack_exec", json!({ "command": ran, "secrets": ["deploy_key"] }))], &[]);
    let error = &malformed[0]["structuredContent"]["error"];
    assert_eq!(error["code"], "invalid_secret", "{error}");
    assert!(error["hint"].as_str().unwrap().contains("upper-case variable names"), "{error}");
    assert_eq!(error["details"][0]["key"], "deploy_key", "{error}");
    let cli = json_result(&fixture.command(&["--json", "exec", "--secret", "deploy_key", "--", "true"]).output().unwrap());
    assert_eq!((cli["error"]["code"].clone(), cli["error"]["hint"].clone()), (error["code"].clone(), error["hint"].clone()), "{cli}");
    let _ = fs::remove_file(root.join("sentinel.log"));
    let _ = fixture.mcp(&[("stack_exec", json!({ "command": ran, "secrets": ["deploy_key"] }))], &[]);
    assert!(!root.join("ran").exists(), "a command ran");
    assert!(!root.join("sentinel.log").exists(), "provider work ran: {}", fs::read_to_string(root.join("sentinel.log")).unwrap_or_default());
    assert!(!root.join("app/.stack/session.json").exists() && !root.join("state/sessions").exists());

    let results = fixture.mcp(
        &[
            ("stack_exec", json!({ "command": ran, "secrets": null, "require": null, "require_all": null, "timeout_secs": null })),
            ("stack_exec", json!({ "command": ["true"], "require": [], "require_all": true, "timeout_secs": u64::MAX })),
            ("stack_run", json!({ "task": "t", "args": null })),
        ],
        &[],
    );
    for result in &results {
        assert_eq!(result["structuredContent"]["data"]["exit_code"], 0, "{result}");
    }
    assert!(root.join("ran").exists());
}

#[test]
fn mcp_rejects_owner_pids_outside_the_supported_range_before_lifecycle_work() {
    let fixture = Fixture::new();
    let log = fixture.dir.path().join("sentinel.log");
    let _ = fs::remove_file(&log);
    let invalid = [
        json!(4_294_967_296u64),
        json!(u64::MAX),
        json!(4_294_967_297u64),
        json!(2_147_483_648u64),
        json!(0),
        json!(-1),
        json!(1.5),
        json!("123"),
        json!(true),
    ];
    let calls: Vec<(&str, Value)> = invalid
        .iter()
        .map(|pid| ("stack_up", json!({ "owner_pid": pid })))
        .collect();
    for (result, pid) in fixture.mcp(&calls, &[]).iter().zip(&invalid) {
        assert_eq!(result["isError"], true, "{pid}");
        assert_eq!(
            result["structuredContent"]["error"]["code"], "usage",
            "{pid}"
        );
    }
    assert!(!log.exists(), "provider work ran for an invalid owner_pid");
    assert!(!fixture.dir.path().join("app/.stack/session.json").exists());
    assert!(!fixture.dir.path().join("state/sessions").exists());

    let pid = std::process::id();
    let results = fixture.mcp(
        &[
            ("stack_up", json!({ "owner_pid": pid })),
            ("stack_up", json!({ "owner_pid": null })),
            ("stack_up", json!({})),
        ],
        &[],
    );
    assert_eq!(
        results[0]["structuredContent"]["data"]["session"]["lease"]["owner_pid"],
        pid
    );
    for result in &results[1..] {
        assert_eq!(result["isError"], false);
        assert!(result["structuredContent"]["data"]["session"]
            .get("lease")
            .is_none());
    }
    assert!(fixture.dir.path().join("app/.stack/session.json").exists(), "a valid stack_up must create a session");

    for bad in ["0", "2147483648", "4294967296"] {
        let out = fixture
            .command(&["up", "--owner-pid", bad])
            .output()
            .unwrap();
        assert!(!out.status.success(), "--owner-pid {bad} was accepted");
    }
}

#[test]
fn tools_only_projects_never_need_the_service_supervisor() {
    let fixture = Fixture::new();
    fs::write(fixture.dir.path().join("fail-query"), "").unwrap();
    fixture.ok(&["up"]);
    fixture.ok(&["status"]);
    fixture.ok(&["exec", "--", "true"]);
    fixture.ok(&["down"]);
}

#[test]
fn repeated_up_of_an_unchanged_generation_keeps_the_session_id() {
    let fixture = Fixture::new();
    let id = |out: Output| serde_json::from_slice::<Value>(&out.stdout).unwrap()["data"]["session"]["id"].clone();
    let first = id(fixture.ok(&["up", "--json"]));
    assert_eq!(id(fixture.ok(&["up", "--json"])), first);
    fs::write(
        fixture.dir.path().join("app/stack.toml"),
        "[[use]]\nbundle='path:../bundle'\n[env]\nMODE='changed'\n",
    )
    .unwrap();
    assert_ne!(id(fixture.ok(&["up", "--json"])), first);
}

#[test]
fn gc_fails_when_an_expired_session_cannot_be_stopped() {
    let fixture = Fixture::new();
    fixture.ok(&["up", "--ttl", "1s"]);
    let paths = fixture.session_paths();
    let mut session: Value = serde_json::from_slice(&fs::read(&paths[0]).unwrap()).unwrap();
    session["services"] = json!({ "worker": { "port":0, "pid":std::process::id(), "identity":"liveness", "verified_at":0 } });
    for path in &paths {
        fs::write(path, session.to_string()).unwrap();
    }
    fs::write(fixture.dir.path().join("fail-stop"), "").unwrap();
    thread::sleep(Duration::from_secs(2));
    let out = fixture.command(&["gc", "--json"]).output().unwrap();
    assert!(!out.status.success());
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["ok"], false);
    assert_eq!(result["error"]["code"], "gc_incomplete");
    assert_eq!(result["error"]["details"][0]["stopped"], false);
    assert!(paths.iter().all(|p| p.exists()), "ownership kept for a retry");
}

/// Expire the budget after a successful plan, before the shared JSON/MCP runner takes it.
/// This exercises the gap a zero timeout on the command line cannot reach.
#[test]
fn a_captured_command_expiring_after_planning_never_starts_and_releases_its_registration() {
    let fixture = Fixture::with_bundle("[bundle]\nname='test'\n[tasks.probe]\nrun='''#!/bin/sh\ntouch ran\n'''\n");
    fixture.ok(&["up"]);
    let base = fixture.dir.path();
    let ctx = stack::project::Ctx {
        root: base.join("app").canonicalize().unwrap(),
        state: base.join("state"),
        cache: base.join("cache"),
        data: base.join("data"),
    };
    let index = fixture.session_paths().pop().unwrap();
    for raise in ["raise --timeout", "raise timeout_secs"] {
        for task in [false, true] {
            let mut plan = if task {
                stack::session::Prepare::default().task(&ctx, "probe", &[], true).unwrap()
            } else {
                stack::session::Prepare::default().exec(&ctx, &["touch".into(), "ran".into()], &stack::session::Require::Nothing, &Default::default()).unwrap()
            };
            assert_eq!(read_value(&index)["active_executions"].as_object().unwrap().len(), 1);
            assert_eq!(stack::commands::listed(&ctx.state, &ctx.root).unwrap().0.len(), 1);
            let expired = stack::process::deadline_scope(Some(Instant::now()));
            let error = stack::run::run_and_finish(&ctx, &mut plan, Duration::from_secs(12), raise).unwrap_err();
            drop(expired);
            assert_eq!(error.code, "timed_out", "{error:?}");
            assert!(error.message.contains("did not start within 12s; nothing ran"), "{error:?}");
            assert!(error.hint.as_deref().is_some_and(|h| h.starts_with(raise) && h.contains("planning")), "{error:?}");
            assert!(error.details.is_empty(), "no started command or cleanup: {error:?}");
            assert!(!ctx.root.join("ran").exists());
            assert_eq!(read_value(&index)["active_executions"], json!({}));
            let (commands, unknown) = stack::commands::listed(&ctx.state, &ctx.root).unwrap();
            assert!(commands.is_empty() && unknown.is_none());
        }
    }
    fixture.ok(&["down"]);
}

#[test]
fn exec_json_reports_the_command_in_one_object_and_keeps_its_exit_code() {
    let fixture = Fixture::new();
    let out = fixture
        .command(&["--json", "exec", "--", "sh", "-c", "echo out; echo err >&2; exit 3"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    let result: Value = serde_json::from_slice(&out.stdout).expect("stdout is exactly one JSON object");
    assert_eq!(result["ok"], true);
    assert_eq!(result["data"]["exit_code"], 3);
    assert_eq!(result["data"]["stdout"], "out\n");
    assert_eq!(result["data"]["stderr"], "err\n");
    assert!(result["data"].get("signal").is_none(), "only a command a signal ended names one: {result}");

    let out = fixture.command(&["--json", "exec", "--", "sh", "-c", "kill -KILL $$"]).output().unwrap();
    assert_eq!(out.status.code(), Some(137));
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!((result["ok"].clone(), result["data"]["exit_code"].clone(), result["data"]["signal"].clone()), (json!(true), Value::Null, json!(9)), "{result}");
    let out = fixture.command(&["exec", "--", "sh", "-c", "kill -KILL $$"]).stdin(Stdio::null()).output().unwrap();
    assert_eq!(out.status.code(), Some(137), "the terminal path reports the signal the same way");

    let out = fixture
        .command(&["--json", "exec", "--timeout", "3s", "--", "sh", "-c", "echo partial; sleep 30"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(124));
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["ok"], false, "{result}");
    assert_eq!(result["error"]["code"], "timed_out");
    assert_eq!(result["error"]["details"][0]["timed_out"], true);
    assert_eq!(result["error"]["details"][0]["stdout"], "partial\n");
}

#[test]
fn exec_timeout_without_json_keeps_the_output_and_kills_the_whole_command() {
    let fixture = Fixture::new();
    let start = Instant::now();
    let out = fixture
        .command(&["exec", "--timeout", "3s", "--", "sh", "-c", "sleep 30 & echo $!; wait"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(124));
    assert!(start.elapsed() < Duration::from_secs(20), "{:?}", start.elapsed());
    assert!(String::from_utf8_lossy(&out.stderr).contains("did not finish within 3s"));
    let pid: u32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
    assert!(gone_soon(pid), "descendant {pid} survived the deadline");

    let out = fixture.command(&["exec", "--timeout", "10s", "--", "sh", "-c", "echo done; exit 7"]).output().unwrap();
    assert_eq!(out.status.code(), Some(7));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "done\n");
}

/// Run `args` with stderr a pipe whose reader is closed before Stack starts, so every write
/// to it fails.
fn status_with_closed_stderr(fixture: &Fixture, args: &[&str]) -> std::process::ExitStatus {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let mut child = fixture.command(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(writer).spawn().unwrap();
    child.wait().unwrap()
}

#[test]
fn a_closed_stderr_does_not_change_a_timed_commands_exit_status() {
    let fixture = Fixture::new();
    let status = status_with_closed_stderr(&fixture, &["exec", "--timeout", "1s", "--", "sleep", "5"]);
    assert_eq!(status.code(), Some(124), "{status:?}");
    let status = status_with_closed_stderr(&fixture, &["exec", "--timeout", "0s", "--", "true"]);
    assert_eq!(status.code(), Some(124), "{status:?}");
    let status = status_with_closed_stderr(&fixture, &["exec", "--up", "--timeout", "10s", "--", "sh", "-c", "exit 7"]);
    assert_eq!(status.code(), Some(7), "{status:?}");
    let status = status_with_closed_stderr(&fixture, &["exec", "--timeout", "10s", "--", "/nonexistent/stack-test-command"]);
    assert_eq!(status.code(), Some(70), "{status:?}");
}

/// Run `args` with stdout `out`, returning the exit status and what Stack said on stderr.
fn run_into(fixture: &Fixture, args: &[&str], out: Stdio, pre: Option<fn() -> std::io::Result<()>>) -> (std::process::ExitStatus, String) {
    use std::os::unix::process::CommandExt;
    let mut command = fixture.command(args);
    command.stdin(Stdio::null()).stdout(out).stderr(Stdio::piped());
    if let Some(pre) = pre {
        unsafe { command.pre_exec(pre) };
    }
    let run = command.output().unwrap();
    let said = String::from_utf8_lossy(&run.stderr).into_owned();
    assert!(!said.contains("panicked"), "{said}");
    (run.status, said)
}

fn gone_pipe() -> Stdio {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    writer.into()
}

fn read_only() -> Stdio {
    fs::File::open("/dev/null").unwrap().into()
}

#[test]
fn text_output_stdout_cannot_take_never_panics() {
    let fixture = Fixture::new();
    for args in [
        &["hook", "direnv"][..], &["completions", "bash"], &["completions", "fish"], &["errors"],
        &["errors", "--markdown"], &["--json", "errors", "--markdown"], &["ps"], &["status"],
        &["inspect"], &["snapshot", "list"], &["setup", "--gc-agent", "--print"],
    ] {
        let healthy = fixture.ok(args);
        assert!(!healthy.stdout.is_empty(), "{args:?}");
        let (status, gone) = run_into(&fixture, args, gone_pipe(), None);
        assert_eq!(status.code(), Some(0), "{args:?}: {gone}");
        assert_eq!(gone.as_bytes(), healthy.stderr, "{args:?}");
        let (status, said) = run_into(&fixture, args, read_only(), None);
        assert_eq!(status.code(), Some(70), "{args:?}: {said}");
        assert_eq!(said.matches("error[io]: cannot write to stdout").count(), 1, "{args:?}: {said}");
    }
    let (reader, mut writer) = std::io::pipe().unwrap();
    let filled = fill(&mut writer);
    let (status, said) = run_into(&fixture, &["errors"], writer.into(), None);
    assert_eq!(status.code(), Some(70), "{said}");
    assert_eq!(said.matches("error[io]: cannot write to stdout").count(), 1);
    assert_eq!(unread(&reader), filled);

    for args in [&["up"][..], &["down"]] {
        let (status, said) = run_into(&fixture, args, read_only(), None);
        assert_eq!(status.code(), Some(0), "{args:?}: {said}");
        assert_eq!(said.matches("error[io]: cannot write to stdout").count(), 1, "{args:?}: {said}");
        assert_eq!(fixture.index_files(), usize::from(args[0] == "up"));
    }
}

#[test]
fn env_with_a_closed_combined_output_keeps_its_status() {
    let fixture = Fixture::with_bundle(WEB);
    let healthy = fixture.ok(&["env"]);
    assert!(String::from_utf8_lossy(&healthy.stderr).contains("not verified"));
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let status = fixture.command(&["env"]).stdout(writer.try_clone().unwrap()).stderr(writer).status().unwrap();
    assert_eq!(status.code(), Some(0));
}

#[test]
fn clap_output_keeps_clap_colour_choice() {
    let fixture = Fixture::new();
    for (force, no_color, styled) in [(None, None, false), (Some("1"), None, true), (Some("0"), None, true), (Some("1"), Some("1"), false)] {
        for (args, on_stderr) in [(&["--help"][..], false), (&["help", "exec"], false), (&["no-such-command"], true)] {
            let mut command = fixture.command(args);
            for name in ["NO_COLOR", "CLICOLOR", "CLICOLOR_FORCE"] {
                command.env_remove(name);
            }
            if let Some(force) = force {
                command.env("CLICOLOR_FORCE", force);
            }
            if let Some(no_color) = no_color {
                command.env("NO_COLOR", no_color);
            }
            let out = command.output().unwrap();
            let (text, empty) = if on_stderr { (&out.stderr, &out.stdout) } else { (&out.stdout, &out.stderr) };
            assert_eq!(out.status.code(), Some(if on_stderr { 2 } else { 0 }));
            assert!(!text.is_empty() && empty.is_empty(), "{args:?}");
            assert_eq!(text.contains(&0x1b), styled, "force={force:?}, no_color={no_color:?}, {args:?}");
        }
    }
    for args in [&["--help"][..], &["help", "exec"], &["--version"]] {
        let (status, said) = run_into(&fixture, args, gone_pipe(), None);
        assert!(status.success() && said.is_empty(), "{args:?}: {said}");
    }
}

fn expire_fixture_lease(fixture: &Fixture) {
    fixture.ok(&["up", "--ttl", "1s"]);
    fixture.expire_lease();
}

#[test]
fn gc_dry_run_warnings_reach_stderr_after_stdout_stops() {
    let fixture = Fixture::new();
    expire_fixture_lease(&fixture);
    let ports = fixture.dir.path().join("state/ports.json");
    fs::write(&ports, "{not json").unwrap();
    let healthy = fixture.ok(&["gc", "--dry-run"]);
    assert!(String::from_utf8_lossy(&healthy.stdout).contains("would stop"));
    assert!(String::from_utf8_lossy(&healthy.stderr).contains("warning:"));
    let (status, said) = run_into(&fixture, &["gc", "--dry-run"], gone_pipe(), None);
    assert_eq!(status.code(), Some(0), "{said}");
    assert_eq!(said.as_bytes(), healthy.stderr);
}

#[test]
fn a_lost_text_summary_does_not_stop_gc_watch_after_one_pass() {
    let fixture = Fixture::new();
    expire_fixture_lease(&fixture);
    let index = index_record(&fixture);
    let expired = fs::read(&index).unwrap();
    let (mut reader, writer) = std::io::pipe().unwrap();
    set_nonblocking(&reader, true);
    let child = fixture.command(&["gc", "--watch", "--interval", "1s", "--max-passes", "2"])
        .env_remove("STACK_TIMINGS").stdout(read_only()).stderr(writer).spawn().unwrap();
    let mut said = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !take(&mut reader, &mut said) && !said.contains(&b'\n') && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    let removed = !index.exists() && !said.is_empty();
    let restored = fs::write(&index, expired);
    let (status, rest) = exit_within(child, Some(&mut reader), Duration::from_secs(15));
    said.extend(rest);
    let said = String::from_utf8_lossy(&said);
    assert!(removed, "the first pass did not run: {said}");
    restored.unwrap();
    assert_eq!(status.code(), Some(0), "{said}");
    assert_eq!(said.matches("error[io]: cannot write to stdout").count(), 1, "{said}");
    assert!(!index.exists(), "the second pass left a reclaimable session");
}

#[test]
fn an_unwritable_json_result_is_never_reported_as_success() {
    let fixture = Fixture::new();
    for args in [&["--json", "errors"][..], &["--json", "exec", "--", "true"]] {
        let (status, said) = run_into(&fixture, args, gone_pipe(), None);
        assert_eq!(status.code(), Some(70), "{args:?}: {said}");
        assert!(said.contains("cannot write the JSON result to stdout"), "{args:?}: {said}");
    }
    let (status, said) = run_into(&fixture, &["--json", "exec", "--", "sh", "-c", "exit 7"], gone_pipe(), None);
    assert_eq!(status.code(), Some(7), "{said}");
    let (status, said) = run_into(&fixture, &["--json", "exec", "--timeout", "1s", "--", "sleep", "5"], gone_pipe(), None);
    assert_eq!(status.code(), Some(124), "{said}");
    let (status, said) = run_into(&fixture, &["--json", "exec", "--timeout", "0s", "--", "true"], gone_pipe(), None);
    assert_eq!(status.code(), Some(124), "{said}");

    let file = fixture.dir.path().join("result.json");
    let limited = || {
        let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        unsafe {
            if libc::getrlimit(libc::RLIMIT_FSIZE, &mut limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            limit.rlim_cur = 64;
            if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
        }
        Ok(())
    };
    let (status, said) = run_into(&fixture, &["--json", "errors"], Stdio::from(fs::File::create(&file).unwrap()), Some(limited));
    assert_eq!(status.code(), Some(70), "{said}");
    assert!(said.contains("cannot write the JSON result to stdout"), "{said}");
    assert_eq!(fs::metadata(&file).unwrap().len(), 64, "the fragment the limit let through");

    let (_reader, mut writer) = std::io::pipe().unwrap();
    fill(&mut writer);
    let (status, said) = run_into(&fixture, &["--json", "exec", "--", "true"], Stdio::from(writer), None);
    assert_eq!(status.code(), Some(70), "{said}");
    assert!(said.contains("cannot write the JSON result to stdout"), "{said}");
}

/// One `--json` call into an ordinary pipe: its exit code and the single object it wrote.
fn one_json_object(fixture: &Fixture, args: &[&str]) -> (Option<i32>, Value) {
    let run = fixture.command(args).stdin(Stdio::null()).output().unwrap();
    let out = String::from_utf8_lossy(&run.stdout);
    assert_eq!(out.matches('\n').count(), 1, "{args:?}: {out} {}", String::from_utf8_lossy(&run.stderr));
    (run.status.code(), serde_json::from_str(&out).unwrap_or_else(|e| panic!("{args:?}: {e}: {out}")))
}

#[test]
fn a_json_result_stdout_cannot_take_is_never_reported_as_success_by_any_command() {
    let fixture = Fixture::new();
    fs::write(fixture.dir.path().join("app/stack.toml"), "[[use]]\nbundle='path:../bundle'\n[tasks.probe]\nrun = 'true'\n").unwrap();
    let sentinel = fixture.dir.path().join("read-only");
    fs::write(&sentinel, "sentinel\n").unwrap();
    let commands: &[&[&str]] = &[
        &["errors"],
        &["compile"],
        &["inspect"],
        &["install"],
        &["status"],
        &["env"],
        &["up", "--ttl", "5m", "--label", "check=result"],
        &["status"],
        &["status", "--all"],
        &["status", "--label", "check=result"],
        &["ps"],
        &["renew"],
        &["exec", "--", "true"],
        &["exec", "--timeout", "30s", "--", "true"],
        &["run", "probe"],
        &["restart", "--changed"],
        &["logs", "--label", "check=result"],
        &["gc"],
        &["gc", "--dry-run"],
        &["gc", "--watch", "--max-passes", "1"],
        &["setup", "--gc-agent", "--print"],
        &["snapshot", "list"],
        &["down", "--label", "check=result"],
        &["down"],
    ];
    for command in commands {
        let args = [&["--json"][..], command].concat();
        let (code, result) = one_json_object(&fixture, &args);
        assert_eq!((code, &result["ok"]), (Some(0), &json!(true)), "{args:?}: {result}");
        let (status, said) = run_into(&fixture, &args, Stdio::from(fs::File::open(&sentinel).unwrap()), None);
        assert_eq!(status.code(), Some(70), "{args:?}: {said}");
        assert!(said.contains("cannot write the JSON result to stdout"), "{args:?}: {said}");
        assert_eq!(fs::read_to_string(&sentinel).unwrap(), "sentinel\n", "{args:?}");
    }
    for (command, code) in [(&["exec", "--", "sh", "-c", "exit 7"][..], 7), (&["exec", "--timeout", "0s", "--", "true"], 124), (&["run", "missing"], 70), (&["status", "--nope"], 2)] {
        let args = [&["--json"][..], command].concat();
        let (status, said) = run_into(&fixture, &args, Stdio::from(fs::File::open(&sentinel).unwrap()), None);
        assert_eq!(status.code(), Some(code), "{args:?}: {said}");
        assert!(said.contains("cannot write the JSON result to stdout"), "{args:?}: {said}");
    }
}

/// Make a descriptor this test owns non-blocking (or blocking again).
fn set_nonblocking(fd: &impl std::os::fd::AsRawFd, on: bool) {
    unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        assert_ne!(flags, -1);
        let wanted = if on { flags | libc::O_NONBLOCK } else { flags & !libc::O_NONBLOCK };
        assert_eq!(libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, wanted), 0);
    }
}

/// Fill a pipe without waiting for its reader, returning how many bytes it holds. Leaves the
/// write end non-blocking.
fn fill(writer: &mut std::io::PipeWriter) -> usize {
    use std::io::Write;
    set_nonblocking(writer, true);
    let mut filled = 0;
    while let Ok(n) = writer.write(&[b'x'; 4096]) {
        filled += n;
    }
    filled
}

/// How many unread bytes a pipe holds.
fn unread(reader: &std::io::PipeReader) -> usize {
    use std::os::fd::AsRawFd;
    let mut n: libc::c_int = 0;
    assert_eq!(unsafe { libc::ioctl(reader.as_raw_fd(), libc::FIONREAD, &mut n) }, 0);
    n as usize
}

/// Append what a non-blocking pipe holds right now, without waiting for more. True at its end.
fn take(reader: &mut std::io::PipeReader, into: &mut Vec<u8>) -> bool {
    use std::io::Read;
    let mut chunk = [0; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => return true,
            Ok(n) => into.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
}

/// Wait for `child` for at most `limit`, optionally taking what it writes to `stderr` (non-blocking) so it
/// is never held by it. Past the limit the child is killed and reaped, and the test fails.
fn exit_within(mut child: std::process::Child, mut stderr: Option<&mut std::io::PipeReader>, limit: Duration) -> (std::process::ExitStatus, Vec<u8>) {
    let started = Instant::now();
    let mut said = Vec::new();
    loop {
        if let Some(reader) = stderr.as_deref_mut() {
            take(reader, &mut said);
        }
        if let Some(status) = child.try_wait().unwrap() {
            if let Some(reader) = stderr {
                take(reader, &mut said);
            }
            return (status, said);
        }
        if started.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            panic!("Stack was still running after {limit:?}: {}", String::from_utf8_lossy(&said));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_json_gc_watch_stops_when_its_reader_is_gone() {
    let fixture = Fixture::new();
    let (code, result) = one_json_object(&fixture, &["--json", "gc", "--watch", "--max-passes", "1"]);
    assert_eq!((code, &result["ok"], &result["data"]["pass"]), (Some(0), &json!(true), &json!(1)), "{result}");
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let (mut err_reader, err_writer) = std::io::pipe().unwrap();
    set_nonblocking(&err_reader, true);
    let mut command = fixture.command(&["--json", "gc", "--watch", "--interval", "1h", "--max-passes", "2"]);
    let child = command.stdin(Stdio::null()).stdout(writer).stderr(err_writer).spawn().unwrap();
    drop(command);
    let (status, said) = exit_within(child, Some(&mut err_reader), Duration::from_secs(60));
    let said = String::from_utf8_lossy(&said);
    assert_eq!(status.code(), Some(70), "{said}");
    assert!(said.contains("cannot write the JSON result to stdout") && !said.contains("panicked"), "{said}");
}

#[test]
fn a_deadline_spent_blocked_on_stderr_before_launch_starts_nothing() {
    let fixture = Fixture::new();
    let marker = fixture.dir.path().join("ran");
    let (mut reader, mut writer) = std::io::pipe().unwrap();
    let filled = fill(&mut writer);
    set_nonblocking(&writer, false);
    set_nonblocking(&reader, true);
    let mut child = fixture
        .command(&["exec", "--up", "--timeout", "1s", "--", "touch"])
        .arg(&marker)
        .env_remove("STACK_TIMINGS")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(writer)
        .spawn()
        .unwrap();

    let session = fixture.dir.path().join("app/.stack/session.json");
    let until = Instant::now() + Duration::from_secs(20);
    let registered = || fs::read(&session).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .is_some_and(|v| v["active_executions"].as_object().is_some_and(|a| !a.is_empty()));
    while !registered() {
        if child.try_wait().unwrap().is_some() || Instant::now() >= until {
            let _ = child.kill();
            let _ = child.wait();
            panic!("no execution registered before the pre-launch note");
        }
        thread::sleep(Duration::from_millis(5));
    }
    thread::sleep(Duration::from_millis(1100));
    let (status, bytes) = exit_within(child, Some(&mut reader), Duration::from_secs(10));
    let said = String::from_utf8_lossy(&bytes[filled..]);
    assert!(said.contains("ran `stack up` first"), "planning did not finish before the block: {said}");
    assert_eq!(status.code(), Some(124), "{said}");
    assert!(said.contains("did not start within 1s; nothing ran"), "{said}");
    assert!(!marker.exists(), "the command ran after its deadline");
    assert_eq!(read_value(&session)["active_executions"], json!({}));
}

#[test]
fn a_full_stderr_nobody_reads_does_not_hold_a_commands_exit_or_change_fd_flags() {
    use std::os::fd::AsRawFd;
    let fixture = Fixture::new();
    for (args, code) in [
        (&["exec", "--timeout", "1s", "--", "sleep", "30"][..], 124),
        (&["run", "missing"], 70),
        (&["--no-such-flag"], 2),
        (&["exec", "--up", "--timeout", "15s", "--", python::python().to_str().unwrap(), "-I", "-c",
            "import os,sys; sys.exit(7 if os.get_blocking(2) else 8)"], 7),
        (&["--json", "exec", "--", "sh", "-c", "exit 9"], 9),
    ] {
        let (reader, mut writer) = std::io::pipe().unwrap();
        let filled = fill(&mut writer);
        set_nonblocking(&writer, false);
        let flags = || unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_GETFL) };
        let original = flags();
        assert!(original >= 0 && original & libc::O_NONBLOCK == 0);
        let mut command = fixture.command(args);
        if code == 7 {
            command.env("STACK_TIMINGS", "1");
        }
        let stdout = if code == 9 { Stdio::from(fs::File::open("/dev/null").unwrap()) } else { Stdio::null() };
        let child = command.stdin(Stdio::null()).stdout(stdout).stderr(writer.try_clone().unwrap()).spawn().unwrap();
        let (status, _) = exit_within(child, None, Duration::from_secs(10));
        assert_eq!(status.code(), Some(code), "{args:?}: {status:?}");
        assert_eq!(flags(), original, "{args:?}: changed inherited flags");
        assert_eq!(unread(&reader), filled, "{args:?}: the pipe stayed full");
    }
}

#[test]
fn a_session_copied_in_from_another_checkout_is_ignored_and_never_committed() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    fixture.ok(&["up"]);
    let ignore = fixture.dir.path().join("app/.stack/.gitignore");
    assert_eq!(fs::read_to_string(&ignore).unwrap(), "*\n");

    let other = fixture.dir.path().join("other");
    fs::create_dir_all(other.join(".stack")).unwrap();
    fs::write(other.join("stack.toml"), "[[use]]\nbundle='path:../bundle'\n").unwrap();
    fs::copy(fixture.dir.path().join("app/.stack/session.json"), other.join(".stack/session.json")).unwrap();
    fs::copy(fixture.dir.path().join("app/stack.lock"), other.join("stack.lock")).unwrap();
    let out = fixture.command_at(&other, &["status", "--json"]).output().unwrap();
    let result = json_result(&out);
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["data"]["session"], Value::Null, "{result}");
    fixture.ok(&["down"]);
}

#[test]
fn restart_changed_restarts_the_services_whose_watched_files_changed_and_those_that_depend_on_them() {
    let fixture = Fixture::with_bundle(
        "[bundle]\nname='test'\n[services.web]\nrun='true'\nwatch=['main.py']\n[services.api]\nrun='true'\ndepends_on=['web']\n[services.other]\nrun='true'\n",
    );
    let help = String::from_utf8(fixture.ok(&["restart", "--help"]).stdout).unwrap();
    assert!(help.contains("changed since they started, and those that depend on them"), "{help}");
    assert!(help.contains("Services to restart, with those that depend on them"), "{help}");
    fs::write(fixture.dir.path().join("app/main.py"), "v1").unwrap();
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    let up = json_result(&fixture.ok(&["up", "--json"]));
    let before = up["data"]["checks"][0]["pid"].clone();
    let none = json_result(&fixture.ok(&["restart", "--changed", "--json"]));
    assert_eq!((none["data"]["restarted"].clone(), none["data"]["checks"][0]["pid"].clone()), (json!([]), before.clone()), "{none}");
    let start = fixture.session()["services"]["web"]["started_at_ms"].as_u64().unwrap();
    let file = fs::File::options().write(true).open(fixture.dir.path().join("app/main.py")).unwrap();
    file.set_modified(std::time::UNIX_EPOCH + Duration::from_millis(start + 1)).unwrap();
    let changed = json_result(&fixture.ok(&["restart", "--changed", "--json"]));
    assert_eq!(changed["data"]["restarted"], json!(["web", "api"]), "{changed}");
    assert_ne!(changed["data"]["checks"][0]["pid"], before, "{changed}");
    assert!(changed["data"]["steps"].as_array().unwrap().iter().any(|s| s["step"] == "changed" && s["detail"] == json!(["web"])), "{changed}");
    let mcp = fixture.mcp(&[("stack_restart", json!({ "changed": true })), ("stack_restart", json!({ "changed": true, "services": ["web"] }))], &[]);
    assert_eq!(mcp[0]["structuredContent"]["data"]["restarted"], json!([]), "{}", mcp[0]);
    assert_eq!(mcp[1]["structuredContent"]["error"]["code"], "usage", "{}", mcp[1]);
    let out = fixture.command(&["restart", "--changed", "web", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    fixture.ok(&["down"]);
}

#[test]
fn restart_replaces_only_the_named_service_and_keeps_the_session() {
    let fixture = Fixture::with_bundle("[bundle]\nname='test'\n[services.web]\nrun='true'\nwatch=['main.py']\n");
    fs::write(fixture.dir.path().join("app/main.py"), "v1").unwrap();
    let port = assigned_port(&fixture, "web");
    supervise_listener(&fixture, port);
    fixture.set_env(&[("WEB_URL", format!("http://127.0.0.1:{port}")), ("WEB_PORT", port.to_string()), ("WEB_TOKEN", "t0ps3cr3t-value".into())]);
    let up = json_result(&fixture.ok(&["up", "--json"]));
    let before = up["data"]["checks"][0]["pid"].as_u64().unwrap();
    assert!(fixture.session()["services"]["web"]["started_at_ms"].is_u64(), "{up}");

    thread::sleep(Duration::from_millis(1100));
    fs::write(fixture.dir.path().join("app/main.py"), "v2").unwrap();
    let status = json_result(&fixture.ok(&["status", "--json"]));
    assert_eq!(status["data"]["checks"][0]["ready"], true);
    assert_eq!(status["data"]["checks"][0]["changed_since_start"], json!(["main.py"]), "{status}");
    let endpoints = json!({ "WEB_PORT": port.to_string(), "WEB_URL": format!("http://127.0.0.1:{port}") });
    assert_eq!(status["data"]["checks"][0]["endpoints"], endpoints, "{status}");
    assert_eq!(up["data"]["checks"][0]["endpoints"], endpoints, "{up}");
    let out = fixture.ok(&["exec", "--", "true"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("stack restart web"));

    let restarted = json_result(&fixture.ok(&["restart", "web", "--json"]));
    assert_eq!(restarted["data"]["restarted"], json!(["web"]));
    assert_eq!(restarted["data"]["session"]["id"], up["data"]["session"]["id"]);
    let after = restarted["data"]["checks"][0]["pid"].as_u64().unwrap();
    assert_ne!(after, before, "a new process");
    assert!(!pid_alive(before as u32));

    let status = json_result(&fixture.ok(&["status", "--json"]));
    assert_eq!(status["data"]["healthy"], true, "{status}");
    assert!(status["data"]["checks"][0].get("changed_since_start").is_none(), "{status}");
    fixture.ok(&["exec", "--require", "web", "--", "true"]);

    let log = fs::read_dir(fixture.dir.path().join("state/supervisors")).unwrap().next().unwrap().unwrap().path().join("logs/web.log");
    let mut file = fs::OpenOptions::new().append(true).open(&log).unwrap();
    std::io::Write::write_all(&mut file, b"1000 from the old process\n").unwrap();
    std::io::Write::write_all(&mut file, format!("{} new\n", u64::MAX / 2).as_bytes()).unwrap();
    let logs = json_result(&fixture.ok(&["logs", "web", "--since-start", "--json"]));
    assert_eq!(logs["data"]["since_start"], true);
    assert_eq!(logs["data"]["lines"], json!(["new"]), "{logs}");

    let url = format!("WEB_URL=http://127.0.0.1:{port}");
    for args in [&["up"][..], &["status"], &["restart", "web"]] {
        let human = String::from_utf8(fixture.ok(args).stdout).unwrap();
        assert!(human.contains(&url) && !human.contains("WEB_PORT=") && !human.contains("t0ps3cr3t"), "{args:?}: {human}");
    }

    let out = fixture.command(&["restart", "nope", "--json"]).output().unwrap();
    assert_eq!(json_result(&out)["error"]["code"], "unknown_service");
    fixture.ok(&["down"]);
    let out = fixture.command(&["restart", "--json"]).output().unwrap();
    assert_eq!(json_result(&out)["error"]["code"], "no_session");
}

#[test]
fn up_and_restart_results_carry_one_check_per_service_and_leave_internals_to_the_record() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    for args in [&["up", "--ttl", "30m", "--json"][..], &["restart", "--json"]] {
        let result = json_result(&fixture.ok(args));
        let data = &result["data"];
        let session = data["session"].as_object().unwrap();
        assert_eq!(session.keys().collect::<Vec<_>>(), ["id", "started_at", "lease"], "{result}");
        assert_eq!(data["checks"][0]["service"], "web");
        assert_eq!(data["checks"][0]["port"], json!(assigned_port(&fixture, "web")));
        assert!(data["steps"].as_array().unwrap().iter().all(|s| s.get("detail").is_none()), "{result}");
        assert!(data.get("reaped").is_none() && data.get("warnings").is_none(), "{result}");
        assert_eq!(result["project"], json!(fixture.dir.path().join("app").canonicalize().unwrap()));
        assert!(data["steps"].as_array().unwrap().iter().all(|s| s["step"] != "stop_previous"), "{result}");
        assert!(result.to_string().len() < 800, "{} bytes: {result}", result.to_string().len());
    }
    let record = fixture.session();
    assert!(record["config_digest"].is_string() && record["services"]["web"]["pid"].is_u64(), "{record}");
    fixture.ok(&["down"]);
}

#[test]
fn a_failed_restart_records_the_replacement_it_launched() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    let up = json_result(&fixture.ok(&["up", "--json"]));
    let old = up["data"]["checks"][0]["pid"].as_u64().unwrap();
    fs::write(fixture.dir.path().join("slow-start"), "30").unwrap();
    let out = fixture.command(&["restart", "web", "--timeout", "2s", "--json"]).output().unwrap();
    assert!(!out.status.success());
    let replacement = fixture.session()["services"]["web"]["pid"].as_u64().expect("the replacement is recorded") as u32;
    assert_ne!(u64::from(replacement), old);
    assert!(pid_alive(replacement));
    for path in fixture.session_paths() {
        let record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(record["launching"], true, "{record}");
        assert_eq!(record["services"]["web"]["pid"], replacement, "{record}");
    }
    let status = json_result(&fixture.command(&["status", "--json"]).output().unwrap());
    assert_eq!(status["data"]["healthy"], false, "{status}");
    let out = fixture.command(&["restart", "--json"]).output().unwrap();
    assert_eq!(json_result(&out)["error"]["code"], "session_stale");

    let moved = fixture.dir.path().join("moved");
    fs::rename(fixture.dir.path().join("app"), &moved).unwrap();
    let gc = json_result(&fixture.command_at(fixture.dir.path(), &["gc", "--json"]).output().unwrap());
    assert_eq!(gc["ok"], true, "{gc}");
    assert_eq!(fixture.index_files(), 0);
    assert!(!pid_alive(replacement));
    fs::rename(&moved, fixture.dir.path().join("app")).unwrap();
    fs::remove_file(fixture.dir.path().join("slow-start")).unwrap();
    fixture.ok(&["up"]);
    fixture.ok(&["exec", "--require", "web", "--", "true"]);
    fixture.ok(&["down"]);
}

#[test]
fn retrying_an_incomplete_launch_keeps_what_it_recorded_until_down_confirms_it() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    fixture.ok(&["up"]);
    fs::write(fixture.dir.path().join("slow-start"), "30").unwrap();
    assert!(!fixture.command(&["restart", "web", "--timeout", "2s", "--json"]).output().unwrap().status.success());
    let replacement = fixture.session()["services"]["web"]["pid"].as_u64().unwrap() as u32;

    let retry = json_result(&fixture.command(&["up", "--timeout", "2s", "--json"]).output().unwrap());
    assert_eq!(retry["ok"], false, "{retry}");
    let record: Value = serde_json::from_slice(&fs::read(&fixture.session_paths()[0]).unwrap()).unwrap();
    assert_eq!(record["services"]["web"]["pid"], replacement, "{record}");
    assert_eq!(record["launching"], true, "{record}");

    let down = json_result(&fixture.command(&["down", "--json"]).output().unwrap());
    assert_eq!(down["data"]["confirmed"], true, "{down}");
    assert!(!pid_alive(replacement), "down confirmed while {replacement} lived: {down}");
}

#[test]
fn a_legacy_session_copy_is_ignored_unless_it_may_be_the_last_record_of_a_live_service() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    fixture.ok(&["up"]);
    let mut legacy: Value = serde_json::from_slice(&fs::read(fixture.dir.path().join("app/.stack/session.json")).unwrap()).unwrap();
    legacy.as_object_mut().unwrap().remove("project_dir_id");
    legacy.as_object_mut().unwrap().remove("project_dir_created");
    let other = fixture.dir.path().join("other");
    fs::create_dir_all(other.join(".stack")).unwrap();
    fs::copy(fixture.dir.path().join("app/stack.toml"), other.join("stack.toml")).unwrap();
    fs::copy(fixture.dir.path().join("app/stack.lock"), other.join("stack.lock")).unwrap();
    fs::write(other.join(".stack/session.json"), legacy.to_string()).unwrap();
    let status = || json_result(&fixture.command_at(&other, &["status", "--json"]).output().unwrap());

    assert_eq!(status()["data"]["session"], Value::Null);
    let index = fixture.session_paths().into_iter().nth(1).unwrap();
    let saved = fs::read(&index).unwrap();
    fs::remove_file(&index).unwrap();
    assert_eq!(status()["error"]["code"], "session_conflict");
    fs::write(&index, saved).unwrap();
    fixture.ok(&["down"]);
    assert_eq!(status()["data"]["session"], Value::Null);
    legacy["launching"] = Value::Bool(true);
    fs::write(other.join(".stack/session.json"), legacy.to_string()).unwrap();
    assert_eq!(status()["error"]["code"], "session_conflict");
}

#[test]
fn a_moved_checkouts_only_record_is_kept_and_named() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    fixture.ok(&["up"]);
    let pid: u32 = fs::read_to_string(fixture.dir.path().join("pf-tracked-pid")).unwrap().trim().parse().unwrap();
    for path in fixture.session_paths().into_iter().skip(1) {
        fs::remove_file(path).unwrap();
    }
    let moved = fixture.dir.path().join("moved");
    fs::rename(fixture.dir.path().join("app"), &moved).unwrap();
    for command in [&["status", "--json"][..], &["down", "--json"]] {
        let result = json_result(&fixture.command_at(&moved, command).output().unwrap());
        assert_eq!(result["error"]["code"], "session_conflict", "{command:?}: {result}");
        assert!(result["error"]["hint"].as_str().unwrap().contains("move the directory back"), "{result}");
    }
    assert!(moved.join(".stack/session.json").exists(), "the last record is kept");
    assert!(pid_alive(pid));
    Command::new("kill").arg(pid.to_string()).status().unwrap();
}

#[test]
fn mcp_restart_rejects_a_malformed_service_list_before_stopping_anything() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    fixture.ok(&["up"]);
    let _ = fs::remove_file(fixture.dir.path().join("sentinel.log"));
    let results = fixture.mcp(
        &[("stack_restart", json!({ "services": "web" })), ("stack_restart", json!({ "services": [123] }))],
        &[],
    );
    for result in &results {
        assert_eq!(result["structuredContent"]["error"]["code"], "usage", "{result}");
    }
    let log = fs::read_to_string(fixture.dir.path().join("sentinel.log")).unwrap_or_default();
    assert!(!log.contains("daemons stop"), "{log}");
    fixture.ok(&["down"]);
}

#[test]
fn watch_compares_modification_times_below_a_second() {
    let fixture = Fixture::with_bundle("[bundle]\nname='test'\n[services.web]\nrun='true'\nwatch=['main.py']\n");
    let file = fixture.dir.path().join("app/main.py");
    fs::write(&file, "before").unwrap();
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    fixture.ok(&["up"]);
    let start = fixture.session()["services"]["web"]["started_at_ms"].as_u64().unwrap();
    let set_mtime = |ms: u64| {
        let file = fs::File::options().write(true).open(&file).unwrap();
        file.set_modified(std::time::UNIX_EPOCH + Duration::from_millis(ms)).unwrap();
    };
    let changed = || json_result(&fixture.ok(&["status", "--json"]))["data"]["checks"][0]["changed_since_start"].clone();
    set_mtime(start - 1);
    assert_eq!(changed(), Value::Null);
    set_mtime(start + 1);
    assert_eq!(changed(), json!(["main.py"]));
    fixture.ok(&["down"]);
}

#[test]
fn a_watch_too_large_to_scan_is_reported_incomplete() {
    let fixture = Fixture::with_bundle("[bundle]\nname='test'\n[services.web]\nrun='true'\nwatch=['wide']\n");
    let wide = fixture.dir.path().join("app/wide");
    fs::create_dir(&wide).unwrap();
    for i in 0..20_010 {
        fs::File::create(wide.join(i.to_string())).unwrap();
    }
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    fixture.ok(&["up"]);
    let start = Instant::now();
    let out = fixture.ok(&["status", "--json"]);
    assert!(start.elapsed() < Duration::from_secs(10));
    assert_eq!(json_result(&out)["data"]["checks"][0]["watch_incomplete"], true);
    fixture.ok(&["down"]);
}

#[test]
fn up_keeps_a_legacy_process_start_time_unknown() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    let up = json_result(&fixture.ok(&["up", "--json"]));
    let pid = up["data"]["checks"][0]["pid"].clone();
    for path in fixture.session_paths() {
        let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        record["services"]["web"].as_object_mut().unwrap().remove("started_at_ms");
        fs::write(path, record.to_string()).unwrap();
    }
    let again = json_result(&fixture.ok(&["up", "--json"]));
    assert_eq!(again["data"]["checks"][0]["pid"], pid);
    assert_eq!(fixture.session()["services"]["web"].get("started_at_ms"), None, "{again}");
    let out = fixture.command(&["logs", "web", "--since-start", "--json"]).output().unwrap();
    assert!(json_result(&out)["error"]["hint"].as_str().unwrap().contains("stack restart"));
    fixture.ok(&["down"]);
}

#[test]
fn exec_with_a_timeout_passes_termination_on_to_the_command() {
    let fixture = Fixture::new();
    let marker = fixture.dir.path().join("child-pid");
    let mut stack = fixture
        .command(&["exec", "--timeout", "60s", "--", "sh", "-c", &format!("echo $$ > {}; exec sleep 60", marker.display())])
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while fs::read_to_string(&marker).map_or(true, |s| s.trim().is_empty()) {
        assert!(Instant::now() < deadline, "command never started");
        thread::sleep(Duration::from_millis(20));
    }
    let child: u32 = fs::read_to_string(&marker).unwrap().trim().parse().unwrap();
    unsafe { libc::kill(stack.id() as i32, libc::SIGTERM) };
    let status = stack.wait().unwrap();
    assert_eq!(status.code(), Some(143), "{status:?}");
    assert!(!pid_alive(child), "command {child} outlived stack");
}

/// A command that records its own PID and a background child's, then waits; `ignore` makes
/// both ignore SIGTERM.
fn tree_script(dir: &Path, ignore: bool) -> String {
    let trap = if ignore { "trap '' TERM; " } else { "" };
    format!("{trap}sleep 60 & echo \"$$ $!\" > {}; wait", dir.join("tree").display())
}

/// The command's and its child's PIDs, once the command wrote them.
fn started_tree(dir: &Path) -> (u32, u32) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(text) = fs::read_to_string(dir.join("tree")) {
            let pids: Vec<u32> = text.split_whitespace().filter_map(|p| p.parse().ok()).collect();
            if let [command, child] = pids[..] {
                return (command, child);
            }
        }
        assert!(Instant::now() < deadline, "command never started");
        thread::sleep(Duration::from_millis(20));
    }
}

/// Fails, naming the prerequisite, unless `perl` runs: the secondary-group and detached workers
/// in these fixtures are Perl one-liners, and without it they never report and the fixture
/// would only say a worker never became ready.
fn require_perl() {
    let ran = Command::new("perl").args(["-MPOSIX", "-e", "exit 0"]).stdin(Stdio::null()).status();
    assert!(
        ran.as_ref().is_ok_and(std::process::ExitStatus::success),
        "this fixture needs perl (with POSIX) on PATH for its secondary-group workers: {ran:?}"
    );
}

/// Whether `pid` is gone within fifteen seconds (an orphan is reaped by its new parent).
fn gone_soon(pid: u32) -> bool {
    let deadline = Instant::now() + Duration::from_secs(15);
    while pid_alive(pid) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    !pid_alive(pid)
}

/// SIGTERM, then a second one after `again` if given, to a stack process; how it ended.
fn terminate(stack: &mut std::process::Child, again: Option<Duration>) -> (std::process::ExitStatus, Duration) {
    let start = Instant::now();
    unsafe { libc::kill(stack.id() as i32, libc::SIGTERM) };
    if let Some(again) = again {
        thread::sleep(again);
        unsafe { libc::kill(stack.id() as i32, libc::SIGTERM) };
    }
    (stack.wait().unwrap(), start.elapsed())
}

#[test]
fn sigterm_to_a_captured_or_attached_exec_stops_the_command_and_its_descendants_only() {
    let fixture = Fixture::new();
    let dir = fixture.dir.path();
    let mut sentinel = Command::new("sleep").arg("60").spawn().unwrap();
    for json in [true, false] {
        let _ = fs::remove_file(dir.join("tree"));
        let script = tree_script(dir, false);
        let args: Vec<&str> = if json { vec!["--json", "exec", "--", "sh", "-c", &script] } else { vec!["exec", "--", "sh", "-c", &script] };
        let mut stack = fixture.command(&args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        let (command, child) = started_tree(dir);
        let (status, _) = terminate(&mut stack, None);
        assert!(gone_soon(command) && gone_soon(child), "json={json}: command {command} or its child {child} outlived stack");
        let mut stdout = String::new();
        std::io::Read::read_to_string(stack.stdout.as_mut().unwrap(), &mut stdout).unwrap();
        if json {
            let result: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout:?}"));
            assert_eq!((result["ok"].clone(), result["data"]["exit_code"].clone(), result["data"]["signal"].clone()), (json!(true), Value::Null, json!(15)), "{result}");
        }
        assert_eq!(status.code(), Some(143), "json={json}: {status:?}");
    }
    assert!(sentinel.try_wait().unwrap().is_none(), "an unrelated process was signalled");
    let _ = sentinel.kill();
    let _ = sentinel.wait();
}

#[test]
fn a_command_ignoring_sigterm_is_killed_with_its_group_at_a_second_signal() {
    let fixture = Fixture::new();
    let dir = fixture.dir.path();
    let script = tree_script(dir, true);
    let mut stack = fixture.command(&["--json", "exec", "--", "sh", "-c", &script]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let (command, child) = started_tree(dir);
    let (_, took) = terminate(&mut stack, Some(Duration::from_millis(300)));
    assert!(took < Duration::from_secs(9), "{took:?}: a second signal must not wait out the grace period");
    assert!(gone_soon(command) && gone_soon(child), "command {command} or child {child} survived");
}

#[test]
fn sigterm_to_the_mcp_server_stops_a_running_command_answers_and_ends_the_server() {
    let fixture = Fixture::new();
    let dir = fixture.dir.path();
    let script = tree_script(dir, false);
    let mut server = fixture.command(&["mcp"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let call = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"stack_exec","arguments":{"command":["sh","-c",script],"dir":dir.join("app")}}});
    use std::io::Write;
    let mut input = server.stdin.take().unwrap();
    writeln!(input, "{call}").unwrap();
    let (command, child) = started_tree(dir);
    let (status, _) = terminate(&mut server, None);
    assert_eq!(status.code(), Some(143), "{status:?}");
    assert!(gone_soon(command) && gone_soon(child), "command {command} or child {child} outlived the server");
    let mut stdout = String::new();
    std::io::Read::read_to_string(server.stdout.as_mut().unwrap(), &mut stdout).unwrap();
    let response: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| panic!("{e}: {stdout:?}"));
    assert_eq!(response["result"]["structuredContent"]["data"]["exit_code"], Value::Null, "{response}");
    drop(input);
}

struct ReleaseOnDrop(std::path::PathBuf);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        let _ = fs::write(&self.0, "go\n");
    }
}

#[test]
fn sigterm_to_timed_json_or_mcp_exec_sweeps_a_secondary_group_worker() {
    require_perl();
    let fixture = Fixture::new();
    let dir = fixture.dir.path();
    let script_for = |tag: &str| {
        let moved = dir.join(format!("moved-{tag}"));
        let left = dir.join(format!("left-{tag}"));
        let check = dir.join(format!("check-{tag}"));
        let release_left = dir.join(format!("release-left-{tag}"));
        let done = dir.join(format!("done-{tag}"));
        format!(
            r#"perl -e 'setpgrp(0, 0); $SIG{{TERM}} = "IGNORE"; open my $f, ">", "$ARGV[0].tmp" or die; print $f "$$ ", getpgrp(0), " $ARGV[1]\n"; close $f; rename "$ARGV[0].tmp", $ARGV[0]; my $end = time + 60; while (time < $end) {{ if (-e $ARGV[2]) {{ open my $d, ">", $ARGV[3] or die; print $d "done\n"; close $d; last; }} select undef, undef, undef, 0.02; }}' {} "$$" {} {} >/dev/null 2>&1 &
perl -MPOSIX -e 'setsid(); open my $f, ">", "$ARGV[0].tmp" or die; print $f "$$ ", getpgrp(0), " $ARGV[1]\n"; close $f; rename "$ARGV[0].tmp", $ARGV[0]; my $end = time + 60; while (!-e $ARGV[2] && time < $end) {{ select undef, undef, undef, 0.02; }}' {} "$$" {} >/dev/null 2>&1 &
until [ -s {} ] && [ -s {} ]; do sleep 0.05; done
exec sleep 60"#,
            moved.display(),
            check.display(),
            done.display(),
            left.display(),
            release_left.display(),
            moved.display(),
            left.display(),
        )
    };
    let _release_guards = ["plain", "json", "mcp"].map(|tag| {
        [ReleaseOnDrop(dir.join(format!("check-{tag}"))), ReleaseOnDrop(dir.join(format!("release-left-{tag}")))]
    });
    let wait_triple = |path: &Path| -> (u32, u32, u32) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(raw) = fs::read_to_string(path) {
                let nums: Vec<u32> = raw.split_whitespace().filter_map(|s| s.parse::<u32>().ok()).collect();
                if nums.len() == 3 {
                    return (nums[0], nums[1], nums[2]);
                }
            }
            assert!(Instant::now() < deadline, "never wrote pid/pgid/sid to {}", path.display());
            thread::sleep(Duration::from_millis(20));
        }
    };
    let assert_membership = |tag: &str, moved: (u32, u32, u32), left: (u32, u32, u32)| {
        assert_eq!(moved.1, moved.0, "{tag}: moved worker did not enter its own process group: {moved:?}");
        assert_ne!(moved.1, moved.2, "{tag}: moved worker stayed in leader's primary group: {moved:?}");
        assert_eq!(stack::procinfo::session(moved.0), Some(moved.2), "{tag}: moved worker not in leader's session");
        assert_eq!(left.1, left.0, "{tag}: detached worker did not lead its own group: {left:?}");
        assert_eq!(stack::procinfo::session(left.0), Some(left.0), "{tag}: detached worker did not lead its own session");
        assert_ne!(left.0, moved.2, "{tag}: detached worker stayed in leader's session");
    };
    for (tag, args) in [
        ("plain", vec!["exec", "--timeout", "60s", "--", "sh", "-c"]),
        ("json", vec!["--json", "exec", "--timeout", "60s", "--", "sh", "-c"]),
    ] {
        let script = script_for(tag);
        let mut full_args = args;
        full_args.push(&script);
        let mut stack = fixture.command(&full_args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        let moved_info = wait_triple(&dir.join(format!("moved-{tag}")));
        let left_info = wait_triple(&dir.join(format!("left-{tag}")));
        assert_membership(tag, moved_info, left_info);
        let (moved, left) = (moved_info.0, left_info.0);
        let (status, _) = terminate(&mut stack, None);
        let moved_gone = gone_soon(moved);
        let left_alive = pid_alive(left);
        fs::write(dir.join(format!("check-{tag}")), "go\n").unwrap();
        fs::write(dir.join(format!("release-left-{tag}")), "go\n").unwrap();
        if !moved_gone {
            thread::sleep(Duration::from_millis(150));
        }
        assert_eq!(status.code(), Some(143), "{tag}: {status:?}");
        assert!(moved_gone, "{tag}: secondary-group worker {moved} survived forwarded SIGTERM");
        assert!(left_alive, "{tag}: setsid worker {left} was killed");
        assert!(gone_soon(left), "{tag}: detached worker {left} missed the release");
        assert!(!dir.join(format!("done-{tag}")).exists(), "{tag}: secondary-group worker finished its work");
        if tag == "json" {
            let mut stdout = String::new();
            std::io::Read::read_to_string(stack.stdout.as_mut().unwrap(), &mut stdout).unwrap();
            let result: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout:?}"));
            assert_eq!((result["ok"].clone(), result["data"]["exit_code"].clone(), result["data"]["signal"].clone()), (json!(true), Value::Null, json!(15)), "{result}");
        }
    }
    let script = script_for("mcp");
    let mut server = fixture.command(&["mcp"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let call = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"stack_exec","arguments":{"command":["sh","-c",script],"dir":dir.join("app")}}});
    use std::io::Write;
    let mut input = server.stdin.take().unwrap();
    writeln!(input, "{call}").unwrap();
    let moved_info = wait_triple(&dir.join("moved-mcp"));
    let left_info = wait_triple(&dir.join("left-mcp"));
    assert_membership("mcp", moved_info, left_info);
    let (moved, left) = (moved_info.0, left_info.0);
    let (status, _) = terminate(&mut server, None);
    let moved_gone = gone_soon(moved);
    let left_alive = pid_alive(left);
    fs::write(dir.join("check-mcp"), "go\n").unwrap();
    fs::write(dir.join("release-left-mcp"), "go\n").unwrap();
    if !moved_gone {
        thread::sleep(Duration::from_millis(150));
    }
    assert_eq!(status.code(), Some(143), "mcp: {status:?}");
    assert!(moved_gone, "mcp: secondary-group worker {moved} survived forwarded SIGTERM");
    assert!(left_alive, "mcp: setsid worker {left} was killed");
    assert!(gone_soon(left), "mcp: detached worker {left} missed the release");
    assert!(!dir.join("done-mcp").exists(), "mcp: secondary-group worker finished its work");
    let mut stdout = String::new();
    std::io::Read::read_to_string(server.stdout.as_mut().unwrap(), &mut stdout).unwrap();
    let response: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| panic!("{e}: {stdout:?}"));
    assert_eq!(response["result"]["structuredContent"]["data"]["exit_code"], Value::Null, "{response}");
    assert_eq!(response["result"]["structuredContent"]["data"]["signal"], json!(15), "{response}");
    drop(input);
}

#[test]
fn mcp_sigterm_during_provider_overlap_sweeps_user_command_secondary_worker() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::ExitStatusExt;
    require_perl();

    let fixture = Fixture::new();
    let dir = fixture.dir.path();
    let exec_dir = dir.join("app");
    let doctor_dir = dir.join("doctor-app");
    fs::create_dir_all(&doctor_dir).unwrap();
    fs::write(doctor_dir.join("stack.toml"), "# empty checkout\n").unwrap();
    let compile_doctor = fixture.command_at(&doctor_dir, &["compile"]).output().unwrap();
    assert!(compile_doctor.status.success(), "{}", String::from_utf8_lossy(&compile_doctor.stderr));

    let bin_dir = dir.join("fake-bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let provider_ready = dir.join("provider-ready");
    let fake_stack = bin_dir.join("stack");
    let moved_file = dir.join("moved");
    let release_file = dir.join("release");
    let marker_file = dir.join("marker");
    let _release_guard = ReleaseOnDrop(release_file.clone());
    fs::write(
        &fake_stack,
        format!(
            "#!/bin/sh\n[ \"$1\" = \"--version\" ] || exit 2\nprintf 'ready\\n' > \"$STACK_TEST_PROVIDER_READY\"\ni=0\nwhile [ ! -e \"{}\" ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done\n",
            release_file.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_stack, fs::Permissions::from_mode(0o755)).unwrap();
    let script = format!(
        r#"perl -e '
            setpgrp(0, 0);
            $SIG{{TERM}} = "IGNORE";
            open my $f, ">", "{moved}.tmp" or die;
            print $f "$$ ", getpgrp(0), " $ARGV[0]\n";
            close $f;
            rename "{moved}.tmp", "{moved}";
            my $deadline = time() + 60;
            while (!-e "{release}" && time() < $deadline) {{ select(undef, undef, undef, 0.02); }}
            if (-e "{release}") {{
                open my $m, ">", "{marker}" or die;
                print $m "wrote\n";
                close $m;
            }}
        ' "$$" </dev/null >/dev/null 2>&1 &
        until [ -s "{moved}" ]; do sleep 0.02; done
        exec sleep 30"#,
        moved = moved_file.display(),
        release = release_file.display(),
        marker = marker_file.display(),
    );

    let mut cmd = fixture.command(&["mcp"]);
    let path_env = format!(
        "{}:{}:{}",
        bin_dir.display(),
        dir.join("bin").display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut server = cmd
        .env("PATH", path_env)
        .env("STACK_TEST_PROVIDER_READY", &provider_ready)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut input = server.stdin.take().unwrap();
    let call_exec = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "stack_exec",
            "arguments": {
                "dir": exec_dir,
                "timeout_secs": 30,
                "command": ["sh", "-c", script],
            }
        }
    });
    writeln!(input, "{call_exec}").unwrap();
    input.flush().unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    while !moved_file.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    let line = fs::read_to_string(&moved_file).expect("secondary-group worker never became ready");
    let nums: Vec<u32> = line.split_whitespace().map(|s| s.parse().unwrap()).collect();
    assert_eq!(nums.len(), 3, "{line:?}");
    let (worker_pid, worker_pgid, leader_sid) = (nums[0], nums[1], nums[2]);
    assert_eq!(worker_pgid, worker_pid, "worker must lead its own secondary group");
    assert_ne!(worker_pgid, leader_sid, "worker must be outside leader's primary group");
    assert_eq!(stack::procinfo::session(worker_pid), Some(leader_sid));

    let call_doctor = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "stack_doctor",
            "arguments": { "dir": doctor_dir }
        }
    });
    writeln!(input, "{call_doctor}").unwrap();
    input.flush().unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    while !provider_ready.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(provider_ready.exists(), "overlapping stack_doctor provider call never became ready");

    unsafe { libc::kill(server.id() as libc::pid_t, libc::SIGTERM) };
    let wait_deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = server.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < wait_deadline, "MCP server did not terminate on SIGTERM");
        thread::sleep(Duration::from_millis(20));
    };

    let worker_gone = {
        let end = Instant::now() + Duration::from_secs(2);
        while stack::procinfo::liveness(worker_pid) != stack::procinfo::Liveness::Gone && Instant::now() < end {
            thread::sleep(Duration::from_millis(20));
        }
        stack::procinfo::liveness(worker_pid) == stack::procinfo::Liveness::Gone
    };
    fs::write(&release_file, "go\n").unwrap();
    if !worker_gone {
        thread::sleep(Duration::from_millis(150));
    }
    let marker_written = marker_file.exists();

    assert_eq!(status.signal(), Some(libc::SIGTERM), "server must preserve SIGTERM termination: {status:?}");
    assert!(worker_gone, "secondary-group worker {worker_pid} survived overlapping provider SIGTERM in MCP");
    assert!(!marker_written, "secondary-group worker {worker_pid} wrote marker after MCP server exit");
    drop(input);
}

#[test]
fn exec_with_timeout_succeeds_when_stack_inherits_ignored_sigchld() {
    use std::os::unix::process::CommandExt;
    let fixture = Fixture::new();
    let mut cmd = fixture.command(&["--json", "exec", "--timeout", "10s", "--", "sh", "-c", "echo ok"]);
    unsafe {
        cmd.pre_exec(|| {
            libc::signal(libc::SIGCHLD, libc::SIG_IGN);
            Ok(())
        });
    }
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let result = json_result(&out);
    assert_eq!((result["ok"].clone(), result["data"]["exit_code"].clone(), result["data"]["stdout"].clone()), (json!(true), json!(0), json!("ok\n")), "{result}");
}

/// Plain untimed `stack exec` attached to a TTY does not forward SIGHUP or SIGINT (the terminal
/// foreground job receives those directly). Sending SIGHUP or SIGINT to Stack must take the
/// immediate default signal action.
#[test]
fn attached_tty_exec_takes_immediate_default_action_on_sighup_and_sigint() {
    use std::ffi::CStr;
    use std::io::Read;
    use std::os::fd::FromRawFd;
    use std::os::unix::process::ExitStatusExt;

    let fixture = Fixture::new();
    let dir = fixture.dir.path();
    for (label, sig) in [("sighup", libc::SIGHUP), ("sigint", libc::SIGINT)] {
        let ready = dir.join(format!("ready-{label}"));
        let release = dir.join(format!("release-{label}"));
        let _release_guard = ReleaseOnDrop(release.clone());

        let (master_fd, slave_fd) = unsafe {
            let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
            assert!(master >= 0, "{label}: posix_openpt failed: {}", std::io::Error::last_os_error());
            assert_eq!(libc::grantpt(master), 0, "{label}: grantpt failed: {}", std::io::Error::last_os_error());
            assert_eq!(libc::unlockpt(master), 0, "{label}: unlockpt failed: {}", std::io::Error::last_os_error());
            let flags = libc::fcntl(master, libc::F_GETFL);
            assert!(flags >= 0);
            assert_eq!(libc::fcntl(master, libc::F_SETFL, flags | libc::O_NONBLOCK), 0);
            let name_ptr = libc::ptsname(master);
            assert!(!name_ptr.is_null(), "{label}: ptsname failed");
            let name = CStr::from_ptr(name_ptr).to_owned();
            let slave = libc::open(name.as_ptr(), libc::O_RDWR | libc::O_NOCTTY);
            assert!(slave >= 0, "{label}: open({name:?}) failed: {}", std::io::Error::last_os_error());
            (master, slave)
        };
        let mut master_file = unsafe { fs::File::from_raw_fd(master_fd) };
        let slave_in = unsafe { fs::File::from_raw_fd(slave_fd) };
        let slave_out = slave_in.try_clone().unwrap();
        let slave_err = slave_in.try_clone().unwrap();

        let script = format!(
            r#"trap '' HUP INT; printf 'ready\n' >"{ready}.tmp" && mv "{ready}.tmp" "{ready}"; i=0; while [ ! -e "{release}" ] && [ $i -lt 300 ]; do sleep 0.05; i=$((i+1)); done"#,
            ready = ready.display(),
            release = release.display(),
        );
        let mut cmd = fixture.command(&["exec", "--", "sh", "-c", &script]);
        cmd.stdin(Stdio::from(slave_in))
            .stdout(Stdio::from(slave_out))
            .stderr(Stdio::from(slave_err));
        unsafe {
            use std::os::unix::process::CommandExt;
            cmd.pre_exec(|| {
                libc::signal(libc::SIGHUP, libc::SIG_DFL);
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                libc::signal(libc::SIGTERM, libc::SIG_DFL);
                Ok(())
            });
        }
        let mut child = cmd.spawn().unwrap();
        drop(cmd);

        let start_ready = Instant::now();
        while !ready.exists() && start_ready.elapsed() < Duration::from_secs(10) {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(ready.exists(), "{label}: attached child never became ready");

        let sent = Instant::now();
        unsafe { libc::kill(child.id() as libc::pid_t, sig) };
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if sent.elapsed() >= Duration::from_secs(8) {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            thread::sleep(Duration::from_millis(20));
        };
        let elapsed = sent.elapsed();
        let _ = fs::write(&release, "go\n");
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            match master_file.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        let output = String::from_utf8_lossy(&buf).into_owned();
        let status = status.unwrap_or_else(|| {
            panic!("{label}: attached TTY `stack exec` deferred past 8s instead of taking immediate default action\npty:\n{output}")
        });
        assert_eq!(
            (status.code(), status.signal()),
            (None, Some(sig)),
            "{label}: must terminate immediately by signal {sig} (elapsed {elapsed:?})\npty:\n{output}"
        );
        assert!(
            !output.contains("shutdown limit elapsed"),
            "{label}: must not emit deferred-shutdown warning\npty:\n{output}"
        );
    }
}

#[test]
fn down_before_any_up_in_a_checkout_without_its_generated_configuration_confirms_nothing_runs() {
    let fixture = Fixture::with_bundle(WEB);
    let app = fixture.dir.path().join("app");
    let out = fixture.command(&["--json", "down"]).output().unwrap();
    let result = json_result(&out);
    assert!(out.status.success(), "{result}");
    assert_eq!((result["ok"].clone(), result["data"]["confirmed"].clone()), (json!(true), json!(true)), "{result}");
    assert!(!app.join(".config").exists(), "Stack's supervisor needs no generated configuration to stop anything");

    let other = fixture.dir.path().join("other");
    fs::create_dir(&other).unwrap();
    fs::copy(app.join("stack.toml"), other.join("stack.toml")).unwrap();
    fs::copy(app.join("stack.lock"), other.join("stack.lock")).unwrap();
    let out = fixture.command_at(&other, &["--json", "down"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
    assert!(!other.join(".config").exists());
    let ports = fs::read_to_string(fixture.dir.path().join("state/ports.json")).unwrap();
    assert!(!ports.contains(other.to_str().unwrap()), "{ports}");
}

#[test]
fn adding_or_editing_a_task_keeps_the_running_session_current() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    let up = json_result(&fixture.ok(&["up", "--json"]));
    let session = up["data"]["session"]["id"].clone();
    for tasks in ["[tasks.probe]\nrun='echo one'\n", "[tasks.probe]\nrun='echo two'\n[tasks.more]\nrun='true'\nservices=['web']\n"] {
        fs::write(fixture.dir.path().join("app/stack.toml"), format!("[[use]]\nbundle='path:../bundle'\n{tasks}")).unwrap();
        fixture.ok(&["compile"]);
        let status = json_result(&fixture.command(&["status", "--json"]).output().unwrap());
        assert_eq!((status["data"]["healthy"].clone(), status["data"]["stale"].clone()), (json!(true), json!(false)), "{tasks}: {status}");
        let exec = json_result(&fixture.command(&["--json", "exec", "--require-all", "--", "true"]).output().unwrap());
        assert_eq!(exec["data"]["exit_code"], 0, "{tasks}: {exec}");
        let again = json_result(&fixture.ok(&["up", "--json"]));
        assert_eq!(again["data"]["session"]["id"], session, "{tasks}: the same generation keeps running: {again}");
        assert!(!again["data"]["steps"].as_array().unwrap().iter().any(|s| s["step"] == "stop_previous"), "{again}");
    }
    fs::write(fixture.dir.path().join("app/stack.toml"), "[[use]]\nbundle='path:../bundle'\n[env]\nMODE='changed'\n").unwrap();
    fixture.ok(&["compile"]);
    let status = json_result(&fixture.command(&["status", "--json"]).output().unwrap());
    assert_eq!(status["data"]["stale"], true, "{status}");
    fixture.ok(&["down"]);
}

#[test]
fn restart_refuses_a_session_started_from_another_configuration() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    fixture.ok(&["up"]);
    fs::write(
        fixture.dir.path().join("app/stack.toml"),
        "[[use]]\nbundle='path:../bundle'\n[env]\nMODE='changed'\n",
    )
    .unwrap();
    let inspect = json_result(&fixture.ok(&["inspect", "--json"]));
    assert!(inspect["data"]["warnings"].to_string().contains("different configuration"), "{inspect}");
    let out = fixture.command(&["restart", "--json"]).output().unwrap();
    assert_eq!(json_result(&out)["error"]["code"], "session_stale");
    fixture.ok(&["down"]);
}

#[test]
fn inspect_lists_custom_services() {
    let fixture = Fixture::with_bundle(WEB);
    let out = fixture.ok(&["inspect"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("service web (custom, bundle:test)"));
}

#[test]
fn argument_errors_honour_json() {
    let fixture = Fixture::new();
    for args in [
        &["--json", "up", "--owner-pid", "0"][..],
        &["--json", "no-such-command"],
        &["exec", "--json"],
        &["--json", "exec", "--timeout", "1ms", "--", "true"],
        &["--json", "up", "--ttl", "banana"],
        &["--json", "up", "--timeout", "0"],
    ] {
        let out = fixture.command(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let result: Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{args:?}: {e}: {}", String::from_utf8_lossy(&out.stdout)));
        assert_eq!(result["error"]["code"], "usage", "{args:?}");
        assert!(result["error"]["hint"].as_str().is_some_and(|h| !h.is_empty()), "{args:?}: {result}");
    }
    let out = fixture.command(&["--json", "mv"]).output().unwrap();
    let error = &json_result(&out)["error"];
    assert_eq!(error["message"], "the following required arguments were not provided: <OLD> <NEW>", "{error}");
    assert!(error["hint"].as_str().unwrap().contains("usage: stack mv <OLD> <NEW>"), "{error}");
    let mcp = fixture.mcp(&[("stack_up", json!({ "ttl": "banana" })), ("stack_exec", json!({ "command": ["true"], "timeout_secs": 0, "require": ["nope"], "require_all": true }))], &[]);
    for result in &mcp {
        let error = &result["structuredContent"]["error"];
        assert_eq!(error["code"], "usage", "{result}");
        assert!(error["hint"].as_str().is_some_and(|h| !h.is_empty()), "{result}");
    }
    let out = fixture.command(&["exec", "--bogus", "--", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
}

#[test]
fn a_failed_start_keeps_ownership_even_after_the_service_is_removed() {
    let fixture = Fixture::with_bundle("[bundle]\nname='test'\n[services.web]\nrun='exit 3'\n");
    let out = fixture.command(&["up", "--json"]).output().unwrap();
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["error"]["code"], "start_failed", "{result}");
    assert_eq!(result["error"]["details"][0]["exit"], "exit code 3", "{result}");
    assert_eq!(fixture.session()["launching"], true, "the launch stays recorded");

    let status: Value = serde_json::from_slice(&fixture.command(&["status", "--json"]).output().unwrap().stdout).unwrap();
    assert_eq!(status["data"]["checks"][0]["ready"], false);

    fs::write(fixture.dir.path().join("bundle/bundle.toml"), "[bundle]\nname='test'\n").unwrap();
    fixture.ok(&["compile"]);
    let down = json_result(&fixture.ok(&["down", "--json"]));
    assert_eq!(down["data"]["confirmed"], true, "{down}");
    assert!(fixture.session_paths().iter().all(|p| !p.exists() || p.is_dir()));
}

#[test]
fn a_failed_start_reports_the_services_error_without_the_supervisors_animation() {
    let run = r#"printf 'Traceback (most recent call last):\n  File "/p/server.py", line 2, in <module>\nRuntimeError: bad edit\n' >&2; exit 1"#;
    let fixture = Fixture::with_bundle(&format!("[bundle]\nname='test'\n[services.web]\nrun='''{run}'''\n"));
    let out = fixture.command(&["up", "--json"]).output().unwrap();
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["error"]["code"], "start_failed", "{result}");
    assert_eq!(result["error"]["message"], "web exited while starting (exit code 1)", "{result}");
    assert_eq!(
        result["error"]["details"][0]["output"],
        "Traceback (most recent call last):\n  File \"/p/server.py\", line 2, in <module>\nRuntimeError: bad edit",
        "{result}"
    );
    let logs = json_result(&fixture.ok(&["logs", "web", "--json"]));
    assert_eq!(logs["data"]["lines"][2], "RuntimeError: bad edit", "{logs}");
    fixture.ok(&["down"]);
}

#[test]
fn non_unicode_arguments_never_crash_usage_errors() {
    use std::os::unix::ffi::OsStrExt;
    let fixture = Fixture::new();
    let out = fixture
        .command(&[])
        .arg(std::ffi::OsStr::from_bytes(b"--invalid-\xff"))
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(serde_json::from_slice::<Value>(&out.stdout).unwrap()["error"]["code"], "usage");
}

#[test]
fn startup_time_does_not_consume_the_idle_ttl() {
    let fixture = Fixture::with_bundle("[bundle]\nname='test'\n[services.web]\nrun='true'\n");
    let inspect: Value = serde_json::from_slice(&fixture.ok(&["inspect", "--json"]).stdout).unwrap();
    let port = inspect["data"]["ports"]["web"].as_u64().unwrap() as u16;
    fixture.sleepers();
    let up = fixture.command(&["up", "--ttl", "1h", "--json"]).stdout(Stdio::piped()).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !fixture.dir.path().join("started").exists() {
        assert!(Instant::now() < deadline, "provider start never ran");
        thread::sleep(Duration::from_millis(10));
    }
    let asked = unix_now();
    wait_until("the startup took two seconds", || unix_now() >= asked + 2, String::new);
    let _listener = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    let out = up.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
    let renewed = fixture.session()["lease"]["renewed_at"].as_u64().unwrap();
    assert!(renewed >= asked + 2, "asked to start at {asked}, the lease counts from {renewed}");
}

/// A TCP "service" whose answer the test controls: each connection gets the current reply
/// after the current delay, then is closed.
struct Responder {
    reply: std::sync::Arc<std::sync::Mutex<(Vec<u8>, Duration)>>,
}

impl Responder {
    fn start(port: u16) -> Self {
        let listener = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
        let reply = std::sync::Arc::new(std::sync::Mutex::new((Vec::new(), Duration::ZERO)));
        let shared = reply.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let (bytes, delay) = shared.lock().unwrap().clone();
                thread::spawn(move || {
                    use std::io::Write;
                    thread::sleep(delay);
                    let _ = stream.write_all(&bytes);
                });
            }
        });
        Self { reply }
    }

    fn set(&self, bytes: impl Into<Vec<u8>>, delay: Duration) {
        *self.reply.lock().unwrap() = (bytes.into(), delay);
    }
}

const PROBED_WEB: &str = r#"[bundle]
name='test'
[services.web]
run='true'
[services.web.identity]
command = 'python3 {{bundle_dir}}/probe.py & echo $! >> "$REVIEW_FIXTURE/probe-pids"; wait $!'
timeout = '4s'
[tasks.check]
run = "true"
"#;

const PROBE_PY: &str = r#"import os, socket, sys
s = socket.create_connection(("127.0.0.1", int(os.environ["WEB_PORT"])), timeout=30)
data = b""
while True:
    chunk = s.recv(65536)
    if not chunk:
        break
    data += chunk
sys.stdout.write(data.decode("utf-8", "replace"))
assert "STACK_IDENTITY_WEB" not in os.environ
"#;

fn web_status(fixture: &Fixture) -> Value {
    let out = fixture.command(&["status", "--json"]).output().unwrap();
    serde_json::from_slice::<Value>(&out.stdout).unwrap()["data"]["checks"][0].clone()
}

#[test]
fn identity_probes_accept_only_this_checkouts_instance() {
    let fixture = Fixture::with_bundle(PROBED_WEB);
    fs::write(fixture.dir.path().join("bundle/probe.py"), PROBE_PY).unwrap();
    fixture.ok(&["compile"]);
    let inspect: Value = serde_json::from_slice(&fixture.ok(&["inspect", "--json"]).stdout).unwrap();
    let port = inspect["data"]["ports"]["web"].as_u64().unwrap() as u16;
    let token = compiled_env(&fixture)["STACK_IDENTITY_WEB"].as_str().unwrap().to_string();
    assert!(token.starts_with("stack-") && token.len() > 30, "{token}");
    fixture.sleepers();

    let up = fixture.command(&["up", "--json"]).stdout(Stdio::piped()).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !fixture.dir.path().join("started").exists() {
        assert!(Instant::now() < deadline, "provider start never ran");
        thread::sleep(Duration::from_millis(10));
    }
    let responder = Responder::start(port);
    responder.set(token.clone(), Duration::ZERO);
    let out = up.wait_with_output().unwrap();
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["data"]["checks"][0]["identity"], "instance", "{result}");
    fixture.ok(&["exec", "--require", "web", "--", "true"]);

    let pids = fixture.dir.path().join("probe-pids");
    for args in [&["exec", "--up", "--", "true"][..], &["run", "--up", "check"], &["exec", "--up", "--install", "--", "true"]] {
        fs::write(&pids, "").unwrap();
        fixture.ok(args);
        assert_eq!(fs::read_to_string(&pids).unwrap().lines().count(), 1, "{args:?}");
    }

    let refused = |reply: Vec<u8>, delay: Duration, reason: &str| {
        responder.set(reply, delay);
        let start = Instant::now();
        let check = web_status(&fixture);
        assert!(start.elapsed() < Duration::from_secs(15), "probe was not bounded: {:?}", start.elapsed());
        assert_eq!(check["ready"], false, "{check}");
        assert!(check["reason"].as_str().unwrap().contains(reason), "{reason}: {check}");
        let out = fixture.command(&["exec", "--json", "--require", "web", "--", "true"]).output().unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&out.stdout).unwrap()["error"]["code"], "service_unavailable");
        let out = fixture.ok(&["exec", "--", "sh", "-c", PRINT_ENDPOINTS]);
        assert_eq!(printed(&String::from_utf8_lossy(&out.stdout))["STACK_UNVERIFIED"], "web");
    };
    refused(b"stack-0123456789abcdef0123456789abcdef".to_vec(), Duration::ZERO, "reached a different instance");
    refused(Vec::new(), Duration::ZERO, "printed no identity");
    refused(format!("{token}\nextra").into_bytes(), Duration::ZERO, "reached a different instance");
    refused(format!("prefix {token}").into_bytes(), Duration::ZERO, "reached a different instance");
    let mut flood = vec![b'a'; 200_000];
    flood.extend_from_slice(token.as_bytes());
    refused(flood, Duration::ZERO, "more than 4096 bytes");
    let _ = fs::remove_file(fixture.dir.path().join("probe-pids"));
    refused(token.clone().into_bytes(), Duration::from_secs(20), "did not answer within 4s");
    let pids = fs::read_to_string(fixture.dir.path().join("probe-pids")).unwrap();
    for pid in pids.split_whitespace() {
        assert!(gone_soon(pid.parse().unwrap()), "probe descendant {pid} survived its deadline");
    }

    responder.set(token.clone(), Duration::ZERO);
    assert_eq!(web_status(&fixture)["identity"], "instance");

    fs::remove_file(fixture.dir.path().join("state/identities.json")).unwrap();
    fixture.ok(&["compile"]);
    assert_ne!(compiled_env(&fixture)["STACK_IDENTITY_WEB"].as_str().unwrap(), token);
    let out = fixture.command(&["status", "--json"]).output().unwrap();
    let status: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(status["data"]["stale"], true, "{status}");
    assert_eq!(status["data"]["checks"][0]["ready"], false);
}

#[test]
fn services_without_probes_stay_liveness_only() {
    let fixture = Fixture::with_bundle("[bundle]\nname='test'\n[services.web]\nrun='true'\n");
    let inspect: Value = serde_json::from_slice(&fixture.ok(&["inspect", "--json"]).stdout).unwrap();
    let port = inspect["data"]["ports"]["web"].as_u64().unwrap() as u16;
    let config = compiled_env(&fixture).keys().cloned().collect::<Vec<_>>().join("\n");
    assert!(!config.contains("STACK_IDENTITY"), "{config}");
    fixture.sleepers();
    let up = fixture.command(&["up", "--json"]).stdout(Stdio::piped()).spawn().unwrap();
    while !fixture.dir.path().join("started").exists() {
        thread::sleep(Duration::from_millis(10));
    }
    let _listener = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    let result: Value = serde_json::from_slice(&up.wait_with_output().unwrap().stdout).unwrap();
    assert_eq!(result["data"]["checks"][0]["identity"], "liveness", "{result}");
}

/// A detached process standing in for a supervised service. Its parent exits at once, so it is
/// reaped as soon as it is killed and its PID reads as gone; it is killed when dropped.
struct Detached(u32);

impl Detached {
    fn spawn() -> Self {
        let out = Command::new("sh").args(["-c", "sleep 300 >/dev/null 2>&1 & echo $!"]).output().unwrap();
        Self(String::from_utf8_lossy(&out.stdout).trim().parse().unwrap())
    }

    fn alive(&self) -> bool {
        alive(self.0)
    }
}

impl Drop for Detached {
    fn drop(&mut self) {
        let _ = Command::new("kill").arg(self.0.to_string()).stderr(Stdio::null()).status();
        gone_soon(self.0);
    }
}

fn alive(pid: u32) -> bool {
    Command::new("kill").args(["-0", &pid.to_string()]).stderr(Stdio::null()).status().unwrap().success()
}

const WEB: &str = "[bundle]\nname='test'\n[services.web]\nrun='true'\n";

struct Running {
    service: Detached,
    port: u16,
    listener: Option<std::net::TcpListener>,
}

impl Fixture {
    /// A session of one service as Stack's own supervisor left it when it died: a native `up`
    /// of a listening service (see [`supervise_listener`]) gives the record its digests and
    /// directory identity and is stopped, then the record and the supervisor's state are
    /// rewritten to name a detached process as the service (its pid and start time), and the
    /// service's port is held by a listener of the test's.
    fn start_web(&self, up_args: &[&str]) -> Running {
        let port = assigned_port(self, "web");
        supervise_listener(self, port);
        let mut args = vec!["up", "--json"];
        args.extend_from_slice(up_args);
        let up = self.command(&args).output().unwrap();
        assert!(up.status.success(), "{}", String::from_utf8_lossy(&up.stdout));
        let index = fs::read_dir(self.dir.path().join("state/sessions")).unwrap().next().unwrap().unwrap().path();
        let mut session: Value = serde_json::from_slice(&fs::read(&index).unwrap()).unwrap();
        self.ok(&["down"]);
        let service = Detached::spawn();
        session["services"]["web"]["pid"] = json!(service.0);
        for path in [index, self.dir.path().join("app/.stack/session.json")] {
            fs::write(path, session.to_string()).unwrap();
        }
        self.supervisor_tracks(service.0, port);
        let listener = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
        Running { service, port, listener: Some(listener) }
    }

    /// What the supervisor says it tracks under the recorded id, and what `stop` kills. On the
    /// supervisor gone.
    fn supervisor_tracks(&self, pid: u32, port: u16) {
        let started = stack::procinfo::process(pid).unwrap().started;
        let state = json!({ "supervisor": null, "applied": 1, "services": { "web": { "status": "running", "process": { "pid": pid, "started": started, "boot": stack::procinfo::boot_id() }, "port": port, "stop_signal": 15 } } });
        fs::create_dir_all(self.supervisor_dir()).unwrap();
        fs::write(self.supervisor_dir().join("state.json"), state.to_string()).unwrap();
    }

    /// Machine-wide gc, run from outside the project.
    fn gc(&self, extra: &[&str]) -> (bool, Value) {
        let mut args = vec!["gc", "--json"];
        args.extend_from_slice(extra);
        let out = self.command_at(self.dir.path(), &args).output().unwrap();
        (out.status.success(), serde_json::from_slice(&out.stdout).unwrap_or(Value::Null))
    }

    fn index_files(&self) -> usize {
        fs::read_dir(self.dir.path().join("state/sessions")).map_or(0, |d| d.count())
    }

    /// Make the bundle's `run='true'` services processes that run until stopped without
    /// listening (see [`SLEEPER`]): the test then stands in for what they serve, binding their
    /// ports once `started` exists. Compiles again; ports are kept.
    fn sleepers(&self) {
        let path = self.dir.path().join("bundle/bundle.toml");
        let bundle = fs::read_to_string(&path).unwrap();
        fs::write(&path, bundle.replace("run='true'", &format!("run='''{SLEEPER}'''"))).unwrap();
        self.ok(&["compile"]);
    }

    /// Switch web to a pinned PostgreSQL release while keeping its port.
    fn postgres_web(&self) -> u16 {
        lock_tools(self, &[postgres_release_pin("web", "17.12", "17", &[])]);

        let path = self.dir.path().join("bundle/bundle.toml");
        let bundle = fs::read_to_string(&path).unwrap();
        fs::write(&path, bundle.replace("[services.web]\nrun='true'", "[services.web]\npreset='postgres'\nversion='17'")).unwrap();
        self.ok(&["compile"]);
        assigned_port(self, "web")
    }

    /// `web`'s data directory as an earlier Stack left it for this checkout before markers
    /// existed, initialised for Postgres 17, where Stack keeps it, its version marker Stack's
    /// own (`.stack-daemon-version`). (Data where Stack 0.1.x's presets kept it is
    /// [`Fixture::legacy_data`], refused, see `tests/native_presets.rs`.)
    fn earlier_data(&self) -> std::path::PathBuf {
        let data = stack::supervisor::new_data_dir(&self.dir.path().join("state"), &self.dir.path().join("app").canonicalize().unwrap(), "web");
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join(".stack-daemon-version"), "postgres:17").unwrap();
        data
    }

    /// Have Stack's supervisor directory `dir` report `service` running as `pid`.
    fn report_running(&self, dir: &Path, service: &str, pid: u32) {
        let started = stack::procinfo::process(pid).unwrap().started;
        let boot = stack::procinfo::boot_id();
        let state = json!({ "supervisor": null, "applied": 1, "services": { service: { "status": "running", "process": { "pid": pid, "started": started, "boot": boot }, "port": 1, "stop_signal": 15 } } });
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("state.json"), state.to_string()).unwrap();
    }

    /// What Stack's supervisor for the checkout last wrote (its `state.json`).
    fn supervisor_state(&self) -> Value {
        let dir = fs::read_dir(self.dir.path().join("state/supervisors")).unwrap().next().unwrap().unwrap().path();
        serde_json::from_slice(&fs::read(dir.join("state.json")).unwrap()).unwrap()
    }
}

#[test]
fn deleted_projects_are_retained_until_the_supervisor_confirms_terminal_cleanup() {
    let fixture = Fixture::with_bundle(WEB);
    let running = fixture.start_web(&[]);
    let index: Value = serde_json::from_slice(&fs::read(fs::read_dir(fixture.dir.path().join("state/sessions")).unwrap().next().unwrap().unwrap().path()).unwrap()).unwrap();
    assert_eq!(index["provider"]["state_dir"].as_str().map(Path::new), Some(fixture.supervisor_dir().as_path()), "{index}");
    assert!(index["project_dir_id"].is_array());
    let state = fixture.supervisor_dir().join("state.json");
    let recorded = fs::read(&state).unwrap();

    let app = fixture.dir.path().join("app");
    fs::remove_dir_all(&app).unwrap();
    fs::write(&state, "not json").unwrap();
    let (ok, result) = fixture.gc(&[]);
    assert!(!ok && result["error"]["code"] == "gc_incomplete", "{result}");
    let entry = &result["error"]["details"][0];
    assert_eq!(entry["reason"], "project directory deleted");
    assert_eq!(entry["stopped"], false, "{result}");
    assert!(entry["error"].as_str().unwrap().contains("state_invalid"), "{result}");
    assert!(running.service.alive(), "signalled without the supervisor's record");
    assert_eq!(fixture.index_files(), 1);
    assert!(!app.exists(), "cleanup recreated the deleted project");

    fs::write(&state, recorded).unwrap();
    let (ok, result) = fixture.gc(&[]);
    assert!(ok, "{result}");
    assert!(!running.service.alive(), "the recorded service was not stopped");
    assert_eq!(fixture.index_files(), 0);
    assert!(!app.exists(), "cleanup recreated the deleted project");
    assert_eq!(reclaimed(&fixture.gc(&[]).1), json!([]));
}

#[test]
fn every_gc_mode_shows_the_recovery_commands() {
    let fixture = Fixture::with_bundle(WEB);
    let running = fixture.start_web(&[]);
    for path in fixture.session_paths().into_iter().filter(|p| p.is_file()) {
        let mut record = read_value(&path);
        record["provider"] = Value::Null;
        record["services"]["web"].as_object_mut().unwrap().remove("provider_id");
        fs::write(path, record.to_string()).unwrap();
    }

    fixture.supervisor_tracks(running.service.0, running.port);
    fs::remove_dir_all(fixture.dir.path().join("app")).unwrap();

    let (ok, result) = fixture.gc(&[]);
    assert!(!ok, "{result}");
    let recovery = &result["error"]["details"][0]["services"][0]["recovery"];
    assert!(recovery["stop"].is_null(), "{result}");
    let commands = vec![recovery["inspect"].as_str().unwrap()];
    for args in [&["gc"][..], &["gc", "--watch", "--max-passes", "1"], &["gc", "--watch", "--max-passes", "1", "--json"]] {
        let out = fixture.command_at(fixture.dir.path(), args).output().unwrap();
        assert_eq!(out.status.code(), Some(70), "{args:?}: a Stack error exits 70");
        let shown = match args.contains(&"--json") {
            true => serde_json::from_slice::<Value>(&out.stdout).unwrap()["error"]["hint"].as_str().unwrap().to_string(),
            false => String::from_utf8_lossy(&out.stderr).into_owned(),
        };
        for command in &commands {
            assert!(shown.contains(command), "{args:?} omits {command}:\n{shown}");
        }
    }
    assert!(running.service.alive(), "GC must not stop by daemon name");
}

#[test]
fn stale_or_reused_pids_are_never_signalled_and_ownership_is_kept() {
    for case in ["another start time", "another boot", "not tracked", "no state", "stopped", "unreadable"] {
        let fixture = Fixture::with_bundle(WEB);
        let running = fixture.start_web(&[]);
        let pid = running.service.0;
        let state = fixture.supervisor_dir().join("state.json");
        let started = stack::procinfo::process(pid).unwrap().started;
        let with = |process: Value, status: &str| {
            let web = json!({ "status": status, "process": process, "port": running.port, "stop_signal": 15 });
            fs::write(&state, json!({ "supervisor": null, "applied": 1, "services": { "web": web } }).to_string()).unwrap();
        };
        match case {
            "another start time" => with(json!({ "pid": pid, "started": started + 7, "boot": stack::procinfo::boot_id() }), "running"),
            "another boot" => with(json!({ "pid": pid, "started": started, "boot": "an-earlier-boot" }), "running"),
            "not tracked" => fs::write(&state, json!({ "supervisor": null, "applied": 1, "services": {} }).to_string()).unwrap(),
            "no state" => fs::remove_file(&state).unwrap(),
            "stopped" => with(Value::Null, "stopped"),
            _ => fs::write(&state, "not json").unwrap(),
        }
        fs::remove_dir_all(fixture.dir.path().join("app")).unwrap();
        let (ok, result) = fixture.gc(&[]);
        assert!(running.service.alive(), "{case}: signalled: {result}");
        if case.starts_with("another") {
            assert!(ok, "{case}: {result}");
            assert_eq!(fixture.index_files(), 0, "{case}");
            continue;
        }
        assert!(!ok && result["error"]["code"] == "gc_incomplete", "{case}: {result}");
        let entry = &result["error"]["details"][0];
        assert_eq!(entry["stopped"], false, "{case}: {result}");
        assert_eq!(fixture.index_files(), 1, "{case}: ownership record dropped");
        if case != "unreadable" {
            let service = &entry["services"][0];
            assert!(service["error"].as_str().unwrap().contains("not signalled"), "{case}: {result}");
            assert_eq!(service["recovery"]["recorded_pid"], pid, "{case}: {result}");
            assert!(service["recovery"]["inspect"].is_string() && service["recovery"].get("stop").is_none(), "{case}: {result}");
        }
    }
}

#[test]
fn a_foreign_process_on_a_dead_services_port_is_left_alone() {
    let fixture = Fixture::with_bundle(WEB);
    let mut running = fixture.start_web(&[]);
    fs::remove_dir_all(fixture.dir.path().join("app")).unwrap();
    let port = running.port;
    drop(running.listener.take());
    drop(running.service);
    let foreign = Detached::spawn();
    let _listener = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    let (ok, result) = fixture.gc(&[]);
    assert!(ok, "{result}");
    let reclaimed = reclaimed(&result);
    assert!(reclaimed[0]["services"][0]["outcome"].as_str().unwrap().contains("left alone"), "{result}");
    assert!(foreign.alive());
    assert_eq!(fixture.index_files(), 0);
}

#[test]
fn a_reused_directory_inode_does_not_inherit_the_old_sessions_authority() {
    let fixture = Fixture::with_bundle(WEB);
    let running = fixture.start_web(&[]);
    for path in fixture.session_paths() {
        let mut session: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let created = session["project_dir_created"]["secs_since_epoch"].as_u64().unwrap();
        session["project_dir_created"]["secs_since_epoch"] = json!(created - 1);
        fs::write(path, serde_json::to_vec(&session).unwrap()).unwrap();
    }
    for args in [&["status", "--json"][..], &["down", "--json"], &["exec", "--json", "--", "true"]] {
        let out = fixture.command(args).output().unwrap();
        let result: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(result["error"]["code"], "session_conflict", "{args:?}: {result}");
    }
    assert!(running.service.alive());
    assert_eq!(fixture.index_files(), 1);
    let (ok, result) = fixture.gc(&[]);
    assert!(ok, "{result}");
    assert_eq!(reclaimed(&result)[0]["reason"], "project directory replaced", "{result}");
    assert!(!running.service.alive(), "the recorded service was not stopped");
    assert_eq!(fixture.index_files(), 0);
    assert!(fixture.dir.path().join("app/.stack/session.json").exists());
    for args in [&["status", "--json"][..], &["down", "--json"]] {
        let out = fixture.command(args).output().unwrap();
        let result: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_ne!(result["error"]["code"], "session_conflict", "{args:?}: {result}");
    }
}

/// The directory at the path replaced (an older birth time recorded), and the recorded pid alive
/// but shown by Stack's supervisor to be another process (another start time): GC reclaims the
/// session on that evidence, signalling nothing and touching nothing in the directory, and
/// records it as reclaimed in the Stack state. The copy the directory kept is then a leftover
/// to this state's commands (CLI and MCP), however its `verified_at` differs from the index's:
/// the first removes it and goes on as with no session. Another Stack state, or a record naming
/// another checkout, still refuses it, and leaves it as it is.
#[test]
fn a_replaced_directorys_copy_stops_refusing_once_gc_reclaims_a_reused_pid() {
    for (case, first) in [("same copy", "cli"), ("verified_at differs", "mcp")] {
        let fixture = Fixture::with_bundle(WEB);
        let running = fixture.start_web(&[]);
        let pid = running.service.0;
        let copy = fixture.dir.path().join("app/.stack/session.json");
        for path in fixture.session_paths() {
            let mut session: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            let created = session["project_dir_created"]["secs_since_epoch"].as_u64().unwrap();
            session["project_dir_created"]["secs_since_epoch"] = json!(created - 1);
            if path == copy && case == "verified_at differs" {
                let verified = session["services"]["web"]["verified_at"].as_u64().unwrap();
                session["services"]["web"]["verified_at"] = json!(verified - 1);
            }
            fs::write(path, serde_json::to_vec(&session).unwrap()).unwrap();
        }
        let id = serde_json::from_slice::<Value>(&fs::read(&copy).unwrap()).unwrap()["id"].as_str().unwrap().to_string();
        let state = fixture.supervisor_dir().join("state.json");
        let started = stack::procinfo::process(pid).unwrap().started;
        let web = json!({ "status": "running", "process": { "pid": pid, "started": started + 7, "boot": stack::procinfo::boot_id() }, "port": running.port, "stop_signal": 15 });
        fs::write(&state, json!({ "supervisor": null, "applied": 1, "services": { "web": web } }).to_string()).unwrap();
        let status = json_result(&fixture.command(&["status", "--json"]).output().unwrap());
        assert_eq!(status["error"]["code"], "session_conflict", "{case}: {status}");

        let kept = fs::read(&copy).unwrap();
        let (ok, result) = fixture.gc(&[]);
        assert!(ok, "{case}: {result}");
        assert_eq!(reclaimed(&result)[0]["reason"], "project directory replaced", "{case}: {result}");
        assert!(running.service.alive(), "{case}: the live pid was signalled");
        assert_eq!(fixture.index_files(), 0, "{case}");
        assert_eq!(fs::read(&copy).unwrap(), kept, "{case}: gc touched the directory's copy");
        let record = fixture.dir.path().join(format!("state/reclaimed/{id}.json"));
        assert!(record.is_file(), "{case}: no reclaim record");

        let other = json_result(&fixture.command(&["status", "--json"]).env("STACK_STATE_DIR", fixture.dir.path().join("other-state")).output().unwrap());
        assert_eq!(other["error"]["code"], "session_conflict", "{case}: {other}");
        assert_eq!(fs::read(&copy).unwrap(), kept, "{case}");
        let recorded = fs::read(&record).unwrap();
        let mut elsewhere: Value = serde_json::from_slice(&recorded).unwrap();
        elsewhere["project"] = json!(fixture.dir.path().join("elsewhere"));
        fs::write(&record, elsewhere.to_string()).unwrap();
        let mismatched = json_result(&fixture.command(&["status", "--json"]).output().unwrap());
        assert_eq!(mismatched["error"]["code"], "session_conflict", "{case}: {mismatched}");
        assert_eq!(fs::read(&copy).unwrap(), kept, "{case}");
        fs::write(&record, recorded).unwrap();

        let cli = || json_result(&fixture.command(&["status", "--json"]).output().unwrap());
        let mcp = || -> Value { fixture.mcp(&[("stack_status", json!({}))], &[]).remove(0) };
        let (a, b) = if first == "cli" { (cli(), mcp()) } else { (mcp(), cli()) };
        for (route, status) in [(first, &a), ("second", &b)] {
            assert_ne!(status["error"]["code"], "session_conflict", "{case} {route}: {status}");
            assert_eq!(status["data"]["session"], Value::Null, "{case} {route}: {status}");
        }
        assert!(!copy.exists() && !record.exists(), "{case}: the leftover and its record stay");
        let down = json_result(&fixture.command(&["down", "--json"]).output().unwrap());
        assert_ne!(down["error"]["code"], "session_conflict", "{case}: {down}");
        assert!(running.service.alive(), "{case}: the live pid was signalled");
    }
}

/// A checkout path that is now a link to another tree, which holds a copy of the session: GC
/// reclaims the session and touches nothing through the link.
#[test]
fn gc_touches_nothing_through_a_link_now_at_the_checkouts_path() {
    let fixture = Fixture::with_bundle(WEB);
    let running = fixture.start_web(&[]);
    let app = fixture.dir.path().join("app");
    let replacement = fixture.dir.path().join("replacement");
    fs::create_dir_all(replacement.join(".stack")).unwrap();
    fs::copy(app.join(".stack/session.json"), replacement.join(".stack/session.json")).unwrap();
    fs::rename(&app, fixture.dir.path().join("moved")).unwrap();
    std::os::unix::fs::symlink(&replacement, &app).unwrap();
    let before = fs::read(replacement.join(".stack/session.json")).unwrap();
    let (ok, result) = fixture.gc(&[]);
    assert!(ok, "{result}");
    assert_eq!(fixture.index_files(), 0, "{result}");
    assert!(!running.service.alive(), "the recorded service was not stopped");
    assert_eq!(fs::read(replacement.join(".stack/session.json")).ok(), Some(before), "gc changed a file through the link: {result}");
}

#[test]
fn sessions_without_directory_birth_times_remain_readable() {
    let fixture = Fixture::new();
    fixture.ok(&["up"]);
    for path in fixture.session_paths() {
        let mut session: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        session.as_object_mut().unwrap().remove("project_dir_created");
        fs::write(path, serde_json::to_vec(&session).unwrap()).unwrap();
    }
    fixture.ok(&["status"]);
    fixture.ok(&["exec", "--", "true"]);
    fixture.ok(&["down"]);
}

#[test]
fn a_replaced_project_directory_does_not_inherit_the_old_sessions_authority() {
    let fixture = Fixture::with_bundle(WEB);
    let running = fixture.start_web(&["--ttl", "1s"]);
    let app = fixture.dir.path().join("app");
    fs::remove_dir_all(&app).unwrap();
    fs::create_dir(&app).unwrap();
    fs::write(app.join("stack.toml"), "[[use]]\nbundle='path:../bundle'\n").unwrap();
    thread::sleep(Duration::from_secs(2));
    fixture.ok(&["compile"]);
    for args in [&["status", "--json"][..], &["down", "--json"], &["exec", "--json", "--", "true"]] {
        let out = fixture.command(args).output().unwrap();
        let result: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(result["error"]["code"], "session_conflict", "{args:?}: {result}");
    }
    assert!(running.service.alive());
    let state = fixture.supervisor_dir().join("state.json");
    let recorded = fs::read(&state).unwrap();
    fs::write(&state, "not json").unwrap();
    let (ok, result) = fixture.gc(&[]);
    assert!(!ok, "{result}");
    assert_eq!(result["error"]["details"][0]["reason"], "project directory replaced", "{result}");
    assert!(running.service.alive());
    assert_eq!(fixture.index_files(), 1);
    fs::write(&state, recorded).unwrap();
    let (ok, result) = fixture.gc(&[]);
    assert!(ok, "{result}");
    assert!(!running.service.alive(), "the recorded service was not stopped");
    assert_eq!(fixture.index_files(), 0);
    let status = json_result(&fixture.command(&["status", "--json"]).output().unwrap());
    assert_eq!(status["data"]["session"], Value::Null, "{status}");
}

#[test]
fn nonterminal_supervisor_states_keep_ownership_even_when_the_recorded_pid_is_dead() {
    for status in ["starting", "stopping", "failed", "running", "stopped", "unreadable"] {
        let fixture = Fixture::with_bundle(WEB);
        let running = fixture.start_web(&[]);
        let state = fixture.supervisor_dir().join("state.json");
        let mut recorded: Value = serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
        drop(running);
        match status {
            "unreadable" => fs::write(&state, "not json").unwrap(),
            _ => {
                recorded["services"]["web"]["status"] = json!(status);
                fs::write(&state, recorded.to_string()).unwrap();
            }
        }
        fs::remove_dir_all(fixture.dir.path().join("app")).unwrap();
        let (ok, result) = fixture.gc(&[]);
        if status == "unreadable" {
            assert!(!ok && result["error"]["code"] == "gc_incomplete", "{status}: {result}");
            assert_eq!(fixture.index_files(), 1, "{status}");
        } else {
            assert!(ok, "{status}: {result}");
            assert_eq!(fixture.index_files(), 0, "{status}");
        }
    }
}

#[test]
fn an_active_command_protects_a_deleted_projects_services_until_it_finishes() {
    let fixture = Fixture::with_bundle(WEB);
    let running = fixture.start_web(&[]);
    let started = fixture.dir.path().join("exec-started");
    let finish = fixture.dir.path().join("finish");
    let script = format!("touch '{}'; {}", started.display(), until_exists(finish.to_str().unwrap(), fixture.dir.path()));
    let mut child = fixture.command(&["exec", "--", "sh", "-c", &script]).stdout(Stdio::null()).spawn().unwrap();
    wait_until("the command started", || started.exists(), String::new);
    let session = fs::read_to_string(fixture.dir.path().join("app/.stack/session.json")).unwrap();
    assert!(session.contains("active_executions\": {\n    \""), "{session}");
    fs::remove_dir_all(fixture.dir.path().join("app")).unwrap();
    let (ok, result) = fixture.gc(&[]);
    assert!(ok && reclaimed(&result) == json!([]), "{result}");
    assert!(running.service.alive(), "stopped under an active command");
    assert_eq!(fixture.index_files(), 1);
    fs::write(&finish, "").unwrap();
    child.wait().unwrap();
    let (ok, result) = fixture.gc(&[]);
    assert!(ok, "{result}");
    assert!(!running.service.alive(), "the recorded service was not stopped");
    assert_eq!(fixture.index_files(), 0);
}

/// The recorded renewal is moved into the past instead of waiting for the lease to run out, so no
/// command here has to finish within its time.
#[test]
fn watch_mode_reclaims_an_expired_lease_without_another_up_but_not_a_renewed_one() {
    use std::io::BufRead;
    let fixture = Fixture::with_bundle(WEB);
    let mut running = fixture.start_web(&["--ttl", "1h"]);
    let watch = |extra: &[&str]| {
        let mut command = fixture.command_at(fixture.dir.path(), &["gc", "--watch", "--interval", "1s", "--json"]);
        command.args(extra);
        command
    };

    fixture.expire_lease();
    fixture.ok(&["renew"]);
    let out = output_within(&mut watch(&["--max-passes", "2"]), None, "gc --watch", Duration::from_secs(30));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "gc --watch: {}\n{stdout}\n{}", out.status, String::from_utf8_lossy(&out.stderr));
    let passes: Vec<Value> = stdout.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(passes.iter().map(|p| p["data"]["pass"].as_u64()).collect::<Vec<_>>(), [Some(1), Some(2)], "one JSON object per pass: {passes:?}");
    assert!(passes.iter().all(|p| p["ok"] == true && p["command"] == "gc" && p["passed"] == true && p["data"]["reclaimed"] == json!([])), "{passes:?}");
    assert_eq!(fixture.index_files(), 1);

    drop(running.listener.take());
    let mut watcher = watch(&["--max-passes", "30"]).stdout(Stdio::piped()).spawn().unwrap();
    let output = watcher.stdout.take().unwrap();
    let _watcher = Queued(Some(watcher));
    let mut passes = std::io::BufReader::new(output).lines().map(|l| serde_json::from_str::<Value>(&l.unwrap()).unwrap());
    let first = passes.next().unwrap();
    assert!(first["ok"] == true && first["data"]["reclaimed"] == json!([]), "{first}");
    fixture.ok(&["renew"]);
    assert!(running.service.alive());
    fixture.expire_lease();
    let pass = passes.find(|p| p["ok"] != true || p["data"]["reclaimed"] != json!([])).unwrap();
    let reclaimed = pass["data"]["reclaimed"].as_array().unwrap_or_else(|| panic!("{pass}"));
    assert_eq!(reclaimed.len(), 1, "{reclaimed:?}");
    assert_eq!(reclaimed[0]["stopped"], true);
    assert!(reclaimed[0]["reason"].as_str().unwrap().contains("lease expired"));
    assert_eq!(fixture.index_files(), 0);
    assert!(!running.service.alive());

    let out = fixture.command_at(fixture.dir.path(), &["gc", "--interval", "1s"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "--interval requires --watch");
}

#[test]
fn every_partial_start_failure_preserves_observed_ownership() {
    let fixture = Fixture::with_bundle("[bundle]\nname='test'\n[services.web]\nrun='true'\n[services.other]\nrun='false'\n");
    fixture.sleepers();
    let out = fixture.command(&["up", "--json"]).output().unwrap();
    assert!(!out.status.success());
    assert_eq!(json_result(&out)["error"]["code"], "start_failed");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !fixture.dir.path().join("pf-tracked-pid").exists() {
        assert!(Instant::now() < deadline, "web never started");
        thread::sleep(Duration::from_millis(10));
    }
    let web: u64 = fs::read_to_string(fixture.dir.path().join("pf-tracked-pid")).unwrap().trim().parse().unwrap();
    for file in fixture.session_paths() {
        let record: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
        assert_eq!(record["launching"], true, "{record}");
        assert_eq!(record["services"]["web"]["pid"], web, "{record}");
        let other = &record["services"]["other"]["pid"];
        assert!(other.is_null() || other.as_u64().is_some_and(|pid| !pid_alive(pid as u32)), "{record}");

        assert_eq!(record["provider"]["supervisor"], "stack", "{record}");
    }
    fixture.ok(&["down"]);
    assert!(!pid_alive(web as u32));
}

fn assigned_port(fixture: &Fixture, service: &str) -> u16 {
    let out = fixture.ok(&["inspect", "--json"]);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    u16::try_from(v["data"]["ports"][service].as_u64().expect("port assigned")).unwrap()
}

fn json_result(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)))
}

#[test]
fn a_foreign_listener_on_an_assigned_port_is_a_port_conflict_not_a_stop_failure() {
    let fixture = Fixture::with_bundle(WEB);
    let port = assigned_port(&fixture, "web");
    let _squatter = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();

    let out = fixture.command(&["up", "--json"]).output().unwrap();
    assert!(!out.status.success());
    let result = json_result(&out);
    assert_eq!(result["error"]["code"], "port_conflict", "{result}");
    assert!(result["error"]["hint"].as_str().unwrap().contains("--reassign-ports"), "{result}");
    assert_eq!(result["error"]["details"][0]["service"], "web");
    assert_eq!(result["error"]["details"][0]["port"], port);
    assert_eq!(result["error"]["details"][0]["pinned"], false);
    let steps = result["error"]["details"].as_array().unwrap().last().unwrap();
    assert_eq!(steps["changed"], false);
    assert!(!fixture.dir.path().join("app/.stack/session.json").exists(), "no ownership was recorded");

    let out = fixture.command(&["down", "--json"]).output().unwrap();
    let result = json_result(&out);
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["data"]["confirmed"], true);
    assert_eq!(result["data"]["conflicts"][0]["port"], port);

    fixture.reassign_ports();
    let moved = assigned_port(&fixture, "web");
    assert_ne!(moved, port);
    supervise_listener(&fixture, moved);
    let result = json_result(&fixture.ok(&["up", "--json"]));
    assert_eq!(result["data"]["checks"][0]["ready"], true, "{result}");
    assert_eq!(result["data"]["checks"][0]["port"], moved);
    assert_eq!(json_result(&fixture.ok(&["down", "--json"]))["data"]["confirmed"], true);
}

/// A service command for Stack's supervisor that runs until stopped without listening, recording
/// that it started (`started`) and its pid (`pf-tracked-pid`).
const SLEEPER: &str = r#"echo $$ >"$REVIEW_FIXTURE/pf-tracked-pid"; touch "$REVIEW_FIXTURE/started"; exec sleep 600"#;

/// A service command for Stack's supervisor: listens on `$PORT` until stopped, recording its
/// pid in `pf-tracked-pid`. With `slow-start`, it first waits that many seconds.
const LISTEN: &str = r#"if test -f "$REVIEW_FIXTURE/slow-start"; then sleep "$(cat "$REVIEW_FIXTURE/slow-start")"; fi; exec "$REVIEW_PYTHON" -c 'import os,socket,time; open(os.environ["REVIEW_FIXTURE"]+"/pf-tracked-pid","w").write(str(os.getpid())); s=socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind(("127.0.0.1", int(os.environ["PORT"]))); s.listen(); time.sleep(600)'"#;

/// Make the bundle's services listen on their ports (see [`LISTEN`]) instead of exiting at
/// once, and compile again. `port` is the service's assigned port, which this keeps.
fn supervise_listener(fixture: &Fixture, port: u16) {
    let path = fixture.dir.path().join("bundle/bundle.toml");
    let bundle = fs::read_to_string(&path).unwrap();
    fs::write(&path, bundle.replace("run='true'", &format!("run='''{LISTEN}'''"))).unwrap();
    fixture.ok(&["compile"]);
    assert_eq!(assigned_port(fixture, "web"), port);
}

#[test]
fn a_killed_service_is_reported_as_not_running_not_as_a_changed_process() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    fixture.ok(&["up"]);
    let pid: i32 = fs::read_to_string(fixture.dir.path().join("pf-tracked-pid")).unwrap().trim().parse().unwrap();
    unsafe { libc::kill(pid, libc::SIGKILL) };
    let deadline = Instant::now() + Duration::from_secs(5);
    while pid_alive(pid as u32) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    let status = json_result(&fixture.command(&["status", "--json"]).output().unwrap());
    let reason = status["data"]["checks"][0]["reason"].as_str().unwrap_or_else(|| panic!("{status}")).to_string();
    assert!(reason.contains("supervisor reports 'failed'"), "{reason}");
    assert!(reason.contains("is gone") && reason.ends_with("run `stack up` to start it again"), "{reason}");
    assert!(!reason.contains("changed since launch"), "{reason}");
    fixture.ok(&["down"]);
}

#[test]
fn a_declared_readiness_check_holds_the_start_until_it_passes() {
    let fixture = Fixture::with_bundle(&format!("[bundle]\nname='test'\n[services.web]\nrun='''{LISTEN}'''\nready_cmd='test -f ready && test -n \"$PORT\"'\n"));
    let out = fixture.command(&["up", "--timeout", "5s", "--json"]).output().unwrap();
    let result = json_result(&out);
    assert_eq!(result["error"]["code"], "timed_out", "a listening service is not ready before its check passes: {result}");
    let hint = result["error"]["hint"].as_str().unwrap();
    assert!(hint.starts_with("web's ready_cmd exits 1") && hint.contains("stack logs") && hint.contains("stack down"), "{hint}");
    let cause = &result["error"]["details"][0]["cause"]["details"];
    let readiness = &cause.as_array().unwrap().iter().find_map(|d| d.get("readiness")).unwrap_or_else(|| panic!("{result}"))[0];
    assert_eq!((readiness["service"].clone(), readiness["exit_code"].clone()), (json!("web"), json!(1)), "{result}");
    assert_eq!(readiness["ready_cmd"], "test -f ready && test -n \"$PORT\"", "{result}");
    fixture.ok(&["down"]);
    fs::write(fixture.dir.path().join("app/ready"), "").unwrap();
    let no_shell = fixture.dir.path().join("no-shell");
    fs::create_dir(&no_shell).unwrap();
    fixture.set_env(&[("PATH", no_shell.display().to_string())]);

    let result = json_result(&fixture.command(&["up", "--timeout", "5s", "--json"]).output().unwrap());
    assert_eq!(result["error"]["code"], "timed_out", "{result}");
    let hint = result["error"]["hint"].as_str().unwrap();
    assert!(hint.starts_with("web's ready_cmd could not be run (cannot run it through sh"), "{hint}");
    fixture.set_env(&[]);

    fixture.ok(&["down"]);
    let started = Instant::now();
    let up = json_result(&fixture.ok(&["up", "--timeout", "2m", "--json"]));
    assert!(started.elapsed() < Duration::from_secs(20), "{:?}", started.elapsed());
    assert_eq!(up["data"]["checks"][0]["ready"], true, "{up}");
    fixture.ok(&["down"]);
}

#[test]
fn gc_releases_a_removed_checkouts_ports_and_removes_its_data_only_when_asked_and_safe() {
    let fixture = Fixture::with_bundle(WEB);
    let dir = fixture.dir.path();
    let app = dir.join("app");
    let (port, data) = (fixture.postgres_web(), fixture.earlier_data());
    fs::write(data.join("rows"), "seeded").unwrap();
    let token = stack::checkout::token(&app).unwrap();
    fixture.ok(&["up"]);
    fixture.ok(&["down"]);
    let ledger: Value = serde_json::from_slice(&fs::read(dir.join("state/data.json")).unwrap()).unwrap();
    assert_eq!(ledger["entries"][0]["checkout"], token.as_str(), "{ledger}");
    assert_eq!(ledger["entries"][0]["supervisor"]["id"], "web", "{ledger}");
    assert!(ledger["entries"][0]["supervisor"]["state_dir"].as_str().unwrap().contains("/state/supervisors/"), "{ledger}");
    assert_eq!(ledger["entries"][0]["location"], json!(data.canonicalize().unwrap()), "{ledger}");
    assert!(ledger["entries"][0]["identity"].is_array(), "{ledger}");
    let recorded = ledger["entries"][0].clone();
    let out = fixture.command_at(dir, &["gc", "--reclaim-data", "--json"]).output().unwrap();
    assert!(out.status.success() && data.join("rows").exists(), "{}", json_result(&out));
    fs::remove_dir_all(&app).unwrap();
    let gc = |args: &[&str]| -> Vec<String> {
        let out = fixture.command_at(dir, args).output().unwrap();
        let result = json_result(&out);
        assert!(out.status.success(), "{result}");
        reclaimed(&result).as_array().unwrap().iter().filter(|e| e["project"].as_str().is_some_and(|p| p.ends_with("/app"))).flat_map(|e| e["services"].as_array().unwrap().clone()).map(|s| s["outcome"].as_str().unwrap().to_string()).collect()
    };
    let ports = || fs::read_to_string(dir.join("state/ports.json")).unwrap();
    assert!(ports().contains(app.to_str().unwrap()));

    let outcomes = gc(&["gc", "--json"]);
    assert!(outcomes.contains(&format!("port {port} released")), "{outcomes:?}");
    assert!(outcomes.iter().any(|o| o.starts_with("data kept in") && o.ends_with("`stack gc --reclaim-data` removes it")), "{outcomes:?}");
    assert!(!ports().contains(app.to_str().unwrap()), "{}", ports());
    assert!(data.join("rows").exists());

    let mut carrier = Command::new(python::python()).args(["-c", "import time; time.sleep(30)"]).env("STACK_CHECKOUT_TOKEN", &token).spawn().unwrap();
    thread::sleep(Duration::from_millis(300));
    let outcomes = gc(&["gc", "--reclaim-data", "--json"]);
    let _ = carrier.kill();
    let _ = carrier.wait();
    assert!(outcomes.iter().any(|o| o.contains("still runs") && o.contains(&carrier.id().to_string())), "{outcomes:?}");
    assert!(data.join("rows").exists());

    let mut busy = Command::new("sleep").arg("30").spawn().unwrap();
    let supervisor_dir = std::path::PathBuf::from(recorded["supervisor"]["state_dir"].as_str().unwrap());
    fixture.report_running(&supervisor_dir, "web", busy.id());
    let outcomes = gc(&["gc", "--reclaim-data", "--json"]);
    let _ = busy.kill();
    let _ = busy.wait();
    assert!(outcomes.iter().any(|o| o.contains("Stack's supervisor reports web running")), "{outcomes:?}");
    assert!(data.join("rows").exists());

    let marker = data.with_file_name("web.stack-checkout");
    let mine = fs::read(&marker).unwrap();
    fs::write(&marker, json!({ "checkout": "another-checkout" }).to_string()).unwrap();
    let outcomes = gc(&["gc", "--reclaim-data", "--json"]);
    assert!(outcomes.iter().any(|o| o.contains("no longer carries this checkout's marker")), "{outcomes:?}");
    assert!(data.join("rows").exists());
    assert!(gc(&["gc", "--reclaim-data", "--json"]).is_empty(), "settled");

    fs::write(&marker, mine).unwrap();
    let mut entry = recorded.clone();
    entry["supervisor"] = json!({ "state_dir": dir.join("no-supervisor"), "id": "web" });

    let record = || fs::write(dir.join("state/data.json"), json!({ "entries": [entry.clone()] }).to_string()).unwrap();
    let parent = data.parent().unwrap().to_path_buf();
    let (original, backup) = (dir.join("original-moved"), dir.join("independent-backup"));
    let copy = |from: &Path, to: &Path| assert!(Command::new("cp").arg("-Rp").arg(from).arg(to).status().unwrap().success());
    let untouched = |root: &Path, case: &str| {
        assert_eq!(fs::read_to_string(root.join("web/rows")).unwrap(), "seeded", "{case}: data under {}", root.display());
        assert!(root.join("web.stack-checkout").exists(), "{case}: marker under {}", root.display());
    };
    fs::write(parent.join("unsaved.txt"), "keep me").unwrap();

    fs::rename(&parent, &original).unwrap();
    copy(&original, &backup);
    fs::write(backup.join("web/backup-only"), "only here").unwrap();
    std::os::unix::fs::symlink(&backup, &parent).unwrap();
    record();
    let outcomes = gc(&["gc", "--reclaim-data", "--json"]);
    assert!(outcomes.iter().any(|o| o.contains("left alone") && o.contains("link")), "{outcomes:?}");
    untouched(&original, "redirected parent");
    untouched(&backup, "redirected parent");
    assert!(backup.join("web/backup-only").exists());
    fs::remove_file(&parent).unwrap();

    copy(&original, &parent);
    record();
    let outcomes = gc(&["gc", "--reclaim-data", "--json"]);
    assert!(outcomes.iter().any(|o| o.contains("left alone") && o.contains("not the directory")), "{outcomes:?}");
    untouched(&parent, "copied in place");
    untouched(&original, "copied in place");
    fs::remove_dir_all(&parent).unwrap();

    fs::rename(&original, &parent).unwrap();
    record();
    let outcomes = gc(&["gc", "--json"]);
    assert!(outcomes.iter().any(|o| o.starts_with("data kept in") && o.ends_with("`stack gc --reclaim-data` removes it")), "{outcomes:?}");
    untouched(&parent, "not asked");
    let outcomes = gc(&["gc", "--reclaim-data", "--json"]);
    assert!(outcomes.iter().any(|o| o.starts_with(&format!("data in {} removed", data.display()))), "{outcomes:?}");
    assert!(!data.exists() && !marker.exists());
    assert_eq!(fs::read_to_string(parent.join("unsaved.txt")).unwrap(), "keep me", "only the recorded directory is removed");
    untouched(&backup, "the independent copy");
    assert!(gc(&["gc", "--json"]).is_empty());
}

#[test]
fn a_services_setup_runs_before_each_start_and_a_failing_one_stops_it() {
    let fixture = Fixture::with_bundle("[bundle]\nname='test'\n[services.web]\nrun='true'\nsetup='echo \"setup port=$PORT\" >> setup.log'\n");
    let port = assigned_port(&fixture, "web");
    supervise_listener(&fixture, port);
    let log = fixture.dir.path().join("app/setup.log");
    fixture.ok(&["up"]);
    assert_eq!(fs::read_to_string(&log).unwrap(), format!("setup port={port}\n"));
    fixture.ok(&["up"]);
    assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), 1);
    fixture.ok(&["restart", "web"]);
    assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), 2);
    fixture.ok(&["down"]);

    fs::write(fixture.dir.path().join("bundle/bundle.toml"), "[bundle]\nname='test'\n[services.web]\nrun='true'\nsetup='echo migrating; echo boom >&2; exit 4'\n").unwrap();
    fixture.ok(&["compile"]);
    let _ = fs::remove_file(fixture.dir.path().join("start-requests.log"));
    let out = fixture.command(&["up", "--json"]).output().unwrap();
    let error = json_result(&out)["error"].clone();
    assert_eq!(error["code"], "setup_failed", "{error}");
    assert_eq!(error["message"], "web's setup exited 4, so web was not started", "{error}");
    assert!(error["hint"].as_str().unwrap().contains("stack exec -- sh -c"), "{error}");
    let detail = error["details"].as_array().unwrap().iter().find(|d| d.get("setup").is_some()).unwrap().clone();
    assert_eq!((detail["exit_code"].clone(), detail["stdout"].clone(), detail["stderr"].clone()), (json!(4), json!("migrating"), json!("boom")), "{error}");
    assert!(!fixture.dir.path().join("start-requests.log").exists(), "web was requested");
    fixture.ok(&["down"]);
}

#[test]
fn a_service_is_requested_only_once_the_services_it_depends_on_are_ready() {
    let fixture = Fixture::with_bundle("[bundle]\nname='test'\n[services.api]\nrun='true'\ndepends_on=['db']\n[services.db]\nrun='true'\n");
    let out = fixture.command(&["up", "--timeout", "3s", "--json"]).output().unwrap();
    let result = json_result(&out);
    assert!(!out.status.success());
    assert!(result.to_string().contains("\"not_started\":[\"api\"]"), "{result}");
    let state = fixture.supervisor_state();
    assert!(state["services"]["db"].is_object() && state["services"].get("api").is_none(), "{state}");
    fixture.ok(&["down"]);
}

/// The directory of the fixture's one supervisor, once there is one.
fn supervisor_dir_if_any(fixture: &Fixture) -> Option<std::path::PathBuf> {
    Some(fs::read_dir(fixture.dir.path().join("state/supervisors")).ok()?.next()?.ok()?.path())
}

/// What the supervisor last recorded of `name`, once it has a record that reads whole.
fn supervised(fixture: &Fixture, name: &str) -> Option<Value> {
    let state: Value = serde_json::from_slice(&fs::read(supervisor_dir_if_any(fixture)?.join("state.json")).ok()?).ok()?;
    state["services"].get(name).cloned()
}

/// The status the supervisor last recorded for `name`.
fn supervised_status(fixture: &Fixture, name: &str) -> Option<String> {
    supervised(fixture, name)?["status"].as_str().map(String::from)
}

/// Wait up to 30 seconds until `done`, saying what `explain` finds if it times out.
fn wait_until(what: &str, mut done: impl FnMut() -> bool, explain: impl FnOnce() -> String) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        if Instant::now() >= deadline {
            panic!("timed out waiting until {what}{}", explain());
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// `queue`'s process and status as the supervisor last recorded them.
fn queue_process(fixture: &Fixture) -> (Option<u64>, Option<String>) {
    let record = supervised(fixture, "queue");
    let pid = record.as_ref().and_then(|r| r["process"]["pid"].as_u64());
    (pid, record.and_then(|r| r["status"].as_str().map(String::from)))
}

/// The client and monitoring ports of a NATS service `queue`, from `compile --json`.
fn nats_ports(compiled: &Value) -> (u16, u16) {
    let data = &compiled["data"];
    let port = |p: &Value| p.as_u64().unwrap_or_else(|| panic!("{compiled}")) as u16;
    (port(&data["ports"]["queue"]), port(&data["secondary_ports"]["queue.monitor"]))
}

/// The last 20 lines of `path`, or why there are none.
fn tail(path: &Path) -> String {
    match fs::read_to_string(path) {
        Ok(text) => {
            let lines: Vec<&str> = text.lines().collect();
            lines[lines.len().saturating_sub(20)..].join("\n")
        }
        Err(e) => format!("({}: {e})", path.display()),
    }
}

fn accepts(port: u16) -> bool {
    std::net::TcpStream::connect_timeout(&std::net::SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_millis(500)).is_ok()
}

/// The readiness check the supervisor runs for NATS (`stack __http-probe <monitor> /healthz`),
/// run here once: it gives up after 5 seconds and is killed after 10. Its output goes to files,
/// so nothing it started can keep this waiting on a pipe; whatever cannot be run or read is said
/// instead of failing here.
fn healthz_by_hand(fixture: &Fixture, monitor: u16) -> String {
    let stack = std::env::var("STACK_TEST_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_stack").to_string());
    let (out_path, err_path) = (fixture.dir.path().join("healthz-by-hand.out"), fixture.dir.path().join("healthz-by-hand.err"));
    let (out, err) = match (fs::File::create(&out_path), fs::File::create(&err_path)) {
        (Ok(out), Ok(err)) => (out, err),
        (out, err) => return format!("cannot keep the check's output: {:?} {:?}", out.err(), err.err()),
    };
    let mut child = match Command::new(&stack).args(["__http-probe", &monitor.to_string(), "/healthz"]).stdin(Stdio::null()).stdout(out).stderr(err).spawn() {
        Ok(child) => child,
        Err(e) => return format!("{stack} could not be run: {e}"),
    };
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break format!("exit {:?}", status.code()),
            Ok(None) if started.elapsed() > Duration::from_secs(10) => {
                let _ = child.kill();
                let _ = child.wait();
                break "killed after 10 seconds".to_string();
            }
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(e) => break format!("could not be waited for: {e}"),
        }
    };
    let read = |path: &Path| fs::read(path).map_or_else(|e| format!("({e})"), |b| String::from_utf8_lossy(&b[..b.len().min(2048)]).trim().to_string());
    format!("{status} after {:?}, stdout {:?}, stderr {:?}", started.elapsed(), read(&out_path), read(&err_path))
}

/// What a test that failed on NATS service `queue` (the fake, see `servers::install_nats`)
/// needs said: the supervisor's record of it and its status over time, whether its ports
/// accept, its readiness command run by hand, what that check answered so far, and the tails of
/// its log and the supervisor's (each record there starts with its time in Unix milliseconds).
fn nats_diagnostics(fixture: &Fixture, (client, monitor): (u16, u16), since: Instant, timeline: &[String]) -> String {
    let path = |name: &str| fixture.dir.path().join(name);
    let served = fs::read_to_string(path("nats-healthz")).unwrap_or_default();
    let codes: Vec<&str> = served.lines().collect();
    let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis();
    let dir = supervisor_dir_if_any(fixture);
    let log = |name: &str| dir.as_ref().map_or_else(|| "(no supervisor directory)".to_string(), |d| tail(&d.join(name)));
    format!(
        "\n--- queue, {:?} after `up` was started (now {now_ms} ms since the epoch) ---\n\
         supervisor's record: {}\n\
         status over time: [{}]\n\
         client port {client} accepts: {}; monitoring port {monitor} accepts: {}\n\
         `stack __http-probe {monitor} /healthz` by hand: {}\n\
         its health check answered {} times, the last {:?}; the fake's monitoring port listened: {}; its getfqdn(127.0.0.1) took: {}\n\
         --- logs/queue.log ---\n{}\n--- supervisor.log ---\n{}\n---",
        since.elapsed(),
        supervised(fixture, "queue").map_or_else(|| "none".to_string(), |r| r.to_string()),
        timeline.join(", "),
        accepts(client),
        accepts(monitor),
        healthz_by_hand(fixture, monitor),
        codes.len(),
        &codes[codes.len().saturating_sub(5)..],
        path("nats-monitor-listening").exists(),
        fs::read_to_string(path("nats-getfqdn")).map_or_else(|_| "(not finished)".to_string(), |s| s.trim().to_string()),
        log("logs/queue.log"),
        log("supervisor.log"),
    )
}

#[test]
fn a_dependency_can_create_a_local_tools_bin_directory_for_the_next_service() {
    let bundle = format!(r#"[bundle]
name = "test"
[tools]
helper = "path:local"
[services.builder]
run = '''mkdir -p local/bin && cp hello local/bin/helper || exit 1; {LISTEN}'''
[services.web]
depends_on = ["builder"]
run = '''helper || exit 1; {LISTEN}'''
ready_cmd = "helper"
"#);
    start_with_local_helper(&bundle);
}

#[test]
fn service_setup_can_create_a_local_tools_bin_directory_before_launch() {
    let bundle = format!(r#"[bundle]
name = "test"
[tools]
helper = "path:local"
[services.web]
setup = "mkdir -p local/bin && cp hello local/bin/helper"
run = '''helper && {LISTEN}'''
ready_cmd = "helper"
"#);
    start_with_local_helper(&bundle);
}

fn start_with_local_helper(bundle: &str) {
    let fixture = Fixture::with_bundle(bundle);
    let app = fixture.dir.path().join("app");
    fs::create_dir(app.join("local")).unwrap();
    write_exe(&app.join("hello"), "#!/bin/sh\necho ok > helper-ran\n");
    let up = fixture.command(&["up", "--timeout", "7s", "--json"]).output().unwrap();
    fixture.ok(&["down"]);
    assert!(up.status.success(), "{}", String::from_utf8_lossy(&up.stdout));
    assert_eq!(fs::read_to_string(app.join("helper-ran")).unwrap(), "ok\n");
}

/// A preset whose readiness check is the supervisor's own (NATS here; CockroachDB and SpiceDB
/// alike): what depends on it is held back while that check fails, and starts once it passes,
/// without waiting out the deadline.
#[test]
fn a_service_depending_on_a_preset_with_its_own_readiness_check_starts_once_it_is_ready() {
    let fixture = Fixture::with_pins(
        &format!("[bundle]\nname='test'\n[services.queue]\npreset='nats'\nversion='2.10.1'\n[services.api]\nrun='''{LISTEN}'''\ndepends_on=['queue']\n"),
        &[nats_pin("queue", "2.10.1")],
    );
    servers::install_nats(&fixture.dir.path().join("bin"));
    let ports = nats_ports(&json_result(&fixture.ok(&["compile", "--json"])));
    let sick = fixture.dir.path().join("nats-unhealthy");
    fs::write(&sick, "").unwrap();
    fs::write(fixture.dir.path().join("sitecustomize.py"), r#"
import os, socket, threading
from pathlib import Path
root = Path(os.environ["REVIEW_FIXTURE"])
def lookup(host):
    if threading.current_thread() is threading.main_thread() or not (root / "nats-monitor-listening").exists():
        raise AssertionError("reverse DNS during startup: " + host)
    (root / "nats-background-lookup").touch()
    return host
socket.getfqdn = lookup
"#).unwrap();
    let spawned = Instant::now();
    let up = fixture.command(&["up", "--timeout", "30s", "--json"])
        .env("PYTHONPATH", fixture.dir.path())
        .stdout(Stdio::piped()).spawn().unwrap();
    let timeline = std::cell::RefCell::new(Vec::<String>::new());
    let seen = std::cell::RefCell::new(None);
    let observe = || {
        let now = queue_process(&fixture);
        if seen.borrow().as_ref() != Some(&now) {
            timeline.borrow_mut().push(format!("{}ms pid {:?} {:?}", spawned.elapsed().as_millis(), now.0, now.1));
            *seen.borrow_mut() = Some(now);
        }
    };
    wait_until(
        "queue's check failed while it was starting and the lookup ran in the background",
        || {
            observe();
            fixture.dir.path().join("nats-503-served").exists()
                && fixture.dir.path().join("nats-background-lookup").exists()
                && supervised_status(&fixture, "queue").as_deref() == Some("starting")
        },
        || nats_diagnostics(&fixture, ports, spawned, &timeline.borrow()),
    );
    assert!(fixture.supervisor_state()["services"].get("api").is_none(), "api started before queue was ready");
    fs::remove_file(&sick).unwrap();
    let released = Instant::now();
    let out = up.wait_with_output().unwrap();
    eprintln!("up finished {:?} after queue's check was let pass", released.elapsed());
    observe();
    let result = json_result(&out);
    assert!(out.status.success(), "{result}{}", nats_diagnostics(&fixture, ports, spawned, &timeline.borrow()));
    let state = fixture.supervisor_state();
    assert!(state["services"]["queue"].is_object() && state["services"]["api"].is_object(), "{state}");
    fixture.ok(&["down"]);
}

/// Compile a separate service without starting it. Stack keeps the gate outside
/// the ephemeral range and the fixture lock reserves it while no listener exists.
struct ReadyPort {
    port: u16,
    _reservation: Fixture,
}

impl ReadyPort {
    fn reserve() -> Self {
        let reservation = Fixture::with_bundle(WEB);
        Self { port: assigned_port(&reservation, "web"), _reservation: reservation }
    }

    /// Bind after exec. Dropping the group signals and reaps the owner even if another process
    /// holds a copy of the stdin writer. EOF is only a fallback if the harness dies.
    fn listen(&self) -> child::Group {
        use std::io::Read;
        use std::os::{fd::OwnedFd, unix::net::UnixStream};

        const LISTENER: &str = r#"
import os, socket, sys
with socket.create_server(("127.0.0.1", int(sys.argv[1]))) as listener:
    os.write(1, b"+")
    os.read(0, 1)
"#;
        let (mut ready, signal) = UnixStream::pair().unwrap();
        ready.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        let listener = child::Group::spawn(
            Command::new(python::python())
                .args(["-I", "-S", "-c", LISTENER, &self.port.to_string()])
                .stdin(Stdio::piped())
                .stdout(OwnedFd::from(signal)),
        ).unwrap();
        let mut ack = [0];
        ready.read_exact(&mut ack).expect("ready_port listener did not report binding");
        assert_eq!(ack, *b"+");
        listener
    }
}

#[test]
fn a_closed_ready_port_remains_reserved_between_listeners() {
    let gate = ReadyPort::reserve();
    assert!((stack::ports::RANGE_START..=stack::ports::RANGE_END).contains(&gate.port));
    let other = sandbox::FixturePorts::default();
    for _ in 0..2 {
        assert_eq!(other.hold([gate.port]), Err(gate.port));
        assert!(!accepts(gate.port));
        let _listener = gate.listen();
        assert!(accepts(gate.port));
    }
}

/// A preset's declared `ready_port` is its readiness, checked when `up` comes back to it: a
/// running preset whose `ready_port` no longer accepts holds back what depends on it.
#[test]
fn up_again_holds_back_a_dependent_while_a_running_presets_ready_port_is_closed() {
    let gate = ReadyPort::reserve();
    let gate_port = gate.port;
    let listener = gate.listen();
    let fixture = Fixture::with_pins(
        &format!("[bundle]\nname='test'\n[services.queue]\npreset='nats'\nversion='2.10.1'\nready_port={gate_port}\n[services.api]\nrun='''{LISTEN}'''\ndepends_on=['queue']\nsetup='test -f setup-ok'\n"),
        &[nats_pin("queue", "2.10.1")],
    );
    servers::install_nats(&fixture.dir.path().join("bin"));
    fixture.ok(&["compile"]);
    let out = fixture.command(&["up", "--timeout", "20s", "--json"]).output().unwrap();
    let result = json_result(&out);
    assert!(!out.status.success(), "{result}");
    let queue = fixture.supervisor_state()["services"]["queue"]["process"]["pid"].clone();
    assert!(queue.is_u64() && fixture.supervisor_state()["services"].get("api").is_none(), "{result}");
    assert_eq!(result["error"]["code"], "setup_failed", "{result}");
    let detail = &result["error"]["details"][0];
    assert_eq!((detail["service"].as_str(), detail["exit_code"].as_i64()), (Some("api"), Some(1)), "{result}");
    assert_eq!(supervised_status(&fixture, "queue").as_deref(), Some("running"), "{result}");

    drop(listener);
    fs::write(fixture.dir.path().join("app/setup-ok"), "").unwrap();
    let out = fixture.command(&["up", "--timeout", "5s", "--json"]).output().unwrap();
    let result = json_result(&out);
    assert!(!out.status.success(), "{result}");
    assert!(result.to_string().contains("queue did not become ready") && result.to_string().contains("\"not_started\":[\"api\"]"), "{result}");
    let state = fixture.supervisor_state();
    assert_eq!(state["services"]["queue"]["process"]["pid"], queue, "queue was restarted: {state}");
    assert!(state["services"].get("api").is_none(), "up started api while queue's ready_port was closed: {state}");

    let listener = gate.listen();
    fixture.ok(&["up", "--timeout", "20s"]);
    let api = fixture.supervisor_state()["services"]["api"]["process"]["pid"].clone();
    assert!(api.is_u64());
    drop(listener);
    let out = fixture.command(&["restart", "api", "--timeout", "5s", "--json"]).output().unwrap();
    let result = json_result(&out);
    assert_eq!(result["error"]["code"], "dependency_not_ready", "{result}");
    assert!(result.to_string().contains("ready_port is not accepting"), "{result}");
    assert_eq!(fixture.supervisor_state()["services"]["api"]["process"]["pid"], api, "restart replaced api while queue's ready_port was closed");
    fixture.ok(&["down"]);
}

/// `up` that timed out while a preset's own check (the supervisor's) failed leaves the preset
/// starting and what depends on it not started. Once the check passes, the supervisor promotes
/// that same process to running, and `up` again starts the dependent.
#[test]
fn up_again_starts_a_dependent_after_its_presets_readiness_recovers() {
    let fixture = Fixture::with_pins(
        &format!("[bundle]\nname='test'\n[services.queue]\npreset='nats'\nversion='2.10.1'\n[services.api]\nrun='''{LISTEN}'''\ndepends_on=['queue']\n"),
        &[nats_pin("queue", "2.10.1")],
    );
    servers::install_nats(&fixture.dir.path().join("bin"));
    let ports = nats_ports(&json_result(&fixture.ok(&["compile", "--json"])));
    let sick = fixture.dir.path().join("nats-unhealthy");
    fs::write(&sick, "").unwrap();
    let spawned = Instant::now();
    let out = fixture.command(&["up", "--timeout", "3s", "--json"]).output().unwrap();
    let result = json_result(&out);
    assert!(!out.status.success() && result.to_string().contains("\"not_started\":[\"api\"]"), "{result}{}", nats_diagnostics(&fixture, ports, spawned, &[]));
    wait_until("queue's check answered 503", || fixture.dir.path().join("nats-503-served").exists(), || nats_diagnostics(&fixture, ports, spawned, &[]));
    let before = queue_process(&fixture);
    assert!(before.0.is_some() && before.1.as_deref() == Some("starting"), "{}", nats_diagnostics(&fixture, ports, spawned, &[]));
    assert!(fixture.supervisor_state()["services"].get("api").is_none(), "api started before queue was ready");

    fs::remove_file(&sick).unwrap();
    let started = Instant::now();
    let mut up = fixture.command(&["up", "--timeout", "30s", "--json"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut timeline = Vec::new();
    let mut last = None;
    while up.try_wait().unwrap().is_none() {
        let now = queue_process(&fixture);
        if last.as_ref() != Some(&now) {
            timeline.push(format!("{:?} pid {:?} {:?}", started.elapsed(), now.0, now.1));
            last = Some(now);
        }
        thread::sleep(Duration::from_millis(50));
    }
    let out = up.wait_with_output().unwrap();
    let took = started.elapsed();
    let result = json_result(&out);
    eprintln!("up again finished after {took:?}; queue before: {before:?}; queue over time: [{}]", timeline.join(", "));
    assert!(out.status.success(), "up again, after {took:?}: {result}\nqueue before: {before:?}{}", nats_diagnostics(&fixture, ports, started, &timeline));
    assert_eq!(
        queue_process(&fixture),
        (before.0, Some("running".to_string())),
        "queue was not promoted in place{}",
        nats_diagnostics(&fixture, ports, started, &timeline)
    );
    assert!(fixture.supervisor_state()["services"]["api"].is_object());
    fixture.ok(&["down"]);
}

/// What `up` does when the wave it waits for turns ready only after its deadline is the same
/// for a preset the supervisor checks with the preset's own check (NATS) as for a service with
/// a `ready_port`. `up` returns `timed_out`, its cause that the wave did not become ready, with
/// the dependent not started. The wave keeps running and turns ready in place, and nothing
/// starts the dependent then. `up` again starts it.
///
/// The wave is held not ready until `up` returns. The session tests also cover a wave
/// that passes its check on the last look, after the deadline.
#[test]
fn a_wave_ready_only_after_ups_deadline_is_handled_alike_for_a_preset_and_a_ready_port() {
    for kind in ["ready_port", "preset"] {
        let gate = (kind == "ready_port").then(ReadyPort::reserve);
        let (queue, pins) = match &gate {
            Some(gate) => (format!("run='''{LISTEN}'''\nready_port={}\n", gate.port), vec![]),
            None => ("preset='nats'\nversion='2.10.1'\n".to_string(), vec![nats_pin("queue", "2.10.1")]),
        };
        let fixture = Fixture::with_pins(&format!("[bundle]\nname='test'\n[services.queue]\n{queue}[services.api]\nrun='''{LISTEN}'''\ndepends_on=['queue']\n"), &pins);
        servers::install_nats(&fixture.dir.path().join("bin"));
        let compiled = json_result(&fixture.ok(&["compile", "--json"]));
        let sick = fixture.dir.path().join("nats-unhealthy");
        fs::write(&sick, "").unwrap();
        let spawned = Instant::now();
        let out = fixture.command(&["up", "--timeout", "3s", "--json"]).output().unwrap();
        let result = json_result(&out);
        let explain = || match kind {
            "preset" => nats_diagnostics(&fixture, nats_ports(&compiled), spawned, &[]),
            _ => format!(": {:?}", supervised(&fixture, "queue")),
        };
        assert_eq!(result["error"]["code"], "timed_out", "{kind}: {result}{}", explain());
        let cause = &result["error"]["details"][0]["cause"];
        assert_eq!((cause["code"].as_str(), cause["message"].as_str()), (Some("start_failed"), Some("queue did not become ready")), "{kind}: {result}{}", explain());
        assert_eq!(cause["details"], json!([{ "not_started": ["api"] }]), "{kind}: {result}{}", explain());

        fs::remove_file(&sick).unwrap();
        let _listener = gate.as_ref().map(ReadyPort::listen);
        wait_until(
            "queue is ready",
            || supervised_status(&fixture, "queue").as_deref() == Some("running"),
            explain,
        );
        assert!(fixture.supervisor_state()["services"].get("api").is_none(), "{kind}: api started without `up`");
        let out = fixture.command(&["up", "--timeout", "30s", "--json"]).output().unwrap();
        assert!(out.status.success(), "{kind}: {}{}", json_result(&out), explain());
        assert!(fixture.supervisor_state()["services"]["api"].is_object(), "{kind}");
        fixture.ok(&["down"]);
    }
}

#[test]
fn up_again_still_checks_that_a_running_dependency_passes_its_readiness() {
    let fixture = Fixture::with_bundle(&format!(
        "[bundle]\nname='test'\n[services.db]\nrun='''{LISTEN}'''\nready_cmd='test -f db-ready'\n[services.api]\nrun='''{LISTEN}'''\ndepends_on=['db']\n"
    ));
    let app = fixture.dir.path().join("app");
    fs::write(app.join("db-ready"), "").unwrap();
    fixture.ok(&["up"]);
    let again = json_result(&fixture.ok(&["up", "--json"]));
    assert!(again["data"]["checks"].as_array().unwrap().iter().all(|c| c["ready"] == true), "{again}");

    fs::remove_file(app.join("db-ready")).unwrap();
    let out = fixture.command(&["up", "--timeout", "5s", "--json"]).output().unwrap();
    let result = json_result(&out);
    assert!(!out.status.success(), "{result}");
    assert_eq!(result["ok"], false, "{result}");
    assert!(result["error"].to_string().contains("db"), "{result}");
    fs::write(app.join("db-ready"), "").unwrap();
    fixture.ok(&["down"]);
}

#[test]
fn restarting_a_dependent_alone_first_checks_what_it_depends_on_and_changes_nothing_when_it_is_not_ready() {
    let fixture = Fixture::with_bundle(&format!(
        "[bundle]\nname='test'\n[services.db]\nrun='''{LISTEN}'''\nready_cmd='test -f db-ready'\n[services.api]\nrun='''{LISTEN}'''\ndepends_on=['db']\nsetup='echo setup >> setup.log'\n"
    ));
    let (dir, app) = (fixture.dir.path().to_path_buf(), fixture.dir.path().join("app"));
    fs::write(app.join("db-ready"), "").unwrap();
    fixture.ok(&["up"]);
    let log = || fs::read_to_string(app.join("setup.log")).unwrap();
    let pid_of = |name: &str| -> u32 { fixture.session()["services"][name]["pid"].as_u64().unwrap() as u32 };
    assert_eq!(log(), "setup\n");
    let pid = pid_of("api");

    let caller_path: std::cell::RefCell<Option<std::path::PathBuf>> = std::cell::RefCell::new(None);
    let refused = |case: &str| {
        let session = fs::read(app.join(".stack/session.json")).unwrap();
        let mut restart = fixture.command(&["restart", "api", "--json"]);
        if let Some(path) = &*caller_path.borrow() {
            restart.env("PATH", path);
        }
        let out = restart.output().unwrap();
        let error = json_result(&out)["error"].clone();
        assert!(!out.status.success(), "{case}: {error}");
        assert_eq!(error["code"], "dependency_not_ready", "{case}: {error}");
        assert!(error["message"].as_str().unwrap().contains("api depends on db"), "{case}: {error}");
        assert!(error["hint"].as_str().unwrap().contains("stack restart db"), "{case}: {error}");
        assert_eq!(log(), "setup\n", "{case}: api was set up");
        assert!(pid_alive(pid), "{case}: the running api was stopped");
        assert_eq!(fs::read(app.join(".stack/session.json")).unwrap(), session, "{case}: the session record changed");
        error
    };
    fs::remove_file(app.join("db-ready")).unwrap();
    let error = refused("db not ready");
    assert!(error.to_string().contains("ready_cmd"), "{error}");
    let no_shell = dir.join("no-shell");
    fs::create_dir(&no_shell).unwrap();
    *caller_path.borrow_mut() = Some(no_shell.clone());

    let error = refused("db's ready_cmd cannot run");
    assert!(error["message"].as_str().unwrap().contains("could not be run"), "{error}");
    assert!(error.to_string().contains("cannot run it through sh"), "{error}");
    *caller_path.borrow_mut() = None;
    fs::write(app.join("db-ready"), "").unwrap();
    let db = pid_of("db");
    unsafe { libc::kill(db as i32, libc::SIGKILL) };
    let gone = Instant::now() + Duration::from_secs(5);
    while pid_alive(db) && Instant::now() < gone {
        thread::sleep(Duration::from_millis(20));
    }
    refused("db stopped");

    fixture.ok(&["up"]);
    assert_eq!(log(), "setup\nsetup\n");
    let pid = pid_of("api");
    let restarted = json_result(&fixture.ok(&["restart", "api", "--json"]));
    assert_eq!(restarted["data"]["restarted"], json!(["api"]), "{restarted}");
    assert_eq!(log(), "setup\nsetup\nsetup\n");
    assert_ne!(pid_of("api"), pid, "api was not started anew");
    assert!(!pid_alive(pid));
    fixture.ok(&["down"]);
}

/// A bundle whose `web` setup records its PID in `setup-ready` and waits; on SIGTERM it exits 0
/// (`graceful`), or ignores it. `api`'s setup, run after it, would log to `api-setup.log`.
fn cancellable_setup(graceful: bool) -> Fixture {
    let trap = if graceful { "trap \"exit 0\" TERM" } else { "trap \"\" TERM" };
    Fixture::with_bundle(&format!(
        "[bundle]\nname='test'\n[services.web]\nrun='true'\nsetup='{trap}; echo $$ > setup-ready; sleep 30 & wait; echo after-wait >> setup-ready'\n[services.api]\nrun='true'\nsetup='echo api >> api-setup.log'\n"
    ))
}

/// The setup's PID, once it is waiting.
fn setup_waiting(app: &Path) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(pid) = fs::read_to_string(app.join("setup-ready")).ok().and_then(|s| s.lines().next()?.trim().parse().ok()) {
            return pid;
        }
        assert!(Instant::now() < deadline, "setup never started");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_signal_during_setup_cancels_the_start_however_the_setup_ends() {
    let mut sentinel = Command::new("sleep").arg("60").spawn().unwrap();
    for graceful in [true, false] {
        let fixture = cancellable_setup(graceful);
        let (dir, app) = (fixture.dir.path(), fixture.dir.path().join("app"));
        let mut stack = fixture.command(&["--json", "up", "--timeout", "1m"]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        let setup = setup_waiting(&app);
        let (status, _) = terminate(&mut stack, (!graceful).then_some(Duration::from_millis(300)));
        let mut stdout = String::new();
        std::io::Read::read_to_string(stack.stdout.as_mut().unwrap(), &mut stdout).unwrap();
        let result: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("graceful={graceful}: {e}: {stdout:?}"));
        assert_eq!(status.code(), Some(143), "graceful={graceful}: {status:?} {result}");
        let error = &result["error"];
        assert_eq!(error["code"], "cancelled", "graceful={graceful}: {result}");
        assert!(error["message"].as_str().unwrap().contains("web's setup"), "{result}");
        assert!(gone_soon(setup), "graceful={graceful}: setup {setup} outlived stack");
        assert!(!app.join("api-setup.log").exists(), "graceful={graceful}: api's setup ran after the cancel");
        assert!(!dir.join("start-requests.log").exists(), "graceful={graceful}: a service was requested after the cancel");
        let status = json_result(&fixture.command(&["status", "--json"]).output().unwrap());
        assert_eq!(status["data"]["healthy"], false, "{status}");
        assert_eq!(status["data"]["session"]["launching"], true, "{status}");
        fixture.ok(&["down"]);
    }
    assert!(sentinel.try_wait().unwrap().is_none(), "an unrelated process was signalled");
    let _ = sentinel.kill();
    let _ = sentinel.wait();
}

#[test]
fn a_signal_to_the_mcp_server_during_setup_cancels_the_start_and_ends_the_server() {
    let fixture = cancellable_setup(true);
    let (dir, app) = (fixture.dir.path(), fixture.dir.path().join("app"));
    let mut server = fixture.command(&["mcp"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let call = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"stack_up","arguments":{"dir":app,"timeout_secs":60}}});
    use std::io::Write;
    let mut input = server.stdin.take().unwrap();
    writeln!(input, "{call}").unwrap();
    let setup = setup_waiting(&app);
    let (status, _) = terminate(&mut server, None);
    assert_eq!(status.code(), Some(143), "{status:?}");
    let mut stdout = String::new();
    std::io::Read::read_to_string(server.stdout.as_mut().unwrap(), &mut stdout).unwrap();
    let response: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| panic!("{e}: {stdout:?}"));
    let envelope = &response["result"]["structuredContent"];
    assert_eq!(envelope["error"]["code"], "cancelled", "{response}");
    assert_eq!(response["result"]["isError"], true, "{response}");
    assert!(gone_soon(setup), "setup {setup} outlived the server");
    assert!(!app.join("api-setup.log").exists() && !dir.join("start-requests.log").exists(), "work went on after the cancel");
    drop(input);
    fixture.ok(&["down"]);
}

#[test]
fn data_a_previous_checkout_at_this_path_left_is_moved_aside_and_this_checkouts_is_kept() {
    let fixture = Fixture::with_bundle(WEB);
    fixture.postgres_web();
    let data = fixture.earlier_data();
    let marker_file = ".stack-daemon-version";
    let marker = data.with_file_name("web.stack-checkout");
    let token = stack::checkout::token(&fixture.dir.path().join("app")).unwrap();
    let aside = || fs::read_dir(data.parent().unwrap()).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with("web.replaced-")).collect::<Vec<_>>();
    fs::write(data.join("legacy"), "").unwrap();
    let up = json_result(&fixture.ok(&["up", "--json"]));
    assert!(up["data"].get("warnings").is_none(), "{up}");
    assert!(data.join("legacy").exists());
    assert!(!fixture.dir.path().join("initdb.log").exists(), "existing data is never initialised again");
    let owner: Value = serde_json::from_slice(&fs::read(&marker).unwrap()).unwrap();
    assert_eq!(owner["checkout"], token.as_str());
    fixture.ok(&["down"]);

    let up = json_result(&fixture.ok(&["up", "--json"]));
    assert!(up["data"].get("warnings").is_none() && data.join("legacy").exists() && aside().is_empty(), "{up}");
    fixture.ok(&["down"]);

    fs::write(&marker, json!({ "checkout": "a-deleted-checkout" }).to_string()).unwrap();
    let up = json_result(&fixture.ok(&["up", "--json"]));
    let warning = up["data"]["warnings"][0].as_str().unwrap_or_else(|| panic!("{up}"));
    assert!(warning.starts_with("web: data an earlier checkout") && warning.contains("starts with empty data"), "{warning}");
    let moved = aside();
    assert_eq!(moved.len(), 2, "the directory and its marker: {moved:?}");
    let moved_dir = data.with_file_name(moved.iter().find(|n| !n.ends_with(".stack-checkout")).unwrap());
    assert!(moved_dir.join("legacy").exists(), "kept, not deleted");
    assert!(!data.join("legacy").exists(), "this checkout starts empty");
    assert!(fs::read_to_string(fixture.dir.path().join("initdb.log")).unwrap().contains("-U postgres --auth=trust"), "a new cluster");
    assert_eq!(fs::read_to_string(data.join(marker_file)).unwrap(), "postgres:17");
    let owner: Value = serde_json::from_slice(&fs::read(&marker).unwrap()).unwrap();
    assert_eq!(owner["checkout"], token.as_str());
    fixture.ok(&["down"]);
}

#[test]
fn down_confirms_only_once_a_lost_service_is_gone_even_when_it_outlives_its_port() {
    let fixture = Fixture::with_bundle(WEB);
    let port = assigned_port(&fixture, "web");
    let token = stack::checkout::token(&fixture.dir.path().join("app")).unwrap();
    let lost = lost_service_with(port, &token, OnTerm::ClosePort);
    let down = json_result(&fixture.ok(&["down", "--json"]));
    assert_eq!(down["data"]["confirmed"], true, "{down}");
    assert!(!pid_alive(lost.listener), "confirmed while the listener lived");
}

#[test]
fn down_confirms_only_once_every_process_of_a_lost_service_is_gone() {
    let fixture = Fixture::with_bundle(WEB);
    let port = assigned_port(&fixture, "web");
    let token = stack::checkout::token(&fixture.dir.path().join("app")).unwrap();
    let lost = lost_service_with(port, &token, OnTerm::KeepWorker);
    let worker = lost.worker.unwrap();
    let down = json_result(&fixture.ok(&["down", "--json"]));
    assert_eq!(down["data"]["confirmed"], true, "{down}");
    assert!(!pid_alive(worker), "confirmed while the worker lived");
    assert!(down["data"]["stopped"].as_array().unwrap().iter().any(|s| s["pid"] == worker), "{down}");
}

#[test]
fn down_stops_a_process_a_lost_service_starts_while_it_stops() {
    let fixture = Fixture::with_bundle(WEB);
    let port = assigned_port(&fixture, "web");
    let token = stack::checkout::token(&fixture.dir.path().join("app")).unwrap();
    let respawned = fixture.dir.path().join("respawned");
    let lost = lost_service_with(port, &token, OnTerm::Respawn(&respawned));
    let down = json_result(&fixture.ok(&["down", "--json"]));
    let worker: u32 = fs::read_to_string(&respawned).unwrap().trim().parse().unwrap();
    let cleanup = Lost { wrapper: worker, listener: worker, worker: Some(worker) };
    assert_eq!(down["data"]["confirmed"], true, "{down}");
    assert!(!pid_alive(worker), "confirmed while the worker it started lived: {down}");
    drop((cleanup, lost));
}

#[test]
fn down_stops_a_service_child_that_keeps_the_port_after_the_supervisor_stops_its_leader() {
    let fixture = Fixture::with_bundle(WEB);
    let port = assigned_port(&fixture, "web");
    let token = stack::checkout::token(&fixture.dir.path().join("app")).unwrap();
    supervise_listener(&fixture, port);
    fixture.ok(&["up"]);
    let tracked = fixture.dir.path().join("pf-tracked-pid");
    let old: i32 = fs::read_to_string(&tracked).unwrap().trim().parse().unwrap();
    unsafe { libc::kill(old, libc::SIGKILL) };
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
        thread::sleep(Duration::from_millis(50));
    }
    let lost = lost_service(port, &token);
    fs::write(&tracked, lost.wrapper.to_string()).unwrap();
    let started = Instant::now();
    let down = json_result(&fixture.ok(&["down", "--json"]));
    assert_eq!(down["data"]["confirmed"], true, "{down}");
    assert!(started.elapsed() < Duration::from_secs(15), "waited {:?} before stopping it", started.elapsed());
    assert!(!pid_alive(lost.wrapper) && !pid_alive(lost.listener), "{down}");
}

/// A service process the supervisor launched and then lost track of, as the supervisor Stack
/// 0.1.x ran did with a start it was still recording when it was told to stop: a wrapper leading
/// its own session (as a supervisor starts each service) with a child listening on `port`, both with
/// `token` in their environment, orphaned to init. Killed with its session when dropped.
struct Lost {
    wrapper: u32,
    listener: u32,
    /// A worker beside the listener, in the same group, that ignores SIGTERM, when asked for.
    worker: Option<u32>,
}

impl Drop for Lost {
    fn drop(&mut self) {
        unsafe { libc::kill(-(self.wrapper as i32), libc::SIGKILL) };
        if let Some(worker) = self.worker {
            unsafe { libc::kill(worker as i32, libc::SIGKILL) };
        }
    }
}

fn lost_service(port: u16, token: &str) -> Lost {
    lost_service_with(port, token, OnTerm::Exit)
}

enum OnTerm<'a> {
    Exit,
    ClosePort,
    KeepWorker,
    Respawn(&'a Path),
    /// End, and until then add a line to the file for each connection accepted.
    ExitLogging(&'a Path),
}

fn lost_service_with(port: u16, token: &str, mode: OnTerm<'_>) -> Lost {
    let script = r#"
import os, subprocess, sys
if sys.argv[1] == "launch":
    wrapper = subprocess.Popen([sys.executable, "-c", sys.argv[2], "wrap", *sys.argv[2:]], start_new_session=True, stdout=subprocess.PIPE, text=True)
    print(wrapper.pid, wrapper.stdout.readline().strip(), flush=True)
    os._exit(0)
listen = """
import os, signal, socket, subprocess, sys, time
s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind(('127.0.0.1', int(sys.argv[1]))); s.listen()
def respawn(*_):
    worker = subprocess.Popen([sys.executable, '-c', 'import time; [time.sleep(1) for _ in range(600)]'])
    open(os.environ['LOST_RESPAWNED'], 'w').write(str(worker.pid))
    os._exit(0)
if sys.argv[2] == 'close': signal.signal(signal.SIGTERM, lambda *_: s.close())
if sys.argv[2] == 'respawn': signal.signal(signal.SIGTERM, respawn)
print('ready', flush=True)
while sys.argv[2] == 'log':
    c = s.accept()[0]; open(os.environ['LOST_CONNECTIONS'], 'a').write('+\\n'); c.close()
[time.sleep(1) for _ in range(600)]
"""
child = subprocess.Popen([sys.executable, "-c", listen, sys.argv[3], sys.argv[4]], stdout=subprocess.PIPE, text=True)
child.stdout.readline()
worker = None
if sys.argv[4] == "worker":
    worker = subprocess.Popen([sys.executable, "-c", "import signal,time; signal.signal(signal.SIGTERM, signal.SIG_IGN); print('ready', flush=True); [time.sleep(1) for _ in range(600)]"], stdout=subprocess.PIPE, text=True)
    worker.stdout.readline()
print(child.pid, worker.pid if worker else 0, flush=True)
child.wait()
"#;
    let mut command = Command::new(python::python());
    let action = match mode {
        OnTerm::Exit => "exit",
        OnTerm::ClosePort => "close",
        OnTerm::KeepWorker => "worker",
        OnTerm::Respawn(path) => {
            command.env("LOST_RESPAWNED", path);
            "respawn"
        }
        OnTerm::ExitLogging(path) => {
            command.env("LOST_CONNECTIONS", path);
            "log"
        }
    };
    let out = command
        .args(["-c", script, "launch", script, &port.to_string(), action])
        .env("STACK_CHECKOUT_TOKEN", token)
        .stderr(Stdio::inherit())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let mut pids = text.split_whitespace().map(|p| p.parse::<u32>().unwrap_or_else(|_| panic!("{text}")));
    Lost { wrapper: pids.next().unwrap(), listener: pids.next().unwrap(), worker: pids.next().filter(|p| *p != 0) }
}

#[test]
fn a_service_process_the_supervisor_lost_is_stopped_by_up_and_down_never_called_foreign() {
    let fixture = Fixture::with_bundle(WEB);
    let port = assigned_port(&fixture, "web");
    let token = stack::checkout::token(&fixture.dir.path().join("app")).unwrap();
    supervise_listener(&fixture, port);

    let lost = lost_service(port, &token);
    let up = json_result(&fixture.ok(&["up", "--json"]));
    let step = |up: &Value, name: &str| up["data"]["steps"].as_array().unwrap().iter().find(|s| s["step"] == name).unwrap().clone();
    let stopped = json!([{ "service": "web", "port": port, "pid": lost.listener, "unrecorded": true }]);
    assert_eq!(step(&up, "stop_previous")["detail"]["stopped"], stopped, "{up}");
    assert!(!pid_alive(lost.wrapper) && !pid_alive(lost.listener), "the wrapper and its listener were both stopped");
    assert_eq!(up["data"]["checks"][0]["ready"], true, "{up}");
    let supervised: u32 = fs::read_to_string(fixture.dir.path().join("pf-tracked-pid")).unwrap().trim().parse().unwrap();
    unsafe { libc::kill(supervised as i32, libc::SIGKILL) };
    let gone = Instant::now() + Duration::from_secs(5);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() && Instant::now() < gone {
        thread::sleep(Duration::from_millis(10));
    }
    let lost = lost_service(port, &token);
    let up = json_result(&fixture.ok(&["up", "--json"]));
    assert_eq!(step(&up, "ports")["detail"]["stopped"], json!([{ "service": "web", "port": port, "pid": lost.listener, "unrecorded": true }]), "{up}");
    assert!(!pid_alive(lost.wrapper) && !pid_alive(lost.listener));
    fixture.ok(&["down"]);

    let lost = lost_service(port, &token);
    let down = json_result(&fixture.ok(&["down", "--json"]));
    assert_eq!(down["data"]["confirmed"], true, "{down}");
    let stopped = json!({ "service": "web", "port": port, "pid": lost.listener, "unrecorded": true });
    assert!(down["data"]["stopped"].as_array().unwrap().contains(&stopped), "{down}");
    assert!(down["data"].get("conflicts").is_none(), "{down}");
    assert!(!pid_alive(lost.wrapper) && !pid_alive(lost.listener));

    let lost = lost_service(port, "another-checkout");
    let out = fixture.command(&["up", "--json"]).output().unwrap();
    assert_eq!(json_result(&out)["error"]["code"], "port_conflict");
    let down = json_result(&fixture.ok(&["down", "--json"]));
    assert_eq!(down["data"]["conflicts"][0]["holder"]["pid"], lost.listener, "{down}");
    assert!(pid_alive(lost.wrapper) && pid_alive(lost.listener), "a foreign process was signalled");
}

/// A supervisor stopped by a signal; it goes on when this is dropped.
struct Paused(i32);

impl Paused {
    fn new(fixture: &Fixture) -> Self {
        let pid = fixture.supervisor_state()["supervisor"]["pid"].as_u64().unwrap() as i32;
        unsafe { libc::kill(pid, libc::SIGSTOP) };
        Self(pid)
    }
}

impl Drop for Paused {
    fn drop(&mut self) {
        unsafe { libc::kill(self.0, libc::SIGCONT) };
    }
}

/// Lines in the file a listener adds one to for each connection it accepts, before it closes it.
/// `up` connects to a port each time it looks at who listens there.
fn connections(log: &Path) -> usize {
    fs::read_to_string(log).unwrap_or_default().lines().count()
}

/// A paused supervisor whose record is set aside is one that has not recorded the service it
/// started yet.
#[test]
fn up_waits_for_a_live_supervisor_to_record_a_listener_and_never_stops_it() {
    let logging = r#"exec "$REVIEW_PYTHON" -c 'import os,socket
here=os.environ["REVIEW_FIXTURE"]; open(here+"/pf-tracked-pid","w").write(str(os.getpid()))
s=socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind(("127.0.0.1", int(os.environ["PORT"]))); s.listen()
while True: c=s.accept()[0]; open(here+"/connections","a").write("+\n"); c.close()'"#;
    let fixture = Fixture::with_bundle(&format!("[bundle]\nname='test'\n[services.web]\nrun='''{logging}'''\n"));
    let (port, log) = (assigned_port(&fixture, "web"), fixture.dir.path().join("connections"));
    fixture.ok(&["up"]);
    let service = service_pid(&fixture);
    let (record, aside) = (fixture.supervisor_dir().join("state.json"), fixture.dir.path().join("aside.json"));
    let paused = Paused::new(&fixture);
    fs::rename(&record, &aside).unwrap();

    let started = Instant::now();
    let cut_short = json_result(&fixture.command(&["up", "--json", "--timeout", "2s"]).output().unwrap());
    let waited = started.elapsed();
    assert!(pid_alive(service), "the service of a live supervisor was stopped: {cut_short}");
    assert_eq!(cut_short["error"]["code"], "timed_out", "{cut_short}");
    assert!(waited < Duration::from_secs(9), "waited {waited:?} for a deadline of 2s");

    let started = Instant::now();
    let refused = json_result(&fixture.command(&["up", "--json", "--timeout", "25s"]).output().unwrap());
    let waited = started.elapsed();
    assert!(pid_alive(service), "the service of a live supervisor was stopped: {refused}");
    assert_eq!(refused["error"]["code"], "start_failed", "{refused}");
    assert!(waited < Duration::from_secs(20), "waited {waited:?} for a supervisor that has 10s to answer");

    let mut own = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    assert_eq!(std::io::Read::read(&mut own, &mut [0]).unwrap(), 0);
    let before = connections(&log);
    let up = fixture.command(&["up", "--json", "--timeout", "1m"]).stdout(Stdio::piped()).spawn().unwrap();
    wait_until("up finds a listener that is not recorded", || connections(&log) > before, String::new);
    fs::rename(&aside, &record).unwrap();
    drop(paused);
    let up = json_result(&up.wait_with_output().unwrap());
    assert_eq!(up["data"]["checks"][0]["pid"], service, "{up}");
    assert_eq!(service_pid(&fixture), service);
    fixture.ok(&["down"]);
}

/// A wanted service whose earlier process is still recorded as stopping is started once that ended:
/// the supervisor paused here has done so, and recorded neither.
#[test]
fn up_never_stops_what_a_supervisor_started_after_a_slow_stop_and_has_not_recorded() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    fixture.ok(&["up"]);
    let service = service_pid(&fixture);
    let record = fixture.supervisor_dir().join("state.json");
    let current = fixture.supervisor_state();
    let paused = Paused::new(&fixture);
    let mut ended = Command::new("sleep").arg("60").spawn().unwrap();
    let mut state = current.clone();
    state["services"]["web"]["process"] = json!(stack::supervisor::Proc::observe(ended.id()));
    state["services"]["web"]["group"] = json!(ended.id());
    state["services"]["web"]["status"] = json!("stopping");
    ended.kill().unwrap();
    ended.wait().unwrap();
    fs::write(&record, state.to_string()).unwrap();

    let cut_short = json_result(&fixture.command(&["up", "--json", "--timeout", "2s"]).output().unwrap());
    assert!(pid_alive(service), "a service its supervisor had not recorded yet was stopped: {cut_short}");
    assert_eq!(cut_short["error"]["code"], "timed_out", "{cut_short}");
    fs::write(&record, current.to_string()).unwrap();
    drop(paused);
    let up = json_result(&fixture.ok(&["up", "--json"]));
    assert_eq!(up["data"]["checks"][0]["pid"], service, "{up}");
    fixture.ok(&["down"]);
}

/// The supervisor dies once `up` has read its record and looked at the port a second time, or, when
/// that record answers only an earlier request, once `up` has looked and has nothing to go by yet.
#[test]
fn up_starts_nothing_before_the_setups_when_the_supervisor_it_waits_for_dies() {
    for behind in [false, true] {
        let service = |name: &str| format!("[services.{name}]\nrun='''echo {name} >> \"$REVIEW_FIXTURE/runs\"; {LISTEN}'''\n");
        let fixture = Fixture::with_bundle(&format!("[bundle]\nname='test'\n{}setup='test ! -f fail || exit 4'\n{}", service("web"), service("api")));
        let (dir, log) = (fixture.dir.path(), fixture.dir.path().join("connections"));
        fixture.ok(&["up"]);
        let web = fixture.supervisor_state()["services"]["web"]["process"]["pid"].as_u64().unwrap();
        unsafe { libc::kill(web as i32, libc::SIGKILL) };
        wait_until("the supervisor records web's end", || supervised_status(&fixture, "web").as_deref() == Some("failed"), String::new);
        let lost = lost_service_with(assigned_port(&fixture, "web"), &stack::checkout::token(&dir.join("app")).unwrap(), OnTerm::ExitLogging(&log));
        fs::write(dir.join("app/fail"), "").unwrap();
        let paused = Paused::new(&fixture);
        if behind {
            let mut state = fixture.supervisor_state();
            state["applied"] = json!(0);
            fs::write(fixture.supervisor_dir().join("state.json"), state.to_string()).unwrap();
        }
        let request = || fs::read(fixture.supervisor_dir().join("spec.json")).unwrap();
        let asked = request();

        let looks = if behind { 1 } else { 2 };
        let up = fixture.command(&["up", "--json", "--timeout", "1m"]).stdout(Stdio::piped()).spawn().unwrap();
        wait_until("up has looked at web's port", || connections(&log) >= looks || request() != asked, String::new);
        let unasked = request() == asked;
        unsafe { libc::kill(paused.0, libc::SIGKILL) };
        let up = json_result(&up.wait_with_output().unwrap());
        let mut runs: Vec<String> = fs::read_to_string(dir.join("runs")).unwrap().lines().map(String::from).collect();
        runs.sort_unstable();
        assert_eq!(up["error"]["code"], "setup_failed", "behind {behind}: {runs:?} {up}");
        assert_eq!(runs, ["api", "web"], "behind {behind}: a service was started before the setup: {up}");
        assert!(unasked, "behind {behind}: the supervisor was asked for something: {up}");
        assert!(!pid_alive(lost.listener), "behind {behind}: {up}");
        fixture.ok(&["down"]);
    }
}

#[test]
fn a_recorded_service_on_another_services_port_is_a_conflict_and_never_stopped() {
    let both = r#"exec "$REVIEW_PYTHON" -c 'import os,socket,time
open("db-pid","w").write(str(os.getpid()))
def listen(port):
    s=socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind(("127.0.0.1", port)); s.listen(); return s
own=listen(int(os.environ["PORT"]))
while not os.path.exists("take"): time.sleep(0.01)
other=listen(int(open("take").read()))
time.sleep(600)'"#;
    let fixture = Fixture::with_bundle(&format!("[bundle]\nname='test'\n[services.web]\nrun='''{LISTEN}'''\n[services.db]\nrun='''{both}'''\n"));
    let app = fixture.dir.path().join("app");
    let port = assigned_port(&fixture, "web");
    fixture.ok(&["up"]);
    let db: u32 = fs::read_to_string(app.join("db-pid")).unwrap().parse().unwrap();
    unsafe { libc::kill(service_pid(&fixture) as i32, libc::SIGKILL) };
    wait_until("web's port closes", || !accepts(port), String::new);
    fs::write(app.join("take.new"), port.to_string()).unwrap();
    fs::rename(app.join("take.new"), app.join("take")).unwrap();
    wait_until("db listens on web's port", || accepts(port), String::new);
    let up = json_result(&fixture.command(&["up", "--json"]).output().unwrap());
    assert!(pid_alive(db), "a recorded service was stopped: {up}");
    assert_eq!(up["error"]["code"], "port_conflict", "{up}");
    assert_eq!(up["error"]["details"][0]["holder"]["pid"], db, "{up}");
    fixture.ok(&["down"]);
}

/// `web`'s setup of a killed `up` still runs, on the data a restore replaces.
/// Nothing `up` can read names the running service: the supervisor has not recorded it yet, and the
/// session is the one saved before the start, or none. The stop `up` asks for still ends it.
#[test]
fn an_up_that_fails_after_it_stopped_a_service_no_record_named_says_that_services_changed() {
    for saved in [true, false] {
        let fixture = Fixture::with_bundle(WEB);
        supervise_listener(&fixture, assigned_port(&fixture, "web"));
        fixture.ok(&["up"]);
        let service = service_pid(&fixture);
        let mut session = fixture.session();
        session["launching"] = json!(true);
        for field in ["pid", "started_at_ms", "data_dir"] {
            session["services"]["web"].as_object_mut().unwrap().remove(field);
        }
        session["services"]["web"]["verified_at"] = json!(0);
        for path in fixture.session_paths() {
            fs::write(path, session.to_string()).unwrap();
        }
        if !saved {
            fixture.remove_session_records();
        }
        let paused = Paused::new(&fixture);
        fs::rename(fixture.supervisor_dir().join("state.json"), fixture.dir.path().join("aside.json")).unwrap();
        fixture.reassign_ports();
        let _squatter = std::net::TcpListener::bind(("127.0.0.1", assigned_port(&fixture, "web"))).unwrap();

        let up = fixture.command(&["up", "--json"]).stdout(Stdio::piped()).spawn().unwrap();
        let asked = || serde_json::from_slice::<Value>(&fs::read(fixture.supervisor_dir().join("spec.json")).unwrap()).unwrap()["shutdown"] == true;
        wait_until("up asks the supervisor to stop", asked, String::new);
        assert!(pid_alive(service), "saved {saved}: the service ended before the supervisor went on");
        drop(paused);
        let up = json_result(&up.wait_with_output().unwrap());
        assert_eq!(up["error"]["code"], "port_conflict", "saved {saved}: {up}");
        assert!(!pid_alive(service), "saved {saved}: {up}");
        assert_eq!(up["error"]["details"].as_array().unwrap().last().unwrap()["changed"], true, "saved {saved}: {up}");
        fixture.ok(&["down"]);
        let after_down = json_result(&fixture.command(&["up", "--json"]).output().unwrap());
        assert_eq!(after_down["error"]["code"], "port_conflict", "saved {saved}: {after_down}");
        assert_eq!(after_down["error"]["details"].as_array().unwrap().last().unwrap()["changed"], false, "saved {saved}: nothing ran: {after_down}");
    }
}

#[test]
fn a_snapshot_is_never_restored_under_a_setup_whose_up_was_killed() {
    let fixture = Fixture::with_bundle(&format!("{WEB}setup='test ! -f hold || {{ echo $$ > setup-pid.new; mv setup-pid.new setup-pid; exec sleep 20; }}'\n"));
    let app = fixture.dir.path().join("app");
    let (_, data) = up_with_data(&fixture, &[], 64);
    fs::write(data.join("rows"), "before").unwrap();
    fixture.ok(&["snapshot", "save", "base"]);
    fs::write(data.join("rows"), "after").unwrap();
    fixture.ok(&["down"]);
    fs::write(app.join("hold"), "").unwrap();
    let mut up = fixture.command(&["up"]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    wait_until("the setup runs", || app.join("setup-pid").exists(), String::new);
    let setup: u32 = fs::read_to_string(app.join("setup-pid")).unwrap().trim().parse().unwrap();
    let registry = fixture.dir.path().join("state/commands").join(format!("{}.json", stack::checkout::identity(&app).unwrap()));
    let recorded = || fs::read(&registry).is_ok_and(|all| String::from_utf8_lossy(&all).contains(&format!("\"pid\": {setup},")));
    wait_until("the setup is recorded", recorded, || format!(": {:?}", fs::read_to_string(&registry)));
    up.kill().unwrap();
    up.wait().unwrap();
    fs::remove_file(app.join("hold")).unwrap();
    let restore = json_result(&fixture.command(&["snapshot", "restore", "base", "--json"]).output().unwrap());
    let interrupted = fixture.dir.path().join("state/init").join(format!("{}.staging.json", stack::state::project_key(&app.canonicalize().unwrap())));
    fs::create_dir_all(interrupted.parent().unwrap()).unwrap();
    fs::write(&interrupted, r#"{"dir":"/","identity":[0,0],"services":[]}"#).unwrap();
    let beside_interrupted = [&["up"][..], &["restart"], &["snapshot", "save", "other"], &["snapshot", "restore", "base"]]
        .map(|args| (args, json_result(&fixture.command(&[args, &["--json"]].concat()).output().unwrap())));
    fs::remove_file(&interrupted).unwrap();
    let kept = pid_alive(setup);
    unsafe { libc::kill(setup as i32, libc::SIGKILL) };
    assert!(kept, "the setup was stopped: {restore}");
    assert_eq!(fs::read_to_string(data.join("rows")).unwrap(), "after", "data replaced under a running setup: {restore}");
    assert_eq!(restore["error"]["code"], "session_busy", "{restore}");
    assert_eq!(restore["error"]["details"][0]["pid"], setup, "{restore}");
    for (args, refused) in beside_interrupted {
        assert_eq!(refused["error"]["code"], "session_busy", "{args:?} with an interrupted preparation: {refused}");
        assert_eq!(refused["error"]["details"][0]["pid"], setup, "{args:?}: {refused}");
    }
    fixture.ok(&["down"]);
}

#[test]
fn a_foreign_listener_on_the_new_port_of_a_changed_generation_is_a_conflict_after_the_old_stops() {
    let fixture = Fixture::with_bundle(WEB);
    let old = assigned_port(&fixture, "web");
    supervise_listener(&fixture, old);
    fixture.ok(&["up", "--json"]);
    let pid: u32 = fs::read_to_string(fixture.dir.path().join("pf-tracked-pid")).unwrap().trim().parse().unwrap();

    fixture.reassign_ports();
    let new = assigned_port(&fixture, "web");
    let _squatter = std::net::TcpListener::bind(("127.0.0.1", new)).unwrap();

    let started = Instant::now();
    let out = fixture.command(&["up", "--json"]).output().unwrap();
    let result = json_result(&out);
    assert_eq!(result["error"]["code"], "port_conflict", "{result}");
    assert!(started.elapsed() < Duration::from_secs(10), "waited on the foreign listener");
    assert_eq!(result["error"]["details"][0]["port"], new);
    let steps = result["error"]["details"].as_array().unwrap().last().unwrap()["steps"].clone();
    assert!(steps.as_array().unwrap().iter().any(|s| s["step"] == "stop_previous" && s["status"] == "ok"), "{steps}");
    assert!(!pid_alive(pid), "old service survived the generation change");
    assert!(std::net::TcpStream::connect(("127.0.0.1", old)).is_err());
}

#[test]
fn down_during_a_changed_generation_stops_the_old_service_and_reports_the_new_ports_squatter() {
    let fixture = Fixture::with_bundle(WEB);
    let old = assigned_port(&fixture, "web");
    supervise_listener(&fixture, old);
    fixture.ok(&["up", "--json"]);
    let pid: u32 = fs::read_to_string(fixture.dir.path().join("pf-tracked-pid")).unwrap().trim().parse().unwrap();
    fixture.reassign_ports();
    let new = assigned_port(&fixture, "web");
    let _squatter = std::net::TcpListener::bind(("127.0.0.1", new)).unwrap();

    let started = Instant::now();
    let down = json_result(&fixture.ok(&["down", "--json"]));
    assert!(started.elapsed() < Duration::from_secs(10), "waited on the foreign listener");
    assert_eq!(down["data"]["confirmed"], true);
    assert_eq!(down["data"]["stopped"][0]["pid"], pid);
    assert_eq!(down["data"]["conflicts"][0]["port"], new, "{down}");
    assert!(!pid_alive(pid));
}

fn pid_alive(pid: u32) -> bool {
    stack::procinfo::process(pid).is_some()
}

#[test]
fn a_pinned_port_held_by_another_program_points_at_the_override() {
    let fixture = Fixture::with_bundle(WEB);
    let squatter = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = squatter.local_addr().unwrap().port();
    fs::write(
        fixture.dir.path().join("app/stack.toml"),
        format!("[[use]]\nbundle='path:../bundle'\n[override.services.web]\nrun='true'\nport = {port}\n"),
    )
    .unwrap();
    fixture.ok(&["compile"]);
    let out = fixture.command(&["up", "--json"]).output().unwrap();
    let result = json_result(&out);
    assert_eq!(result["error"]["code"], "port_conflict", "{result}");
    let hint = result["error"]["hint"].as_str().unwrap();
    assert!(hint.contains("[override.services]") && !hint.contains("--reassign-ports"), "{hint}");
    assert_eq!(result["error"]["details"][0]["pinned"], true);
    assert!(result["error"].get("next").is_none(), "{result}");
}

fn queue_with_pinned_client() -> (Fixture, u16, u16) {
    let fixture = Fixture::with_pins("[bundle]\nname='test'\n[services.queue]\npreset='nats'\nversion='2.10.1'\n", &[nats_pin("queue", "2.10.1")]);
    let (client, monitor) = nats_ports(&json_result(&fixture.ok(&["compile", "--json"])));
    fs::write(
        fixture.dir.path().join("app/stack.toml"),
        format!("{}[[use]]\nbundle='path:../bundle'\n[override.services.queue]\npreset='nats'\nversion='2.10.1'\nport={client}\n", sandbox::lock_table()),
    )
    .unwrap();
    assert_eq!(nats_ports(&json_result(&fixture.ok(&["compile", "--json"]))), (client, monitor));
    (fixture, client, monitor)
}

#[test]
fn a_foreign_listener_on_a_preset_port_moves_only_that_reservation_on_request() {
    let (fixture, client, monitor) = queue_with_pinned_client();
    let _foreign = std::net::TcpListener::bind(("127.0.0.1", monitor)).unwrap();
    let out = fixture.command(&["up", "--timeout", "10s", "--json"]).output().unwrap();
    let refused = json_result(&out);
    let recorded = fixture.dir.path().join("app/.stack/session.json").exists();
    if recorded {
        fixture.ok(&["down"]);
    }
    assert!(!out.status.success());
    assert_eq!(refused["error"]["code"], "port_conflict", "{refused}");
    let conflict = &refused["error"]["details"][0];
    assert_eq!(conflict["service"], "queue.monitor");
    assert_eq!(conflict["port"], monitor);
    assert_eq!(conflict["pinned"], false);
    assert!(refused["error"]["hint"].as_str().unwrap().contains("--reassign-ports"));
    let progress = refused["error"]["details"].as_array().unwrap().last().unwrap();
    assert_eq!(progress["changed"], false);
    assert_eq!(progress["steps"].as_array().unwrap().last().unwrap()["step"], "ports");
    assert!(!recorded);
    assert_eq!(nats_ports(&json_result(&fixture.ok(&["inspect", "--json"]))), (client, monitor));
    let status = json_result(&fixture.command(&["status", "--json"]).output().unwrap());
    assert!(status["data"]["checks"][0]["reason"].as_str().unwrap().contains(&monitor.to_string()), "{status}");

    let pinned = std::net::TcpListener::bind(("127.0.0.1", client)).unwrap();
    let blocked = json_result(&fixture.command(&["up", "--reassign-ports", "--json"]).output().unwrap());
    assert_eq!(blocked["error"]["code"], "port_conflict", "{blocked}");
    assert_eq!(blocked["error"]["details"][0]["pinned"], true);
    assert_eq!(blocked["error"]["details"][1]["service"], "queue.monitor");
    assert!(blocked["error"].get("next").is_none());
    assert!(!blocked["error"]["hint"].as_str().unwrap().contains("--reassign-ports"));
    assert_eq!(nats_ports(&json_result(&fixture.ok(&["inspect", "--json"]))), (client, monitor));
    drop(pinned);

    let started = json_result(&fixture.ok(&["up", "--reassign-ports", "--json"]));
    let (same, moved) = nats_ports(&json_result(&fixture.ok(&["inspect", "--json"])));
    let env = compiled_env(&fixture);
    let kept = json_result(&fixture.ok(&["up", "--json"]));
    fixture.ok(&["down"]);
    assert_eq!(same, client);
    assert_ne!(moved, monitor);
    assert_eq!(started["data"]["reassigned_ports"], json!([{"service": "queue.monitor", "old": monitor, "new": moved}]));
    assert_eq!(env["NATS_MONITOR_PORT"], moved.to_string());
    let pid = started["data"]["checks"][0]["pid"].as_u64().unwrap();
    assert_eq!(kept["data"]["checks"][0]["pid"], pid, "{kept}");
    assert!(accepts(monitor), "the foreign listener survived startup and shutdown");
}

#[test]
fn a_kept_primary_does_not_grant_ownership_of_a_recompiled_preset_port() {
    let (fixture, client, monitor) = queue_with_pinned_client();
    fixture.ok(&["up"]);
    let compiled = fixture.reassign_ports()["data"].take();
    let moved = compiled["secondary_ports"]["queue.monitor"].as_u64().unwrap() as u16;
    assert_eq!(compiled["ports"]["queue"], client);
    assert_ne!(moved, monitor);
    let _foreign = std::net::TcpListener::bind(("127.0.0.1", moved)).unwrap();
    let status = json_result(&fixture.command(&["status", "--json"]).output().unwrap());
    let result = json_result(&fixture.command(&["up", "--json"]).output().unwrap());
    fixture.ok(&["down"]);
    assert_eq!(result["error"]["code"], "port_conflict", "{result}");
    assert_eq!(result["error"]["details"][0]["port"], moved);
    assert_eq!(status["data"]["stale"], true, "{status}");
    assert_eq!(status["data"]["checks"][0]["ready"], false);
    assert!(status["data"]["checks"][0]["endpoints"].get("NATS_MONITOR_PORT").is_none());
    assert!(accepts(moved));
}

/// Every service is given every address, whether or not it verified before one moved.
#[test]
fn a_port_reassigned_after_a_failed_start_reaches_what_was_left_running() {
    let fixture = Fixture::with_pins(
        &format!("[bundle]\nname='test'\n[services.web]\nrun='''echo \"$NATS_MONITOR_PORT\" > monitor; {LISTEN}'''\n[services.queue]\npreset='nats'\nversion='2.10.1'\ndepends_on=['web']\nsetup='test -f setup-ok'\n[tasks.read]\nrun='cat monitor'\nservices=['web']\n"),
        &[nats_pin("queue", "2.10.1")],
    );
    let before = json_result(&fixture.ok(&["compile", "--json"]));
    let monitor = |report: &Value| nats_ports(report).1;
    let mut foreign = Vec::new();
    let mut occupy = |port: u16| foreign.push(std::net::TcpListener::bind(("127.0.0.1", port)).unwrap());
    let failed = json_result(&fixture.command(&["up", "--json"]).output().unwrap());
    assert_eq!(failed["error"]["code"], "setup_failed", "{failed}");
    occupy(monitor(&before));
    let moved = fixture.reassign_ports();
    let selected = json_result(&fixture.ok(&["--json", "run", "--up", "read"]));

    let failed = json_result(&fixture.command(&["up", "--json"]).output().unwrap());
    assert_eq!(failed["error"]["code"], "setup_failed", "{failed}");
    fs::write(fixture.dir.path().join("app/setup-ok"), "").unwrap();
    occupy(monitor(&moved));
    let blocked = json_result(&fixture.command(&["up", "--json"]).output().unwrap());
    let recovered = json_result(&fixture.command(&["up", "--reassign-ports", "--json"]).output().unwrap());
    let after = json_result(&fixture.ok(&["inspect", "--json"]));
    let read = json_result(&fixture.ok(&["--json", "run", "read"]));
    fixture.ok(&["down"]);
    assert!(monitor(&before) != monitor(&moved) && monitor(&moved) != monitor(&after));
    assert_eq!(selected["data"]["stdout"], format!("{}\n", monitor(&moved)));
    assert_eq!(blocked["error"]["code"], "port_conflict", "{blocked}");
    assert_eq!(recovered["ok"], true, "{recovered}");
    assert_eq!(read["data"]["stdout"], format!("{}\n", monitor(&after)));
    assert_eq!(after["data"]["ports"]["queue"], moved["data"]["ports"]["queue"]);
    assert!(accepts(monitor(&before)) && accepts(monitor(&moved)));
}

#[test]
fn stacks_own_running_service_on_its_port_is_not_a_conflict() {
    let fixture = Fixture::with_bundle(WEB);
    let port = assigned_port(&fixture, "web");
    supervise_listener(&fixture, port);
    let first = json_result(&fixture.ok(&["up", "--json"]));
    assert_eq!(first["data"]["checks"][0]["ready"], true, "{first}");
    let second = json_result(&fixture.ok(&["up", "--json"]));
    assert_eq!(second["data"]["session"]["id"], first["data"]["session"]["id"]);
    assert_eq!(second["data"]["checks"][0]["pid"], first["data"]["checks"][0]["pid"], "the same process");
    assert!(second["data"]["steps"].as_array().unwrap().iter().all(|s| s["status"] == "ok"), "{second}");
    let down = json_result(&fixture.ok(&["down", "--json"]));
    assert_eq!(down["data"]["confirmed"], true);
    assert!(down["data"]["conflicts"].is_null(), "{down}");
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err(), "supervised listener survived down");
}

#[test]
fn install_puts_locked_tools_in_place_without_starting_or_recording_anything() {
    let fixture = Fixture::with_bundle(WEB);
    let result = json_result(&fixture.ok(&["install", "--json"]));
    let steps: Vec<&str> = result["data"]["steps"].as_array().unwrap().iter().map(|s| s["step"].as_str().unwrap()).collect();
    assert_eq!(steps, ["compile", "install"], "{result}");
    assert!(!fixture.dir.path().join("state/supervisors").exists(), "no supervisor");
    assert!(!fixture.dir.path().join("app/.stack/session.json").exists());
    let status = json_result(&fixture.command(&["status", "--json"]).output().unwrap());
    assert!(status["data"]["session"].is_null() && status["data"]["checks"][0]["ready"] == false, "{status}");

    fs::write(fixture.dir.path().join("bundle/bundle.toml"), format!("{WEB}[tools]\npython='3.13'\n")).unwrap();
    let out = fixture.command(&["install", "--json"]).output().unwrap();
    assert_eq!(json_result(&out)["error"]["code"], "lock_outdated");
}

#[test]
fn logs_return_a_bounded_tail_of_what_the_supervisor_kept() {
    let fixture = Fixture::with_bundle("[bundle]\nname='test'\n[services.web]\nrun='''printf 'one\\ntwo\\nthree\\n'; exec sleep 600'''\n");
    let out = fixture.command(&["logs", "web", "--json"]).output().unwrap();
    assert_eq!(json_result(&out)["error"]["code"], "logs_failed", "never started: the supervisor has nothing");
    let out = fixture.command(&["logs", "nope", "--json"]).output().unwrap();
    assert_eq!(json_result(&out)["error"]["code"], "unknown_service");

    let _ = fixture.command(&["up", "--timeout", "2s"]).output().unwrap();
    let result = json_result(&fixture.ok(&["logs", "web", "--tail", "2", "--json"]));
    assert_eq!(result["data"]["lines"], json!(["two", "three"]), "{result}");
    assert_eq!(result["data"]["truncated"], false);
    let out = fixture.ok(&["logs", "web"]);
    assert!(String::from_utf8_lossy(&out.stdout).ends_with("one\ntwo\nthree\n"), "{}", String::from_utf8_lossy(&out.stdout));
    let out = fixture.command(&["logs", "web", "--tail", "0"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    fixture.ok(&["down"]);
}

#[test]
fn status_of_a_checkout_never_compiled_here_says_to_start_it_without_asking_the_supervisor() {
    let fixture = Fixture::with_bundle(WEB);
    let out = fixture.command(&["status", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "nothing started is not a failed check");
    let result = json_result(&out);
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!((&result["data"]["healthy"], &result["data"]["started"]), (&json!(false), &json!(false)), "{result}");
    assert_eq!(result["data"]["checks"][0]["ready"], false);
    assert!(result["data"]["checks"][0]["reason"].as_str().unwrap().contains("stack up"), "{result}");
    let out = fixture.command(&["logs", "web", "--json"]).output().unwrap();
    assert!(json_result(&out)["error"]["hint"].as_str().unwrap().contains("stack up"));
    assert!(!fixture.dir.path().join("state/supervisors").exists(), "no supervisor was started to find that out");
}

#[test]
fn status_reports_health_alongside_the_exit_code() {
    let fixture = Fixture::new();
    fixture.ok(&["up"]);
    let result = json_result(&fixture.ok(&["status", "--json"]));
    assert_eq!(result["data"]["healthy"], true, "{result}");
}

#[test]
fn unknown_required_services_name_the_ones_that_exist() {
    let fixture = Fixture::with_bundle(WEB);
    let out = fixture.command(&["--json", "exec", "--require", "kafka", "--", "true"]).output().unwrap();
    let error = &json_result(&out)["error"];
    assert_eq!(error["code"], "unknown_service");
    assert_eq!(error["hint"], "services: web");
}

#[test]
fn run_runs_a_declared_task_itself_never_through_another_runner() {
    let fixture = Fixture::with_bundle("[bundle]\nname='test'\n[tasks.greet]\nrun=\"printf '[%s]'\"\n[tasks.fail]\nrun='exit 3'\n");
    let out = fixture.ok(&["run", "greet", "--", "a b", "it's", "--flag", "", "$HOME"]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "[a b][it's][--flag][][$HOME]", "arguments arrive intact");
    let out = fixture.ok(&["run", "--timeout", "1m", "greet", "--timeout", "3", "--json", "--", "x"]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "[--timeout][3][--json][--][x]", "forwarded");

    let out = fixture.command(&["--json", "run", "fail"]).output().unwrap();
    assert_eq!(out.status.code(), Some(3), "the task's exit code");
    assert_eq!(json_result(&out)["data"]["exit_code"], 3);

    let out = fixture.command(&["--json", "run", "nope"]).output().unwrap();
    let error = &json_result(&out)["error"];
    assert_eq!(error["code"], "unknown_task");
    assert_eq!(error["hint"], "tasks: greet, fail");
}

#[test]
fn tasks_get_the_real_session_or_none_and_a_declared_stack_session_is_refused_first() {
    let fixture = Fixture::with_bundle("[bundle]\nname='test'\n[tasks.showenv]\nrun='env'\n");
    let show = "printf '%s' \"${STACK_SESSION-unset}\"";
    let session_of = |out: &Output| {
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .find_map(|l| l.strip_prefix("STACK_SESSION=").map(str::to_string))
    };

    assert_eq!(String::from_utf8_lossy(&fixture.ok(&["exec", "--", "sh", "-c", show]).stdout), "unset");
    assert_eq!(session_of(&fixture.ok(&["run", "showenv"])), None);

    let up = json_result(&fixture.ok(&["--json", "up"]));
    let id = up["data"]["session"]["id"].as_str().unwrap().to_string();
    assert_eq!(String::from_utf8_lossy(&fixture.ok(&["exec", "--", "sh", "-c", show]).stdout), id);
    assert_eq!(session_of(&fixture.ok(&["run", "showenv"])).as_deref(), Some(id.as_str()));
    fixture.ok(&["down"]);

    fs::write(
        fixture.dir.path().join("app/stack.toml"),
        "[[use]]\nbundle='path:../bundle'\n[env]\nSTACK_SESSION='fixture'\n",
    )
    .unwrap();
    for args in [&["--json", "run", "showenv"][..], &["--json", "exec", "--", "true"], &["--json", "compile"]] {
        let out = fixture.command(args).output().unwrap();
        assert!(!out.status.success(), "{args:?}");
        let error = &json_result(&out)["error"];
        assert_eq!(error["code"], "invalid_env", "{args:?}: {error}");
        assert!(error["message"].as_str().unwrap().contains("env.STACK_SESSION (project)"), "{error}");
    }
}

#[test]
fn run_refuses_while_any_service_is_unverified() {
    let fixture = Fixture::with_bundle(
        "[bundle]\nname='test'\n[services.web]\nrun='true'\n[tasks.lint]\nrun='touch ran'\n",
    );
    let out = fixture.command(&["--json", "run", "lint"]).output().unwrap();
    let error = &json_result(&out)["error"];
    assert_eq!(error["code"], "service_unavailable", "{error}");
    assert_eq!(error["details"][0]["service"], "web");
    assert!(!fixture.dir.path().join("app/ran").exists(), "the task must not start");
}

#[test]
fn mcp_runs_tasks_and_can_reassign_ports() {
    let tasks = Fixture::with_bundle("[bundle]\nname='test'\n[tasks.hello]\nrun=\"printf '[%s]'\"\n");
    let results = tasks.mcp(
        &[
            ("stack_run", json!({ "task": "hello", "args": ["there", "a b", "", "$HOME"] })),
            ("stack_run", json!({ "task": "nope" })),
        ],
        &[],
    );
    assert_eq!(results[0]["structuredContent"]["data"]["stdout"], "[there][a b][][$HOME]", "{}", results[0]);
    assert_eq!(results[1]["structuredContent"]["error"]["code"], "unknown_task");

    let fixture = Fixture::with_bundle(WEB);
    let before = json_result(&fixture.ok(&["inspect", "--json"]))["data"]["ports"]["web"].clone();
    let _held = std::net::TcpListener::bind(("127.0.0.1", before.as_u64().unwrap() as u16)).unwrap();
    let results = fixture.mcp(&[("stack_compile", json!({ "reassign_ports": true }))], &[]);
    let after = &results[0]["structuredContent"]["data"]["ports"]["web"];
    assert!(after.is_u64() && *after != before, "{before} -> {after}");
}

#[test]
fn an_ignored_hangup_stays_ignored_after_captured_commands() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::process::CommandExt;
    let fixture = Fixture::new();
    let mut command = fixture.command(&["mcp"]);
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
            Ok(())
        });
    }
    let mut server = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let mut stdin = server.stdin.take().unwrap();
    let mut lines = BufReader::new(server.stdout.take().unwrap()).lines();
    let app = fixture.dir.path().join("app");
    let call = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"stack_exec","arguments":{"command":["true"],"dir":app}}});
    writeln!(stdin, "{call}").unwrap();
    assert!(lines.next().unwrap().unwrap().contains("\"isError\":false"), "a captured command ran");
    unsafe { libc::kill(server.id() as i32, libc::SIGHUP) };
    thread::sleep(Duration::from_millis(200));
    writeln!(stdin, "{}", json!({"jsonrpc":"2.0","id":2,"method":"ping"})).unwrap();
    let reply: Value = serde_json::from_str(&lines.next().expect("server still answering").unwrap()).unwrap();
    assert_eq!(reply["id"], 2);
    drop(stdin);
    assert!(server.wait().unwrap().success());
}

/// `web` as the supervisor reports it once started: running as `service`, which never listens.
fn supervise_never_ready(fixture: &Fixture) {
    fixture.sleepers();
}

/// The pid of the service a [`SLEEPER`] or [`LISTEN`] command started, once it recorded it.
fn service_pid(fixture: &Fixture) -> u32 {
    let path = fixture.dir.path().join("pf-tracked-pid");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(pid) = fs::read_to_string(&path).ok().and_then(|p| p.trim().parse().ok()) {
            return pid;
        }
        assert!(Instant::now() < deadline, "the service never started");
        thread::sleep(Duration::from_millis(10));
    }
}

fn launch_records(fixture: &Fixture) -> Vec<Value> {
    fixture.session_paths().iter().map(|p| serde_json::from_slice(&fs::read(p).unwrap()).unwrap()).collect()
}

/// The `timed_out` error of a startup whose deadline passed while verifying `service`, which
/// started but never became ready: readiness failed (`not_ready`, naming the service), in the
/// `verify` step, after the start.
fn assert_cut_short_verifying(error: &Value, service: &str) {
    let cause = &error["details"][0]["cause"];
    let unready = cause["code"] == "not_ready" && cause["details"][0]["service"] == service;
    assert!(unready, "{error}");
    let progress = &error["details"][1];
    assert_eq!(progress["changed"], true, "{error}");
    let steps = progress["steps"].as_array().unwrap();
    assert_eq!(steps[steps.len() - 2], json!({ "step": "start", "status": "ok", "detail": null }), "{error}");
    assert_eq!(steps[steps.len() - 1], json!({ "step": "verify", "status": "failed", "code": cause["code"] }), "{error}");
}

#[test]
fn up_gives_up_at_its_timeout_and_keeps_a_never_ready_service_recorded_until_down() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_never_ready(&fixture);
    let start = Instant::now();
    let out = fixture.command(&["up", "--timeout", "5s", "--json"]).output().unwrap();
    let took = start.elapsed();
    assert!(took >= Duration::from_secs(5) && took < Duration::from_secs(20), "{took:?} {out:?}");
    assert_eq!(out.status.code(), Some(124));
    let result = json_result(&out);
    let error = &result["error"];
    assert_eq!(error["code"], "timed_out", "{result}");
    assert_eq!(error["message"], "`stack up` did not finish within 5s");
    assert!(error["hint"].as_str().unwrap().contains("`stack down` stops them"), "{result}");
    assert_cut_short_verifying(error, "web");

    let service = service_pid(&fixture);
    assert!(pid_alive(service));
    for record in launch_records(&fixture) {
        assert_eq!(record["launching"], true, "{record}");
        assert_eq!(record["services"]["web"]["pid"], service, "{record}");
    }
    let status = json_result(&fixture.command(&["status", "--json"]).output().unwrap());
    assert_eq!(status["data"]["healthy"], false, "{status}");
    assert!(!fixture.command(&["exec", "--require", "web", "--", "true"]).output().unwrap().status.success());

    fixture.ok(&["down"]);
    assert!(!pid_alive(service));
    assert_eq!(reclaimed(&json_result(&fixture.ok(&["gc", "--json"]))), json!([]));

    let path = fixture.dir.path().join("bundle/bundle.toml");
    fs::write(&path, fs::read_to_string(&path).unwrap().replace(SLEEPER, LISTEN)).unwrap();
    fixture.ok(&["compile"]);
    fixture.ok(&["up", "--timeout", "30s"]);
    fixture.ok(&["exec", "--require", "web", "--", "true"]);
    fixture.ok(&["down"]);
}

#[test]
fn an_implicit_up_shares_the_command_deadline_but_the_next_queued_up_gets_its_own() {
    let fixture = Fixture::with_bundle(
        "[bundle]\nname='test'\n\
         [services.db]\nrun='true'\nsetup='if test -f attempted; then exit 42; fi; touch attempted; exec sleep 30'\n\
         [services.api]\nrun='true'\ndepends_on=['db']\nready_cmd='touch api-probed; exit 1'\n",
    );
    let results = fixture.mcp(&[
        ("stack_exec", json!({ "command": ["touch", "ran"], "up": true, "timeout_secs": 6 })),
        ("stack_up", json!({ "timeout": "5s" })),
        ("stack_down", json!({})),
    ], &[]);
    let command = &results[0]["structuredContent"]["error"];
    let startup = &command["details"][0]["cause"];
    assert_eq!(command["code"], "timed_out", "{command}");
    assert_eq!(startup["code"], "timed_out", "{command}");
    let details = startup["details"][0]["cause"]["details"].as_array().unwrap();
    assert!(details.iter().any(|d| d["not_started"] == json!(["db", "api"])), "{command}");
    let retry = &results[1]["structuredContent"]["error"];
    assert_eq!(retry["code"], "setup_failed", "{retry}");
    assert_eq!(retry["details"][0]["exit_code"], 42, "{retry}");
    assert_eq!(results[2]["isError"], false, "{}", results[2]);
    let app = fixture.dir.path().join("app");
    assert!(!app.join("ran").exists());
    assert!(!app.join("api-probed").exists(), "a probe ran for a wave that was never requested");
}

#[test]
fn mcp_up_reports_its_timeout_as_an_error_and_down_still_stops_what_launched() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_never_ready(&fixture);
    mcp_up_times_out_and_down_stops(&fixture);
}

/// `stack_up` of `service` (supervised, never ready) with a 5s timeout, then `stack_status` and
/// `stack_down` from the same server: the timeout is a tool error that leaves the launch
/// recorded and unhealthy, and `down` stops it. Returns the timeout's cause.
fn mcp_up_times_out_and_down_stops(fixture: &Fixture) -> Value {
    let results = fixture.mcp(&[("stack_up", json!({ "timeout_secs": 5 })), ("stack_status", json!({})), ("stack_down", json!({}))], &[]);
    assert_eq!(results[0]["isError"], true, "{}", results[0]);
    let error = &results[0]["structuredContent"]["error"];
    assert_eq!(error["code"], "timed_out", "{error}");
    assert_eq!(error["message"], "`stack up` did not finish within 5s");
    assert!(error["hint"].as_str().unwrap().contains("`stack down` stops them"), "{error}");
    assert_cut_short_verifying(error, "web");
    let service = service_pid(fixture);
    let status = &results[1]["structuredContent"]["data"];
    assert_eq!(status["healthy"], false, "{status}");
    assert_eq!(status["session"]["launching"], true, "{status}");
    assert_eq!(status["session"]["services"]["web"]["pid"], service, "{status}");
    assert_eq!(results[2]["isError"], false, "{}", results[2]);
    assert!(!pid_alive(service));
    assert!(fixture.session_paths().iter().all(|p| !p.exists()), "the launch is still recorded after down");
    error["details"][0]["cause"].clone()
}

#[test]
fn startup_waits_for_a_busy_project_only_until_its_timeout() {
    use std::os::unix::process::CommandExt;
    let fixture = Fixture::with_bundle("[bundle]\nname='test'\n[services.web]\nrun='true'\nsetup='touch \"$REVIEW_FIXTURE/client-waiting\"; sleep 30'\n");
    let mut first = fixture.command(&["up", "--timeout", "60s"]).process_group(0).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let waiting = fixture.dir.path().join("client-waiting");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !waiting.exists() {
        assert!(Instant::now() < deadline, "the first start never reached its setup");
        thread::sleep(Duration::from_millis(20));
    }

    let start = Instant::now();
    let out = fixture.command(&["restart", "--timeout", "1s", "--json"]).output().unwrap();
    assert!(start.elapsed() < Duration::from_secs(10), "{:?}", start.elapsed());
    assert_eq!(out.status.code(), Some(124));
    let result = json_result(&out);
    assert_eq!(result["error"]["code"], "timed_out", "{result}");
    assert_eq!(result["error"]["details"][0]["cause"]["code"], "lock_busy", "{result}");
    assert!(result["error"]["hint"].as_str().unwrap().starts_with("nothing was started"), "{result}");
    let results = fixture.mcp(&[("stack_up", json!({ "timeout_secs": 1 }))], &[]);
    assert_eq!(results[0]["isError"], true, "{}", results[0]);
    assert_eq!(results[0]["structuredContent"]["error"]["details"][0]["cause"]["code"], "lock_busy", "{}", results[0]);

    unsafe { libc::kill(-(first.id() as i32), libc::SIGINT) };
    assert!(!first.wait().unwrap().success());
    fixture.ok(&["down"]);
}

#[test]
fn a_restart_cut_short_keeps_the_session_and_records_the_incomplete_launch() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    let up = json_result(&fixture.ok(&["up", "--json"]));
    fs::write(fixture.dir.path().join("slow-start"), "6").unwrap();
    let start = Instant::now();
    let out = fixture.command(&["restart", "web", "--timeout", "2s", "--json"]).output().unwrap();
    assert!(start.elapsed() < Duration::from_secs(20), "{:?}", start.elapsed());
    assert_eq!(out.status.code(), Some(124));
    let result = json_result(&out);
    assert_eq!(result["error"]["code"], "timed_out", "{result}");
    assert_eq!(result["error"]["message"], "`stack restart` did not finish within 2s");
    assert_eq!(result["error"]["details"][1]["changed"], true, "{result}");
    for record in launch_records(&fixture) {
        assert_eq!(record["id"], up["data"]["session"]["id"], "{record}");
        assert_eq!(record["launching"], true, "{record}");
    }
    assert!(!fixture.command(&["exec", "--require", "web", "--", "true"]).output().unwrap().status.success());

    fs::remove_file(fixture.dir.path().join("slow-start")).unwrap();
    fixture.ok(&["up", "--timeout", "30s"]);
    fixture.ok(&["exec", "--require", "web", "--", "true"]);
    fixture.ok(&["down"]);
}

#[test]
fn startup_timeouts_are_checked_before_any_lifecycle_work() {
    let fixture = Fixture::with_bundle(WEB);
    for args in [&["up", "--timeout", "0s"][..], &["up", "--timeout", "soon"], &["restart", "web", "--timeout", "0"]] {
        let out = fixture.command(&[&["--json"][..], args].concat()).output().unwrap();
        assert!(!out.status.success() && out.status.code() != Some(124), "{args:?}");
        assert_eq!(json_result(&out)["error"]["code"], "usage", "{args:?}");
    }
    let results = fixture.mcp(
        &[
            ("stack_up", json!({ "timeout_secs": 0 })),
            ("stack_up", json!({ "timeout_secs": "30" })),
            ("stack_restart", json!({ "services": ["web"], "timeout_secs": 1.5 })),
        ],
        &[],
    );
    for result in &results {
        assert_eq!(result["isError"], true, "{result}");
        assert_eq!(result["structuredContent"]["error"]["code"], "usage", "{result}");
    }
    assert!(!fixture.dir.path().join("state/supervisors").exists(), "nothing was started");
    assert!(!fixture.dir.path().join("app/.stack/session.json").exists());
    assert_eq!(fixture.index_files(), 0);
}

#[test]
fn doctor_names_another_stack_first_on_path_and_the_release_that_wrote_the_lock() {
    let fixture = Fixture::new();
    let check = |fixture: &Fixture| -> Value {
        let out = fixture.command(&["doctor", "--json"]).output().unwrap();
        let result = json_result(&out);
        let checks = result["data"].as_array().or(result["error"]["details"].as_array()).unwrap().clone();
        checks.into_iter().find(|c| c["name"] == "stack").unwrap_or_else(|| panic!("{result}"))
    };
    let other = fixture.dir.path().join("bin/stack");
    write_exe(&other, "#!/bin/sh\necho 'stack 0.0.9'\n");
    let found = check(&fixture);
    let detail = found["detail"].as_str().unwrap();
    assert!(detail.starts_with(&format!("stack {}", env!("CARGO_PKG_VERSION"))), "{found}");
    assert!(detail.contains("`stack` on PATH is") && detail.contains("(stack 0.0.9), not this one"), "{found}");
    assert_eq!(found["ok"], true, "a notice, not a failure: {found}");
    fs::remove_file(&other).unwrap();
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_stack"), &other).unwrap();
    let lock = fixture.dir.path().join("app/stack.lock");
    let text = fs::read_to_string(&lock).unwrap();
    fs::write(&lock, text.replace(&format!("written_by = \"stack {}\"", env!("CARGO_PKG_VERSION")), "written_by = \"stack 0.0.9\"")).unwrap();
    let found = check(&fixture);
    let detail = found["detail"].as_str().unwrap();
    assert!(!detail.contains("on PATH is"), "{found}");
    assert!(detail.contains("stack.lock was last written by stack 0.0.9"), "{found}");
}

#[test]
fn a_tasks_shell_is_the_first_executable_sh_on_its_path_found_from_the_project_root() {
    let fixture = Fixture::with_bundle("[bundle]\nname = 'shells'\n[tasks.which]\nrun = 'echo task-ran'\n");
    let dir = fixture.dir.path();
    let set_path = |path: String| fixture.set_env(&[("PATH", path)]);
    let rest = format!("{}:{}", dir.join("bin").display(), std::env::var("PATH").unwrap());
    let script = |path: &Path, body: &str, mode: u32| {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    };
    let plain = dir.join("plain");
    script(&plain.join("sh"), "#!/bin/sh\necho wrong-sh\n", 0o644);
    let runnable = dir.join("runnable");
    script(&runnable.join("sh"), "#!/bin/sh\necho via-runnable\nexec /bin/sh \"$@\"\n", 0o755);
    set_path(format!("{}:{}:{rest}", plain.display(), runnable.display()));
    for route in ["cli", "mcp"] {
        let data = match route {
            "cli" => json_result(&fixture.ok(&["--json", "run", "which"]))["data"].clone(),
            _ => fixture.mcp(&[("stack_run", json!({ "task": "which" }))], &[])[0]["structuredContent"]["data"].clone(),
        };
        assert_eq!((data["exit_code"].clone(), data["stdout"].clone()), (json!(0), json!("via-runnable\ntask-ran\n")), "{route}: {data}");
    }
    script(&dir.join("app/tools/sh"), "#!/bin/sh\necho via-project-tools\nexec /bin/sh \"$@\"\n", 0o755);
    let started_in = dir.join("started-in");
    script(&started_in.join("tools/sh"), "#!/bin/sh\necho via-start-directory\nexec /bin/sh \"$@\"\n", 0o755);
    set_path(format!("{}:tools:{rest}", plain.display()));
    let out = fixture.command(&["--json", "run", "which"]).current_dir(&started_in).output().unwrap();
    let data = json_result(&out)["data"].clone();
    assert_eq!(data["stdout"], "via-project-tools\ntask-ran\n", "{data}");
    set_path(plain.display().to_string());
    let (envelope, text, _) = json_run(&fixture, &["run", "which"]);
    assert_eq!(envelope["error"]["code"], "command_not_found", "{text}");
}

const DEPLOY_VALUE: &str = "leak-sentinel-deploy-0001";
/// Every value the fake fnox can print, on any stream; none may reach a result or a file.
const SENTINELS: &[&str] = &[
    DEPLOY_VALUE,
    "leak-sentinel-sentry-0002",
    "leak-sentinel-dependency-0003",
    "leak-sentinel-stderr-0004",
    "leak-sentinel-config-0005",
    "leak-sentinel-garbage-0006",
    "short77",
];

/// A stand-in for fnox. Steps answer from files the test writes
/// (`fnox-<step>-mode`, `fnox-<step>.json`); every run logs its arguments and prints a
/// diagnostic quoting a secret on stderr, as fnox does for a malformed configuration.
const FAKE_FNOX: &str = include_str!("fakes/fnox.sh");


fn write_exe(path: &Path, script: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn fnox_tools() -> String {
    format!("{}[tools]\n{}", sandbox::lock_table(), fnox_tool().declaration())
}

fn lock_fnox(fixture: &Fixture) {
    lock_tools(fixture, &[fnox_tool()]);
}

fn lock_tools(fixture: &Fixture, tools: &[sandbox::Tool]) {
    fixture.serve(tools);
    fs::write(fixture.dir.path().join("app/stack.lock"), lock_of(tools)).unwrap();
}

/// The tool of NATS preset service `service` at `version`: the stand-in of
/// `servers::install_nats`, for [`Fixture::with_pins`].
fn nats_pin(service: &str, version: &str) -> sandbox::Tool {
    let dir = tempfile::tempdir().unwrap();
    servers::install_nats(dir.path());
    let script = fs::read_to_string(dir.path().join("nats-server")).unwrap();
    sandbox::Tool::service(service, "nats-server", version, sandbox::Payload::tar_gz("nats-server", &script)).requested(version)
}

/// Where `usharma123/stack-binaries` publishes the preset servers' releases.
const STACK_BINARIES: &str = "https://github.com/usharma123/stack-binaries/releases/download";

fn postgres_pin(service: &str) -> sandbox::Tool {
    postgres_release_pin(service, "17.12", "latest", &[])
}

/// PostgreSQL `version` as `postgres` preset service `service` requests it (`requested`), its
/// release without the files at `missing` (see [`postgres_pin`]).
fn postgres_release_pin(service: &str, version: &str, requested: &str, missing: &[&str]) -> sandbox::Tool {
    let platform = sandbox::platform();
    let payload = sandbox::Payload { format: sandbox::Format::TarGz, bytes: servers::postgres_archive_without(version, &platform, python::python(), missing), bin: vec!["bin".into()], name: None };
    let url = format!("{STACK_BINARIES}/postgres-{version}/postgresql-{version}-{platform}.tar.gz");
    sandbox::Tool::service(service, "postgres", version, payload).requested(requested).published(&url, 1)
}

fn valkey_pin(service: &str) -> sandbox::Tool {
    let platform = sandbox::platform();
    let payload = sandbox::Payload { format: sandbox::Format::TarGz, bytes: servers::valkey_archive("8.1.12", &platform, python::python()), bin: vec!["bin".into()], name: None };
    let url = format!("{STACK_BINARIES}/valkey-8.1.12/valkey-8.1.12-{platform}.tar.gz");
    sandbox::Tool::service(service, "valkey", "8.1.12", payload).published(&url, 1)
}

/// fnox 1.39.0 (the fake) as a verified artifact.
fn fnox_tool() -> sandbox::Tool {
    sandbox::Tool::artifact("fnox", "1.39.0", sandbox::Payload::tar_gz("fnox", FAKE_FNOX))
}

/// A project with fnox 1.39.0 in its tools, plus `extra` in stack.toml.
fn secrets_fixture(extra: &str) -> Fixture {
    let fixture = Fixture::new();
    fs::write(
        fixture.dir.path().join("app/stack.toml"),
        format!("[[use]]\nbundle='path:../bundle'\n{}{extra}", fnox_tools()),
    )
    .unwrap();
    lock_fnox(&fixture);
    fixture.ok(&["compile"]);
    fixture.ok(&["install"]);
    fixture
}

fn assert_no_leak(text: &str, context: &str) {
    for sentinel in SENTINELS {
        assert!(!text.contains(sentinel), "{context}: {sentinel} leaked into {text}");
    }
}

/// No sentinel in anything stack wrote: the project's `.stack/`, generated config, stack.lock,
/// the machine state and the cache.
fn assert_no_leak_on_disk(fixture: &Fixture) {
    fn walk(dir: &Path, files: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                walk(&path, files);
            } else if kind.is_file() {
                files.push(path);
            }
        }
    }
    let mut files = Vec::new();
    for dir in ["app", "state", "cache"] {
        walk(&fixture.dir.path().join(dir), &mut files);
    }
    assert!(files.iter().any(|f| f.ends_with("stack.lock")), "{files:?}");
    for file in files {
        let text = String::from_utf8_lossy(&fs::read(&file).unwrap()).into_owned();
        assert_no_leak(&text, &file.display().to_string());
    }
}

/// `stack --json <args>`: the envelope, and both streams for leak checks.
fn json_run(fixture: &Fixture, args: &[&str]) -> (Value, String, Output) {
    let mut full = vec!["--json"];
    full.extend_from_slice(args);
    let out = fixture.command(&full).output().unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let envelope: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{args:?}: {text}"));
    (envelope, text, out)
}

fn fnox_log(fixture: &Fixture) -> Vec<String> {
    fs::read_to_string(fixture.dir.path().join("fnox.log")).unwrap_or_default().lines().map(String::from).collect()
}

#[test]
fn a_preset_export_is_refused_at_compile_and_command_planning_before_fnox_runs() {
    let fnox = fnox_tool();
    let bundle = format!("[bundle]\nname='test'\n[tools]\n{}[services.events]\npreset='nats'\nversion='2.10.1'\n", fnox.declaration());
    let fixture = Fixture::with_pins(&bundle, &[fnox, nats_pin("events", "2.10.1")]);
    fixture.ok(&["install"]);
    let manifest = fixture.dir.path().join("app/stack.toml");
    let project = fs::read_to_string(&manifest).unwrap();
    let task = |key: &str| format!("{project}[tasks.publish]\nrun='true'\nservices=[]\nsecrets=['{key}']\n");

    fs::write(&manifest, task("NATS_MONITORING_URL")).unwrap();
    let (compile, _, compile_out) = json_run(&fixture, &["compile", "--locked"]);
    assert!(!compile_out.status.success(), "{compile}");
    assert_eq!(compile["error"]["details"][0]["task"], "publish", "{compile}");
    fs::write(&manifest, task("NATS_TOKEN")).unwrap();
    fixture.ok(&["compile", "--locked"]);
    let (exec, _, exec_out) = json_run(&fixture, &["exec", "--secret", "NATS_MONITORING_URL", "--", "true"]);
    assert!(!exec_out.status.success(), "{exec}");
    for result in [compile, exec] {
        assert_eq!(result["error"]["code"], "invalid_secret", "{result}");
        let detail = &result["error"]["details"][0];
        assert_eq!(detail["key"], "NATS_MONITORING_URL");
        assert_eq!(detail["operation"], "declare");
        assert!(detail["reason"].as_str().unwrap().contains("service 'events'"), "{detail}");
    }
    let key = "NATS_URL";
    let value = "fake-nats-url-0119";
    let root = fixture.dir.path();
    stack::secrets::store::set(&root.join("state"), &root.join("app"), key, value.into()).unwrap();
    let (exec, all, _) = json_run(&fixture, &["exec", "--secret", key, "--", "true"]);
    assert_eq!(exec["error"]["code"], "invalid_secret", "{exec}");
    assert_eq!(exec["error"]["details"][0]["key"], key);
    assert_eq!(exec["error"]["details"][0]["operation"], "declare");
    assert!(!all.contains(value));
    assert!(fnox_log(&fixture).is_empty());
}

#[test]
fn a_secret_cannot_replace_a_variable_added_only_when_planning_the_command() {
    let fixture = secrets_fixture("go = 'path:.'\n[tasks.deploy]\nrun = 'touch ran'\nsecrets = ['GOROOT']\n");
    assert!(compiled_env(&fixture).contains_key("GOROOT"));
    let root = fixture.dir.path();
    fs::write(root.join("fnox-describe-mode"), "file").unwrap();
    fs::write(root.join("fnox-describe.json"), r#"{"schema":1,"keys":[{"key":"GOROOT","injectable":{"exec":true}}]}"#).unwrap();
    answer_keys(&fixture, json!({ "GOROOT": DEPLOY_VALUE }));
    let (result, text, out) = json_run(&fixture, &["run", "deploy"]);
    assert!(!out.status.success(), "{result}");
    assert_eq!(result["error"]["code"], "invalid_secret", "{result}");
    assert_eq!(result["error"]["details"][0]["key"], "GOROOT");
    assert_eq!(result["error"]["details"][0]["operation"], "set");
    assert!(fnox_log(&fixture).iter().any(|call| call.contains("--keys GOROOT|")));
    assert!(!root.join("app/ran").exists());
    assert_no_leak(&text, "planned environment");
}

#[test]
fn a_secret_provider_cannot_remove_the_postgres_presets_unverified_endpoints() {
    let fnox = fnox_tool();
    let bundle = format!("[bundle]\nname='test'\n[tools]\n{}[services.db]\npreset='postgres'\n", fnox.declaration());
    let fixture = Fixture::with_pins(&bundle, &[fnox, postgres_pin("db")]);
    fixture.ok(&["install"]);
    let result = json_result(&fixture.ok(&["exec", "--json", "--secret", "DEPLOY_KEY", "--", "sh", "-c", r#"printf '%s\n' "$PGHOST" "$DATABASE_URL""#]));
    assert_no_leak(&result.to_string(), "database grant");
    let data = &result["data"];
    let stdout = data["stdout"].as_str().unwrap();
    let port = assigned_port(&fixture, "db");
    assert!(stdout.starts_with(&format!("{UNVERIFIED}\npostgresql://postgres@{UNVERIFIED}:{port}/")), "{stdout}");
    for name in ["PGHOST", "DATABASE_URL"] {
        let warning = json!(format!("fnox asked to remove {name}; kept"));
        assert!(data["warnings"].as_array().unwrap().contains(&warning), "{result}");
    }
}

#[test]
fn a_grant_reaches_only_its_command_and_is_redacted_from_captured_output() {
    let fixture = secrets_fixture("");
    let script = r#"printf '%s\n' "$DEPLOY_KEY"; printf 'x%sy\n' "$DEPLOY_KEY" >&2; env | sort"#;
    let mut command = fixture.command(&["--json", "exec", "--secret", "DEPLOY_KEY", "--", "sh", "-c", script]);
    let out = command.env("HIDDEN", "inherited-hidden").env("DATABASE_URL", "postgresql://u@127.0.0.1:5432/db").output().unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "{text}");
    assert_no_leak(&text, "exec --json");
    let data = &serde_json::from_slice::<Value>(&out.stdout).unwrap()["data"];
    assert_eq!(data["secrets"], json!(["DEPLOY_KEY"]));
    let stdout = data["stdout"].as_str().unwrap();
    assert!(stdout.starts_with("[redacted:DEPLOY_KEY]\n"), "{stdout}");
    assert!(stdout.contains("\nDEPLOY_KEY=[redacted:DEPLOY_KEY]\n"), "{stdout}");
    assert_eq!(data["stderr"], "x[redacted:DEPLOY_KEY]y\n");
    for absent in ["SENTRY_DSN=", "SHORT_KEY=", "DEP=", "HIDDEN="] {
        assert!(!stdout.contains(&format!("\n{absent}")), "{absent} in {stdout}");
    }
    assert!(stdout.contains("\nPATH=") && stdout.contains("\nSTACK_PROJECT="), "{stdout}");
    let warnings: Vec<&str> = data["warnings"].as_array().unwrap().iter().map(|w| w.as_str().unwrap()).collect();
    assert!(!stdout.contains("\nDATABASE_URL=") && !warnings.iter().any(|w| w.contains("DATABASE_URL")), "{stdout} {warnings:?}");
    for name in ["PGHOST", "PATH", "STACK_PROJECT"] {
        assert!(warnings.contains(&format!("fnox asked to remove {name}; kept").as_str()), "{name}: {warnings:?}");
    }
    let app = fixture.dir.path().join("app").canonicalize().unwrap();
    let log = fnox_log(&fixture);
    assert_eq!(log.len(), 2, "{log:?}");
    assert_eq!(log[0], format!("--non-interactive --no-daemon env --json --describe|1|{}", app.display()));
    assert_eq!(log[1], format!("--non-interactive --no-daemon env --json --keys DEPLOY_KEY|1|{}", app.display()));

    let (envelope, text, out) = json_run(&fixture, &["exec", "--timeout", "1s", "--secret", "DEPLOY_KEY", "--", "sh", "-c", r#"echo "$DEPLOY_KEY"; sleep 5"#]);
    assert_eq!(out.status.code(), Some(124), "{text}");
    assert_eq!(envelope["error"]["code"], "timed_out");
    assert_eq!(envelope["error"]["details"][0]["stdout"], "[redacted:DEPLOY_KEY]\n");
    assert_no_leak(&text, "exec --json timeout");

    let results = fixture.mcp(
        &[
            ("stack_exec", json!({ "command": ["sh", "-c", script], "secrets": ["DEPLOY_KEY"] })),
            ("stack_exec", json!({ "command": ["sh", "-c", r#"echo "$DEPLOY_KEY"; sleep 5"#], "secrets": ["DEPLOY_KEY"], "timeout_secs": 1 })),
            ("stack_exec", json!({ "command": ["true"], "secrets": "DEPLOY_KEY" })),
            ("stack_exec", json!({ "command": ["true"], "secrets": [7] })),
            ("stack_exec", json!({ "command": ["true"], "secrets": ["PGHOST"] })),
        ],
        &[],
    );
    assert_no_leak(&results.iter().map(Value::to_string).collect::<String>(), "MCP");
    let data = &results[0]["structuredContent"]["data"];
    assert_eq!(data["secrets"], json!(["DEPLOY_KEY"]), "{}", results[0]);
    assert!(data["stdout"].as_str().unwrap().contains("DEPLOY_KEY=[redacted:DEPLOY_KEY]"));
    assert_eq!(results[1]["structuredContent"]["error"]["code"], "timed_out");
    assert_eq!(results[1]["structuredContent"]["error"]["details"][0]["stdout"], "[redacted:DEPLOY_KEY]\n");
    assert_eq!(results[2]["structuredContent"]["error"]["code"], "usage");
    assert_eq!(results[3]["structuredContent"]["error"]["code"], "usage");
    assert_eq!(results[4]["structuredContent"]["error"]["code"], "invalid_secret");

    let out = fixture.command(&["exec", "--secret", "DEPLOY_KEY", "--", "sh", "-c", r#"printf %s "$DEPLOY_KEY""#]).output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), DEPLOY_VALUE);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("stack: fnox asked to remove PGHOST; kept"), "{stderr}");
    assert_no_leak(&stderr, "terminal stderr");

    use std::os::unix::ffi::OsStrExt;
    let raw: &[u8] = b"raw\xff\xfebytes";
    let out = fixture
        .command(&["exec", "--secret", "DEPLOY_KEY", "--", "sh", "-c", DUMP_RAW])
        .env("UNRELATED_RAW", std::ffi::OsStr::from_bytes(raw))
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(dumped(&fixture)["UNRELATED_RAW"], raw);
    assert_no_leak_on_disk(&fixture);
}

#[test]
fn tasks_get_exactly_their_declared_secrets() {
    let fixture = secrets_fixture("[tasks.showenv]\nrun = 'echo; env | sort; env | sort >&2'\nsecrets = ['DEPLOY_KEY']\n[tasks.plain]\nrun = 'true'\n");
    let (envelope, text, out) = json_run(&fixture, &["run", "showenv"]);
    assert!(out.status.success(), "{text}");
    assert_no_leak(&text, "run --json");
    let data = &envelope["data"];
    assert_eq!(data["secrets"], json!(["DEPLOY_KEY"]));
    for stream in ["stdout", "stderr"] {
        let s = data[stream].as_str().unwrap();
        assert!(s.contains("\nDEPLOY_KEY=[redacted:DEPLOY_KEY]\n"), "{stream}: {s}");
        assert!(!s.contains("SENTRY_DSN="), "{stream}: {s}");
    }
    assert_eq!(fnox_log(&fixture).len(), 2);
    let (envelope, _, out) = json_run(&fixture, &["run", "plain"]);
    assert!(out.status.success());
    assert!(envelope["data"].get("secrets").is_none(), "{envelope}");
    assert_eq!(fnox_log(&fixture).len(), 2);

    let results = fixture.mcp(
        &[
            ("stack_run", json!({ "task": "showenv" })),
            ("stack_run", json!({ "task": "plain", "secrets": ["DEPLOY_KEY"] })),
            ("stack_inspect", json!({})),
        ],
        &[],
    );
    assert_no_leak(&results.iter().map(Value::to_string).collect::<String>(), "MCP");
    assert!(results[0]["structuredContent"]["data"]["stdout"].as_str().unwrap().contains("DEPLOY_KEY=[redacted:DEPLOY_KEY]"), "{}", results[0]);
    assert_eq!(results[1]["structuredContent"]["error"]["code"], "usage");
    assert_eq!(results[2]["structuredContent"]["data"]["stack"]["tasks"]["showenv"]["value"]["secrets"], json!(["DEPLOY_KEY"]));
    let (inspect, text, _) = json_run(&fixture, &["inspect"]);
    assert_eq!(inspect["data"]["stack"]["tasks"]["showenv"]["value"]["secrets"], json!(["DEPLOY_KEY"]));
    assert_no_leak(&text, "inspect");
    assert_no_leak_on_disk(&fixture);
}

/// A `stack run` (or MCP `stack_run`) started while another command holds the project lock.
/// Killed if the test fails before it finishes.
struct Queued(Option<std::process::Child>);

impl Queued {
    /// Start `command` while `lock` is held, and wait until it has had time to read the
    /// project, still blocked on the lock.
    fn start(mut command: Command, mcp_call: Option<Value>) -> Self {
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        if let Some(call) = mcp_call {
            use std::io::Write;
            writeln!(stdin, "{}", json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{}})).unwrap();
            writeln!(stdin, "{}", json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"stack_run","arguments":call}})).unwrap();
        }
        drop(stdin);
        thread::sleep(Duration::from_millis(750));
        let mut queued = Self(Some(child));
        assert!(queued.0.as_mut().unwrap().try_wait().unwrap().is_none(), "the run must wait for the held project lock");
        queued
    }

    fn finish(mut self) -> Output {
        let mut child = self.0.take().unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the queued run did not finish once the lock was released");
            }
            thread::sleep(Duration::from_millis(20));
        }
        child.wait_with_output().unwrap()
    }
}

impl Drop for Queued {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Hold the project lock as another stack command would, queue `stack run <task>` (CLI) or
/// `stack_run` (MCP) behind it, write `edited` as stack.toml while it waits, then release.
/// Returns the run's result envelope.
fn run_queued_behind_an_edit(fixture: &Fixture, task: &str, edited: &str, mcp: bool) -> Value {
    let app = fixture.dir.path().join("app").canonicalize().unwrap();
    let held = stack::state::project_lock(&fixture.dir.path().join("state"), &app).unwrap();
    let queued = if mcp {
        Queued::start(fixture.command(&["mcp"]), Some(json!({ "dir": app, "task": task })))
    } else {
        Queued::start(fixture.command(&["--json", "run", task]), None)
    };
    fs::write(app.join("stack.toml"), edited).unwrap();
    drop(held);
    let out = queued.finish();
    let stdout = String::from_utf8_lossy(&out.stdout);
    if !mcp {
        return serde_json::from_str(&stdout).unwrap_or_else(|_| panic!("{stdout} {}", String::from_utf8_lossy(&out.stderr)));
    }
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let response = stdout.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).find(|r| r["id"] == 1).unwrap();
    response["result"]["structuredContent"].clone()
}

#[test]
fn a_task_edited_while_its_run_waits_for_the_lock_runs_with_its_new_definition_and_grant() {
    let manifest = |body: &str, secret: &str| {
        format!("[[use]]\nbundle='path:../bundle'\n{}[tasks.showenv]\nrun = 'echo ran={body}; env | sort'\nsecrets = ['{secret}']\n", fnox_tools())
    };
    let (old, new) = (manifest("old-definition", "DEPLOY_KEY"), manifest("new-definition", "SENTRY_DSN"));
    let fixture = secrets_fixture("");
    let app = fixture.dir.path().join("app");
    for mcp in [false, true] {
        let context = if mcp { "MCP" } else { "CLI" };
        fs::write(app.join("stack.toml"), &old).unwrap();
        fixture.ok(&["compile"]);
        let before = fnox_log(&fixture).len();
        let envelope = run_queued_behind_an_edit(&fixture, "showenv", &new, mcp);
        assert_no_leak(&envelope.to_string(), context);
        let data = &envelope["data"];
        assert_eq!(envelope["ok"], true, "{context}: {envelope}");
        assert_eq!(data["secrets"], json!(["SENTRY_DSN"]), "{context}: {envelope}");
        let stdout = data["stdout"].as_str().unwrap();
        assert!(stdout.contains("\nSENTRY_DSN=[redacted:SENTRY_DSN]\n"), "{context}: {stdout}");
        assert!(!stdout.contains("DEPLOY_KEY="), "{context}: the old grant reached the task: {stdout}");
        assert!(stdout.starts_with("ran=new-definition\n"), "{context}: {stdout}");
        let log = fnox_log(&fixture);
        assert_eq!(log.len(), before + 2, "{context}: {log:?}");
        assert!(log[before + 1].contains("--keys SENTRY_DSN|"), "{context}: {log:?}");
    }
    assert_no_leak_on_disk(&fixture);
}

#[test]
fn a_task_installs_its_missing_pinned_fnox_before_resolving_its_secrets() {
    let fixture = Fixture::new();
    let root = fixture.dir.path();
    let in_store = |route: &str| root.join(format!("data-{route}/store/fnox/1.39.0"));
    lock_fnox(&fixture);

    fs::write(
        root.join("app/stack.toml"),
        format!("[[use]]\nbundle='path:../bundle'\n{}[tasks.sign]\nrun = 'true'\nsecrets = ['DEPLOY_KEY']\n", fnox_tools()),
    )
    .unwrap();
    fixture.ok(&["compile"]);
    for route in ["cli", "mcp"] {
        let _ = fs::remove_file(root.join("installed"));
        fixture.set_data(root.join(format!("data-{route}")));
        assert!(!in_store(route).exists(), "{route}: already installed");
        let served = fixture.served();
        let envelope = match route {
            "cli" => json_run(&fixture, &["run", "sign"]).0,
            _ => fixture.mcp(&[("stack_run", json!({ "task": "sign" }))], &[])[0]["structuredContent"].clone(),
        };
        assert_eq!(envelope["ok"], true, "{route}: {envelope}");
        assert_eq!(envelope["data"]["exit_code"], 0, "{route}: {envelope}");
        assert_eq!(envelope["data"]["secrets"], json!(["DEPLOY_KEY"]), "{route}: {envelope}");
        assert!(in_store(route).is_dir(), "{route}: fnox was installed first");
        assert_eq!(fixture.served(), served + 1, "{route}: fnox was downloaded");

        assert_no_leak(&envelope.to_string(), route);
    }
    assert!(fnox_log(&fixture).iter().any(|l| l.contains("--keys")), "the pinned fnox resolved the grant");
}

#[test]
fn a_task_deleted_or_ungranted_while_its_run_waits_is_refused_or_runs_without_secrets() {
    let head = format!("[[use]]\nbundle='path:../bundle'\n{}", fnox_tools());
    let granted = format!("{head}[tasks.showenv]\nrun = 'echo ran=old-definition; env | sort'\nsecrets = ['DEPLOY_KEY']\n[tasks.plain]\nrun = 'true'\n");
    let fixture = secrets_fixture("");
    let app = fixture.dir.path().join("app");
    let generated = app.join("stack.lock");
    for mcp in [false, true] {
        let context = if mcp { "MCP" } else { "CLI" };

        fs::write(app.join("stack.toml"), &granted).unwrap();
        fixture.ok(&["compile"]);
        let config = fs::read_to_string(&generated).unwrap();
        let fnox_before = fnox_log(&fixture).len();
        let deleted = format!("{head}[tasks.plain]\nrun = 'renamed'\n");
        let envelope = run_queued_behind_an_edit(&fixture, "showenv", &deleted, mcp);
        assert_eq!(envelope["error"]["code"], "unknown_task", "{context}: {envelope}");
        assert_eq!(envelope["error"]["hint"], "tasks: plain", "{context}");
        assert_eq!(fs::read_to_string(&generated).unwrap(), config, "{context}: the refused run wrote the generated config");
        assert_eq!(fnox_log(&fixture).len(), fnox_before, "{context}");

        fs::write(app.join("stack.toml"), &granted).unwrap();
        fixture.ok(&["compile"]);
        let fnox_before = fnox_log(&fixture).len();
        let ungranted = format!("{head}[tasks.showenv]\nrun = 'echo ran=new-definition; env | sort'\n");
        let envelope = run_queued_behind_an_edit(&fixture, "showenv", &ungranted, mcp);
        assert_eq!(envelope["ok"], true, "{context}: {envelope}");
        assert!(envelope["data"].get("secrets").is_none(), "{context}: {envelope}");
        assert!(!envelope["data"]["stdout"].as_str().unwrap().contains("DEPLOY_KEY="), "{context}: {envelope}");
        assert!(envelope["data"]["stdout"].as_str().unwrap().starts_with("ran=new-definition\n"), "{context}: {envelope}");
        assert_eq!(fnox_log(&fixture).len(), fnox_before, "{context}: fnox ran for a task that declares no secrets");
    }
    assert_no_leak_on_disk(&fixture);
}

/// The private directories holding the shebang scripts of planned tasks (`<cache>/tasks/*`).
fn task_scripts(fixture: &Fixture) -> Vec<std::path::PathBuf> {
    fs::read_dir(fixture.dir.path().join("cache/tasks"))
        .map(|entries| entries.map(|e| e.unwrap().path()).collect())
        .unwrap_or_default()
}

/// A shebang task body that waits at the gate `run-gate` (saying so in `run-waiting`) once it
/// starts, bounded at 30 seconds, then says which definition it is, where it runs and what
/// environment it got.
fn gated_body(definition: &str) -> String {
    format!(
        "#!/bin/sh\ntouch \"$REVIEW_FIXTURE/run-waiting\"\nn=0; while test -f \"$REVIEW_FIXTURE/run-gate\" && test $n -lt 600; do sleep 0.05; n=$((n + 1)); done\necho ran={definition}\necho dir=$(pwd -P)\nenv | sort"
    )
}

/// Start `stack run <task>` (CLI) or `stack_run` (MCP) with the gate held, and return once
/// the task waits at it: Stack has planned the task and released the project lock. Then write
/// `edited` as stack.toml and compile it as any other command would, check the script the run
/// holds, open the gate and return the run's result envelope.
fn run_gated_across_a_compile(fixture: &Fixture, task: &str, edited: &str, mcp: bool) -> Value {
    let root = fixture.dir.path();
    let app = root.join("app").canonicalize().unwrap();
    let (gate, waiting) = (root.join("run-gate"), root.join("run-waiting"));
    let _ = fs::remove_file(&waiting);
    fs::write(&gate, "").unwrap();
    let mut command = if mcp { fixture.command(&["mcp"]) } else { fixture.command(&["--json", "run", task]) };
    let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    if mcp {
        use std::io::Write;
        writeln!(stdin, "{}", json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{}})).unwrap();
        writeln!(stdin, "{}", json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"stack_run","arguments":{"dir": app, "task": task}}})).unwrap();
    }
    drop(stdin);
    let queued = Queued(Some(child));
    let deadline = Instant::now() + Duration::from_secs(30);
    while !waiting.exists() {
        assert!(Instant::now() < deadline, "the task never reached the gate");
        thread::sleep(Duration::from_millis(20));
    }
    let scripts = task_scripts(fixture);
    assert_eq!(scripts.len(), 1, "{scripts:?}");
    assert_eq!(fs::metadata(&scripts[0]).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(fs::metadata(scripts[0].join("script")).unwrap().permissions().mode() & 0o777, 0o700);
    let held = fs::read_to_string(scripts[0].join("script")).unwrap();
    assert!(held.contains("ran=old-definition"), "{held}");
    assert_no_leak(&held, "the task's script");
    fs::write(app.join("stack.toml"), edited).unwrap();
    fixture.ok(&["compile"]);
    fs::remove_file(&gate).unwrap();
    let out = queued.finish();
    let stdout = String::from_utf8_lossy(&out.stdout);
    if !mcp {
        return serde_json::from_str(&stdout).unwrap_or_else(|_| panic!("{stdout} {}", String::from_utf8_lossy(&out.stderr)));
    }
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let response = stdout.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).find(|r| r["id"] == 1).unwrap();
    response["result"]["structuredContent"].clone()
}

#[test]
fn a_planned_task_runs_the_definition_and_grant_it_was_planned_with_whatever_is_compiled_before_it_starts() {
    let head = format!("[[use]]\nbundle='path:../bundle'\n{}", fnox_tools());
    let manifest = |body: &str, secret: &str| format!("{head}[tasks.showenv]\nrun = '''\n{body}\n'''\nsecrets = ['{secret}']\n[tasks.other]\nrun = 'true'\n");
    let (old, new) = (manifest(&gated_body("old-definition"), "DEPLOY_KEY"), manifest("echo ran=new-definition; env | sort", "SENTRY_DSN"));
    let deleted = format!("{head}[tasks.other]\nrun = 'true'\n");
    let fixture = secrets_fixture("");
    let app = fixture.dir.path().join("app").canonicalize().unwrap();
    for mcp in [false, true] {
        for (edit, edited) in [("edited", &new), ("deleted", &deleted)] {
            let context = format!("{} {edit}", if mcp { "MCP" } else { "CLI" });
            fs::write(app.join("stack.toml"), &old).unwrap();
            fixture.ok(&["compile"]);
            let envelope = run_gated_across_a_compile(&fixture, "showenv", edited, mcp);
            assert_no_leak(&envelope.to_string(), &context);
            assert_eq!(envelope["ok"], true, "{context}: {envelope}");
            let data = &envelope["data"];
            let stdout = data["stdout"].as_str().unwrap();
            assert!(stdout.starts_with(&format!("ran=old-definition\ndir={}\n", app.display())), "{context}: {stdout}");
            assert_eq!(data["secrets"], json!(["DEPLOY_KEY"]), "{context}: {envelope}");
            assert!(stdout.contains("\nDEPLOY_KEY=[redacted:DEPLOY_KEY]\n"), "{context}: {stdout}");
            assert!(!stdout.contains("SENTRY_DSN="), "{context}: {stdout}");
            assert!(task_scripts(&fixture).is_empty(), "{context}: the script outlived its run");

            let (envelope, text, _) = json_run(&fixture, &["run", "showenv"]);
            assert_no_leak(&text, &context);
            if edit == "edited" {
                assert_eq!(envelope["data"]["secrets"], json!(["SENTRY_DSN"]), "{context}: {envelope}");
                let stdout = envelope["data"]["stdout"].as_str().unwrap();
                assert!(stdout.contains("\nSENTRY_DSN=[redacted:SENTRY_DSN]\n") && !stdout.contains("DEPLOY_KEY="), "{context}: {stdout}");
                assert!(stdout.starts_with("ran=new-definition\n"), "{context}: {stdout}");
            } else {
                assert_eq!(envelope["error"]["code"], "unknown_task", "{context}: {envelope}");
            }
        }
    }
    assert!(task_scripts(&fixture).is_empty());
    assert_no_leak_on_disk(&fixture);
}

#[test]
fn a_tasks_script_is_removed_after_a_timeout_a_failed_plan_and_a_terminal_run() {
    let fixture = secrets_fixture("[tasks.hang]\nrun = '''\n#!/bin/sh\nsleep 30\n'''\n[tasks.showenv]\nrun = '''\n#!/bin/sh\ntouch \"$REVIEW_FIXTURE/showenv-ran\"\nenv\n'''\nsecrets = ['DEPLOY_KEY']\n");
    let ran = fixture.dir.path().join("showenv-ran");
    let (envelope, text, out) = json_run(&fixture, &["run", "--timeout", "1s", "hang"]);
    assert_eq!(out.status.code(), Some(124), "{text}");
    assert_eq!(envelope["error"]["code"], "timed_out", "{text}");
    assert!(task_scripts(&fixture).is_empty(), "CLI timeout");
    let results = fixture.mcp(&[("stack_run", json!({ "task": "hang", "timeout_secs": 1 }))], &[]);
    assert_eq!(results[0]["structuredContent"]["error"]["code"], "timed_out", "{}", results[0]);
    assert!(task_scripts(&fixture).is_empty(), "MCP timeout");
    fs::write(fixture.dir.path().join("fnox-keys-mode"), "exit").unwrap();
    let (envelope, text, _) = json_run(&fixture, &["run", "showenv"]);
    assert_eq!(envelope["ok"], false, "{text}");
    assert_no_leak(&text, "failed plan");
    let results = fixture.mcp(&[("stack_run", json!({ "task": "showenv" }))], &[]);
    assert_eq!(results[0]["structuredContent"]["ok"], false, "{}", results[0]);
    assert!(!ran.exists(), "a failed plan runs nothing");
    assert!(task_scripts(&fixture).is_empty(), "failed plan");
    fs::remove_file(fixture.dir.path().join("fnox-keys-mode")).unwrap();
    let scripts = fixture.dir.path().join("cache/tasks");
    let entry = |name: &str| {
        let dir = scripts.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("lock"), "").unwrap();
        fs::write(dir.join("script"), "#!/bin/sh\n").unwrap();
        dir
    };
    let (killed, live, foreign) = (entry("stack-task-killed0000000000"), entry("stack-task-live00000000000a"), entry("999999999-killed"));
    let held = fs::File::open(live.join("lock")).unwrap();
    fs2::FileExt::try_lock_exclusive(&held).unwrap();
    let out = fixture.command(&["run", "showenv"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(ran.exists(), "terminal run");
    let mut left = task_scripts(&fixture);
    left.sort();
    assert!(!killed.exists(), "terminal run");
    assert_eq!(left, [foreign, live], "terminal run");
    drop(held);
    assert_no_leak_on_disk(&fixture);
}

#[test]
fn short_values_are_refused_when_captured_and_allowed_on_the_terminal() {
    let fixture = secrets_fixture("");
    let marker = fixture.dir.path().join("ran");
    let (envelope, text, _) = json_run(&fixture, &["exec", "--secret", "SHORT_KEY", "--", "touch", marker.to_str().unwrap()]);
    assert_eq!(envelope["error"]["code"], "secret_unsupported", "{text}");
    assert_eq!(envelope["error"]["details"][0]["key"], "SHORT_KEY");
    assert!(!marker.exists());
    assert_no_leak(&text, "exec --json short");
    let results = fixture.mcp(&[("stack_exec", json!({ "command": ["true"], "secrets": ["SHORT_KEY"] }))], &[]);
    assert_eq!(results[0]["structuredContent"]["error"]["code"], "secret_unsupported");
    let out = fixture.command(&["exec", "--secret", "SHORT_KEY", "--", "sh", "-c", r#"printf %s "$SHORT_KEY""#]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "short77");
    assert_no_leak_on_disk(&fixture);
}

/// fnox answers `--keys` with `set`, whatever keys were asked for.
fn answer_keys(fixture: &Fixture, set: Value) {
    let root = fixture.dir.path();
    fs::write(root.join("fnox-keys-mode"), "file").unwrap();
    fs::write(root.join("fnox-keys.json"), json!({ "schema": 1, "set": set, "files": {}, "remove": [], "missing": [], "leases": [] }).to_string()).unwrap();
}

/// No `values` in either captured stream of `data`, for every way of returning a result.
fn assert_streams_clean(data: &Value, values: &[&str], context: &str) {
    for stream in ["stdout", "stderr"] {
        let text = data[stream].as_str().unwrap_or_else(|| panic!("{context}: no {stream} in {data}"));
        for value in values {
            assert!(!text.contains(value), "{context}: {value} in {stream}: {text}");
        }
    }
}

#[test]
fn a_redaction_marker_never_reproduces_a_granted_value() {
    let fixture = secrets_fixture("");
    let marker = fixture.dir.path().join("ran");

    answer_keys(&fixture, json!({ "DEPLOY_KEY": "redacted" }));
    let (envelope, text, _) = json_run(&fixture, &["exec", "--secret", "DEPLOY_KEY", "--", "touch", marker.to_str().unwrap()]);
    assert_eq!(envelope["error"]["code"], "secret_unsupported", "{text}");
    assert_eq!(envelope["error"]["details"][0]["key"], "DEPLOY_KEY");
    assert!(!marker.exists(), "the command ran");
    let results = fixture.mcp(&[("stack_exec", json!({ "command": ["touch", marker.to_str().unwrap()], "secrets": ["DEPLOY_KEY"] }))], &[]);
    assert_eq!(results[0]["structuredContent"]["error"]["code"], "secret_unsupported", "{}", results[0]);
    assert!(!marker.exists(), "the command ran");
    let out = fixture.command(&["exec", "--secret", "DEPLOY_KEY", "--", "sh", "-c", r#"printf %s "$DEPLOY_KEY""#]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "redacted");

    let tail = "d:DEPLOY_KEY]-tail-0007";
    answer_keys(&fixture, json!({ "DEPLOY_KEY": DEPLOY_VALUE, "SENTRY_DSN": tail }));
    let script = r#"printf '%s-tail-0007\n' "$DEPLOY_KEY"; printf '%s-tail-0007\n' "$DEPLOY_KEY" >&2; printf '%s\n' "$SENTRY_DSN""#;
    let (envelope, text, out) = json_run(&fixture, &["exec", "--secret", "DEPLOY_KEY", "--secret", "SENTRY_DSN", "--", "sh", "-c", script]);
    assert!(out.status.success(), "{text}");
    assert_streams_clean(&envelope["data"], &[DEPLOY_VALUE, tail], "exec --json");
    assert_eq!(envelope["data"]["stdout"], "[redacted]-tail-0007\n[redacted:SENTRY_DSN]\n");
    assert_eq!(envelope["data"]["stderr"], "[redacted]-tail-0007\n");
    assert_no_leak(&text, "exec --json");
    let results = fixture.mcp(
        &[
            ("stack_exec", json!({ "command": ["sh", "-c", script], "secrets": ["DEPLOY_KEY", "SENTRY_DSN"] })),
            ("stack_exec", json!({ "command": ["sh", "-c", format!("{script}; sleep 5")], "secrets": ["DEPLOY_KEY", "SENTRY_DSN"], "timeout_secs": 1 })),
        ],
        &[],
    );
    assert_streams_clean(&results[0]["structuredContent"]["data"], &[DEPLOY_VALUE, tail], "MCP");
    assert_eq!(results[1]["structuredContent"]["error"]["code"], "timed_out", "{}", results[1]);
    assert_streams_clean(&results[1]["structuredContent"]["error"]["details"][0], &[DEPLOY_VALUE, tail], "MCP timeout");

    answer_keys(&fixture, json!({ "DEPLOY_KEY": "DEPLOY_KEY" }));
    let (envelope, text, out) = json_run(&fixture, &["exec", "--secret", "DEPLOY_KEY", "--", "sh", "-c", r#"printf '%s\n' "$DEPLOY_KEY" | tee /dev/stderr"#]);
    assert!(out.status.success(), "{text}");
    assert_eq!((envelope["data"]["stdout"].as_str(), envelope["data"]["stderr"].as_str()), (Some("[redacted]\n"), Some("[redacted]\n")));

    answer_keys(&fixture, json!({ "DEPLOY_KEY": "LEAKSENTINEL0008", "DEP_LEAKSENTINEL0008": "leak-sentinel-dependency-0003" }));
    let (envelope, text, out) = json_run(&fixture, &["exec", "--secret", "DEPLOY_KEY", "--", "sh", "-c", r#"printf '%s leak-sentinel-dependency-0003\n' "$DEPLOY_KEY""#]);
    assert!(out.status.success(), "{text}");
    assert_eq!(envelope["data"]["stdout"], "[redacted:DEPLOY_KEY] [redacted]\n");
    assert_streams_clean(&envelope["data"], &["LEAKSENTINEL0008", "leak-sentinel-dependency-0003"], "dependency");

    answer_keys(&fixture, json!({ "DEPLOY_KEY": DEPLOY_VALUE, "SENTRY_DSN": tail }));
    let script = r#"i=0; while [ $i -lt 4000 ]; do printf '%s-tail-0007' "$DEPLOY_KEY"; i=$((i+1)); done"#;
    let (envelope, text, out) = json_run(&fixture, &["exec", "--secret", "DEPLOY_KEY", "--secret", "SENTRY_DSN", "--", "sh", "-c", script]);
    assert!(out.status.success(), "{text}");
    let stdout = envelope["data"]["stdout"].as_str().unwrap();
    let body = stdout.strip_prefix("…[truncated]…").unwrap_or_else(|| panic!("not truncated: {} bytes", stdout.len()));
    assert_eq!(body.len(), 64 * 1024);
    assert!(body.ends_with("[redacted]-tail-0007"), "{}", &body[body.len() - 40..]);
    assert_streams_clean(&envelope["data"], &[DEPLOY_VALUE, tail], "bounded");
    assert_no_leak_on_disk(&fixture);
}

#[test]
fn fnox_failures_map_to_codes_and_nothing_fnox_printed_is_forwarded() {
    let fixture = secrets_fixture("");
    let root = fixture.dir.path().to_path_buf();
    let marker = root.join("ran");
    let describe = |keys: &str, leases: &str| {
        format!(r#"{{"schema":1,"fnox_version":"1.39.0","keys":[{keys}],"dynamic_leases":[{leases}]}}"#)
    };
    let ok_key = r#"{"key":"DEPLOY_KEY","kind":"secret","env":true,"as_file":false,"injectable":{"exec":true,"shell":true}}"#;
    type Case<'a> = (&'a str, &'a str, Option<String>, &'a str, &'a str, usize);
    let cases: Vec<Case> = vec![
        ("describe", "garbage", None, "secret_unavailable", "kind=protocol", 1),
        ("describe", "config", None, "secret_unavailable", "kind=config", 1),
        ("describe", "oversized", None, "secret_unavailable", "kind=oversized", 1),
        ("describe", "exit", None, "secret_unavailable", "kind=protocol", 1),
        ("describe", "file", Some(describe(&ok_key.replace(r#""as_file":false"#, r#""as_file":true"#), "")), "secret_unsupported", "key=DEPLOY_KEY", 1),
        ("describe", "file", Some(describe(&ok_key.replace(r#""kind":"secret""#, r#""kind":"lease","lease":"aws""#), "")), "secret_unsupported", "key=DEPLOY_KEY", 1),
        ("describe", "file", Some(describe(&ok_key.replace(r#""exec":true"#, r#""exec":false"#), "")), "secret_unsupported", "key=DEPLOY_KEY", 1),
        ("describe", "file", Some(describe("", "")), "secret_missing", "reason=unknown", 1),
        ("keys", "garbage", None, "secret_unavailable", "kind=protocol", 2),
        ("keys", "config", None, "secret_unavailable", "kind=config", 2),
        ("keys", "oversized", None, "secret_unavailable", "kind=oversized", 2),
        ("keys", "exit", None, "secret_unavailable", "kind=protocol", 2),
        ("keys", "file", Some(r#"{"schema":1,"error":{"kind":"invalid_keys","message":"leak-sentinel-config-0005","unknown":["DEPLOY_KEY"]}}"#.into()), "secret_missing", "reason=unknown", 2),
        ("keys", "file", Some(r#"{"schema":1,"set":{},"files":{},"remove":[],"missing":["DEPLOY_KEY"],"leases":[]}"#.into()), "secret_missing", "reason=unresolved", 2),
        ("keys", "file", Some(r#"{"schema":1,"set":{"DEPLOY_KEY":"leak-sentinel-deploy-0001","PGHOST":"leak-sentinel-garbage-0006"},"files":{},"remove":[],"missing":[],"leases":[]}"#.into()), "invalid_secret", "operation=set", 2),
        ("keys", "file", Some(r#"{"schema":1,"set":{"DEPLOY_KEY":"leak-sentinel-deploy-0001"},"files":{"DEPLOY_KEY":"/x"},"remove":[],"missing":[],"leases":[]}"#.into()), "secret_unsupported", "key=DEPLOY_KEY", 2),
        ("keys", "file", Some(r#"{"schema":1,"set":{"DEPLOY_KEY":["leak-sentinel-deploy-0001"]}}"#.into()), "secret_unavailable", "kind=protocol", 2),
    ];
    for (step, mode, body, code, detail, runs) in cases {
        for f in ["fnox.log", "fnox-describe-mode", "fnox-keys-mode", "fnox-describe.json", "fnox-keys.json"] {
            let _ = fs::remove_file(root.join(f));
        }
        fs::write(root.join(format!("fnox-{step}-mode")), mode).unwrap();
        if let Some(body) = &body {
            fs::write(root.join(format!("fnox-{step}.json")), body).unwrap();
            fs::write(root.join(format!("fnox-{step}-exit")), if body.contains("\"error\"") { "1" } else { "0" }).unwrap();
        }
        let context = format!("{step} {mode} {}", body.as_deref().unwrap_or(""));
        let (envelope, text, out) = json_run(&fixture, &["exec", "--secret", "DEPLOY_KEY", "--", "touch", marker.to_str().unwrap()]);
        assert!(!out.status.success(), "{context}: {text}");
        assert_eq!(envelope["error"]["code"], code, "{context}: {text}");
        let (field, value) = detail.split_once('=').unwrap();
        assert_eq!(envelope["error"]["details"][0][field], value, "{context}: {text}");
        assert_no_leak(&text, &context);
        assert!(!marker.exists(), "{context}: the command ran");
        assert_eq!(fnox_log(&fixture).len(), runs, "{context}");
        let out = fixture.command(&["exec", "--secret", "DEPLOY_KEY", "--", "touch", marker.to_str().unwrap()]).output().unwrap();
        let human = String::from_utf8_lossy(&out.stderr);
        assert!(human.contains(&format!("error[{code}]")), "{context}: {human}");
        assert_no_leak(&human, &context);
    }
    assert_no_leak_on_disk(&fixture);
}

#[test]
fn only_the_fnox_release_stack_lock_pins_is_run() {
    let fixture = secrets_fixture("");
    let root = fixture.dir.path().to_path_buf();
    let impostor = format!("#!/bin/sh\ntouch \"$REVIEW_FIXTURE/impostor-ran\"\n{}", FAKE_FNOX.trim_start_matches("#!/bin/sh\n"));
    write_exe(&root.join("bin/fnox"), &impostor);
    let (envelope, text, out) = json_run(&fixture, &["exec", "--secret", "DEPLOY_KEY", "--", "true"]);
    assert!(out.status.success(), "{text}");
    assert_eq!(envelope["data"]["secrets"], json!(["DEPLOY_KEY"]), "{text}");
    assert!(!root.join("impostor-ran").exists(), "the impostor ran");
    assert!(!fnox_log(&fixture).is_empty(), "the pinned fnox resolved the grant");
    let calls = fnox_log(&fixture).len();
    fixture.set_data(root.join("empty-data"));
    let (envelope, text, _) = json_run(&fixture, &["exec", "--secret", "DEPLOY_KEY", "--", "true"]);
    assert_eq!(envelope["error"]["code"], "tools_not_installed", "{text}");
    assert_eq!(envelope["error"]["details"], json!([{ "tool": "fnox", "version": "1.39.0" }]), "{text}");
    assert!(!root.join("impostor-ran").exists(), "the impostor ran");
    assert_eq!(fnox_log(&fixture).len(), calls, "fnox ran without its pin");
    assert_no_leak(&text, "not installed");
    assert_no_leak_on_disk(&fixture);
}

#[test]
fn secret_declarations_are_checked_when_the_stack_compiles() {
    let fixture = secrets_fixture("");
    let app = fixture.dir.path().join("app");
    let compile = |stack: &str, bundle: &str| {
        fs::write(fixture.dir.path().join("bundle/bundle.toml"), format!("[bundle]\nname='test'\n{bundle}")).unwrap();
        fs::write(app.join("stack.toml"), format!("[[use]]\nbundle='path:../bundle'\n{stack}")).unwrap();
        json_run(&fixture, &["compile"]).0
    };
    let fnox = fnox_tools();
    let fnox = fnox.as_str();
    let ok = compile(fnox, "[tasks.deploy]\nrun = 'x'\nsecrets = ['DEPLOY_KEY']\n");
    assert_eq!(ok["ok"], true, "{ok}");
    assert_eq!(ok["data"]["stack"]["tasks"]["deploy"]["value"]["secrets"], json!(["DEPLOY_KEY"]));
    for (stack, bundle, key) in [
        (format!("{fnox}[services.db]\npreset='postgres'\nversion='17'\n[tasks.t]\nrun='x'\nsecrets=['DATABASE_URL']\n"), "", "DATABASE_URL"),
        (format!("{fnox}[services.api]\nrun='x'\n[tasks.t]\nrun='x'\nsecrets=['API_PORT']\n"), "", "API_PORT"),
        (format!("{fnox}[tasks.t]\nrun='x'\nsecrets=['lower']\n"), "", "lower"),
        (format!("{fnox}[env]\nAPP_KEY='1'\n[tasks.t]\nrun='x'\nsecrets=['APP_KEY']\n"), "", "APP_KEY"),
        (format!("{fnox}[override.tasks.t]\nrun='x'\nsecrets=['STACK_SESSION']\n"), "[tasks.t]\nrun='y'\n", "STACK_SESSION"),
        ("[tools]\nfnox='system'\n[tasks.t]\nrun='x'\nsecrets=['DEPLOY_KEY']\n".to_string(), "", "DEPLOY_KEY"),
        (fnox.to_string(), "[tasks.t]\nrun='x'\nsecrets=['DEPLOY_KEY', 'DEPLOY_KEY']\n", "DEPLOY_KEY"),
    ] {
        let failed = compile(&stack, bundle);
        assert_eq!(failed["error"]["code"], "invalid_secret", "{stack}{bundle}: {failed}");
        assert_eq!(failed["error"]["details"][0]["key"], key, "{stack}{bundle}: {failed}");
        assert_eq!(failed["error"]["details"][0]["operation"], "declare");
    }
    for token in ["PORT", "STACK_SESSION", "API_KEY=fake-bundle-value"] {
        let bundle = format!("[services.api]\nrun='x'\nsecrets=[{}]\n", json!(token));
        let failed = compile(&format!("{fnox}[override.services.api]\nrun='y'\n"), &bundle);
        assert_eq!(failed["error"]["code"], "invalid_secret", "{failed}");
        assert_eq!(failed["error"]["details"][0]["service"], "api");
        let message = failed["error"]["message"].as_str().unwrap();
        assert!(!message.contains("fake-bundle-value") && !message.chars().any(char::is_control), "{message:?}");
    }
    for kind in ["services", "tasks"] {
        let bundle = format!("[{kind}.api]\nrun='x'\nsecrets=[{}]\n", json!("API_KEY=fake-bundle-value\u{1b}[31m"));
        let failed = compile(&format!("{fnox}[override.{kind}.api]\nrun='y'\n"), &bundle);
        assert_eq!(failed["error"]["code"], "bundle_invalid", "{failed}");
        assert_eq!(failed["error"]["details"][0]["field"], format!("{kind}.<name>.secrets"));
        assert!(!failed.to_string().contains("fake-bundle-value"));
        assert!(!failed["error"]["message"].as_str().unwrap().chars().any(char::is_control));
    }
    let conflict = compile(&format!("{fnox}[tasks.t]\nrun='x'\nsecrets=['A_KEY']\n"), "[tasks.t]\nrun='x'\nsecrets=['B_KEY']\n");
    assert_eq!(conflict["error"]["code"], "conflict", "{conflict}");
    compile(fnox, "");
    for key in ["PATH", "bad", "STACK_PROJECT"] {
        let (envelope, _, _) = json_run(&fixture, &["exec", "--secret", key, "--", "true"]);
        assert_eq!(envelope["error"]["code"], "invalid_secret", "{key}: {envelope}");
    }
    assert!(!fixture.dir.path().join("fnox-ls.log").exists());
    let builtin = compile("", "[tasks.deploy]\nrun = 'x'\nsecrets = ['DEPLOY_KEY']\n[services.api]\nrun = 'x'\nsecrets = ['API_KEY']\n");
    assert_eq!(builtin["ok"], true, "{builtin}");
    assert_eq!(builtin["data"]["stack"]["services"]["api"]["value"]["secrets"], json!(["API_KEY"]));
    assert!(fnox_log(&fixture).is_empty());
}

#[test]
fn doctor_reports_fnox_from_its_value_free_description_only() {
    let fixture = secrets_fixture("[tasks.deploy]\nrun = 'x'\nsecrets = ['DEPLOY_KEY']\n");
    let fnox_check = |envelope: &Value| -> Value {
        let checks = if envelope["ok"] == true { &envelope["data"] } else { &envelope["error"]["details"] };
        checks.as_array().unwrap().iter().find(|c| c["name"] == "fnox").cloned().unwrap_or_else(|| panic!("{envelope}"))
    };
    let (envelope, text, _) = json_run(&fixture, &["doctor"]);
    let check = fnox_check(&envelope);
    assert_eq!(check["ok"], true, "{text}");
    assert!(check["detail"].as_str().unwrap().contains("fnox 1.39.0 at "), "{check}");
    assert_no_leak(&text, "doctor");
    let log = fnox_log(&fixture);
    assert_eq!(log.len(), 1, "{log:?}");
    assert!(log[0].starts_with("--non-interactive --no-daemon env --json --describe|1|"), "{log:?}");

    fs::write(fixture.dir.path().join("fnox-describe-mode"), "config").unwrap();
    let (envelope, text, _) = json_run(&fixture, &["doctor"]);
    assert_eq!(envelope["error"]["code"], "doctor_failed", "{text}");
    let check = fnox_check(&envelope);
    assert_eq!(check["ok"], false);
    assert!(check["detail"].as_str().unwrap().contains("config error"), "{check}");
    assert_no_leak(&text, "doctor with a malformed fnox config");

    fs::write(fixture.dir.path().join("fnox-describe-mode"), "file").unwrap();
    fs::write(fixture.dir.path().join("fnox-describe.json"), r#"{"schema":1,"keys":[],"dynamic_leases":[]}"#).unwrap();
    let (envelope, text, _) = json_run(&fixture, &["doctor"]);
    let check = fnox_check(&envelope);
    assert_eq!(check["ok"], false, "{text}");
    assert!(check["detail"].as_str().unwrap().contains("does not know DEPLOY_KEY"), "{check}");

    fixture.set_data(fixture.dir.path().join("data-empty"));

    let (envelope, _, _) = json_run(&fixture, &["doctor"]);
    let check = fnox_check(&envelope);
    assert_eq!(check["ok"], true);
    assert!(check["detail"].as_str().unwrap().contains("not installed"), "{check}");
    assert!(fnox_log(&fixture).iter().all(|l| !l.contains("--keys")), "doctor resolved a value");
    assert_no_leak_on_disk(&fixture);
}

#[test]
fn templated_fnox_pins_never_reach_the_release_query() {
    let fixture = secrets_fixture("");
    let root = fixture.dir.path().to_path_buf();
    let marker = root.join("template-ran");
    let template = format!("{{{{ exec(command='touch {}') }}}}", marker.display());
    let lock_path = root.join("app/stack.lock");
    let lock = fs::read_to_string(&lock_path).unwrap();
    assert!(lock.contains("resolved = \"1.39.0\""), "{lock}");
    fs::write(&lock_path, lock.replace("resolved = \"1.39.0\"", &format!("resolved = {:?}", template))).unwrap();
    let (envelope, text, _) = json_run(&fixture, &["exec", "--secret", "DEPLOY_KEY", "--", "true"]);
    assert_eq!(envelope["error"]["code"], "lock_invalid", "{text}");
    fs::write(&lock_path, &lock).unwrap();
    fs::write(
        root.join("app/stack.toml"),
        format!("[[use]]\nbundle='path:../bundle'\n[tools]\nfnox = {{ version = \"1.39.0\", identity = {:?} }}\n", template),
    )
    .unwrap();
    let (compiled, text, _) = json_run(&fixture, &["compile"]);
    if compiled["ok"] == true {
        let (envelope, text, _) = json_run(&fixture, &["exec", "--secret", "DEPLOY_KEY", "--", "true"]);
        assert_eq!(envelope["error"]["code"], "secret_unavailable", "{text}");
        assert_eq!(envelope["error"]["details"][0]["kind"], "templated", "{text}");
    } else {
        assert_eq!(compiled["error"]["code"], "invalid_tool", "{text}");
    }
    assert!(fnox_log(&fixture).is_empty());
    assert!(!marker.exists());
}

/// A project pinning jq 1.7.1 (a verified artifact) whose download is
/// served with other bytes than stack.lock records, plus `extra` in stack.toml. The tool as
/// locked.
fn mismatched_jq(extra: &str) -> (Fixture, sandbox::Tool) {
    let locked = sandbox::Tool::artifact("jq", "1.7.1", sandbox::Payload::tar_gz("jq", "#!/bin/sh\necho jq-1.7.1\n"));
    let served = sandbox::Tool::artifact("jq", "1.7.1", sandbox::Payload::tar_gz("jq", "#!/bin/sh\necho tampered\n"));
    let fixture = Fixture::new();
    fs::write(fixture.dir.path().join("app/stack.toml"), format!("[[use]]\nbundle='path:../bundle'\n{}{extra}[tools]\n{}", sandbox::lock_table(), locked.declaration())).unwrap();
    fs::write(fixture.dir.path().join("app/stack.lock"), lock_of(std::slice::from_ref(&locked))).unwrap();
    fixture.serve(&[served]);
    fixture.ok(&["compile"]);
    (fixture, locked)
}

/// jq 1.7.1 as a loopback artifact that prints `jq-1.7.1`.
fn served_jq() -> sandbox::Tool {
    sandbox::Tool::artifact("jq", "1.7.1", sandbox::Payload::tar_gz("jq", "#!/bin/sh\necho jq-1.7.1\n"))
}

fn served_jq_fixture(rest: &str) -> Fixture {
    let jq = served_jq();
    Fixture::with_pins(&format!("[bundle]\nname='test'\n[tools]\n{}{rest}", jq.declaration()), &[jq])
}

/// [`lock_of`] artifact `tools`, each built for `platform` alone instead of this machine: a lock
/// made on another machine.
fn lock_for(tools: &[sandbox::Tool], platform: &str) -> String {
    let here = sandbox::platform();
    lock_of(tools)
        .lines()
        .map(|line| {
            if line.starts_with("platforms = [") {
                format!("platforms = [\"{platform}\"]")
            } else if line.trim_start().starts_with("url = \"https://fixture.invalid/") && !line.contains('{') {
                let (os, arch) = platform.split_once('-').unwrap();
                let os = if os == "macos" { "darwin" } else { os };
                let arch = if arch.starts_with("x64") { "amd64" } else { "arm64" };
                let (head, tail) = line.rsplit_once('-').unwrap();
                let (head, _) = head.rsplit_once('-').unwrap();
                let suffix = tail.split_once('.').map_or(String::new(), |(_, s)| format!(".{s}"));
                format!("{head}-{os}-{arch}{suffix}")
            } else {
                line.replace(&format!("platform = \"{here}\""), &format!("platform = \"{platform}\""))
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

/// Compile kept `jq` (its row in a compile report) checked for `platform`. On the default
/// path the report says so (`artifacts.<platform>.state`); a native report names no coverage,
/// so stack.lock is read instead: its jq row builds for `platform`, with a checksum.
fn assert_pinned_for(fixture: &Fixture, jq: &Value, platform: &str) {
    assert_eq!(jq["resolved"], "1.7.1", "{jq}");
    let lock: toml::Table = fs::read_to_string(fixture.dir.path().join("app/stack.lock")).unwrap().parse().unwrap();
    let row = lock["tool"].as_array().unwrap().iter().find(|t| t["name"].as_str() == Some("jq")).unwrap();
    let target = row["target"].as_array().unwrap().iter().find(|t| t["platform"].as_str() == Some(platform)).unwrap_or_else(|| panic!("no {platform} target: {row}"));
    assert_eq!(target["artifact"][0]["sha256"].as_str(), Some(served_jq().payload.sha256().as_str()), "{row}");
}

/// A loopback server that accepts every connection and answers nothing until the client goes:
/// a download that stalls.
struct Stall {
    port: u16,
    accepted: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    open: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl Stall {
    fn start() -> Stall {
        use std::io::Read;
        use std::sync::atomic::Ordering;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (accepted, open) = (std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)), std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)));
        let (a, o) = (accepted.clone(), open.clone());
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                a.fetch_add(1, Ordering::SeqCst);
                o.fetch_add(1, Ordering::SeqCst);
                let o = o.clone();
                thread::spawn(move || {
                    let mut buf = [0u8; 1024];
                    while matches!(stream.read(&mut buf), Ok(n) if n > 0) {}
                    o.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        Stall { port, accepted, open }
    }

    fn origin(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn accepted(&self) -> usize {
        self.accepted.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Whether every connection was closed by its client within two seconds.
    fn all_closed(&self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.open.load(std::sync::atomic::Ordering::SeqCst) > 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        self.open.load(std::sync::atomic::Ordering::SeqCst) == 0
    }
}

#[test]
fn a_task_can_time_out_behind_another_checkouts_install_and_retry() {
    let installer = served_jq_fixture("");
    let waiter = served_jq_fixture("[tasks.q]\nrun='jq --version'\n");
    waiter.set_data(installer.dir.path().join("data"));
    let stall = Stall::start();
    let mut command = installer.command(&["install"]);
    command.env("STACK_TEST_ARTIFACT_ORIGIN", stall.origin());
    let held = Queued(Some(command.spawn().unwrap()));
    wait_until("the first installer is downloading jq", || stall.accepted() > 0, String::new);

    let mut run = waiter.command(&["--json", "run", "--timeout", "1s", "q"]);
    let out = output_within(&mut run, None, "waiting-install", Duration::from_secs(10));
    let error = &json_result(&out)["error"];
    assert_eq!(out.status.code(), Some(124), "{error}");
    assert_eq!(error["code"], "timed_out", "{error}");
    assert_eq!(error["details"][0]["cause"]["code"], "lock_busy", "{error}");
    assert_eq!(waiter.served(), 0);

    drop(held);
    let result = json_result(&waiter.ok(&["--json", "run", "q"]));
    assert_eq!(result["data"]["stdout"], "jq-1.7.1\n", "{result}");
    assert_eq!(waiter.served(), 1);
}

#[test]
fn refused_downloads_and_signers_are_artifact_mismatch_and_other_failures_install_failed() {
    let (fixture, locked) = mismatched_jq("");
    let out = fixture.command(&["install", "--json"]).output().unwrap();
    let e = &json_result(&out)["error"];
    assert_eq!(e["code"], "artifact_mismatch", "{e}");
    let url = locked.url();
    assert_eq!(e["details"][0], json!({ "url": url, "tool": "jq", "version": "1.7.1", "sha256": locked.payload.sha256(), "size": locked.payload.size() }), "{e}");
    let message = e["message"].as_str().unwrap();
    assert!(message.contains("differs from stack.lock") && message.contains(&format!("expected {}", locked.payload.sha256())), "{e}");
    assert!(e["hint"].as_str().unwrap().contains("compile --update"), "{e}");
    let entries = fs::read_dir(fixture.dir.path().join("data/store/jq/1.7.1")).map(|d| d.flatten().filter(|e| !e.file_name().to_string_lossy().starts_with('.')).count()).unwrap_or(0);
    assert_eq!(entries, 0, "nothing is installed after a refusal");

    let fixture = Fixture::new();
    fs::write(fixture.dir.path().join("app/stack.toml"), format!("[[use]]\nbundle='path:../bundle'\n{}[tools]\n{}", sandbox::lock_table(), locked.declaration())).unwrap();
    lock_tools(&fixture, &[]);
    fs::write(fixture.dir.path().join("app/stack.lock"), lock_of(std::slice::from_ref(&locked))).unwrap();
    fixture.ok(&["compile"]);
    let e = json_result(&fixture.command(&["install", "--json"]).output().unwrap())["error"].clone();
    assert_eq!((e["code"].as_str(), e["retryable"].as_bool()), (Some("store_failed"), Some(true)), "a download that cannot be had: {e}");
}

#[test]
fn a_tasks_missing_pins_install_before_it_runs_and_a_warm_run_installs_nothing() {
    let fixture = served_jq_fixture("[tasks.q]\nrun='jq --version'\n");
    assert_eq!(fixture.served(), 0, "compile keeps the pin");
    let data = json_result(&fixture.command(&["--json", "run", "q"]).output().unwrap())["data"].clone();
    assert_eq!((data["exit_code"].clone(), data["stdout"].clone()), (json!(0), json!("jq-1.7.1\n")), "{data}");
    assert_eq!(fixture.served(), 1, "one download, before the task ran");
    assert!(fixture.dir.path().join("data/store/jq/1.7.1").is_dir());
    for route in ["cli", "mcp"] {
        let data = match route {
            "cli" => json_result(&fixture.command(&["--json", "run", "q"]).output().unwrap())["data"].clone(),
            _ => fixture.mcp(&[("stack_run", json!({ "task": "q" }))], &[])[0]["structuredContent"]["data"].clone(),
        };
        assert_eq!(data["exit_code"], 0, "{route}: {data}");
        assert_eq!(fixture.served(), 1, "{route}: a warm run downloads nothing");
    }
}

#[test]
fn a_cold_tasks_install_loads_the_projects_configuration_and_the_task_gets_the_planned_env() {
    let fixture = served_jq_fixture("[tasks.q]\nrun='echo \"$TASK_ENV\"'\n");
    let dir = fixture.dir.path();
    for route in ["cli", "mcp", "terminal"] {
        let data = dir.join(format!("data-{route}"));
        fixture.set_data(data.clone());
        fixture.set_env(&[("TASK_ENV", "from-project".into())]);
        let before = fixture.served();
        let stdout = match route {
            "cli" => json_result(&fixture.command(&["--json", "run", "q"]).output().unwrap())["data"]["stdout"].as_str().unwrap().to_string(),
            "mcp" => fixture.mcp(&[("stack_run", json!({ "task": "q" }))], &[])[0]["structuredContent"]["data"]["stdout"].as_str().unwrap().to_string(),
            _ => String::from_utf8(fixture.command(&["run", "q"]).output().unwrap().stdout).unwrap(),
        };
        assert_eq!(stdout, "from-project\n", "{route}");
        assert_eq!(fixture.served(), before + 1, "{route}: installed before the task ran");
        assert!(data.join("store/jq/1.7.1").is_dir(), "{route}");
    }
}

#[test]
fn a_task_whose_pins_the_store_refuses_fails_with_stacks_remedy_before_it_runs() {
    let (fixture, _) = mismatched_jq("[tasks.q]\nrun='touch \"$REVIEW_FIXTURE/q-ran\"; jq --version'\n");
    let cli = fixture.command(&["--json", "run", "q"]).output().unwrap();
    let mcp = fixture.mcp(&[("stack_run", json!({ "task": "q" }))], &[])[0]["structuredContent"].clone();
    for e in [json_result(&cli)["error"].clone(), mcp["error"].clone()] {
        assert_eq!(e["code"], "artifact_mismatch", "{e}");
        assert_eq!((e["details"][0]["tool"].as_str(), e["details"][0]["version"].as_str()), (Some("jq"), Some("1.7.1")), "{e}");
        assert!(e["hint"].as_str().unwrap().contains("stack compile --update"), "{e}");
    }
    let terminal = fixture.command(&["run", "q"]).output().unwrap();
    assert!(!terminal.status.success());
    let text = format!("{}{}", String::from_utf8_lossy(&terminal.stdout), String::from_utf8_lossy(&terminal.stderr));
    assert!(text.contains("artifact_mismatch") && text.contains("differs from stack.lock"), "{text}");
    assert!(text.contains("stack compile --update"), "{text}");
    assert!(!fixture.dir.path().join("q-ran").exists(), "the task never started");
}

#[test]
fn a_stalled_cold_install_is_cut_short_by_the_runs_timeout_and_the_next_call_runs() {
    let fixture = served_jq_fixture("[tasks.q]\nrun='touch \"$REVIEW_FIXTURE/q-ran\"; jq --version'\n");
    let dir = fixture.dir.path();
    let stall = Stall::start();
    let stalled = |args: &[&str]| {
        let mut command = fixture.command(args);
        command.env("STACK_TEST_ARTIFACT_ORIGIN", stall.origin());
        command
    };
    let ran = || dir.join("q-ran").exists();
    for route in ["cli", "terminal", "mcp"] {
        fixture.set_data(dir.join(format!("data-{route}")));
        let _ = fs::remove_file(dir.join("q-ran"));
        let asked = stall.accepted();
        let start = Instant::now();
        let error = match route {
            "cli" => {
                let out = output_within(&mut stalled(&["--json", "run", "--timeout", "2s", "q"]), None, route, Duration::from_secs(20));
                assert_eq!(out.status.code(), Some(124), "{route}: {}", String::from_utf8_lossy(&out.stdout));
                json_result(&out)["error"].clone()
            }
            "terminal" => {
                let out = output_within(&mut stalled(&["run", "--timeout", "2s", "q"]), None, route, Duration::from_secs(20));
                assert_eq!(out.status.code(), Some(124), "{route}: {}", String::from_utf8_lossy(&out.stderr));
                assert!(String::from_utf8_lossy(&out.stderr).contains("timed_out"), "{route}");
                json!({ "code": "timed_out", "details": [{ "cause": {} }] })
            }
            _ => {
                let results = fixture.mcp_with(stalled(&["mcp"]), &[("stack_run", json!({ "task": "q", "timeout_secs": 2 })), ("stack_status", json!({}))]);
                assert_eq!(results[1]["structuredContent"]["ok"], true, "{route}: {}", results[1]);
                results[0]["structuredContent"]["error"].clone()
            }
        };
        assert!(start.elapsed() < Duration::from_secs(8), "{route}: took {:?}", start.elapsed());
        assert_eq!(error["code"], "timed_out", "{route}: {error}");
        assert!(error["details"][0].get("cause").is_some(), "{route}: what was cut short: {error}");
        assert!(stall.accepted() > asked, "{route}: the download was asked for");
        assert!(stall.all_closed(), "{route}: the stalled download is dropped");
        assert!(!ran(), "{route}: the task never started");
        let store = dir.join(format!("data-{route}/store"));
        let names = |sub: &str| -> Vec<String> {
            fs::read_dir(store.join(sub)).map_or(Vec::new(), |d| d.map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).filter(|n| !n.starts_with(".lock-")).collect())
        };
        assert_eq!(names("jq/1.7.1"), Vec::<String>::new(), "{route}: an entry was left");
        assert_eq!(names("tmp"), Vec::<String>::new(), "{route}: a download was left");
        let data = json_result(&fixture.command(&["--json", "run", "--timeout", "30s", "q"]).output().unwrap())["data"].clone();
        assert_eq!(data["exit_code"], 0, "{route}: {data}");
        assert!(ran(), "{route}");
    }
}

#[test]
fn a_tasks_own_output_is_returned_as_it_wrote_it_and_never_read_for_refusals() {
    let fixture = Fixture::with_bundle("[bundle]\nname='test'\n[tasks.refused]\nrun='cat \"$REVIEW_FIXTURE/run-refusal\" >&2; exit 1'\n");
    let refusal = "ERROR Failed to install aqua:jqlang/jq@1.7.1: lockfile entry for jq@1.7.1 on macos-arm64 locks https://example.invalid/jq: Checksum mismatch for file /tmp/x/jq:\nExpected: sha256:00\nActual:   sha256:11\nhint: update the checksum in the lock.\n";
    fs::write(fixture.dir.path().join("run-refusal"), refusal).unwrap();
    for data in [
        json_result(&fixture.command(&["--json", "run", "refused"]).output().unwrap())["data"].clone(),
        fixture.mcp(&[("stack_run", json!({ "task": "refused" }))], &[])[0]["structuredContent"]["data"].clone(),
    ] {
        assert_eq!(data["exit_code"], 1, "{data}");
        assert_eq!(data["stderr"], refusal, "the task's output is not rewritten");
        assert!(data.get("warnings").is_none(), "{data}");
    }
}

/// stack.lock, the session record and the machine state, byte for byte.
fn snapshot(fixture: &Fixture) -> std::collections::BTreeMap<String, Option<Vec<u8>>> {
    let root = fixture.dir.path();
    let mut files: std::collections::BTreeMap<String, Option<Vec<u8>>> = ["app/stack.lock", "app/.stack/session.json"]
        .iter()
        .map(|f| (f.to_string(), fs::read(root.join(f)).ok()))
        .collect();
    for dir in ["state", "state/sessions"] {
        for entry in fs::read_dir(root.join(dir)).into_iter().flatten().flatten().filter(|e| e.path().is_file()) {
            let name = entry.path().strip_prefix(root).unwrap().display().to_string();
            files.insert(name, fs::read(entry.path()).ok());
        }
    }
    files
}

#[test]
fn every_locked_operation_refuses_an_unlisted_platform_under_required_and_ordinary_compile_does_not() {
    let other = if stack::runtime::platform::Host::current().name() == "linux-x64" { "linux-arm64" } else { "linux-x64" };
    let jq = served_jq();
    let fixture = Fixture::with_pins(&format!("[bundle]\nname='test'\n[tools]\n{}[tasks.lint]\nrun='true'\n", jq.declaration()), std::slice::from_ref(&jq));
    fs::write(fixture.dir.path().join("app/stack.lock"), lock_for(&[jq], other)).unwrap();

    fs::write(fixture.dir.path().join("app/stack.toml"), format!("[[use]]\nbundle='path:../bundle'\n[lock]\nplatforms=['{other}']\nartifacts='required'\n")).unwrap();
    let compiled = json_result(&fixture.ok(&["compile", "--json"]));
    let jq = compiled["data"]["versions"].as_array().unwrap().iter().find(|v| v["name"] == "jq").unwrap().clone();
    assert_pinned_for(&fixture, &jq, other);

    let before = snapshot(&fixture);
    let refused = |e: &Value, context: &str| {
        assert_eq!(e["code"], "artifact_unlocked", "{context}: {e}");
        let detail = e["details"].as_array().unwrap().iter().find(|d| d["state"] == "unlisted").unwrap_or_else(|| panic!("{context}: {e}"));
        assert_eq!(detail["platform"], stack::runtime::platform::Host::current().name().as_str(), "{context}");
        assert_eq!(detail["platforms"], json!([other]), "{context}");
    };
    for args in [
        &["--json", "install"][..],
        &["--json", "up"],
        &["--json", "exec", "--", "touch", "ran"],
        &["--json", "run", "lint"],
        &["--json", "status"],
        &["--json", "inspect"],
        &["--json", "compile", "--locked"],
    ] {
        let out = fixture.command(args).output().unwrap();
        assert!(!out.status.success(), "{args:?}");
        refused(&json_result(&out)["error"], &format!("{args:?}"));
    }
    let results = fixture.mcp(
        &[
            ("stack_install", json!({})),
            ("stack_up", json!({})),
            ("stack_exec", json!({ "command": ["touch", "ran"] })),
            ("stack_run", json!({ "task": "lint" })),
            ("stack_status", json!({})),
            ("stack_inspect", json!({})),
            ("stack_compile", json!({ "locked": true })),
        ],
        &[],
    );
    for (i, result) in results.iter().enumerate() {
        assert_eq!(result["isError"], true, "{i}: {result}");
        refused(&result["structuredContent"]["error"], &format!("mcp call {i}"));
    }
    assert!(!fixture.dir.path().join("app/ran").exists(), "the command never ran");
    assert_eq!(fixture.served(), 0, "nothing was downloaded");
    assert_eq!(snapshot(&fixture), before, "nothing was written");
}

/// The success side of `required` (BundleIntegrity's witness): on a machine `[lock] platforms`
/// lists, with every pin checked, every locked operation goes ahead and leaves stack.lock as it
/// was.
#[test]
fn every_locked_operation_runs_under_required_on_a_listed_platform_with_every_pin_checked() {
    let platform = stack::runtime::platform::Host::current().name();
    let jq = served_jq();
    let fixture = Fixture::with_pins(&format!("[bundle]\nname='test'\n[tools]\n{}[tasks.lint]\nrun='true'\n", jq.declaration()), &[jq]);
    fs::write(fixture.dir.path().join("app/stack.toml"), "[[use]]\nbundle='path:../bundle'\n[lock]\nplatforms=['current']\nartifacts='required'\n").unwrap();
    let compiled = json_result(&fixture.ok(&["compile", "--json"]));
    let jq = compiled["data"]["versions"].as_array().unwrap().iter().find(|v| v["name"] == "jq").unwrap().clone();
    assert_pinned_for(&fixture, &jq, &platform);
    let lock = fs::read(fixture.dir.path().join("app/stack.lock")).unwrap();

    for args in [
        &["--json", "install"][..],
        &["--json", "up"],
        &["--json", "exec", "--", "touch", "ran"],
        &["--json", "run", "lint"],
        &["--json", "status"],
        &["--json", "inspect"],
        &["--json", "compile", "--locked"],
    ] {
        let result = json_result(&fixture.ok(args));
        assert_eq!(result["ok"], true, "{args:?}: {result}");
    }
    assert!(fixture.dir.path().join("app/ran").exists(), "the command ran");
    fs::remove_file(fixture.dir.path().join("app/ran")).unwrap();
    let results = fixture.mcp(
        &[
            ("stack_install", json!({})),
            ("stack_up", json!({})),
            ("stack_exec", json!({ "command": ["touch", "ran"] })),
            ("stack_run", json!({ "task": "lint" })),
            ("stack_status", json!({})),
            ("stack_inspect", json!({})),
            ("stack_compile", json!({ "locked": true })),
        ],
        &[],
    );
    for (i, result) in results.iter().enumerate() {
        assert_ne!(result["isError"], true, "{i}: {result}");
    }
    assert!(fixture.dir.path().join("app/ran").exists(), "the MCP command ran");
    assert_eq!(fixture.served(), 1);
    assert!(fixture.dir.path().join("data/store/jq/1.7.1").is_dir());

    assert_eq!(fs::read(fixture.dir.path().join("app/stack.lock")).unwrap(), lock, "no locked operation rewrites stack.lock");
}

/// `web`, a Postgres preset, started by Stack's supervisor with the data directory an earlier
/// Stack kept for this checkout (see [`Fixture::earlier_data`]), holding `bytes` bytes; `up`
/// records it (marker, machine data record).
fn up_with_data(fixture: &Fixture, up_args: &[&str], bytes: usize) -> (u16, std::path::PathBuf) {
    let (port, data) = (fixture.postgres_web(), fixture.earlier_data());
    fs::write(data.join("rows"), vec![b'x'; bytes]).unwrap();
    fixture.ok(&[&["up"], up_args].concat());
    (port, data)
}

#[test]
fn ps_lists_every_checkout_without_a_lock_or_a_stack_toml() {
    let fixture = Fixture::with_bundle(WEB);
    let dir = fixture.dir.path();
    let app = dir.join("app").canonicalize().unwrap();
    let (port, data) = up_with_data(&fixture, &["--ttl", "30m"], 8192);
    let gone = dir.canonicalize().unwrap().join("deleted");
    fs::create_dir(&gone).unwrap();
    let (dev, ino) = stack::session::dir_id(&gone).unwrap();
    let location = stack::checkout::location(&gone);
    fs::remove_dir(&gone).unwrap();
    let record = json!({ "id": "gone12345678", "project": gone, "lock_digest": "", "started_at": 1, "project_dir_id": [dev, ino], "project_location": location, "services": { "web": { "port": 1, "identity": "liveness", "verified_at": 1 } } });
    fs::write(dir.join(format!("state/sessions/{}.json", stack::state::project_key(&gone))), record.to_string()).unwrap();

    let ps = |args: &[&str]| -> Value {
        let out = fixture.command_at(dir, &[&["ps", "--json"], args].concat()).output().unwrap();
        let result = json_result(&out);
        assert!(out.status.success(), "{result}");
        result["data"].clone()
    };
    let row = |report: &Value, path: &Path| -> Value {
        report["checkouts"].as_array().unwrap().iter().find(|c| Path::new(c["path"].as_str().unwrap()) == path).cloned().unwrap_or_else(|| panic!("{path:?} in {report}"))
    };
    let held = stack::state::project_lock(&dir.join("state"), &app).unwrap();
    let started = Instant::now();
    let report = ps(&[]);
    assert!(started.elapsed() < Duration::from_secs(10));
    drop(held);
    assert!(report["checks"].as_str().unwrap().starts_with("liveness only"), "{report}");
    let a = row(&report, &app);
    assert_eq!((a["dir"].as_str(), a["state"].as_str(), a["reclaimable"].as_bool()), (Some("present"), Some("running"), Some(false)), "{a}");
    assert_eq!(a["lease"]["kind"], "ttl", "{a}");
    assert_eq!(a["lease"]["expired"], false, "{a}");
    let web = &a["services"][0];
    assert_eq!((web["name"].as_str(), web["port"].as_u64()), (Some("web"), Some(u64::from(port))), "{web}");
    assert_eq!(web["port_accepting"], true, "{web}");
    assert_eq!(web["data_dir"].as_str(), Some(data.to_str().unwrap()), "{web}");
    assert!(web["data_bytes"].as_u64().unwrap() >= 8192, "{web}");
    let g = row(&report, &gone);
    assert_eq!((g["dir"].as_str(), g["state"].as_str(), g["reclaimable"].as_bool()), (Some("missing"), Some("stopped"), Some(false)), "{g}");
    assert_eq!(g["lease"]["kind"], "none");
    assert_eq!(report["totals"]["checkouts"], 2, "{report}");
    assert_eq!(report["totals"]["running"], 1, "{report}");
    assert_eq!(report["totals"]["reclaimable_bytes"], 0, "{report}");
    assert_eq!(row(&ps(&["--no-size"]), &app)["services"][0]["data_bytes"], Value::Null);
    let human = String::from_utf8_lossy(&fixture.command_at(dir, &["ps"]).output().unwrap().stdout).into_owned();
    assert!(human.contains("running  session") && human.contains("directory missing") && human.contains("liveness only"), "{human}");
    let mcp = fixture.mcp(&[("stack_ps", json!({ "no_size": true }))], &[]);
    assert_eq!(mcp[0]["structuredContent"]["data"]["totals"]["checkouts"], 2, "{}", mcp[0]);

    fixture.ok(&["down"]);
    fs::remove_dir_all(dir.join("app")).unwrap();
    let report = ps(&[]);
    let a = row(&report, &app);
    assert_eq!((a["dir"].as_str(), a["state"].as_str(), a["reclaimable"].as_bool()), (Some("missing"), Some("reserved"), Some(true)), "{a}");
    assert_eq!(a["services"][0]["data_dir"].as_str(), Some(data.to_str().unwrap()), "from the data record: {a}");
    assert!(report["totals"]["reclaimable_bytes"].as_u64().unwrap() >= 8192, "{report}");
    let human = String::from_utf8_lossy(&fixture.command_at(dir, &["ps"]).output().unwrap().stdout).into_owned();
    assert!(human.contains("reclaimable by `stack gc`"), "{human}");
}

#[test]
fn mv_carries_a_moved_checkouts_ports_tokens_and_data_to_its_new_path() {
    let fixture = Fixture::with_bundle(WEB);
    let dir = fixture.dir.path();
    let (port, data) = up_with_data(&fixture, &[], 8192);
    fixture.ok(&["down"]);
    let app = dir.join("app").canonicalize().unwrap();
    let supervisor = dir.join("state/supervisors").join(stack::state::project_key(&app));
    assert!(supervisor.join("state.json").exists(), "the stopped supervisor's record stays until the checkout moves");
    let token = "stack-0123456789abcdef0123456789abcdef";
    fs::write(dir.join("state/identities.json"), json!({ "tokens": [{ "project": app, "service": "web", "token": token }] }).to_string()).unwrap();
    let tokens = || -> Value { serde_json::from_slice(&fs::read(dir.join("state/identities.json")).unwrap()).unwrap() };
    let moved = dir.canonicalize().unwrap().join("moved");
    fs::rename(&app, &moved).unwrap();
    let new_data = dir.join("state/data").join(stack::state::project_key(&moved)).join("web");

    let out = fixture.command_at(dir, &["mv", "app", "moved", "--json"]).current_dir(dir).output().unwrap();
    let result = json_result(&out);
    assert!(out.status.success(), "{result}");
    let m = &result["data"];
    assert_eq!((m["from"].as_str(), m["to"].as_str()), (app.to_str(), moved.to_str()), "{result}");
    assert_eq!((m["ports"].as_u64(), m["identity_tokens"].as_u64()), (Some(1), Some(1)), "{result}");
    assert_eq!(m["data"][0]["to"].as_str(), new_data.to_str(), "{result}");
    assert_eq!(fs::read(new_data.join("rows")).unwrap().len(), 8192);
    assert!(!data.exists() && !data.with_file_name("web.stack-checkout").exists(), "the old directory and marker are gone");
    assert!(!supervisor.exists(), "the supervisor directory of the old path is forgotten");
    let new_token = stack::checkout::token(&moved).unwrap();
    let marker: Value = serde_json::from_slice(&fs::read(new_data.with_file_name("web.stack-checkout")).unwrap()).unwrap();
    assert_eq!(marker["checkout"], new_token.as_str());
    let ledger: Value = serde_json::from_slice(&fs::read(dir.join("state/data.json")).unwrap()).unwrap();
    let entries = ledger["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "{ledger}");
    assert_eq!(entries[0]["project"].as_str(), moved.to_str(), "{ledger}");
    assert_eq!(entries[0]["checkout"], new_token.as_str(), "{ledger}");
    assert_eq!(entries[0]["location"], json!(new_data.canonicalize().unwrap()), "{ledger}");
    assert!(entries[0]["identity"].is_array(), "{ledger}");
    assert_eq!(tokens()["tokens"][0]["token"], token);
    assert_eq!(tokens()["tokens"][0]["project"].as_str(), moved.to_str());
    let inspect = json_result(&fixture.command_at(&moved, &["inspect", "--json"]).output().unwrap());
    assert_eq!(inspect["data"]["ports"]["web"].as_u64(), Some(u64::from(port)), "{inspect}");
    let gc = json_result(&fixture.command_at(dir, &["gc", "--reclaim-data", "--json"]).output().unwrap());
    assert_eq!(reclaimed(&gc), json!([]), "{gc}");
    assert!(new_data.join("rows").exists());
}

/// The first `mv` may write no file past a size: at 1024 bytes the session, but not the ledger of
/// three services, nor a copy of the session the checkout had if that is longer; at 10 nothing.
#[test]
fn mv_that_cannot_write_a_file_is_undone_and_carries_the_data_when_run_again() {
    for (limit, padding) in [(1024, 0), (1024, 2000), (10, 0)] {
        moves_data_after_a_failed_write(limit, padding);
    }
}

fn moves_data_after_a_failed_write(limited_to: libc::rlim_t, padding: usize) {
    use std::os::unix::process::CommandExt;
    let fixture = Fixture::with_bundle(WEB);
    let dir = fixture.dir.path().canonicalize().unwrap();
    let (app, moved, state) = (dir.join("app"), dir.join("moved"), dir.join("state"));
    fs::rename(&app, &moved).unwrap();
    let token = stack::checkout::token_as(&app, &moved).unwrap();
    let services = ["one", "two", "three"];
    let entries = services.map(|service| {
        let data = state.join("data/old").join(service);
        fs::create_dir_all(&data).unwrap();
        fs::write(data.with_file_name(format!("{service}.stack-checkout")), json!({ "checkout": token }).to_string()).unwrap();
        let (location, identity) = stack::datadirs::locate(&data);
        json!({ "project": app, "service": service, "dir": data, "checkout": token, "location": location, "identity": identity })
    });
    let ledger = state.join("data.json");
    fs::write(&ledger, json!({ "entries": entries }).to_string()).unwrap();
    let before = fs::read_to_string(&ledger).unwrap();
    let session = json!({ "id": "sess12345678", "project": app, "lock_digest": "", "started_at": 1, "services": {} }).to_string();
    let copy = moved.join(".stack/session.json");
    fs::create_dir_all(copy.parent().unwrap()).unwrap();
    fs::write(&copy, format!("{}{session}", " ".repeat(padding))).unwrap();
    let mv = || fixture.command_at(&dir, &["mv", "app", "moved", "--json"]);
    let mut limited = mv();
    unsafe {
        limited.pre_exec(move || {
            let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            if libc::getrlimit(libc::RLIMIT_FSIZE, &mut limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            limit.rlim_cur = limited_to;
            if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
            Ok(())
        })
    };
    let r = json_result(&limited.current_dir(&dir).output().unwrap());
    assert_eq!(r["error"]["code"], "io", "{r}");
    assert_eq!(fs::read_to_string(&ledger).unwrap(), before);
    assert!(fs::read_to_string(&copy).unwrap().ends_with(&session), "the checkout's copy of its session is whole");
    assert!(services.iter().all(|s| state.join("data/old").join(s).is_dir()), "put back");
    let r = json_result(&mv().current_dir(&dir).output().unwrap());
    assert_eq!(r["data"]["data"].as_array().map(Vec::len), Some(3), "{r}");
}

#[test]
fn mv_refuses_what_it_cannot_do_safely_and_changes_nothing() {
    let fixture = Fixture::with_bundle(WEB);
    let dir = fixture.dir.path();
    let app = dir.join("app").canonicalize().unwrap();
    let port = assigned_port(&fixture, "web");
    let ports = || fs::read_to_string(dir.join("state/ports.json")).unwrap();
    let mv = |args: &[&str]| json_result(&fixture.command_at(dir, &[&["mv"], args, &["--json"]].concat()).current_dir(dir).output().unwrap());

    fs::create_dir(dir.join("copy")).unwrap();
    assert_eq!(mv(&["app", "copy"])["error"]["code"], "mv_source_exists");
    let r = mv(&["never-there", "copy"]);
    assert_eq!(r["error"]["code"], "mv_nothing_recorded", "{r}");
    assert!(r["error"]["hint"].as_str().unwrap().contains("stack ps"), "{r}");
    assert_eq!(mv(&["app", "nowhere"])["error"]["code"], "mv_target_missing");
    let copy = dir.canonicalize().unwrap().join("copy");
    let mcp = fixture.mcp(&[("stack_mv", json!({ "from": app, "to": copy })), ("stack_mv", json!({ "from": app }))], &[]);
    assert_eq!(mcp[0]["structuredContent"]["error"]["code"], "mv_source_exists", "{}", mcp[0]);
    assert_eq!(mcp[1]["structuredContent"]["error"]["code"], "usage", "{}", mcp[1]);

    let mut live = Command::new("sleep").arg("60").spawn().unwrap();
    let index = dir.join(format!("state/sessions/{}.json", stack::state::project_key(&app)));
    fs::create_dir_all(index.parent().unwrap()).unwrap();
    let record = json!({ "id": "sess12345678", "project": app, "lock_digest": "", "started_at": 1, "services": { "web": { "port": port, "pid": live.id(), "identity": "liveness", "verified_at": 1 } } });
    fs::write(&index, record.to_string()).unwrap();
    let moved = dir.canonicalize().unwrap().join("moved");
    fs::rename(&app, &moved).unwrap();
    let r = mv(&["app", "moved"]);
    assert_eq!(r["error"]["code"], "mv_services_running", "{r}");
    assert!(r["error"]["hint"].as_str().unwrap().contains("down"), "{r}");
    assert!(ports().contains(app.to_str().unwrap()) && index.exists(), "nothing changed");

    fs::create_dir_all(moved.join(".stack")).unwrap();
    fs::rename(&index, moved.join(".stack/session.json")).unwrap();
    let r = json_result(&fixture.command_at(&moved, &["status", "--json"]).output().unwrap());
    assert_eq!(r["error"]["code"], "session_conflict", "{r}");
    assert!(r["error"]["hint"].as_str().unwrap().contains(&format!("stack mv {} {}", app.display(), moved.display())), "{r}");
    let _ = live.kill();
    let _ = live.wait();

    let other = dir.canonicalize().unwrap().join("other");
    fs::create_dir(&other).unwrap();
    let theirs = dir.join(format!("state/sessions/{}.json", stack::state::project_key(&other)));
    fs::write(&theirs, json!({ "id": "other1234567", "project": other, "lock_digest": "", "started_at": 1, "services": {} }).to_string()).unwrap();
    assert_eq!(mv(&["app", "other"])["error"]["code"], "mv_target_has_state");

    let data = dir.join("old-state/daemons/0123/data/web");
    fs::create_dir_all(&data).unwrap();
    let token = stack::checkout::token_as(&app, &moved).unwrap();
    let entry = json!({ "project": app, "service": "web", "dir": data, "checkout": token });
    fs::write(dir.join("state/data.json"), json!({ "entries": [entry] }).to_string()).unwrap();
    let r = mv(&["app", "moved"]);
    assert_eq!(r["error"]["code"], "mv_data_unmovable", "{r}");
    assert!(ports().contains(app.to_str().unwrap()), "nothing changed");
    fs::remove_file(dir.join("state/data.json")).unwrap();

    let r = mv(&["app", "moved"]);
    assert_eq!(r["data"]["session"], "sess12345678", "{r}");
    assert!(dir.join(format!("state/sessions/{}.json", stack::state::project_key(&moved))).exists());
    assert!(ports().contains(moved.to_str().unwrap()) && !ports().contains(&format!("{}\"", app.display())), "{}", ports());
}

#[test]
fn down_purge_removes_the_data_up_recorded_only_where_gc_would_and_releases_ports() {
    let fixture = Fixture::with_bundle(WEB);
    let dir = fixture.dir.path();
    let (_port, data) = up_with_data(&fixture, &[], 8192);
    let marker = data.with_file_name("web.stack-checkout");
    fs::write(data.with_file_name("unsaved.txt"), "keep me").unwrap();
    let purge = |args: &[&str]| -> Value {
        let out = fixture.command(&[&["down", "--purge", "--json"], args].concat()).output().unwrap();
        let result = json_result(&out);
        assert!(out.status.success(), "{result}");
        assert_eq!(result["data"]["confirmed"], true, "{result}");
        result["data"]["purge"].clone()
    };

    let p = purge(&[]);
    assert_eq!(p["complete"], true, "{p}");
    assert_eq!(p["data"][0]["kept"], false, "{p}");
    assert!(p["data"][0]["outcome"].as_str().unwrap().starts_with(&format!("data in {} removed", data.display())), "{p}");
    assert!(!data.exists() && !marker.exists());
    assert_eq!(fs::read_to_string(data.with_file_name("unsaved.txt")).unwrap(), "keep me");
    let ledger: Value = serde_json::from_slice(&fs::read(dir.join("state/data.json")).unwrap()).unwrap();
    assert_eq!(ledger["entries"], json!([]), "{ledger}");
    assert!(!fs::read_to_string(dir.join("state/ports.json")).unwrap().contains("\"web\""));

    let mcp = fixture.mcp(&[("stack_down", json!({ "purge": true }))], &[]);
    let p = &mcp[0]["structuredContent"]["data"]["purge"];
    assert_eq!((p["complete"].clone(), p["data"].clone()), (json!(true), json!([])), "{}", mcp[0]);
}

#[test]
fn down_purge_says_what_it_left_and_keeps_its_record() {
    let fixture = Fixture::with_bundle(WEB);
    let (_port, data) = up_with_data(&fixture, &[], 8192);
    let marker = data.with_file_name("web.stack-checkout");
    let purge = || json_result(&fixture.ok(&["down", "--purge", "--json"]))["data"]["purge"].clone();
    let left = |why: &str| {
        for _ in 0..2 {
            let p = purge();
            assert_eq!((&p["complete"], &p["data"][0]["kept"]), (&json!(false), &json!(true)), "{why}: {p}");
            assert!(p["data"][0]["outcome"].as_str().unwrap().contains(why), "{p}");
            assert_eq!(fs::read(data.join("rows")).unwrap().len(), 8192, "{why}");
        }
    };

    let aside = data.with_file_name("aside");
    fs::rename(&data, &aside).unwrap();
    fs::create_dir(&data).unwrap();
    fs::copy(aside.join("rows"), data.join("rows")).unwrap();
    left("is not the directory Stack recorded");
    fs::remove_dir_all(&data).unwrap();
    std::os::unix::fs::symlink(&aside, &data).unwrap();
    left("is now a link");
    fs::remove_file(&data).unwrap();
    fs::rename(&aside, &data).unwrap();

    let owner = fs::read(&marker).unwrap();
    fs::remove_file(&marker).unwrap();
    left("no longer carries this checkout's marker");
    fs::write(&marker, owner).unwrap();

    let p = purge();
    assert_eq!((&p["complete"], &p["data"][0]["kept"]), (&json!(true), &json!(false)), "{p}");
    assert!(!data.exists() && !marker.exists());
}

/// A fixture whose data directories are reached through the link `state/data`, stopped after an
/// `up`: the link, the service's data directory as recorded, and where it really is.
fn linked_data() -> (Fixture, std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
    let fixture = Fixture::with_bundle(WEB);
    let root = fixture.dir.path().canonicalize().unwrap();
    let link = root.join("state/data");
    fs::create_dir(root.join("permanent")).unwrap();
    std::os::unix::fs::symlink(root.join("permanent"), &link).unwrap();
    let (_, data) = up_with_data(&fixture, &[], 8192);
    fixture.ok(&["down"]);
    let actual = data.canonicalize().unwrap();
    (fixture, link, data, actual)
}

#[test]
fn down_purge_never_removes_an_earlier_checkouts_data() {
    let (fixture, link, _, actual) = linked_data();
    let app = fixture.dir.path().join("app");
    fs::rename(&app, fixture.dir.path().join("previous")).unwrap();
    fs::create_dir(&app).unwrap();
    fs::write(app.join("stack.toml"), "[[use]]\nbundle='path:../bundle'\n").unwrap();
    for linked in [true, false] {
        if !linked {
            fs::remove_file(&link).unwrap();
        }
        let p = json_result(&fixture.ok(&["down", "--purge", "--json"]))["data"]["purge"].clone();
        assert!(actual.join("rows").exists(), "linked {linked}: {p}");
        assert_eq!((&p["complete"], &p["data"][0]["kept"]), (&json!(false), &json!(true)), "linked {linked}: {p}");
        assert!(p["data"][0]["outcome"].as_str().unwrap().contains("an earlier directory at this checkout's path"), "{p}");
    }
}

/// What is no regular file where another checkout's marker was is not waited on.
#[test]
fn down_purge_does_not_wait_on_a_fifo_in_place_of_a_marker() {
    let (fixture, _, _, actual) = linked_data();
    let marker = actual.with_file_name("web.stack-checkout");
    fs::remove_file(&marker).unwrap();
    assert!(Command::new("mkfifo").arg(&marker).status().unwrap().success());
    let mut purge = fixture.command(&["down", "--purge", "--json"]).stdout(std::process::Stdio::piped()).spawn().unwrap();
    let started = Instant::now();
    while purge.try_wait().unwrap().is_none() {
        if started.elapsed() > Duration::from_secs(20) {
            purge.kill().unwrap();
            purge.wait().unwrap();
            panic!("the purge waits on the marker");
        }
        thread::sleep(Duration::from_millis(20));
    }
    let p = json_result(&purge.wait_with_output().unwrap())["data"]["purge"].clone();
    assert!(actual.join("rows").exists() && p["data"][0]["kept"] == true, "{p}");
}

#[test]
fn down_purge_reports_a_copy_beside_data_it_removed_or_found_gone() {
    for gone in [false, true] {
        let (fixture, link, data, actual) = linked_data();
        fs::remove_file(&link).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::copy(actual.join("rows"), data.join("rows")).unwrap();
        if gone {
            fs::remove_dir_all(&actual).unwrap();
        }
        for _ in 0..2 {
            let p = json_result(&fixture.ok(&["down", "--purge", "--json"]))["data"]["purge"].clone();
            assert_eq!((&p["complete"], &p["data"][0]["kept"]), (&json!(false), &json!(true)), "gone {gone}: {p}");
            assert!(data.join("rows").exists() && !actual.exists(), "gone {gone}: {p}");
        }
    }
}

#[test]
fn down_purge_is_complete_when_the_data_never_came_to_exist() {
    let fixture = Fixture::with_bundle(&format!("{WEB}depends_on=['pre']\n[services.pre]\nrun='exit 1'\n"));
    fixture.postgres_web();
    let up = json_result(&fixture.command(&["up", "--json", "--timeout", "5s"]).output().unwrap());
    assert_eq!(up["ok"], false, "{up}");
    let p = json_result(&fixture.ok(&["down", "--purge", "--json"]))["data"]["purge"].clone();
    assert_eq!((&p["complete"], &p["data"][0]["service"], &p["data"][0]["kept"]), (&json!(true), &json!("web"), &json!(false)), "{p}");
}

#[test]
fn exec_reports_truncation_and_full_size_of_each_stream() {
    let fixture = Fixture::new();
    let script = "head -c 70000 /dev/zero | tr '\\0' a; printf 0123456789 >&2";
    let result = json_result(&fixture.ok(&["--json", "exec", "--", "sh", "-c", script]));
    let data = &result["data"];
    assert_eq!((data["stdout_truncated"].as_bool(), data["stderr_truncated"].as_bool()), (Some(true), Some(false)), "{data}");
    assert_eq!((data["stdout_bytes"].as_u64(), data["stderr_bytes"].as_u64()), (Some(70000), Some(10)));
    let results = fixture.mcp(&[("stack_exec", json!({ "command": ["sh", "-c", "head -c 70000 /dev/zero >&2"] }))], &[]);
    let data = &results[0]["structuredContent"]["data"];
    assert_eq!((data["stdout_truncated"].as_bool(), data["stderr_truncated"].as_bool()), (Some(false), Some(true)), "{data}");
    assert_eq!(data["stderr_bytes"], 70000);
}

#[test]
fn a_service_that_does_not_verify_has_a_stable_reason_code() {
    let fixture = Fixture::with_bundle(WEB);
    let status = json_result(&fixture.command(&["--json", "status"]).output().unwrap());
    let web = &status["data"]["checks"][0];
    assert_eq!((web["service"].as_str(), web["ready"].as_bool()), (Some("web"), Some(false)), "{status}");
    assert_eq!(web["reason_code"], "not_launched", "{status}");
    assert!(web["reason"].is_string(), "{status}");
    let results = fixture.mcp(&[("stack_status", json!({}))], &[]);
    assert_eq!(results[0]["structuredContent"]["data"]["checks"][0]["reason_code"], "not_launched", "{}", results[0]);
}

/// A checkout never started, or stopped by a confirmed `down`, is not a failed check: `status`
/// exits 0, says to run `up`, and `started: false` (with `healthy: false`: nothing was verified)
/// tells it apart from a healthy one. A started checkout with a service that is not ready, or
/// one whose service still runs without a session, exits 1 as before.
#[test]
fn status_of_a_checkout_with_nothing_started_exits_0_and_says_so() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    let not_started = |when: &str| {
        let out = fixture.command(&["status"]).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{when}: {out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "not started; run `stack up`\n", "{when}");
        let out = fixture.command(&["status", "--json"]).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{when}");
        let status = json_result(&out);
        let data = &status["data"];
        assert_eq!((&status["passed"], &data["started"], &data["healthy"]), (&json!(true), &json!(false), &json!(false)), "{when}: {status}");
        assert_eq!(data["checks"][0]["reason_code"], "not_launched", "{when}: {status}");
        let results = fixture.mcp(&[("stack_status", json!({}))], &[]);
        let content = &results[0]["structuredContent"];
        assert_eq!((&content["passed"], &content["data"]["started"]), (&json!(true), &json!(false)), "{when}: {content}");
    };
    not_started("never started");

    fixture.ok(&["up"]);
    let status = json_result(&fixture.ok(&["status", "--json"]));
    assert_eq!((&status["passed"], &status["data"]["started"], &status["data"]["healthy"]), (&json!(true), &json!(true), &json!(true)), "{status}");

    let pid: i32 = fs::read_to_string(fixture.dir.path().join("pf-tracked-pid")).unwrap().trim().parse().unwrap();
    unsafe { libc::kill(pid, libc::SIGKILL) };
    let deadline = Instant::now() + Duration::from_secs(5);
    while pid_alive(pid as u32) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    let out = fixture.command(&["status"]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(text.starts_with("session ") && text.contains("NOT READY") && !text.contains("not started"), "{text}");
    let out = fixture.command(&["status", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let status = json_result(&out);
    assert_eq!((&status["passed"], &status["data"]["started"], &status["data"]["healthy"]), (&json!(false), &json!(true), &json!(false)), "{status}");
    let results = fixture.mcp(&[("stack_status", json!({}))], &[]);
    let content = &results[0]["structuredContent"];
    assert_eq!((&content["ok"], &content["passed"], &content["data"]["started"]), (&json!(true), &json!(false), &json!(true)), "{content}");

    fixture.ok(&["down"]);
    not_started("after a confirmed down");
}

/// A service the supervisor still runs for this checkout is something started, even once its
/// session record is gone: `status` does not call that "not started".
#[test]
fn status_without_a_session_but_with_a_running_service_is_not_not_started() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    fixture.ok(&["up"]);
    for path in fixture.session_paths() {
        fs::remove_file(path).unwrap();
    }
    let out = fixture.command(&["status", "--json"]).output().unwrap();
    let status = json_result(&out);
    assert_eq!(out.status.code(), Some(1), "{status}");
    assert!(status["data"]["session"].is_null(), "{status}");
    assert_eq!((&status["passed"], &status["data"]["started"], &status["data"]["healthy"]), (&json!(false), &json!(true), &json!(false)), "{status}");
    let text = String::from_utf8_lossy(&fixture.command(&["status"]).output().unwrap().stdout).into_owned();
    assert!(text.starts_with("no session") && text.contains("NOT READY"), "{text}");
    fixture.ok(&["down"]);
}

/// Not started, `status` still shows what would make `up` fail: another program on a service's
/// port, with the way out, beside the "not started" line, and still exits 0.
#[test]
fn status_of_a_checkout_not_started_still_names_a_port_another_program_holds() {
    let fixture = Fixture::with_bundle(WEB);
    let port = assigned_port(&fixture, "web");
    supervise_listener(&fixture, port);
    let _held = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    let out = fixture.command(&["status"]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(out.status.code(), Some(0), "{text}");
    let mut lines = text.lines();
    assert_eq!(lines.next(), Some("not started; run `stack up`"), "{text}");
    let web = lines.next().unwrap_or_else(|| panic!("{text}"));
    assert!(web.starts_with("web ") && web.contains(&format!("is now listening on its port {port}")) && web.contains("--reassign-ports"), "{text}");
    assert!(!web.contains("no launch record"), "only what is more than not started: {text}");
}

/// With both session copies gone, a service still running under this checkout's supervisor is
/// found by the look `down` relies on even when the cheap evidence misses it: (a) the manifest
/// renamed the service, so no check names it; (b) the supervisor's record cannot be read, so it
/// lists nothing. `status` is then `started`, exits 1, and says what it found.
#[test]
fn status_without_a_session_finds_a_service_the_checks_miss() {
    for case in ["renamed", "corrupt"] {
        let fixture = Fixture::with_bundle(WEB);
        supervise_listener(&fixture, assigned_port(&fixture, "web"));
        fixture.ok(&["up"]);
        let pid: u32 = fs::read_to_string(fixture.dir.path().join("pf-tracked-pid")).unwrap().trim().parse().unwrap();
        for path in fixture.session_paths() {
            fs::remove_file(path).unwrap();
        }
        let bundle = fixture.dir.path().join("bundle/bundle.toml");
        let original = fs::read_to_string(&bundle).unwrap();
        let state = fs::read_dir(fixture.dir.path().join("state/supervisors")).unwrap().next().unwrap().unwrap().path().join("state.json");
        let saved = fs::read(&state).unwrap();
        if case == "renamed" {
            fs::write(&bundle, original.replace("[services.web]", "[services.api]")).unwrap();
            fixture.ok(&["compile"]);
        } else {
            fs::write(&state, "{ not json").unwrap();
        }
        let out = fixture.command(&["status", "--json"]).output().unwrap();
        let status = json_result(&out);
        assert!(pid_alive(pid), "{case}: the service runs");
        assert_eq!(out.status.code(), Some(1), "{case}: {status}");
        let data = &status["data"];
        assert_eq!((&status["passed"], &data["started"], &data["healthy"], &data["session"]), (&json!(false), &json!(true), &json!(false), &Value::Null), "{case}: {status}");
        let found = data["found"].to_string();
        match case {
            "renamed" => assert!(found.contains(&format!("service web (pid {pid})")), "{case}: {status}"),
            _ => assert!(found.contains("cannot tell what this checkout's supervisor runs"), "{case}: {status}"),
        }
        let text = String::from_utf8_lossy(&fixture.command(&["status"]).output().unwrap().stdout).into_owned();
        assert!(text.starts_with("no session") && text.contains("found") && !text.contains("not started"), "{case}: {text}");
        fs::write(&state, &saved).unwrap();
        fs::write(&bundle, &original).unwrap();
        fixture.ok(&["compile"]);
        fixture.ok(&["down"]);
        assert!(!pid_alive(pid), "{case}");
    }
}

/// A service left running by a checkout that was moved away, with its session index gone, and a
/// fresh checkout (another directory, another token) at the same path: the supervisor record at
/// this path is the other checkout's. `status` here does not call it this checkout's: not
/// started, exit 0, with `other_checkout` naming what runs; `up` here stops it and starts this
/// checkout's own.
#[test]
fn status_does_not_take_another_checkouts_supervisor_at_this_path_for_its_own() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    fixture.ok(&["up"]);
    let pid: u32 = fs::read_to_string(fixture.dir.path().join("pf-tracked-pid")).unwrap().trim().parse().unwrap();
    for path in fixture.session_paths().into_iter().skip(1) {
        fs::remove_file(path).unwrap();
    }
    let app = fixture.dir.path().join("app");
    let old = fixture.dir.path().join("app-old");
    fs::rename(&app, &old).unwrap();
    fs::create_dir(&app).unwrap();
    fs::copy(old.join("stack.toml"), app.join("stack.toml")).unwrap();
    fs::copy(old.join("stack.lock"), app.join("stack.lock")).unwrap();
    fixture.ok(&["compile"]);
    let out = fixture.command(&["status", "--json"]).output().unwrap();
    let status = json_result(&out);
    let data = &status["data"];
    assert_eq!(out.status.code(), Some(0), "{status}");
    assert_eq!((&data["started"], &status["passed"], data.get("found")), (&json!(false), &json!(true), None), "{status}");
    let other = data["other_checkout"].to_string();
    assert!(other.contains(&format!("service web (pid {pid}) runs for that other checkout")) && !other.contains("this checkout's supervisor"), "{status}");
    let text = String::from_utf8_lossy(&fixture.command(&["status"]).output().unwrap().stdout).into_owned();
    assert!(text.starts_with("not started; run `stack up`\n") && text.contains("other        the supervisor at this path"), "{text}");
    let up = json_result(&fixture.ok(&["up", "--json"]));
    assert!(up["data"]["steps"].as_array().unwrap().iter().any(|s| s["step"] == "stop_previous"), "{up}");
    assert!(!pid_alive(pid), "up stops the other checkout's service first");
    fixture.ok(&["down"]);
}

/// The marker a `down` that did not confirm leaves: `status` without a session is started and
/// says so; `up` starts anyway and warns that what that `down` reported may still run; `up`
/// leaves the marker, and the `down` that confirms removes it.
#[test]
fn an_unconfirmed_down_marker_keeps_status_started_and_up_warns() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    let identity = stack::checkout::identity(&fixture.dir.path().join("app")).unwrap();
    let marker = fixture.dir.path().join("state/unconfirmed").join(format!("{identity}.json"));
    fs::create_dir_all(marker.parent().unwrap()).unwrap();
    fs::write(&marker, json!({ "at_ms": 0, "code": "stop_unconfirmed", "message": "services did not stop" }).to_string()).unwrap();
    let out = fixture.command(&["status", "--json"]).output().unwrap();
    let status = json_result(&out);
    assert_eq!((out.status.code(), &status["data"]["started"]), (Some(1), &json!(true)), "{status}");
    assert!(status["data"]["found"][0].as_str().unwrap().contains("(stop_unconfirmed: services did not stop)"), "{status}");
    let up = json_result(&fixture.ok(&["up", "--json"]));
    assert!(up["data"]["warnings"].to_string().contains("the last `stack down` here was not confirmed"), "{up}");
    assert!(marker.exists(), "up leaves it to the next down");
    fixture.ok(&["down"]);
    assert!(!marker.exists(), "a confirmed down removes it");
    fs::write(&marker, "{ not json").unwrap();
    let out = fixture.command(&["status", "--json"]).output().unwrap();
    let status = json_result(&out);
    assert_eq!((out.status.code(), &status["data"]["started"]), (Some(1), &json!(true)), "{status}");
    assert!(status["data"]["found"][0].as_str().unwrap().contains("cannot tell whether the last `stack down` here was confirmed"), "{status}");
    fixture.ok(&["down"]);
}

/// Every envelope says what ran, with which Stack, in which schema, and how long it took.
fn assert_self_described(envelope: &Value, command: &str) {
    assert_eq!(envelope["command"], command, "{envelope}");
    assert_eq!(envelope["schema"], 1, "{envelope}");
    assert_eq!(envelope["stack_version"], env!("CARGO_PKG_VERSION"), "{envelope}");
    assert!(envelope["duration_ms"].is_u64(), "{envelope}");
    assert!(envelope["passed"].is_boolean(), "{envelope}");
}

#[test]
fn every_envelope_describes_itself_and_says_whether_it_passed() {
    let fixture = Fixture::new();
    let out = fixture.command(&["--json", "exec", "--", "sh", "-c", "exit 7"]).output().unwrap();
    assert_eq!(out.status.code(), Some(7));
    let result = json_result(&out);
    assert_self_described(&result, "exec");
    assert_eq!((result["ok"].as_bool(), result["passed"].as_bool()), (Some(true), Some(false)), "{result}");
    let result = json_result(&fixture.ok(&["--json", "exec", "--", "true"]));
    assert_eq!((result["ok"].as_bool(), result["passed"].as_bool()), (Some(true), Some(true)), "{result}");

    let out = fixture.command(&["--json", "restart"]).output().unwrap();
    assert_eq!(out.status.code(), Some(70), "a Stack error exits 70");
    let result = json_result(&out);
    assert_self_described(&result, "restart");
    assert_eq!((result["ok"].as_bool(), result["passed"].as_bool()), (Some(false), Some(false)), "{result}");
    let out = fixture.command(&["--json", "logs", "--tail", "many"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let result = json_result(&out);
    assert_self_described(&result, "logs");
    assert_eq!(result["error"]["code"], "usage", "{result}");

    let fixture = Fixture::with_bundle(WEB);
    let result = json_result(&fixture.command(&["--json", "status"]).output().unwrap());
    assert_self_described(&result, "status");
    assert_eq!((result["ok"].as_bool(), result["passed"].as_bool()), (Some(true), Some(true)), "{result}");
    let results = fixture.mcp(&[("stack_status", json!({})), ("stack_inspect", json!({}))], &[]);
    assert_self_described(&results[0]["structuredContent"], "status");
    assert_eq!(results[0]["structuredContent"]["passed"], true);
    assert_self_described(&results[1]["structuredContent"], "inspect");
    assert_eq!(results[1]["structuredContent"]["passed"], true);
}

#[test]
fn every_error_code_is_registered_with_a_hint_a_retry_flag_and_next_steps() {
    let fixture = Fixture::new();
    let listed = json_result(&fixture.ok(&["--json", "errors"]));
    let codes = listed["data"].as_array().unwrap();
    let no_session = codes.iter().find(|i| i["code"] == "no_session").unwrap();
    assert_eq!(no_session["retryable"], false, "{no_session}");
    assert!(no_session["hint"].as_str().is_some_and(|h| h.contains("stack up")), "{no_session}");
    assert_eq!(fixture.ok(&["errors", "--markdown"]).stdout, fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/user/errors.md")).unwrap());

    let failed = json_result(&fixture.command(&["--json", "restart"]).output().unwrap());
    let app = fixture.dir.path().join("app").canonicalize().unwrap().display().to_string();
    assert_eq!(failed["error"]["code"], "no_session", "{failed}");
    assert_eq!(failed["error"]["retryable"], false, "{failed}");
    assert_eq!(failed["error"]["next"], json!([{ "command": ["stack", "-C", app, "up"], "tool": "stack_up", "args": { "dir": app } }]), "{failed}");
    let results = fixture.mcp(&[("stack_restart", json!({})), ("stack_errors", json!({}))], &[]);
    assert_eq!(results[0]["structuredContent"]["error"]["next"], failed["error"]["next"], "{}", results[0]);
    assert_eq!(results[1]["structuredContent"]["data"], listed["data"], "{}", results[1]);
}

/// The supervisor of the checkout killed outright: its service runs on unsupervised, so it is
/// no longer verified (its endpoints withheld); `down` stops it from the recorded pid, start
/// time and group, and `up` replaces it under a new supervisor.
#[test]
fn a_killed_supervisor_leaves_nothing_down_cannot_stop_and_up_replaces_it() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    fixture.ok(&["up"]);
    let service = service_pid(&fixture);
    let supervisor = fixture.supervisor_state()["supervisor"]["pid"].as_u64().unwrap() as u32;
    unsafe { libc::kill(supervisor as i32, libc::SIGKILL) };
    assert!(gone_soon(supervisor));
    if cfg!(target_os = "linux") {
        assert!(gone_soon(service), "Linux stops a service with its supervisor");
    } else {
        let status = json_result(&fixture.command(&["status", "--json"]).output().unwrap());
        assert_eq!(status["data"]["checks"][0]["ready"], false, "{status}");
        assert!(status["data"]["checks"][0]["reason"].as_str().unwrap().contains("orphaned"), "{status}");
        let out = fixture.ok(&["exec", "--", "sh", "-c", PRINT_ENDPOINTS]);
        assert_eq!(printed(&String::from_utf8_lossy(&out.stdout))["STACK_UNVERIFIED"], "web");
    }
    let up = json_result(&fixture.ok(&["up", "--json"]));
    assert_eq!(up["data"]["checks"][0]["ready"], true, "{up}");
    assert!(!pid_alive(service));
    let replacement = fixture.session()["services"]["web"]["pid"].as_u64().unwrap() as u32;
    assert_ne!(replacement, service);
    let supervisor = fixture.supervisor_state()["supervisor"]["pid"].as_u64().unwrap() as u32;
    unsafe { libc::kill(supervisor as i32, libc::SIGKILL) };
    assert!(gone_soon(supervisor));
    let down = json_result(&fixture.ok(&["down", "--json"]));
    assert_eq!(down["data"]["confirmed"], true, "{down}");
    assert!(!pid_alive(replacement));
    assert!(fixture.supervisor_state()["supervisor"].is_null());
}

/// Services start in their dependency order through Stack's supervisor: one starts only once
/// what it depends on verified and is ready, and services of one wave start together.
#[test]
fn up_starts_each_wave_once_the_one_before_is_ready_and_a_wave_at_once() {
    let together = |me: &str, other: &str, after: &str| {
        format!(
            r#"touch "$REVIEW_FIXTURE/started-{me}"; n=0; while ! test -f "$REVIEW_FIXTURE/started-{other}"; do if test $n -ge 200; then echo "{other} did not start with {me}" >&2; touch "$REVIEW_FIXTURE/alone-{me}"; exit 1; fi; sleep 0.05; n=$((n + 1)); done; {after}{LISTEN}"#
        )
    };
    let (db, cache) = (together("db", "cache", "sleep 1; "), together("cache", "db", ""));
    let check = r#"if "$REVIEW_PYTHON" -c 'import socket,sys; socket.create_connection(("127.0.0.1", int(sys.argv[1])), 1)' "$DB_PORT"; then echo up; else echo down; fi >"$REVIEW_FIXTURE/db-at-api-start"; "#;
    let fixture = Fixture::with_bundle(&format!(
        "[bundle]\nname='test'\n[services.db]\nrun='''{db}'''\n[services.cache]\nrun='''{cache}'''\n[services.api]\nrun='''{check}{LISTEN}'''\ndepends_on=['db', 'cache']\n"
    ));
    let db = assigned_port(&fixture, "db");
    fixture.set_env(&[("DB_PORT", db.to_string())]);
    let out = fixture.command(&["up", "--json"]).output().unwrap();
    for (name, peer) in [("db", "cache"), ("cache", "db")] {
        assert!(
            !fixture.dir.path().join(format!("alone-{name}")).exists(),
            "{name} timed out waiting for {peer}'s start marker: {} {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }
    assert!(
        out.status.success(),
        "up --json: {} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let up = json_result(&out);
    assert!(up["data"]["checks"].as_array().unwrap().iter().all(|c| c["ready"] == true), "{up}");
    assert_eq!(fs::read_to_string(fixture.dir.path().join("db-at-api-start")).unwrap().trim(), "up", "api started before db was ready");
    fixture.ok(&["down"]);
}

impl Fixture {
    fn remove_session_records(&self) {
        let _ = fs::remove_file(self.dir.path().join("app/.stack/session.json"));
        if let Ok(entries) = fs::read_dir(self.dir.path().join("state/sessions")) {
            for e in entries.flatten() {
                let _ = fs::remove_file(e.path());
            }
        }
    }

    fn supervisor_dir(&self) -> std::path::PathBuf {
        self.dir.path().join("state/supervisors").join(stack::state::project_key(&self.dir.path().join("app").canonicalize().unwrap()))
    }

    fn kill_supervisor(&self) -> u32 {
        let pid = self.supervisor_state()["supervisor"]["pid"].as_u64().unwrap() as u32;
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        let gone = Instant::now() + Duration::from_secs(5);
        while pid_alive(pid) && Instant::now() < gone {
            thread::sleep(Duration::from_millis(10));
        }
        pid
    }
}

#[test]
fn snapshot_recovery_can_restart_dependencies_after_the_copy_used_its_budget() {
    let run = format!(r#"export REVIEW_FIXTURE=. REVIEW_PYTHON="{}"; {LISTEN}"#, python::python().display());
    let fixture = Fixture::with_bundle(&format!(
        "[bundle]\nname='test'\n[services.db]\nrun='''{run}'''\n[services.api]\nrun='''{run}'''\ndepends_on=['db']\n"
    ));
    let dir = fixture.dir.path();
    let ctx = stack::project::Ctx {
        root: dir.join("app").canonicalize().unwrap(), state: dir.join("state"), cache: dir.join("cache"), data: dir.join("data"),
    };
    fixture.ok(&["up"]);
    let supervisor = fixture.supervisor_dir();
    let state = || stack::supervisor::read_state(&supervisor).unwrap().unwrap();
    let names = ["db", "api"];
    for outcome in ["ok", "snapshot_failed", "restore_incomplete"] {
        let before = state();
        let running = names.map(|name| {
            let service = &before.services[name];
            (name, service.live().unwrap(), service.port)
        });
        let copy = stack::session::with_stopped(&ctx, &["db".into()], |_, statuses, _| {
            assert!(statuses.iter().all(|s| s.pid.is_none()));
            for (name, process, port) in &running {
                assert!(!process.alive(), "{outcome}: {name} still runs at copy time");
                assert!(!accepts(*port), "{outcome}: {name}'s port is still open at copy time");
            }
            std::mem::forget(stack::process::deadline_scope(Some(Instant::now())));
            match outcome {
                "ok" => Ok(json!({})),
                code => Err(stack::error::StackError::new(code, "synthetic copy failure")),
            }
        });
        assert!(stack::process::deadline().is_none());
        match outcome {
            "ok" => assert_eq!(copy.unwrap().restarted, ["db", "api"]),
            code => {
                let err = copy.unwrap_err();
                assert_eq!(err.code, code, "{err:?}");
                assert!(err.details.iter().all(|d| d.get("restart_error").is_none()), "{err:?}");
                if code == "restore_incomplete" {
                    assert_eq!(err.details.last().unwrap()["left_stopped"], json!(["db", "api"]));
                }
            }
        }
        if outcome == "restore_incomplete" {
            let spec = stack::supervisor::read_spec(&supervisor).unwrap().unwrap();
            for name in names {
                assert!(!spec.services[name].want, "{name} was requested after an incomplete restore");
            }
            wait_until("the supervisor publishes both stops", || {
                let current = state();
                let mut pending = false;
                for name in names {
                    let service = &current.services[name];
                    assert!(service.live().is_none(), "{name} restarted: {current:?}");
                    match service.status.as_str() {
                        "stopping" => pending = true,
                        "stopped" => assert!(service.process.is_none() && service.group.is_none(), "{current:?}"),
                        _ => panic!("{outcome}: {current:?}"),
                    }
                }
                !pending
            }, || format!(": {:?}", state()));
        } else {
            let current = state();
            for name in names {
                assert_eq!(current.services[name].status, "running", "{outcome}: {current:?}");
                assert!(current.services[name].live().is_some(), "{outcome}: {current:?}");
            }
        }
    }
    fixture.ok(&["down"]);
}

/// No data is replaced while a server a dead supervisor left still runs, even with no launch record
/// left to say so.
#[test]
fn a_snapshot_is_never_restored_under_a_server_a_dead_supervisor_left_running() {
    let fixture = Fixture::with_bundle(WEB);
    let (_port, data) = up_with_data(&fixture, &[], 64);
    fs::write(data.join("rows"), "before").unwrap();
    fixture.ok(&["snapshot", "save", "base"]);
    fs::write(data.join("rows"), "after").unwrap();
    let server = fixture.session()["services"]["web"]["pid"].as_u64().unwrap() as u32;
    #[cfg(target_os = "linux")]
    let keep = {
        let p = fixture.dir.path().join("ignore-signals");
        fs::write(&p, "").unwrap();
        p
    };
    fixture.kill_supervisor();
    fixture.remove_session_records();
    let out = fixture.command(&["snapshot", "restore", "base", "--json"]).output().unwrap();
    assert!(!out.status.success(), "{}", json_result(&out));
    assert!(pid_alive(server));
    assert_eq!(fs::read_to_string(data.join("rows")).unwrap(), "after", "data replaced under a running server");
    #[cfg(target_os = "linux")]
    fs::remove_file(&keep).unwrap();
    let down = json_result(&fixture.ok(&["down", "--json"]));
    assert_eq!(down["data"]["confirmed"], true, "{down}");
    assert!(!pid_alive(server));
}

#[test]
fn each_preset_service_runs_its_own_pinned_release() {
    for (pinned, other) in [("18.1", "17.6"), ("17.6", "17.11")] {
        let bundle = format!("[bundle]\nname='test'\n[services.pg]\npreset='postgres'\nversion='{pinned}'\n");
        let fixture = Fixture::with_pins(&bundle, &[postgres_release_pin("pg", pinned, pinned, &[])]);
        let bin = fixture.dir.path().join("bin");
        servers::install(&bin);
        let (dp, dother) = (servers::postgres_release(fixture.dir.path(), &bin, pinned), servers::postgres_release(fixture.dir.path(), &bin, other));
        let path = format!("{}:{}:{}:{}", dother.display(), dp.display(), bin.display(), std::env::var("PATH").unwrap());
        let mut up = fixture.command(&["up", "--timeout", "6s"]);
        up.env("PATH", &path);

        let _ = up.output().unwrap();
        let port = assigned_port(&fixture, "pg");
        let record = fixture.dir.path().join(format!("postgres-{port}.version"));
        let deadline = Instant::now() + Duration::from_secs(10);
        while !record.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        let ran = fs::read_to_string(&record).unwrap_or_default();
        assert_eq!(ran.trim(), pinned, "ran {other}, which PATH lists first");
        fixture.ok(&["down"]);
    }
}

/// Two checkouts run a preset with further ports at once, each answering its own readiness check.
#[test]
fn two_checkouts_run_a_preset_with_further_ports_at_once() {
    let fixture = Fixture::with_pins("[bundle]\nname='test'\n[services.queue]\npreset='nats'\nversion='2.10.1'\n", &[nats_pin("queue", "2.10.1")]);
    servers::install_nats(&fixture.dir.path().join("bin"));
    let other = fixture.dir.path().join("app2");
    fs::create_dir(&other).unwrap();
    fs::copy(fixture.dir.path().join("app/stack.toml"), other.join("stack.toml")).unwrap();
    fs::copy(fixture.dir.path().join("app/stack.lock"), other.join("stack.lock")).unwrap();

    fixture.ok(&["compile"]);
    fixture.ports.compile(&fixture.dir.path().join("state"), || json_result(&fixture.command_at(&other, &["compile", "--json"]).output().unwrap())["data"].take());
    let monitor = |dir: &Path| -> String {
        let compiled = json_result(&fixture.command_at(dir, &["compile", "--json"]).output().unwrap());
        format!("NATS_MONITOR_PORT = {}", nats_ports(&compiled).1)
    };
    let (mine, theirs) = (monitor(&fixture.dir.path().join("app")), monitor(&other));
    assert_ne!(mine, theirs);
    assert!(!mine.contains("8222"), "{mine}");
    fixture.ok(&["up"]);
    let out = fixture.command_at(&other, &["up", "--json"]).output().unwrap();
    assert!(out.status.success(), "{}", json_result(&out));
    fixture.ok(&["down"]);
    assert!(fixture.command_at(&other, &["down"]).output().unwrap().status.success());
}

/// At the deadline a healthy service is reported as it last verified, and the one still starting as
/// not verified in time.
#[test]
fn at_the_deadline_only_the_service_still_starting_is_reported() {
    let fixture = Fixture::with_bundle(&format!("[bundle]\nname='test'\n[services.web]\nrun='''{LISTEN}'''\n[services.slow]\nrun='exec sleep 600'\nready_port=1\n"));
    let out = fixture.command(&["up", "--timeout", "4s", "--json"]).output().unwrap();
    let result = json_result(&out);
    assert_eq!(result["error"]["code"], "timed_out", "{result}");
    let cause = &result["error"]["details"][0]["cause"];
    let failed: Vec<&str> = cause["details"].as_array().unwrap().iter().filter_map(|d| d["service"].as_str()).collect();
    assert_eq!(failed, ["slow"], "{result}");
    assert!(cause["details"][0]["reason"].as_str().unwrap().contains("not verified before the deadline"), "{result}");
    fixture.ok(&["down"]);
}

/// `gc` shuts down a supervisor still running for a deleted checkout whose session record is gone,
/// and stops its services, before removing its directory. That it has ended shows in the lock it
/// holds for life: Linux frees it, with every file of an ending process, some milliseconds before the
/// pid no longer names a live process.
#[test]
fn gc_stops_a_live_supervisor_a_deleted_checkout_left_without_a_session() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    fixture.ok(&["up"]);
    let service = service_pid(&fixture);
    let supervisor = fixture.supervisor_state()["supervisor"]["pid"].as_u64().unwrap() as u32;
    let dir = fixture.supervisor_dir();
    let lock = fs::File::open(dir.join("lock")).unwrap();
    let ended = || unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&lock), libc::LOCK_EX | libc::LOCK_NB) == 0 };
    assert!(!ended(), "the supervisor {supervisor} does not hold its lock");
    fixture.remove_session_records();
    fs::remove_dir_all(fixture.dir.path().join("app")).unwrap();
    let gc = json_result(&fixture.command_at(fixture.dir.path(), &["gc", "--json"]).output().unwrap());
    assert_eq!(gc["ok"], true, "{gc}");
    assert!(ended(), "gc returned while the supervisor {supervisor} still ran");
    assert!(!pid_alive(service), "gc returned while the service {service} still ran");
    wait_until("the pid of the ended supervisor is gone", || !pid_alive(supervisor), String::new);
    assert!(!dir.exists());
}

/// The supervisor's own log is cut to its tail before it grows past a bound.
#[test]
fn the_supervisors_own_log_is_bounded() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    let dir = fixture.supervisor_dir();
    fs::create_dir_all(&dir).unwrap();
    let line = "an old line of the supervisor's own\n";
    fs::write(dir.join("supervisor.log"), line.repeat(3 * 1024 * 1024 / line.len()) + "the last old line\n").unwrap();
    fixture.ok(&["up"]);
    let log = fs::read_to_string(dir.join("supervisor.log")).unwrap();
    assert!(log.len() <= 300 * 1024, "{} bytes", log.len());
    assert!(log.contains("the last old line") && log.starts_with(line), "the tail is kept, from a line");
    fixture.ok(&["down"]);
}

/// An interrupted `up` leaves nothing `down` cannot stop, and nothing starts after it.
#[test]
fn interrupting_up_leaves_nothing_down_cannot_stop() {
    use std::os::unix::process::CommandExt;
    let fixture = Fixture::with_bundle(&format!(
        "[bundle]\nname='test'\n[services.db]\nrun='''{LISTEN}'''\n[services.web]\nrun='exec sleep 600'\ndepends_on=['db']\nsetup='touch \"$REVIEW_FIXTURE/in-setup\"; sleep 30'\n"
    ));
    let mut up = fixture.command(&["up", "--json"]).process_group(0).stdout(Stdio::piped()).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !fixture.dir.path().join("in-setup").exists() {
        assert!(Instant::now() < deadline, "the setup never ran");
        thread::sleep(Duration::from_millis(20));
    }
    unsafe { libc::kill(-(up.id() as i32), libc::SIGINT) };
    assert!(!up.wait().unwrap().success());
    let db = service_pid(&fixture);
    assert!(fixture.supervisor_state()["services"].get("web").is_none(), "web started after the interrupt");
    let down = json_result(&fixture.ok(&["down", "--json"]));
    assert_eq!(down["data"]["confirmed"], true, "{down}");
    assert!(!pid_alive(db));
    assert!(std::net::TcpStream::connect(("127.0.0.1", assigned_port(&fixture, "db"))).is_err());
}

/// Without a launch record, what the supervisor runs on the checkout's port is still the checkout's
/// to stop, and `down` waits for it.
#[test]
fn without_a_record_down_stops_what_the_supervisor_runs_and_waits_for_its_port() {
    let fixture = Fixture::with_bundle(WEB);
    let port = assigned_port(&fixture, "web");
    supervise_listener(&fixture, port);
    fixture.ok(&["up"]);
    let service = service_pid(&fixture);
    fixture.remove_session_records();
    let down = json_result(&fixture.ok(&["down", "--json"]));
    assert_eq!(down["data"]["confirmed"], true, "{down}");
    assert!(down["data"]["conflicts"].is_null(), "its own service is not foreign: {down}");
    assert!(!pid_alive(service));
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err());
}

/// A service process of this checkout listening on its port with nothing recording it (its record
/// never written) is stopped by `up`, never called foreign. See also
/// `a_service_process_the_supervisor_lost_is_stopped_by_up_and_down_never_called_foreign`.
#[test]
fn a_launched_but_unrecorded_service_is_stopped_by_up_and_replaced() {
    let fixture = Fixture::with_bundle(WEB);
    let port = assigned_port(&fixture, "web");
    supervise_listener(&fixture, port);
    fixture.ok(&["up"]);
    let first = service_pid(&fixture);
    fixture.kill_supervisor();
    fs::remove_file(fixture.supervisor_dir().join("state.json")).unwrap();
    fixture.remove_session_records();
    let up = json_result(&fixture.ok(&["up", "--json"]));
    assert!(!pid_alive(first), "the unrecorded process was left running: {up}");
    assert_eq!(up["data"]["checks"][0]["ready"], true, "{up}");
    fixture.ok(&["down"]);
}

fn index_record(fixture: &Fixture) -> std::path::PathBuf {
    fs::read_dir(fixture.dir.path().join("state/sessions")).unwrap().flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|e| e == "json")).unwrap()
}

fn supervisor_record_dir(fixture: &Fixture) -> std::path::PathBuf {
    fs::read_dir(fixture.dir.path().join("state/supervisors")).unwrap().next().unwrap().unwrap().path()
}

fn running_pid(fixture: &Fixture) -> u32 {
    fs::read_to_string(fixture.dir.path().join("pf-tracked-pid")).unwrap().trim().parse().unwrap()
}

/// `args` fails `state_invalid`, naming `stack down`.
fn refused_unreadable(fixture: &Fixture, args: &[&str]) {
    let mut with_json = vec!["--json"];
    with_json.extend_from_slice(args);
    let out = fixture.command(&with_json).output().unwrap();
    let result = json_result(&out);
    assert!(!out.status.success(), "{args:?} succeeded: {result}");
    assert_eq!(result["error"]["code"], "state_invalid", "{args:?}: {result}");
    assert!(result["error"]["hint"].as_str().unwrap_or_default().contains("stack down"), "{args:?}: {result}");
}

#[test]
fn an_unreadable_session_record_stops_every_command_but_down_which_recovers_it() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    fixture.ok(&["up"]);
    let pid = running_pid(&fixture);
    let ports_before = fs::read_to_string(fixture.dir.path().join("state/ports.json")).unwrap();
    let index = index_record(&fixture);
    fs::write(&index, "").unwrap();
    for args in [&["status"][..], &["exec", "--", "true"], &["env"], &["up"], &["restart"]] {
        refused_unreadable(&fixture, args);
    }
    assert!(pid_alive(pid));
    assert_eq!(running_pid(&fixture), pid, "another instance was started");
    let out = fixture.command(&["--json", "gc"]).output().unwrap();
    let gc = json_result(&out);
    assert_eq!(gc["error"]["code"], "gc_incomplete", "{gc}");
    assert!(gc["error"]["details"].to_string().contains("session record unreadable"), "{gc}");
    assert!(gc["error"]["hint"].as_str().unwrap().contains("stack down"), "{gc}");
    assert!(pid_alive(pid));
    assert_eq!(fs::read_to_string(&index).unwrap(), "", "gc touched the record");
    assert_eq!(fs::read_to_string(fixture.dir.path().join("state/ports.json")).unwrap(), ports_before);
    let down = json_result(&fixture.ok(&["--json", "down"]));
    assert_eq!(down["data"]["confirmed"], true, "{down}");
    assert!(down["data"]["removed_unreadable"].to_string().contains(index.file_name().unwrap().to_str().unwrap()), "{down}");
    let deadline = Instant::now() + Duration::from_secs(5);
    while pid_alive(pid) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(!pid_alive(pid));
    assert!(!index.exists());
    let status = json_result(&fixture.command(&["status", "--json"]).output().unwrap());
    assert_eq!((status["ok"].clone(), status["data"]["session"].clone()), (json!(true), json!(null)), "{status}");
}

/// `down` recovering an unreadable record confirms only once the supervisor process itself has
/// exited, not as soon as its record says it is gone.
#[test]
fn down_recovering_an_unreadable_record_returns_once_the_supervisor_has_exited() {
    let (fixture, _index) = unreadable_with_service();
    let supervisor = supervisor_pid(&fixture);
    let down = json_result(&fixture.ok(&["--json", "down"]));
    assert_eq!(down["data"]["confirmed"], true, "{down}");
    assert!(!pid_alive(supervisor), "down returned while the supervisor {supervisor} still ran");
}

#[test]
fn an_unreadable_project_copy_is_not_overridden_by_a_readable_index_nor_reclaimed_by_gc() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    fixture.ok(&["up", "--ttl", "1s"]);
    let pid = running_pid(&fixture);
    let copy = fixture.dir.path().join("app/.stack/session.json");
    fs::write(&copy, "{\"id\":").unwrap();
    refused_unreadable(&fixture, &["status"]);
    thread::sleep(Duration::from_millis(2200));
    let gc = json_result(&fixture.command(&["--json", "gc"]).output().unwrap());
    assert!(gc["error"]["details"].to_string().contains("session record unreadable"), "{gc}");
    assert!(pid_alive(pid), "gc stopped a checkout whose record it could not read");
    assert!(index_record(&fixture).exists());
    refused_unreadable(&fixture, &["up"]);
    assert!(pid_alive(pid));
    fixture.ok(&["down"]);
    assert!(!copy.exists());
}

#[test]
fn down_without_the_supervisors_own_record_of_this_checkout_keeps_everything() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    fixture.ok(&["up"]);
    let pid = running_pid(&fixture);
    let index = index_record(&fixture);
    fs::write(&index, "").unwrap();
    let dir = supervisor_record_dir(&fixture);
    let spec = fs::read(dir.join("spec.json")).unwrap();
    fs::write(dir.join("spec.json"), "{").unwrap();
    let result = json_result(&fixture.command(&["--json", "down"]).output().unwrap());
    assert_eq!(result["error"]["code"], "state_invalid", "{result}");
    assert!(result["error"]["message"].as_str().unwrap().contains("nothing was stopped and every record was kept"), "{result}");
    let mut other: Value = serde_json::from_slice(&spec).unwrap();
    other["project"] = json!("/elsewhere");
    fs::write(dir.join("spec.json"), other.to_string()).unwrap();
    let out = fixture.command(&["--json", "down"]).output().unwrap();
    let result = json_result(&out);
    assert_eq!(result["error"]["code"], "state_invalid", "{result}");
    assert!(result["error"]["message"].as_str().unwrap().contains("not this checkout's"), "{result}");
    assert!(pid_alive(pid));
    assert!(index.exists() && fs::read(&index).unwrap().is_empty());
    fs::write(dir.join("spec.json"), &spec).unwrap();
    fixture.ok(&["down"]);
    assert!(!index.exists());
}

#[test]
fn down_recovering_an_unreadable_record_never_signals_a_process_the_supervisor_record_does_not_match() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    fixture.ok(&["up"]);
    let service = running_pid(&fixture);
    let index = index_record(&fixture);
    fs::write(&index, "").unwrap();
    let dir = supervisor_record_dir(&fixture);
    let mut state: Value = serde_json::from_slice(&fs::read(dir.join("state.json")).unwrap()).unwrap();
    let supervisor = state["supervisor"]["pid"].as_u64().unwrap() as i32;
    unsafe { libc::kill(supervisor, libc::SIGKILL) };
    let deadline = Instant::now() + Duration::from_secs(5);
    while pid_alive(supervisor as u32) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    let mut bystander = Command::new("sleep").arg("30").spawn().unwrap();
    state["services"]["web"]["pid"] = json!(bystander.id());
    fs::write(dir.join("state.json"), state.to_string()).unwrap();
    let out = fixture.command(&["--json", "down"]).output().unwrap();
    let bystander_alive = bystander.try_wait().unwrap().is_none();
    let _ = bystander.kill();
    let _ = bystander.wait();
    assert!(bystander_alive, "down signalled a process its record did not match: {}", String::from_utf8_lossy(&out.stdout));
    assert_eq!(json_result(&out)["data"]["confirmed"], true, "{}", String::from_utf8_lossy(&out.stdout));
    assert!(!pid_alive(service));
    assert!(!index.exists());
}

/// Up a listening `web`, then empty its index record: the checkout and its record.
fn unreadable_with_service() -> (Fixture, std::path::PathBuf) {
    let fixture = Fixture::with_bundle(WEB);
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    fixture.ok(&["up"]);
    let index = index_record(&fixture);
    fs::write(&index, "").unwrap();
    (fixture, index)
}

fn edit_state(fixture: &Fixture, edit: impl FnOnce(&mut Value)) -> Vec<u8> {
    let path = supervisor_record_dir(fixture).join("state.json");
    let before = fs::read(&path).unwrap();
    let mut state: Value = serde_json::from_slice(&before).unwrap();
    edit(&mut state);
    fs::write(&path, state.to_string()).unwrap();
    before
}

fn down_refused(fixture: &Fixture, says: &str) {
    let result = json_result(&fixture.command(&["--json", "down"]).output().unwrap());
    assert_eq!(result["error"]["code"], "state_invalid", "{result}");
    let message = result["error"]["message"].as_str().unwrap();
    assert!(message.contains(says) && message.contains("every record was kept"), "{result}");
}

#[test]
fn recovery_needs_a_supervisor_state_that_accounts_for_every_service() {
    let (fixture, index) = unreadable_with_service();
    let pid = running_pid(&fixture);
    let state = supervisor_record_dir(&fixture).join("state.json");
    let original = fs::read(&state).unwrap();
    fs::write(&state, "{}").unwrap();
    down_refused(&fixture, "records no request");
    fs::write(&state, &original).unwrap();
    edit_state(&fixture, |s| {
        s["services"].as_object_mut().unwrap().remove("web");
    });
    down_refused(&fixture, "records nothing of web");
    fs::write(&state, &original).unwrap();
    edit_state(&fixture, |s| {
        s["services"]["web"]["process"].as_object_mut().unwrap().remove("boot");
    });
    down_refused(&fixture, "without the boot");
    assert!(pid_alive(pid), "a refused recovery stopped something");
    assert!(fs::read(&index).unwrap().is_empty());
    fs::write(&state, &original).unwrap();
    fixture.ok(&["down"]);
    assert!(!index.exists() && !pid_alive(pid));
}

#[test]
fn recovery_after_a_reboot_takes_an_earlier_boots_record_as_proof_its_processes_are_gone() {
    let (fixture, index) = unreadable_with_service();
    let service = running_pid(&fixture);
    let supervisor = supervisor_pid(&fixture);
    for pid in [supervisor, service] {
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while (pid_alive(service) || pid_alive(supervisor)) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    edit_state(&fixture, |s| {
        s["supervisor"]["boot"] = json!("an-earlier-boot");
        s["services"]["web"]["process"]["boot"] = json!("an-earlier-boot");
    });
    let down = json_result(&fixture.ok(&["--json", "down"]));
    assert_eq!(down["data"]["confirmed"], true, "{down}");
    assert!(!index.exists());
}

fn supervisor_pid(fixture: &Fixture) -> u32 {
    let state: Value = serde_json::from_slice(&fs::read(supervisor_record_dir(fixture).join("state.json")).unwrap()).unwrap();
    state["supervisor"]["pid"].as_u64().unwrap() as u32
}

#[test]
fn an_unreadable_project_copy_is_reported_by_gc_and_its_dry_run_alike_before_and_after_expiry() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    fixture.ok(&["up", "--ttl", "2s"]);
    let app = fixture.dir.path().join("app").canonicalize().unwrap();
    fs::write(app.join(".stack/session.json"), "").unwrap();
    for _ in ["before expiry", "after expiry"] {
        let (ok, gc) = fixture.gc(&[]);
        assert!(!ok && gc["error"]["details"][0]["reason"] == "session record unreadable", "{gc}");
        assert_eq!(gc["error"]["details"][0]["project"], json!(app), "{gc}");
        let (ok, plan) = fixture.gc(&["--dry-run"]);
        assert!(ok, "{plan}");
        assert_eq!(plan["data"]["would_reclaim"], json!([]), "{plan}");
        assert_eq!(plan["data"]["unreadable"][0]["project"], json!(app), "{plan}");
        thread::sleep(Duration::from_millis(2500));
    }
    assert!(pid_alive(running_pid(&fixture)));
    fixture.ok(&["down"]);
}

#[test]
fn an_unreadable_record_names_its_checkout_where_another_record_does() {
    let (fixture, index) = unreadable_with_service();
    let app = fixture.dir.path().join("app").canonicalize().unwrap();
    let (_, gc) = fixture.gc(&[]);
    assert_eq!(gc["error"]["details"][0]["project"], json!(app), "{gc}");
    assert!(gc["error"]["details"][0]["error"].as_str().unwrap().contains(&format!("checkout {}", app.display())), "{gc}");
    let ps = json_result(&fixture.ok(&["--json", "ps", "--no-size"]));
    let row = ps["data"]["checkouts"].as_array().unwrap().iter().find(|c| c["path"] == json!(app)).cloned().unwrap_or_else(|| panic!("{ps}"));
    assert_eq!(row["state"], "unreadable", "{ps}");
    assert!(row["unreadable"].as_str().unwrap().contains(index.file_name().unwrap().to_str().unwrap()), "{ps}");
    fixture.ok(&["down"]);
}

#[test]
fn a_tools_only_checkouts_unreadable_record_is_cleared_by_down_and_listed_by_ps() {
    let fixture = Fixture::with_bundle("[bundle]\nname='test'\n[tools]\njq='system'\n");
    fixture.ok(&["up"]);
    let index = index_record(&fixture);
    fs::write(&index, "").unwrap();
    let ps = json_result(&fixture.ok(&["--json", "ps", "--no-size"]));
    assert!(ps["data"]["checkouts"].as_array().unwrap().iter().any(|c| c["state"] == "unreadable"), "{ps}");
    assert!(!fixture.dir.path().join("state/supervisors").exists());
    let down = json_result(&fixture.ok(&["--json", "down"]));
    assert_eq!(down["data"]["confirmed"], true, "{down}");
    assert_eq!(down["data"]["recovery_checked"], stack::session::TOOLS_ONLY_CHECKED, "{down}");
    assert!(!index.exists());
    fixture.ok(&["status", "--json"]);
}

/// macOS hides the environment of its own binaries: a process of them carrying the checkout's
/// token is not seen. `down` clears the record, says what it could and could not check, and
/// signals nothing.
#[cfg(target_os = "macos")]
#[test]
fn clearing_a_tools_only_record_says_what_was_checked_and_never_signals_an_unseen_token_carrier() {
    let fixture = Fixture::with_bundle("[bundle]\nname='test'\n[tools]\njq='system'\n");
    fixture.ok(&["up"]);
    let app = fixture.dir.path().join("app").canonicalize().unwrap();
    let token = stack::checkout::token(&app).unwrap();
    let mut carrier = Command::new("/bin/sleep").arg("30").env(stack::checkout::TOKEN_VAR, &token).spawn().unwrap();
    thread::sleep(Duration::from_millis(100));
    if stack::procinfo::carrying(stack::checkout::TOKEN_VAR, &token).iter().any(|p| p.pid == carrier.id()) {
        let _ = carrier.kill();
        let _ = carrier.wait();
        child::skipped("down and an unseen token carrier", "this machine shows /bin/sleep's environment");
        return;
    }
    let index = index_record(&fixture);
    fs::write(&index, "").unwrap();
    let out = fixture.ok(&["down"]);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let alive = carrier.try_wait().unwrap().is_none();
    let _ = carrier.kill();
    let _ = carrier.wait();
    assert!(alive, "down signalled a process it could not see");
    assert!(text.contains(&format!("checked: {}", stack::session::TOOLS_ONLY_CHECKED)), "{text}");
    assert!(text.contains("a process whose environment cannot be read is not seen") && text.contains("the command registry, and their mark"), "{text}");
    assert!(!index.exists());
}

/// The one supervisor directory of the fixture's checkout.
fn supervisor_dir(fixture: &Fixture) -> std::path::PathBuf {
    fs::read_dir(fixture.dir.path().join("state/supervisors")).unwrap().next().unwrap().unwrap().path()
}

#[test]
fn records_a_live_supervisor_of_an_older_stack_wrote_are_read_as_before() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    fixture.ok(&["up", "--json"]);
    let dir = supervisor_dir(&fixture);
    for file in ["spec.json", "state.json"] {
        let record: Value = serde_json::from_slice(&fs::read(dir.join(file)).unwrap()).unwrap();
        assert_eq!(record["schema_version"], 1, "{file}: {record}");
    }
    let mut state: Value = serde_json::from_slice(&fs::read(dir.join("state.json")).unwrap()).unwrap();
    state.as_object_mut().unwrap().remove("schema_version");
    fs::write(dir.join("state.json"), state.to_string()).unwrap();
    let status = json_result(&fixture.ok(&["status", "--json"]));
    assert_eq!(status["data"]["healthy"], true, "{status}");
    fixture.ok(&["restart", "web"]);
    fixture.ok(&["down"]);
}

#[test]
fn a_supervisor_record_of_a_newer_stack_is_refused_and_left_as_it_is() {
    let fixture = Fixture::with_bundle(WEB);
    supervise_listener(&fixture, assigned_port(&fixture, "web"));
    fixture.ok(&["up", "--json"]);
    let state_file = supervisor_dir(&fixture).join("state.json");
    let written = fs::read(&state_file).unwrap();
    let mut newer: Value = serde_json::from_slice(&written).unwrap();
    newer["schema_version"] = json!(99);
    let newer = newer.to_string();
    fs::write(&state_file, &newer).unwrap();
    for args in [&["down", "--json"][..], &["up", "--json"], &["restart", "web", "--json"]] {
        let out = fixture.command(args).output().unwrap();
        let result = json_result(&out);
        assert_eq!(result["error"]["code"], "state_invalid", "{args:?}: {result}");
        assert!(result["error"]["message"].as_str().unwrap().contains("written by a newer Stack (schema_version 99"), "{args:?}: {result}");
        assert_ne!(out.status.code(), Some(0), "{args:?}");
        assert_eq!(fs::read_to_string(&state_file).unwrap(), newer, "{args:?}: the record was written over");
    }
    let human = fixture.command(&["down"]).output().unwrap();
    assert!(String::from_utf8_lossy(&human.stderr).contains("newer Stack"), "{}", String::from_utf8_lossy(&human.stderr));
    fs::write(&state_file, &written).unwrap();
    fixture.ok(&["down"]);
}

#[test]
fn a_reassigned_preset_port_reaches_a_service_that_only_reads_it() {
    let (fixture, client, monitor) = queue_with_pinned_client();
    let web = fixture.ports.free();
    let path = fixture.dir.path().join("app/stack.toml");
    let mut manifest = fs::read_to_string(&path).unwrap();
    manifest += &format!("[services.web]\nport={web}\nrun='''echo \"$NATS_MONITOR_PORT\" > monitor; {LISTEN}'''\n[tasks.read]\nrun='cat monitor'\nservices=['web']\n");
    fs::write(&path, manifest).unwrap();
    fixture.ok(&["compile"]);
    let first = json_result(&fixture.ok(&["--json", "run", "--up", "read"]));
    let foreign = std::net::TcpListener::bind(("127.0.0.1", monitor)).unwrap();
    fixture.ok(&["up", "--reassign-ports"]);
    drop(foreign);
    let second = json_result(&fixture.ok(&["--json", "run", "read"]));
    let between = nats_ports(&json_result(&fixture.ok(&["inspect", "--json"]))).1;
    let data = fixture.reassign_ports();
    let (same, moved) = nats_ports(&data);
    fixture.ok(&["up"]);
    let read = json_result(&fixture.ok(&["--json", "run", "read"]));
    fixture.ok(&["down"]);
    assert_eq!(same, client);
    assert!(monitor != between && between != moved);
    assert_eq!(first["data"]["stdout"], format!("{monitor}\n"));
    assert_eq!(second["data"]["stdout"], format!("{between}\n"));
    assert_eq!(read["data"]["stdout"], format!("{moved}\n"));
}

#[test]
fn a_new_identity_token_reaches_every_running_service() {
    let fixture = Fixture::new();
    let path = fixture.dir.path().join("app/stack.toml");
    let manifest = format!("{}[services.db]\nrun='''echo \"$STACK_IDENTITY_DB\" > token; {LISTEN}'''\n[services.web]\nrun='''echo \"$STACK_IDENTITY_DB\" > webtoken; {LISTEN}'''\n[tasks.request]\nrun='cmp token webtoken'\nservices=['web']\n", sandbox::lock_table());
    fs::write(&path, &manifest).unwrap();
    fixture.compile();
    fixture.ok(&["up"]);
    fs::write(&path, format!("{manifest}[services.db.identity]\ncommand='cat token'\ntimeout='2s'\n")).unwrap();
    fixture.ok(&["compile"]);
    fixture.ok(&["up", "--timeout", "8s"]);
    let run = json_result(&fixture.command(&["--json", "run", "--up", "request"]).output().unwrap());
    fixture.ok(&["down"]);
    assert_eq!(run["data"]["exit_code"], 0, "{run}");
}

#[test]
fn a_restart_for_a_changed_configuration_resolves_each_grant_once() {
    let fixture = Fixture::new();
    let script = FAKE_FNOX.replacen("#!/bin/sh", r#"#!/bin/sh
if [ -f "$REVIEW_FIXTURE/fnox.log" ] && [ "$(grep -c -- --keys "$REVIEW_FIXTURE/fnox.log")" -ge 2 ]; then
    touch "$REVIEW_FIXTURE/third-request"
    exit 3
fi"#, 1);
    let tool = sandbox::Tool::artifact("fnox", "1.39.0", sandbox::Payload::tar_gz("fnox", &script));
    let manifest = |prefix: &str| format!("{}[tools]\n{}\n[services.api]\nsecrets=['DEPLOY_KEY']\nrun='''{prefix}{LISTEN}'''\n", sandbox::lock_table(), tool.declaration());
    let path = fixture.dir.path().join("app/stack.toml");
    fs::write(&path, manifest("")).unwrap();
    lock_tools(&fixture, std::slice::from_ref(&tool));
    fixture.compile();
    fixture.ok(&["up"]);
    fs::write(&path, manifest("true; ")).unwrap();
    fixture.ok(&["compile"]);
    let up = json_result(&fixture.command(&["--json", "up"]).output().unwrap());
    let live = json_result(&fixture.command(&["--json", "status"]).output().unwrap())["data"]["checks"][0]["pid"].clone();
    fixture.ok(&["down"]);
    assert_eq!(up["ok"], true, "extra grant={} pid={live} up={up}", fixture.dir.path().join("third-request").exists());
}

#[test]
fn a_new_supervisor_starts_nothing_whose_setup_did_not_run() {
    let fixture = Fixture::new();
    let app = fixture.dir.path().join("app");
    let manifest = format!(r#"{}
[services.db]
run='''{LISTEN}'''
[services.worker]
setup='test ! -f blocked && echo setup >> events'
run='''echo started >> events; {LISTEN}'''
[tasks.db]
run='true'
services=['db']
[tasks.worker]
run='cat events'
services=['worker']
"#, sandbox::lock_table());
    fs::write(app.join("stack.toml"), manifest).unwrap();
    fixture.compile();
    fixture.ok(&["up"]);
    fs::write(app.join("blocked"), "").unwrap();
    let supervisor = fixture.supervisor_state()["supervisor"]["pid"].as_u64().unwrap() as u32;
    assert!(supervisor > 1);
    assert_eq!(unsafe { libc::kill(supervisor as i32, libc::SIGKILL) }, 0);
    wait_until("supervisor has exited", || !pid_alive(supervisor), String::new);
    let task = |name| json_result(&fixture.command(&["--json", "run", "--up", "--timeout", "10s", name]).output().unwrap());
    let db = task("db");
    let worker = task("worker");
    let events = fs::read_to_string(app.join("events")).unwrap();
    fixture.ok(&["down"]);
    assert_eq!(events, "setup\nstarted\n", "DB request={} worker request={worker}", db["ok"]);
    assert_eq!(worker["error"]["code"], "setup_failed", "{worker}");
}

#[test]
fn a_dependent_never_starts_against_a_dependency_of_another_configuration() {
    let fixture = Fixture::new();
    let path = fixture.dir.path().join("app/stack.toml");
    let manifest = format!(r#"{}
[services.db]
run='''echo v1 > version; {LISTEN}'''
[services.api]
depends_on=['db']
run='''cp version connected; {LISTEN}'''
[tasks.request]
run='cat connected'
services=['api']
[tasks.db]
run='true'
services=['db']
"#, sandbox::lock_table());
    fs::write(&path, &manifest).unwrap();
    fixture.compile();
    fixture.ok(&["up"]);
    fs::write(&path, manifest.replace("depends_on=['db']", "").replace("echo v1", "echo v2")).unwrap();
    fixture.ok(&["compile"]);
    fixture.ok(&["run", "--up", "db"]);
    fs::write(&path, &manifest).unwrap();
    fixture.ok(&["compile"]);
    let restart = json_result(&fixture.command(&["--json", "restart", "api"]).output().unwrap());
    let request = json_result(&fixture.command(&["--json", "run", "request"]).output().unwrap());
    fixture.ok(&["down"]);
    assert_ne!(request["data"]["stdout"], "v2\n", "restart={} request={request}", restart["ok"]);
    assert_ne!(restart["ok"], true, "{restart}");
}

/// A restart an older Stack left unfinished kept the time its services verified before it.
#[test]
fn what_an_older_stack_left_restarting_stays_unverified_until_it_is_checked() {
    let fixture = Fixture::new();
    let service = |name: &str| format!("[services.{name}]\nrun='''{LISTEN}'''\n[tasks.{name}]\nrun='true'\nservices=['{name}']\n");
    fs::write(fixture.dir.path().join("app/stack.toml"), sandbox::lock_table() + &service("db") + &service("other")).unwrap();
    fixture.compile();
    fixture.ok(&["up"]);
    let mut record = fixture.session();
    record["launching"] = json!(true);
    record["services"]["db"].as_object_mut().unwrap().remove("started_at_ms");
    for path in fixture.session_paths() {
        fs::write(path, record.to_string()).unwrap();
    }
    fixture.ok(&["run", "--up", "other"]);
    let status = json_result(&fixture.command(&["--json", "status"]).output().unwrap());
    let other = json_result(&fixture.command(&["--json", "run", "other"]).output().unwrap());
    fixture.ok(&["run", "--up", "db"]);
    let healthy = json_result(&fixture.ok(&["--json", "status"]))["data"]["healthy"].clone();
    fixture.ok(&["down"]);
    assert_eq!(status["data"]["checks"][0]["reason_code"], "launch_incomplete", "{status}");
    assert_eq!(other["data"]["exit_code"], 0, "{other}");
    assert_eq!(healthy, true);
}
