//! `run --up <task>` starts the services its task needs and leaves the others as they are.

use super::*;
use std::collections::BTreeMap;
use std::net::TcpListener;
use std::time::{Duration, Instant};

const LISTEN: &str = r#"exec "$REVIEW_PYTHON" -c 'import os,socket,time
while os.path.exists("hold"): time.sleep(.05)
s=socket.socket()
s.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1)
s.bind(("127.0.0.1",int(os.environ["PORT"])))
s.listen(100)
time.sleep(300)'"#;

/// `db` with `api` depending on it, `other` and `broken` on their own, and a task for each.
fn services() -> String {
    let mut manifest = String::from("[tasks.none]\nrun='true'\nservices=[]\n");
    for (name, more) in [("db", ""), ("api", "depends_on=['db']\n"), ("other", "")] {
        manifest += &format!("[services.{name}]\nrun='''{LISTEN}'''\n{more}[tasks.{name}]\nrun='echo \"$STACK_UNVERIFIED\"'\nservices=['{name}']\n");
    }
    manifest + "[services.broken]\nrun='exit 4'\n[tasks.broken]\nrun='true'\nservices=['broken']\n"
}

fn checkout(manifest: &str) -> (Fixture, PathBuf) {
    let f = Fixture::with_presets(manifest);
    let at = f.repo();
    f.compile(&at);
    (f, at)
}

fn run(f: &Fixture, at: &Path, args: &[&str]) -> Value {
    result(&f.command(at, &["--json", "run", "--up"]).args(args).output().unwrap())
}

fn run_error(f: &Fixture, at: &Path, task: &str) -> Value {
    result(&f.command(at, &["--json", "run", task]).output().unwrap())["error"]["code"].clone()
}

/// The recorded process of each service.
fn pids(f: &Fixture, at: &Path) -> BTreeMap<String, u64> {
    let status = f.json(at, &["status"]);
    let services = status["data"]["session"]["services"].as_object().cloned().unwrap_or_default();
    services.into_iter().filter_map(|(name, r)| Some((name, r["pid"].as_u64()?))).collect()
}

fn reason(f: &Fixture, at: &Path, service: &str) -> Value {
    let status = f.json(at, &["status"]);
    status["data"]["checks"].as_array().unwrap().iter().find(|c| c["service"] == service).unwrap()["reason_code"].clone()
}

fn until(done: impl Fn() -> bool) {
    let limit = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < limit);
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn stop(pid: u64) {
    assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGTERM) }, 0);
    until(|| !stack::state::pid_alive(pid as u32));
}

fn listening(f: &Fixture, at: &Path, service: &str) {
    let port = f.ok(at, &["inspect"])["ports"][service].as_u64().unwrap() as u16;
    until(|| std::net::TcpStream::connect(("127.0.0.1", port)).is_ok());
}

#[test]
fn run_up_starts_what_the_task_needs_past_a_broken_service_and_a_taken_port() {
    let (f, at) = checkout(&services());
    let ports = f.ok(&at, &["inspect"])["ports"].clone();
    let taken = TcpListener::bind(("127.0.0.1", ports["other"].as_u64().unwrap() as u16)).unwrap();
    assert!(run(&f, &at, &["none"])["data"].get("prepared").is_none());
    assert!(pids(&f, &at).is_empty());

    let first = run(&f, &at, &["api"]);
    assert_eq!(first["data"]["stdout"], "other,broken\n", "{first}");
    let started = pids(&f, &at);
    assert_eq!(started.keys().collect::<Vec<_>>(), ["api", "db"]);
    assert!(run(&f, &at, &["api"])["data"].get("prepared").is_none());
    assert_eq!(reason(&f, &at, "other"), "not_launched");
    drop(taken);

    let mcp = native::mcp_session(f.command(&at, &["mcp"]), &at, &[("stack_run", json!({ "up": true, "task": "other" }))]);
    assert_eq!(mcp[0]["data"]["exit_code"], 0, "{mcp:?}");
    let grown = pids(&f, &at);
    assert_eq!(grown.keys().collect::<Vec<_>>(), ["api", "db", "other"]);
    assert!(started.iter().all(|(name, pid)| grown[name] == *pid), "{started:?} {grown:?}");
    f.ok(&at, &["down"]);
}

/// The check `restart` makes of a dependency it leaves running.
#[test]
fn a_dependent_never_restarts_against_a_dependency_that_did_not_verify() {
    let (f, at) = checkout(&services());
    for task in ["api", "other"] {
        assert_eq!(run(&f, &at, &[task])["data"]["exit_code"], 0);
    }
    let before = pids(&f, &at);
    stop(before["api"]);
    stop(before["db"]);
    fs::write(at.join("hold"), "").unwrap();
    assert_eq!(run(&f, &at, &["--timeout", "2s", "db"])["ok"], false);
    assert_eq!(run(&f, &at, &["other"])["data"]["exit_code"], 0);
    fs::remove_file(at.join("hold")).unwrap();
    listening(&f, &at, "db");
    let refused = f.json(&at, &["restart", "api"]);
    assert_eq!(refused["error"]["code"], "dependency_not_ready", "{refused}");
    f.ok(&at, &["down"]);
}

/// An init task without a `services` list requires every service.
#[test]
fn run_up_starts_everything_for_an_init_task_that_lists_no_services() {
    let manifest = two_services().replacen("services = [\"db\"]", "", 1).replacen("run = 'D=", "run = 'case \"$REDIS_URL\" in *unverified*) exit 66;; esac; D=", 1)
        + "[tasks.one]\nrun='true'\nservices=['db']\n";
    let (f, at) = checkout(&manifest);
    let one = run(&f, &at, &["one"]);
    assert_eq!(one["data"]["exit_code"], 0, "{one}");
    assert_eq!(pids(&f, &at).keys().collect::<Vec<_>>(), ["cache", "db"]);
    f.ok(&at, &["down"]);
}

/// The first task to need a service leaves the data plain `up` would have.
#[test]
fn run_up_runs_init_in_the_order_the_manifest_declares_services() {
    let manifest = two_services().replace("version = \"8\"\n", "version = \"8\"\ninit = ['warm']\n") + r#"
[tasks.warm]
run='D=$(psql "$DATABASE_URL" -Atc "show data_directory"); C=$(redis-cli -u "$REDIS_URL" config get dir | tail -1); cat "$D/applied" > "$C/warmed"'
services=['db','cache']
[tasks.read]
run='C=$(redis-cli -u "$REDIS_URL" config get dir | tail -1); cat "$C/warmed"'
services=['cache']
"#;
    let (f, at) = checkout(&manifest);
    let read = run(&f, &at, &["read"]);
    assert_eq!(read["data"]["stdout"], "migrate\nseed\n", "{read}");
    f.ok(&at, &["down"]);
}

/// Stack 0.2.0 and earlier take a session with their digest of the configuration, and not
/// `launching`, as started and verified whole.
#[test]
fn an_older_stack_finds_a_session_current_only_once_every_service_verified() {
    let manifest = services().replace("[services.broken]\nrun='exit 4'\n[tasks.broken]\nrun='true'\nservices=['broken']\n", "");
    let (f, at) = checkout(&manifest);
    let recorded = || {
        let session = f.json(&at, &["status"])["data"]["session"].clone();
        assert_ne!(session["launching"], true);
        session["config_digest"].clone()
    };
    f.ok(&at, &["up"]);
    let whole = recorded();
    f.ok(&at, &["down"]);
    assert_eq!(run(&f, &at, &["db"])["data"]["exit_code"], 0);
    assert_ne!(recorded(), whole);
    f.ok(&at, &["restart", "db"]);
    assert_ne!(recorded(), whole);
    f.ok(&at, &["up"]);
    assert_eq!(recorded(), whole);
    let before = pids(&f, &at);

    fs::write(at.join("hold"), "").unwrap();
    stop(before["other"]);
    assert_eq!(run(&f, &at, &["--timeout", "1s", "other"])["error"]["code"], "timed_out");
    assert_ne!(recorded(), whole);
    assert_eq!(f.json(&at, &["restart", "other", "--timeout", "1s"])["error"]["code"], "session_stale");
    assert_eq!(run(&f, &at, &["db"])["data"]["exit_code"], 0);
    assert_ne!(recorded(), whole);
    fs::remove_file(at.join("hold")).unwrap();
    f.ok(&at, &["up"]);
    assert_eq!(recorded(), whole);
    let after = pids(&f, &at);
    assert_eq!((after["db"], after["api"]), (before["db"], before["api"]));
    f.ok(&at, &["down"]);
}

#[test]
fn restart_never_leaves_a_live_dependent_that_did_not_verify_on_the_old_process() {
    let (f, at) = checkout(&services().replace("depends_on=['db']\n", "depends_on=['db']\nready_cmd='test ! -f unready'\n"));
    assert_eq!(run(&f, &at, &["api"])["data"]["exit_code"], 0);
    let before = pids(&f, &at);
    stop(before["api"]);
    fs::write(at.join("unready"), "").unwrap();
    assert_eq!(run(&f, &at, &["--timeout", "2s", "api"])["error"]["code"], "timed_out");
    fs::remove_file(at.join("unready")).unwrap();
    listening(&f, &at, "api");
    let refused = f.json(&at, &["restart", "db"]);
    assert_eq!(refused["error"]["code"], "session_stale", "{refused}");
    assert_eq!(run(&f, &at, &["api"])["data"]["exit_code"], 0);
    assert_eq!(f.ok(&at, &["restart", "db"])["restarted"], json!(["db", "api"]));
    let after = pids(&f, &at);
    assert!(after["db"] != before["db"] && after["api"] != before["api"], "{before:?} {after:?}");
    f.ok(&at, &["down"]);
}

/// An init task can require a service nothing depends on, and other services' init waits.
#[test]
fn run_up_starts_what_init_requires_and_runs_only_the_init_of_what_the_task_needs() {
    let manifest = two_services().replacen("services = [\"db\"]", "services = [\"db\", \"cache\"]", 1).replace("version = \"8\"\n", "version = \"8\"\ninit = [\"warm\"]\n")
        + "[tasks.warm]\nrun = 'echo warm >> warms'\nservices = ['cache']\n[tasks.cache]\nrun = 'true'\nservices = ['cache']\n[tasks.db]\nrun = 'true'\nservices = ['db']\n";
    let (f, at) = checkout(&manifest);
    assert_eq!(run(&f, &at, &["cache"])["data"]["exit_code"], 0);
    assert!(f.tasks_log().is_empty() && !f.data_dir(&at).exists());
    let cache = pids(&f, &at)["cache"];
    f.ok(&at, &["down", "--purge"]);
    f.compile(&at);
    let db = run(&f, &at, &["db"]);
    assert_eq!(db["data"]["exit_code"], 0, "{db}");
    assert_eq!(f.applied(&at), "migrate\nseed\n");
    assert!(pids(&f, &at)["cache"] != cache);
    f.ok(&at, &["down"]);
}

#[test]
fn recovering_a_dead_dependency_restarts_its_running_dependent() {
    let (f, at) = checkout(&services());
    assert_eq!(run(&f, &at, &["api"])["data"]["exit_code"], 0);
    let before = pids(&f, &at);
    stop(before["db"]);
    assert_eq!(run(&f, &at, &["db"])["data"]["exit_code"], 0);
    let after = pids(&f, &at);
    assert!(after["db"] != before["db"] && after["api"] != before["api"], "{before:?} {after:?}");
    assert_eq!(run(&f, &at, &["api"])["data"].get("prepared"), None);
    f.ok(&at, &["down"]);
}

#[test]
fn a_replacement_that_never_verified_stays_unverified_after_another_task_starts() {
    let (f, at) = checkout(&services());
    for task in ["db", "other"] {
        assert_eq!(run(&f, &at, &[task])["data"]["exit_code"], 0);
    }
    fs::write(at.join("hold"), "").unwrap();
    assert_eq!(f.json(&at, &["restart", "db", "--timeout", "1s"])["error"]["code"], "timed_out");
    assert_eq!(run(&f, &at, &["other"])["data"]["exit_code"], 0);
    fs::remove_file(at.join("hold")).unwrap();
    listening(&f, &at, "db");
    assert_eq!(reason(&f, &at, "db"), "launch_incomplete");
    assert_eq!(run_error(&f, &at, "db"), "service_unavailable");
    assert_eq!(run(&f, &at, &["db"])["data"]["exit_code"], 0);
    f.ok(&at, &["down"]);
}

#[test]
fn a_failed_unrelated_launch_leaves_restart_and_snapshots_of_the_database_working() {
    let (f, at) = checkout(&format!("{STACK}\n[services.broken]\nrun='exit 4'\n[tasks.broken]\nrun='true'\nservices=['broken']\n[tasks.read]\nrun='true'\nservices=['db']\n"));
    assert_eq!(run(&f, &at, &["broken"])["error"]["code"], "start_failed");
    assert_eq!(run(&f, &at, &["read"])["data"]["exit_code"], 0);
    assert_eq!(f.ok(&at, &["restart", "db"])["restarted"], json!(["db"]));
    f.ok(&at, &["snapshot", "save", "base", "--service", "db"]);
    fs::write(f.data_dir(&at).join("applied"), "edited\n").unwrap();
    f.ok(&at, &["snapshot", "restore", "base"]);
    assert_eq!(f.applied(&at), "migrate\nseed\n");
    assert_eq!(reason(&f, &at, "broken"), "not_running");
    assert_eq!(run(&f, &at, &["read"])["data"].get("prepared"), None);
    f.ok(&at, &["down"]);
}

#[test]
fn a_changed_configuration_restarts_what_was_running_and_nothing_else() {
    let manifest = services();
    let (f, at) = checkout(&manifest);
    for task in ["api", "broken"] {
        run(&f, &at, &[task]);
    }
    assert_eq!(run(&f, &at, &["db"])["data"]["exit_code"], 0);
    let first = pids(&f, &at);
    f.rewrite_stack(&at, &format!("{manifest}[env]\nMODE='changed'\n"));
    f.compile(&at);
    assert_eq!(reason(&f, &at, "db"), "config_changed");
    assert_eq!(run_error(&f, &at, "db"), "service_unavailable");
    let changed = run(&f, &at, &["db"]);
    assert_eq!(changed["data"]["stdout"], "other,broken\n", "{changed}");
    let second = pids(&f, &at);
    assert_eq!(second.keys().collect::<Vec<_>>(), ["api", "db"]);
    assert!(second.iter().all(|(name, pid)| first[name] != *pid), "{first:?} {second:?}");
    assert_eq!(reason(&f, &at, "broken"), "not_launched");
    f.ok(&at, &["down"]);
}

#[test]
fn restart_takes_only_services_the_session_verified() {
    let (f, at) = checkout(&services());
    assert_eq!(run(&f, &at, &["db"])["data"]["exit_code"], 0);
    let before = pids(&f, &at);
    let refused = f.json(&at, &["restart", "api"]);
    assert_eq!(refused["error"]["code"], "session_stale", "{refused}");
    assert_eq!(pids(&f, &at), before);
    assert_eq!(f.ok(&at, &["restart"])["restarted"], json!(["db"]));
    f.ok(&at, &["down"]);
}

#[test]
fn a_setup_that_failed_in_a_restart_blocks_neither_restart_nor_restore_of_the_database() {
    let (f, at) = checkout(&format!("{STACK}\n[services.worker]\nsetup='test ! -f fail'\nrun='''{LISTEN}'''\n[tasks.read]\nrun='true'\nservices=['db']\n"));
    f.ok(&at, &["up"]);
    f.ok(&at, &["snapshot", "save", "base", "--service", "db"]);
    fs::write(f.data_dir(&at).join("applied"), "local\n").unwrap();
    fs::write(at.join("fail"), "").unwrap();
    let failed = f.json(&at, &["restart", "worker"]);
    let read = run(&f, &at, &["read"]);
    let restarted = f.json(&at, &["restart", "db", "--timeout", "10s"]);
    let restored = f.json(&at, &["snapshot", "restore", "base"]);
    let applied = f.applied(&at);
    f.ok(&at, &["down"]);
    assert_eq!(failed["error"]["code"], "setup_failed");
    assert_eq!(read["data"]["exit_code"], 0, "{read}");
    assert_eq!(restarted["ok"], true, "{restarted}");
    assert_eq!(restored["ok"], true, "{restored}");
    assert_eq!(applied, "migrate\nseed\n");
}

/// While `api` does not declare `db` it holds a socket whose peer is closed instead of connecting to
/// it: the two start together then, and `api` answers `lost` until it is started again after `db`.
#[test]
fn restoring_a_dependency_never_reuses_a_connection_to_the_replaced_service() {
    let manifest = r#"
[services.db]
run='''exec "$REVIEW_PYTHON" -c 'import os,socket
s=socket.socket()
s.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1)
s.bind(("127.0.0.1",int(os.environ["PORT"])))
s.listen()
clients=[]
while True:
    c,_=s.accept()
    clients.append(c)
' '''
[services.api]
depends_on=['db']
run='''exec "$REVIEW_PYTHON" -c 'import os,socket,select
db=socket.create_connection(("127.0.0.1",int(os.environ["DB_PORT"])))
s=socket.socket()
s.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1)
s.bind(("127.0.0.1",int(os.environ["PORT"])))
s.listen()
while True:
    c,_=s.accept()
    try: c.sendall(b"lost" if select.select([db],[],[],0)[0] else b"connected")
    except OSError: pass
    c.close()
' '''
[tasks.request]
services=['api']
run='''"$REVIEW_PYTHON" -c 'import os,socket
s=socket.create_connection(("127.0.0.1",int(os.environ["API_PORT"])))
print(s.recv(64).decode())
' '''
[tasks.db_only]
services=['db']
run='true'
"#;
    let (f, at) = checkout(manifest);
    f.ok(&at, &["up"]);
    let before = pids(&f, &at);
    let first = run(&f, &at, &["request"]);
    let independent = manifest
        .replace("depends_on=['db']", "")
        .replace(r#"socket.create_connection(("127.0.0.1",int(os.environ["DB_PORT"])))"#, "socket.socketpair()[0]");
    f.rewrite_stack(&at, &independent);
    f.compile(&at);
    assert_eq!(f.json(&at, &["restart", "db"])["error"]["code"], "session_stale");
    stop(before["db"]);
    let recovered = run(&f, &at, &["db_only"]);
    f.rewrite_stack(&at, manifest);
    f.compile(&at);
    let after = pids(&f, &at);
    let status = f.json(&at, &["status"]);
    let request = run(&f, &at, &["request"]);
    f.ok(&at, &["down"]);
    assert_eq!(first["data"]["stdout"], "connected\n");
    assert_eq!(recovered["data"]["exit_code"], 0, "{recovered}");
    assert_eq!(request["data"]["stdout"], "connected\n", "{before:?} {after:?} healthy={} result={request}", status["data"]["healthy"]);
}
