#![cfg(unix)]
//! `[tasks.<name>].services` on `stack run` and MCP `stack_run`: omitted, every service must
//! verify; `[]`, none; a list, exactly those, without their `depends_on`. A service the task does
//! not require runs it either way, with that service's endpoints withheld while it is
//! unverified. A task refused for a required service installs nothing first.

use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

#[path = "support/native.rs"]
mod native;
#[path = "support/python.rs"]
mod python;

use native::{write_exe, Payload, Runtime, Sandbox, Tool};

/// The provider as Stack drives it: answers from files a test writes under `$REVIEW_FIXTURE`.
const FAKE_PROVIDER: &str = include_str!("fakes/mise.sh");
/// fnox, installed under `installs/fnox/<version>/bin` (see the secret grant test).
const FAKE_FNOX: &str = include_str!("fakes/fnox.sh");

const UNVERIFIED: &str = "unverified.stack.invalid";

/// A service that runs until stopped, recording that it started; the test listens on its port.
fn sleeper(name: &str) -> String {
    format!(r#"touch "$REVIEW_FIXTURE/started-{name}"; exec sleep 600"#)
}

/// `db`, and `api` that depends on it, with a task for each way of declaring `services`. The
/// project pins a release and a `ref:` tool, neither installed.
fn bundle() -> String {
    format!(
        "[bundle]\nname='test'\n\
         [services.db]\nrun='''{}'''\n\
         [services.api]\nrun='''{}'''\ndepends_on=['db']\n\
         [tasks.every]\nrun='''{PRINT}'''\n\
         [tasks.none]\nrun='''{PRINT}'''\nservices=[]\n\
         [tasks.api]\nrun='''{PRINT}'''\nservices=['api']\n\
         [tasks.db]\nrun='''{PRINT}'''\nservices=['db']\n",
        sleeper("db"),
        sleeper("api"),
    )
}

const PRINT: &str = r#"for v in API_URL DB_URL STACK_UNVERIFIED STACK_SESSION; do eval "printf '%s=%s\n' $v \"\${$v-ABSENT}\""; done"#;

/// Each scenario's checkout, on either runtime: `bundle/` and `app/` under one directory. On
/// the default path that directory holds the fake provider and the files it answers from; on the
/// native path it is a [`Sandbox`], and the provider's environment (`env.json`) is the project's
/// `[env]` together with the endpoints Stack renders for each service.
struct Fixture {
    runtime: Runtime,
    /// The default path's directory, removed with the fixture.
    _dir: Option<TempDir>,
    /// The native path's sandbox.
    sandbox: Option<Sandbox>,
    root: PathBuf,
    /// The native path's `stack.toml` before its `[env]`.
    project: String,
    /// The native path's `[env]`, as [`Fixture::set_env`] last set it.
    env: RefCell<Vec<(String, String)>>,
}

impl Fixture {
    fn new(runtime: Runtime, bundle: &str, project: &str) -> Self {
        Self::with_tools(runtime, bundle, project, Vec::new())
    }

    /// [`Fixture::new`]; natively, with `tools` pinned in stack.lock and served.
    fn with_tools(runtime: Runtime, bundle: &str, project: &str, tools: Vec<Tool>) -> Self {
        let project = format!("[[use]]\nbundle='path:../bundle'\n{project}");
        let (dir, sandbox, root, project) = match runtime {
            Runtime::Default => {
                let dir = tempfile::tempdir().unwrap();
                let root = dir.path().to_path_buf();
                fs::create_dir(root.join("bin")).unwrap();
                fs::write(root.join("daemons.json"), "[]").unwrap();
                let path = format!("{}:{}", root.join("bin").display(), std::env::var("PATH").unwrap());
                fs::write(root.join("env.json"), json!({ "PATH": path }).to_string()).unwrap();
                write_exe(&root.join("bin/mise"), FAKE_PROVIDER);
                (Some(dir), None, root, project)
            }
            Runtime::Native => {
                let sandbox = Sandbox::serving(tools);
                let root = sandbox.work().to_path_buf();
                (None, Some(sandbox), root, format!("{}{project}", native::lock_table()))
            }
        };
        for name in ["bundle", "app"] {
            fs::create_dir(root.join(name)).unwrap();
        }
        fs::write(root.join("bundle/bundle.toml"), bundle).unwrap();
        fs::write(root.join("app/stack.toml"), &project).unwrap();
        let fixture = Self { runtime, _dir: dir, sandbox, root, project, env: RefCell::new(Vec::new()) };
        if let Some(sandbox) = &fixture.sandbox {
            if !sandbox.tools().is_empty() {
                sandbox.write_lock(&fixture.app());
            }
        }
        fixture.ok(&["compile"]);
        fixture
    }

    fn native(&self) -> bool {
        self.runtime.is_native()
    }

    fn sandbox(&self) -> &Sandbox {
        self.sandbox.as_ref().expect("the native path")
    }

    fn app(&self) -> PathBuf {
        self.root.join("app")
    }

    fn state(&self) -> PathBuf {
        self.root.join("state")
    }

    fn command(&self, args: &[&str]) -> Command {
        self.command_at(&self.app(), args)
    }

    fn command_at(&self, dir: &Path, args: &[&str]) -> Command {
        if let Some(sandbox) = &self.sandbox {
            return sandbox.command_at(dir, args);
        }
        let mut command = Command::new(env!("CARGO_BIN_EXE_stack"));
        command
            .args(["-C", dir.to_str().unwrap()])
            .args(args)
            .env("PATH", format!("{}:{}", self.root.join("bin").display(), std::env::var("PATH").unwrap()))
            .env("REVIEW_FIXTURE", &self.root)
            .env("REVIEW_PYTHON", python::python())
            .env("STACK_STATE_DIR", self.state())
            .env("STACK_CACHE_DIR", self.root.join("cache"))
            .env_remove("STACK_SESSION")
            .env_remove("STACK_UNVERIFIED");
        command
    }

    fn ok(&self, args: &[&str]) -> Output {
        let out = self.command(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {} {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        out
    }

    fn port(&self, service: &str) -> u16 {
        let inspect = json_result(&self.ok(&["inspect", "--json"]));
        u16::try_from(inspect["data"]["ports"][service].as_u64().expect("port assigned")).unwrap()
    }

    /// What the provider's environment holds besides PATH: on the default path the fake
    /// answers from `env.json`; natively, the project's `[env]` holds it (compiled again).
    fn set_env(&self, vars: &[(&str, String)]) {
        if self.native() {
            let table: String = vars.iter().map(|(k, v)| format!("{k} = {}\n", json!(v))).collect();
            fs::write(self.app().join("stack.toml"), format!("{}\n[env]\n{table}", self.project)).unwrap();
            *self.env.borrow_mut() = vars.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
            self.ok(&["compile"]);
            return;
        }
        let mut env: serde_json::Map<String, Value> = serde_json::from_slice(&fs::read(self.root.join("env.json")).unwrap()).unwrap();
        env.retain(|k, _| k == "PATH");
        for (k, v) in vars {
            env.insert(k.to_string(), json!(v));
        }
        fs::write(self.root.join("env.json"), Value::Object(env).to_string()).unwrap();
    }

    /// The URL a service on `port` is reached at, as this runtime's provider environment spells
    /// it: the default path's tests give the fake `http://127.0.0.1:<port>/`; Stack renders
    /// `http://127.0.0.1:<port>`.
    fn url(&self, port: u16) -> String {
        if self.native() {
            format!("http://127.0.0.1:{port}")
        } else {
            format!("http://127.0.0.1:{port}/")
        }
    }

    /// `stack up`, listening on each service's port once it has started (a port taken before
    /// would be a conflict). The listeners are the services' readiness: drop one to make its
    /// service unverified.
    fn up(&self, services: &[&str]) -> BTreeMap<String, TcpListener> {
        let ports: Vec<(String, u16)> = services.iter().map(|s| (s.to_string(), self.port(s))).collect();
        let mut up = self.command(&["up", "--json"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let mut listeners = BTreeMap::new();
        let deadline = Instant::now() + Duration::from_secs(60);
        while listeners.len() < ports.len() {
            // `up` failing (a port conflict, say) fails the test at once, with its error.
            if up.try_wait().unwrap().is_some_and(|status| !status.success()) {
                let out = up.wait_with_output().unwrap();
                panic!("stack up failed: {} {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            }
            assert!(Instant::now() < deadline, "services never started: {listeners:?}");
            for (service, port) in &ports {
                if !listeners.contains_key(service) && self.root.join(format!("started-{service}")).exists() {
                    listeners.insert(service.clone(), TcpListener::bind(("127.0.0.1", *port)).unwrap());
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        let out = up.wait_with_output().unwrap();
        assert!(out.status.success(), "{} {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        listeners
    }

    fn provider_log(&self) -> String {
        fs::read_to_string(self.root.join("mise.log")).unwrap_or_default()
    }

    /// Installer calls made since the provider log was `before` bytes long.
    fn installs_since(&self, before: usize) -> Vec<String> {
        self.provider_log()[before..].lines().filter(|l| l.starts_with("install")).map(|l| l.trim().to_string()).collect()
    }

    /// One `stack mcp` session; each call's tool envelope, in order.
    fn mcp(&self, calls: &[(&str, Value)], caller: &[(&str, &str)]) -> Vec<Value> {
        let mut command = self.command(&["mcp"]);
        command.envs(caller.iter().copied());
        native::mcp_session(command, &self.app(), calls)
    }

    /// Natively, nothing of the default path's ran or was written.
    fn assert_untouched(&self) {
        if let Some(sandbox) = &self.sandbox {
            sandbox.assert_untouched();
        }
    }

    /// `stack run <task>` three ways (plain CLI, CLI `--json`, MCP `stack_run`), each with the
    /// caller's `env`: what the task printed, which must agree, and the JSON results.
    fn run_everywhere(&self, task: &str, caller: &[(&str, &str)]) -> (BTreeMap<String, String>, Vec<Value>) {
        let plain = self.command(&["run", task]).envs(caller.iter().copied()).output().unwrap();
        assert!(plain.status.success(), "plain {task}: {} {}", String::from_utf8_lossy(&plain.stdout), String::from_utf8_lossy(&plain.stderr));
        let seen = printed(&String::from_utf8_lossy(&plain.stdout));
        let cli = json_result(&self.command(&["--json", "run", task]).envs(caller.iter().copied()).output().unwrap());
        let mcp = self.mcp(&[("stack_run", json!({ "task": task }))], caller).remove(0);
        for (route, result) in [("cli", &cli), ("mcp", &mcp)] {
            assert_eq!(result["data"]["exit_code"], 0, "{route} {task}: {result}");
            let theirs = printed(result["data"]["stdout"].as_str().unwrap());
            // A session id is the same; nothing else differs between routes.
            assert_eq!(theirs, seen, "{route} {task}");
        }
        (seen, vec![cli, mcp])
    }

    /// `stack run <task>` on the CLI (`--json`, exit 70) and over MCP, both refused with
    /// `service_unavailable`: the error of each.
    fn refused_everywhere(&self, task: &str) -> Vec<Value> {
        let out = self.command(&["--json", "run", task]).output().unwrap();
        assert_eq!(out.status.code(), Some(70), "{task}: {}", String::from_utf8_lossy(&out.stdout));
        let cli = json_result(&out)["error"].clone();
        let mcp = self.mcp(&[("stack_run", json!({ "task": task }))], &[]).remove(0)["error"].clone();
        for (route, error) in [("cli", &cli), ("mcp", &mcp)] {
            assert_eq!(error["code"], "service_unavailable", "{route} {task}: {error}");
            assert_eq!(error["retryable"], false, "{route} {task}: {error}");
        }
        vec![cli, mcp]
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if self.app().join(".stack/session.json").exists() {
            let _ = self.command(&["down"]).output();
        }
    }
}

fn json_result(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {} {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
}

fn printed(stdout: &str) -> BTreeMap<String, String> {
    stdout.lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

/// `url` withheld: its host replaced, and written back as a parsed URL is (an empty path is
/// `/`), so a rendered `http://127.0.0.1:<port>` is withheld as `http://<unverified>:<port>/`.
fn poisoned(url: &str) -> String {
    let withheld = url.replace("127.0.0.1", UNVERIFIED);
    if withheld.matches('/').count() == 2 {
        format!("{withheld}/")
    } else {
        withheld
    }
}

fn services_of(error: &Value) -> Vec<&str> {
    error["details"].as_array().unwrap().iter().map(|d| d["service"].as_str().unwrap()).collect()
}

/// A fixture of [`bundle`] whose provider environment carries both services' URLs (natively,
/// the URLs Stack renders for them).
fn endpoints_fixture(runtime: Runtime, project: &str) -> (Fixture, String, String) {
    endpoints_fixture_with(runtime, project, Vec::new())
}

fn endpoints_fixture_with(runtime: Runtime, project: &str, tools: Vec<Tool>) -> (Fixture, String, String) {
    let fixture = Fixture::with_tools(runtime, &bundle(), project, tools);
    let (api, db) = (fixture.url(fixture.port("api")), fixture.url(fixture.port("db")));
    if !fixture.native() {
        fixture.set_env(&[("API_URL", api.clone()), ("DB_URL", db.clone())]);
    }
    (fixture, api, db)
}

both_runtimes! {
    a_task_runs_once_the_services_it_requires_verify_and_withholds_the_rest,
    a_task_refused_for_a_required_service_installs_no_pin_and_no_ref_tool,
    a_task_that_requires_nothing_withholds_another_checkouts_endpoints,
    a_services_list_edited_while_the_run_waits_for_the_lock_decides,
    an_unverified_service_keeps_no_endpoint_named_after_it_or_on_any_port_it_owns,
    a_port_is_matched_only_as_a_whole_number,
    a_secret_grant_never_replaces_a_withheld_endpoint_of_an_unrequired_service,
}

fn a_task_runs_once_the_services_it_requires_verify_and_withholds_the_rest(runtime: Runtime) {
    let (fixture, api, db) = endpoints_fixture(runtime, "");

    // Nothing started. A task that requires nothing runs, every endpoint withheld; on the
    // terminal it is told which, as `stack exec` tells it.
    let (seen, results) = fixture.run_everywhere("none", &[]);
    assert_eq!(seen["API_URL"], poisoned(&api));
    assert_eq!(seen["DB_URL"], poisoned(&db));
    assert_eq!(seen["STACK_UNVERIFIED"], "db,api");
    assert_eq!(seen["STACK_SESSION"], "ABSENT");
    for result in &results {
        assert_eq!(result["data"]["unverified"], json!(["db", "api"]), "{result}");
    }
    let stderr = String::from_utf8_lossy(&fixture.command(&["run", "none"]).output().unwrap().stderr).into_owned();
    assert!(stderr.contains("stack: not verified: db, api ("), "{stderr}");
    // The others are refused, each naming only what it requires.
    for (task, required) in [("every", vec!["db", "api"]), ("api", vec!["api"]), ("db", vec!["db"])] {
        for error in fixture.refused_everywhere(task) {
            assert_eq!(services_of(&error), required, "{task}: {error}");
        }
    }

    // Both verified, then `db` is not: `api` is required alone, without its `depends_on`.
    let mut listeners = fixture.up(&["db", "api"]);
    let session: Value = serde_json::from_slice(&fs::read(fixture.app().join(".stack/session.json")).unwrap()).unwrap();
    let session = session["id"].as_str().unwrap().to_string();
    let (seen, _) = fixture.run_everywhere("every", &[]);
    assert_eq!((seen["API_URL"].as_str(), seen["DB_URL"].as_str(), seen["STACK_UNVERIFIED"].as_str()), (api.as_str(), db.as_str(), "ABSENT"));
    drop(listeners.remove("db"));
    let (seen, results) = fixture.run_everywhere("api", &[]);
    assert_eq!(seen["API_URL"], api, "the required service's endpoint is passed through");
    assert_eq!(seen["DB_URL"], poisoned(&db), "an unrequired unverified service is withheld");
    assert_eq!(seen["STACK_UNVERIFIED"], "db");
    assert_eq!(seen["STACK_SESSION"], session, "the session is still the task's");
    for result in &results {
        assert_eq!(result["data"]["unverified"], json!(["db"]), "{result}");
    }
    // A verified service the task does not require keeps its endpoint.
    let (seen, _) = fixture.run_everywhere("none", &[]);
    assert_eq!((seen["API_URL"].as_str(), seen["DB_URL"].as_str()), (api.as_str(), poisoned(&db).as_str()));
    for task in ["every", "db"] {
        for error in fixture.refused_everywhere(task) {
            assert_eq!(services_of(&error), ["db"], "{task}: only the required service that is down: {error}");
        }
    }
    fixture.assert_untouched();
}

/// Natively the project pins a catalog release and an artifact tool (a `ref:` tool is the
/// provider's alone), both served by the sandbox: a refused task downloads neither.
fn a_task_refused_for_a_required_service_installs_no_pin_and_no_ref_tool(runtime: Runtime) {
    if runtime.is_native() {
        let tools = vec![
            Tool::catalog("jq", "1.7.1", Payload::tar_gz("jq", "#!/bin/sh\necho jq\n")),
            Tool::artifact("demo", "1.0.0", Payload::zip("demo", "#!/bin/sh\necho demo\n")),
        ];
        let project = format!("[tools]\n{}{}", tools[0].declaration(), tools[1].declaration());
        let (fixture, _, _) = endpoints_fixture_with(runtime, &project, tools);
        let sandbox = fixture.sandbox();
        for task in ["every", "api", "db"] {
            fixture.refused_everywhere(task);
            assert_eq!(sandbox.served(), 0, "{task}: nothing is downloaded");
            assert!(sandbox.entries("jq", "1.7.1").is_empty() && sandbox.entries("demo", "1.0.0").is_empty(), "{task}: nothing is installed");
        }
        // A task that requires nothing installs both before it runs.
        let out = fixture.command(&["--json", "run", "none"]).output().unwrap();
        assert_eq!(json_result(&out)["data"]["exit_code"], 0, "{}", json_result(&out));
        assert_eq!(sandbox.served(), 2);
        assert_eq!((sandbox.entries("jq", "1.7.1").len(), sandbox.entries("demo", "1.0.0").len()), (1, 1));
        fixture.assert_untouched();
        return;
    }
    let (fixture, _, _) = endpoints_fixture(runtime, "[tools]\njq = '1.7.1'\nreftool = 'ref:main'\n");
    let dir = fixture.root.as_path();
    for task in ["every", "api", "db"] {
        let before = fixture.provider_log().len();
        fixture.refused_everywhere(task);
        assert_eq!(fixture.installs_since(before), Vec::<String>::new(), "{task}: nothing is installed");
        let asked = fs::read_to_string(dir.join("ls.log")).unwrap_or_default();
        assert!(!asked.contains("reftool"), "{task}: the ref is not looked up: {asked}");
        assert!(!dir.join("installed").exists(), "{task}");
    }
    // A task that requires nothing installs both before it runs.
    let before = fixture.provider_log().len();
    let out = fixture.command(&["--json", "run", "none"]).output().unwrap();
    assert_eq!(json_result(&out)["data"]["exit_code"], 0, "{}", json_result(&out));
    let installs = fixture.installs_since(before);
    assert!(installs.iter().any(|l| l.contains("jq")), "{installs:?}");
    assert!(installs.iter().any(|l| l.contains("reftool")), "{installs:?}");
}

/// A checkout with no session of its own, run from a shell that loaded another checkout's
/// environment: a task that requires nothing gets none of the other checkout's endpoints or
/// session.
fn a_task_that_requires_nothing_withholds_another_checkouts_endpoints(runtime: Runtime) {
    let (fixture, api, db) = endpoints_fixture(runtime, "");
    let _listeners = fixture.up(&["db", "api"]);
    let env = json_result(&fixture.ok(&["env", "--json"]));
    let loaded = &env["data"]["env"];
    let session = loaded["STACK_SESSION"].as_str().expect("a session").to_string();
    assert_eq!((loaded["API_URL"].as_str(), loaded["DB_URL"].as_str()), (Some(api.as_str()), Some(db.as_str())));

    let other = fixture.root.join("other");
    fs::create_dir(&other).unwrap();
    fs::copy(fixture.app().join("stack.toml"), other.join("stack.toml")).unwrap();
    let out = fixture.command_at(&other, &["compile"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let caller = [("API_URL", api.as_str()), ("DB_URL", db.as_str()), ("STACK_SESSION", session.as_str()), ("STACK_UNVERIFIED", "")];
    let out = fixture.command_at(&other, &["--json", "run", "none"]).envs(caller).output().unwrap();
    let result = json_result(&out);
    assert_eq!(result["data"]["exit_code"], 0, "{result}");
    let seen = printed(result["data"]["stdout"].as_str().unwrap());
    for var in ["API_URL", "DB_URL"] {
        assert!(seen[var].contains(UNVERIFIED), "{var}: {seen:?}");
        assert!(!seen[var].contains("127.0.0.1"), "{var}: {seen:?}");
    }
    assert_eq!(seen["STACK_SESSION"], "ABSENT", "{seen:?}");
    assert_eq!(seen["STACK_UNVERIFIED"], "db,api", "{seen:?}");
    fixture.assert_untouched();
}

/// A `stack run` started while another command holds the project lock; killed if the test
/// fails before it finishes.
struct Queued(Option<std::process::Child>);

impl Queued {
    fn start(mut command: Command) -> Self {
        let child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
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

/// The requirement is read from the compile that plans the task, under the project lock: a
/// `services` list edited while the run waits for that lock decides.
fn a_services_list_edited_while_the_run_waits_for_the_lock_decides(runtime: Runtime) {
    let fixture = Fixture::new(runtime, &format!("[bundle]\nname='test'\n[services.web]\nrun='''{}'''\n", sleeper("web")), "[tasks.t]\nrun='touch ran'\n");
    let app = fixture.app().canonicalize().unwrap();
    let edit = |services: &str| format!("[[use]]\nbundle='path:../bundle'\n[tasks.t]\nrun='touch ran'\n{services}");
    for (services, runs) in [("services = []\n", true), ("services = ['web']\n", false)] {
        fs::write(app.join("stack.toml"), edit(if runs { "" } else { "services = []\n" })).unwrap();
        fixture.ok(&["compile"]);
        let _ = fs::remove_file(app.join("ran"));
        let held = stack::state::project_lock(&fixture.state(), &app).unwrap();
        let queued = Queued::start(fixture.command(&["--json", "run", "t"]));
        fs::write(app.join("stack.toml"), edit(services)).unwrap();
        drop(held);
        let result = json_result(&queued.finish());
        if runs {
            assert_eq!(result["data"]["exit_code"], 0, "{services}: {result}");
            assert!(app.join("ran").exists(), "{services}");
        } else {
            assert_eq!(result["error"]["code"], "service_unavailable", "{services}: {result}");
            assert!(!app.join("ran").exists(), "{services}");
        }
    }
    fixture.assert_untouched();
}

/// A task's secret grant cannot replace the withheld endpoint of a service it does not
/// require: fnox's removal of the Postgres variables is refused and reported, and the grant
/// still reaches the task. Natively fnox and the `db` service's PostgreSQL are pinned and
/// served (the server never starts: the task requires no service).
fn a_secret_grant_never_replaces_a_withheld_endpoint_of_an_unrequired_service(runtime: Runtime) {
    let root_project = "[tools]\nfnox = \"1.39.0\"\n[services.db]\npreset = 'postgres'\nversion = '17'\n\
                        [tasks.t]\nrun = 'env | sort'\nservices = []\nsecrets = ['DEPLOY_KEY']\n";
    let top = format!("postgresql-17.11-{}", native::platform());
    let postgres = Payload { bytes: native::tar_gz(&[(&format!("{top}/bin/postgres"), "#!/bin/sh\nexit 1\n")]), ..Payload::tar_gz("postgres", "") };
    let tools = vec![
        Tool::catalog("fnox", "1.39.0", Payload::tar_gz("fnox", FAKE_FNOX)),
        Tool::service("db", "postgres", "17.11", postgres)
            .requested("17")
            .published(&format!("https://github.com/usharma123/stack-binaries/releases/download/postgres-17.11/{top}.tar.gz"), 1),
    ];
    let fixture = Fixture::with_tools(runtime, "[bundle]\nname='test'\n", root_project, tools);
    if !fixture.native() {
        let root = fixture.root.as_path();
        let install = root.join("installs/fnox/1.39.0");
        write_exe(&install.join("bin/fnox"), FAKE_FNOX);
        let rows = json!([{ "version": "1.39.0", "install_path": install, "installed": true, "active": true }]);
        fs::write(root.join("ls.json"), rows.to_string()).unwrap();
        let path = format!("{}:{}:{}", install.join("bin").display(), root.join("bin").display(), std::env::var("PATH").unwrap());
        fs::write(root.join("env.json"), json!({ "PATH": path }).to_string()).unwrap();
        fixture.ok(&["compile"]);
    }
    fixture.ok(&["install"]);

    let caller = [("DATABASE_URL", "postgresql://u@127.0.0.1:5432/db")];
    // The default path poisons the caller's URL; natively the variable is the one Stack renders
    // for the service, poisoned on the service's port.
    let database_url = if fixture.native() {
        let port = json_result(&fixture.ok(&["inspect", "--json"]))["data"]["ports"]["db"].as_u64().unwrap();
        format!("postgresql://postgres@{UNVERIFIED}:{port}/")
    } else {
        format!("postgresql://u@{UNVERIFIED}:5432/")
    };
    let cli = json_result(&fixture.command(&["--json", "run", "t"]).envs(caller).output().unwrap());
    let mcp = fixture.mcp(&[("stack_run", json!({ "task": "t" }))], &caller).remove(0);
    for (route, result) in [("cli", &cli), ("mcp", &mcp)] {
        let data = &result["data"];
        assert_eq!(data["exit_code"], 0, "{route}: {result}");
        assert_eq!(data["secrets"], json!(["DEPLOY_KEY"]), "{route}: {result}");
        let stdout = data["stdout"].as_str().unwrap();
        assert!(stdout.contains("\nDEPLOY_KEY=[redacted:DEPLOY_KEY]\n"), "{route}: {stdout}");
        assert!(stdout.contains(&format!("\nPGHOST={UNVERIFIED}\n")), "{route}: {stdout}");
        // `env | sort` may print it first.
        assert!(format!("\n{stdout}").contains(&format!("\nDATABASE_URL={database_url}")), "{route}: {stdout}");
        assert!(stdout.contains("\nSTACK_UNVERIFIED=db\n"), "{route}: {stdout}");
        let warnings: Vec<&str> = data["warnings"].as_array().unwrap().iter().map(|w| w.as_str().unwrap()).collect();
        for name in ["PGHOST", "DATABASE_URL"] {
            assert!(warnings.contains(&format!("fnox asked to remove {name}; kept").as_str()), "{route} {name}: {warnings:?}");
        }
    }
}

const PRINT_ALL: &str = r#"env | grep -E '^(NATS_|API_|DB_|OTHER_|STACK_UNVERIFIED=)' | sort"#;

/// Every variable the renderer gives an unverified service is withheld: a preset's further
/// port (NATS monitoring), and a name the renderer spells with `_` for `.` (`api.v2` gets
/// `API_V2_URL`) even when the project points that variable at another port. Natively the NATS
/// variables are the ones Stack renders, and the preset's tool is pinned and served.
fn an_unverified_service_keeps_no_endpoint_named_after_it_or_on_any_port_it_owns(runtime: Runtime) {
    let nats = vec![Tool::service("bus", "nats-server", "2.11.0", Payload::tar_gz("nats-server", "#!/bin/sh\nexec sleep 600\n"))];
    let fixture = Fixture::with_tools(
        runtime,
        &format!("[bundle]\nname='test'\n[services.bus]\npreset='nats'\n[services.'api.v2']\nrun='''{}'''\n[tasks.t]\nrun='''{PRINT_ALL}'''\nservices=[]\n", sleeper("api")),
        "",
        nats,
    );
    let inspect = json_result(&fixture.ok(&["inspect", "--json"]));
    let bus = inspect["data"]["ports"]["bus"].as_u64().unwrap();
    let monitor = inspect["data"]["secondary_ports"]["bus.monitor"].as_u64().unwrap_or_else(|| panic!("{inspect}"));
    // A project override to a port that is not the service's.
    let mut env = vec![("API_V2_URL", "http://127.0.0.1:29999/".to_string())];
    if !fixture.native() {
        env.extend([
            ("NATS_URL", format!("nats://127.0.0.1:{bus}")),
            ("NATS_MONITOR_PORT", monitor.to_string()),
            ("NATS_MONITORING_URL", format!("http://127.0.0.1:{monitor}")),
        ]);
    }
    fixture.set_env(&env);
    let cli = json_result(&fixture.command(&["--json", "run", "t"]).output().unwrap());
    let mcp = fixture.mcp(&[("stack_run", json!({ "task": "t" }))], &[]).remove(0);
    for (route, result) in [("cli", &cli), ("mcp", &mcp)] {
        assert_eq!(result["data"]["exit_code"], 0, "{route}: {result}");
        let seen = printed(result["data"]["stdout"].as_str().unwrap());
        assert_eq!(seen["NATS_URL"], format!("nats://{UNVERIFIED}:{bus}"), "{route}: {seen:?}");
        assert_eq!(seen["NATS_MONITORING_URL"], format!("http://{UNVERIFIED}:{monitor}/"), "{route}: {seen:?}");
        assert!(!seen.contains_key("NATS_MONITOR_PORT"), "{route}: a port is removed: {seen:?}");
        assert_eq!(seen["API_V2_URL"], format!("http://{UNVERIFIED}:29999/"), "{route}: {seen:?}");
    }
    fixture.assert_untouched();
}

/// A value names a port only as a whole number: `db` on 2412 down does not withhold `api` on
/// 24123, and a keyword DSN's `port=2412` is withheld with `db`. Natively the two URLs are the
/// ones Stack renders, and the ports are 2416 and 24167: the two variants run at once.
fn a_port_is_matched_only_as_a_whole_number(runtime: Runtime) {
    let (db_port, api_port) = if runtime.is_native() { (2416, 24167) } else { (2412, 24123) };
    let fixture = Fixture::new(
        runtime,
        "[bundle]\nname='test'\n",
        &format!(
            "[services.db]\nrun='''{}'''\nport={db_port}\n[services.api]\nrun='''{}'''\nport={api_port}\n[tasks.t]\nrun='''{PRINT_ALL}'''\nservices=['api']\n",
            sleeper("db"),
            sleeper("api"),
        ),
    );
    let (api, db) = (fixture.url(api_port), fixture.url(db_port));
    let mut env = vec![("OTHER_DSN", format!("host=127.0.0.1 port={db_port} dbname=app"))];
    if !fixture.native() {
        env.extend([("API_URL", api.clone()), ("DB_URL", db.clone())]);
    }
    fixture.set_env(&env);
    let mut listeners = fixture.up(&["db", "api"]);
    drop(listeners.remove("db"));
    let (seen, _) = fixture.run_everywhere("t", &[]);
    assert_eq!(seen["API_URL"], api, "{seen:?}");
    assert_eq!(seen["DB_URL"], poisoned(&db), "{seen:?}");
    assert!(seen.get("OTHER_DSN").is_none_or(|v| !v.contains("127.0.0.1")), "{seen:?}");
    assert_eq!(seen["STACK_UNVERIFIED"], "db");
    fixture.assert_untouched();
}
