#![cfg(unix)]
//! Parallel safety and leases: GC that never waits on another checkout, `gc --dry-run`, the
//! structured lease, and fewer round-trips, in a native sandbox.

use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[path = "support/native.rs"]
mod native;
#[path = "support/python.rs"]
mod python;

use native::{Payload, Runtime, Sandbox, Tool};

/// The supervisor as stack reaches it without a project, as in tests/runtime.rs: answers from
/// files the test controls, and "stops" a daemon by killing the PID it was told it tracks.
const PITCHFORK: &str = r#"#!/bin/sh
echo "$PITCHFORK_STATE_DIR $*" >>"$REVIEW_FIXTURE/pitchfork.log"
# `pf-supervisor`, when it exists, is a running supervisor: the PID it holds, if any, is its
# process, which `supervisor stop` ends.
case "$1" in
  status)
    if test "$3" = global/pitchfork; then
      pid=$(cat "$REVIEW_FIXTURE/pf-supervisor" 2>/dev/null)
      if test -n "$pid"; then echo "{\"id\":\"global/pitchfork\",\"status\":\"running\",\"pid\":$pid}"; exit 0; fi
      echo "Error: Daemon $3 not found" >&2; exit 1
    fi
    # `pf-status/<id>.json`, when a test gives one, is what Pitchfork says about that daemon.
    if test -f "$REVIEW_FIXTURE/pf-status/$3.json"; then cat "$REVIEW_FIXTURE/pf-status/$3.json"; exit 0; fi
    if test -f "$REVIEW_FIXTURE/pf-status.json"; then cat "$REVIEW_FIXTURE/pf-status.json"; exit 0; fi
    echo "Error: Daemon $3 not found" >&2; exit 1 ;;
  list)
    # With `pf-list-gate`, the next list is answered only once `release-list` exists (at most
    # 30 seconds), after `list-ready` says it was asked: a caller held right after it looked.
    if mv "$REVIEW_FIXTURE/pf-list-gate" "$REVIEW_FIXTURE/pf-list-gated" 2>/dev/null; then
      touch "$REVIEW_FIXTURE/list-ready"; n=0
      while ! test -f "$REVIEW_FIXTURE/release-list" && test $n -lt 600; do sleep 0.05; n=$((n + 1)); done
    fi
    if test -f "$REVIEW_FIXTURE/pf-list.json"; then cat "$REVIEW_FIXTURE/pf-list.json"; else echo '[]'; fi ;;
  supervisor)
    case "$2" in
      status) test -f "$REVIEW_FIXTURE/pf-supervisor" ;;
      stop)
        if test -f "$REVIEW_FIXTURE/pf-fail-supervisor-stop"; then echo 'cannot stop the supervisor' >&2; exit 1; fi
        pid=$(cat "$REVIEW_FIXTURE/pf-supervisor" 2>/dev/null); test -n "$pid" && kill "$pid"
        rm -f "$REVIEW_FIXTURE/pf-supervisor"
        # With `supervisor-owns-services`, a supervisor takes the services it runs with it: those
        # a request that reached this state directory started (see the fake mise).
        if test -f "$REVIEW_FIXTURE/supervisor-owns-services" && test -f "$REVIEW_FIXTURE/supervised-by.log"; then
          while read -r state service; do
            if test "$state" = "$PITCHFORK_STATE_DIR"; then kill "$service" 2>/dev/null; fi
          done <"$REVIEW_FIXTURE/supervised-by.log"
        fi
        true ;;
    esac ;;
  stop)
    if test -f "$REVIEW_FIXTURE/pf-fail-stop"; then echo 'cannot stop' >&2; exit 1; fi
    kill "$(cat "$REVIEW_FIXTURE/pf-tracked-pid")" ;;
esac
"#;

/// jq 1.8.2: served from loopback and pinned in the lock.
fn jq() -> Tool {
    Tool::catalog("jq", "1.8.2", Payload::tar_gz("jq", "#!/bin/sh\n"))
}

/// `bundle/` and `app/` in a [`Sandbox`], with the fake Pitchfork only where a legacy session
/// names it (see [`Fixture::pitchfork`]).
struct Fixture {
    sandbox: Sandbox,
    root: PathBuf,
}

impl Fixture {
    fn new(runtime: Runtime) -> Self {
        Self::with_bundle(runtime, "[bundle]\nname='test'\n")
    }

    fn with_bundle(runtime: Runtime, bundle: &str) -> Self {
        Self::with_tools(runtime, bundle, Vec::new())
    }

    /// [`Fixture::with_bundle`], with `tools` served and pinned in stack.lock before the first
    /// compile, so it reaches no network.
    fn with_tools(_: Runtime, bundle: &str, tools: Vec<Tool>) -> Self {
        let sandbox = Sandbox::serving(tools);
        let root = sandbox.work().to_path_buf();
        for name in ["bin", "bundle", "app"] {
            fs::create_dir_all(root.join(name)).unwrap();
        }
        fs::write(root.join("bundle/bundle.toml"), bundle).unwrap();
        fs::write(root.join("app/stack.toml"), format!("{}[[use]]\nbundle='path:../bundle'\n", native::lock_table())).unwrap();
        if !sandbox.tools().is_empty() {
            sandbox.write_lock(&root.join("app"));
        }
        write_exe(&root.join("fake-pitchfork/pitchfork"), PITCHFORK);
        let fixture = Self { sandbox, root };
        fixture.ok(&["compile"]);
        fixture
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    /// The fake Pitchfork a legacy session names: outside `bin`, where the failing sentinel
    /// stands for any Pitchfork Stack would look up.
    fn pitchfork(&self) -> PathBuf {
        self.path("fake-pitchfork/pitchfork")
    }

    /// What the failing provider sentinels logged: nothing, unless a provider ran.
    fn provider_calls(&self) -> String {
        self.sandbox.sentinel_log()
    }

    /// Another checkout using the same bundle, compiled.
    fn add_project(&self, name: &str) -> PathBuf {
        let dir = self.path(name);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("stack.toml"), "[[use]]\nbundle='path:../bundle'\n").unwrap();
        self.ok_at(&dir, &["compile"]);
        dir
    }

    fn command(&self, args: &[&str]) -> Command {
        self.command_at(&self.path("app"), args)
    }

    fn command_at(&self, dir: &Path, args: &[&str]) -> Command {
        let mut command = self.sandbox.command_at(dir, args);
        // `lsof`, which names a port's listener, is in /usr/sbin on macOS: a caller's PATH has it.
        command.env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", self.sandbox.bin().display())).env("REVIEW_PYTHON", python::python());
        command
    }

    fn ok(&self, args: &[&str]) -> Output {
        self.ok_at(&self.path("app"), args)
    }

    fn ok_at(&self, dir: &Path, args: &[&str]) -> Output {
        let out = self.command_at(dir, args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {} {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        out
    }

    fn json(&self, args: &[&str]) -> Value {
        json_result(&self.command(args).output().unwrap())
    }

    fn index_files(&self) -> Vec<PathBuf> {
        fs::read_dir(self.path("state/sessions")).map_or(Vec::new(), |d| d.map(|e| e.unwrap().path()).collect())
    }

    /// Tool calls to one `stack mcp`, each given this fixture's app as `dir` (unless it names
    /// one); the `structuredContent` of each.
    fn mcp(&self, calls: &[(&str, Value)]) -> Vec<Value> {
        let mut input = json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{}}).to_string();
        input.push('\n');
        for (i, (name, args)) in calls.iter().enumerate() {
            let mut args = args.clone();
            if args.get("dir").is_none() {
                args["dir"] = json!(self.path("app"));
            }
            input.push_str(&format!("{}\n", json!({"jsonrpc":"2.0","id":i + 1,"method":"tools/call","params":{"name":name,"arguments":args}})));
        }
        let mut child = self.command(&["mcp"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        use std::io::Write;
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "MCP server failed: {}", String::from_utf8_lossy(&out.stderr));
        let responses: Vec<Value> = String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        (1..=calls.len()).map(|id| responses.iter().find(|r| r["id"] == id).unwrap()["result"]["structuredContent"].clone()).collect()
    }

    /// Rewrite every copy of the session record.
    fn edit_session(&self, edit: impl Fn(&mut Value)) {
        let mut paths = self.index_files();
        paths.push(self.path("app/.stack/session.json"));
        for path in paths.into_iter().filter(|p| p.exists()) {
            let mut session: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            edit(&mut session);
            fs::write(&path, session.to_string()).unwrap();
        }
    }

    /// Machine-wide gc, run from outside any project.
    fn gc(&self, extra: &[&str]) -> (bool, Value) {
        let mut args = vec!["gc", "--json"];
        args.extend_from_slice(extra);
        let out = self.command_at(&self.root, &args).output().unwrap();
        (out.status.success(), serde_json::from_slice(&out.stdout).unwrap_or(Value::Null))
    }

    /// The sessions a `gc --json` result reclaimed: `data` is `{"reclaimed": [...], "store":
    /// {...}}`, the store pass beside the sessions.
    fn reclaimed(&self, result: &Value) -> Value {
        assert!(result["data"]["store"].is_object(), "{result}");
        result["data"]["reclaimed"].clone()
    }
}

impl Drop for Fixture {
    /// No provider ran and nothing of Stack 0.1's provider files was written.
    fn drop(&mut self) {
        if !thread::panicking() {
            self.sandbox.assert_untouched();
        }
    }
}

fn write_exe(path: &Path, script: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn json_result(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)))
}

fn gc_step(up: &Value) -> Value {
    up["data"]["steps"].as_array().unwrap().iter().find(|s| s["step"] == "gc").cloned().unwrap()
}

both_runtimes! {
    up_skips_another_checkouts_busy_expired_session_instead_of_waiting_for_it,
    a_gc_problem_is_a_warning_of_up_never_its_failure,
    standalone_gc_never_locks_a_session_that_is_not_a_candidate,
    gc_dry_run_reports_what_would_be_reclaimed_and_changes_nothing,
    stop_orphans_never_signals_a_retired_supervisors_service_even_when_every_recorded_fact_matches,
    stop_orphans_never_stops_a_service_whose_supervisor_reports_another_pid,
    status_renews_a_lease_and_status_and_up_report_it_structured,
    renew_sets_the_ttl_and_a_session_without_a_lease_says_how_to_give_it_one,
    owner_pid_can_name_the_nearest_ancestor_by_command_name,
    exec_up_starts_the_stack_only_when_needed_and_keeps_the_lease,
    exec_up_and_run_up_never_start_a_session_that_lives_forever,
    exec_install_installs_missing_pins_instead_of_failing,
    up_reassign_ports_moves_a_port_another_program_holds_and_leaves_the_program_alone,
    a_repeated_up_skips_the_install_only_while_every_pin_is_installed,
    commands_in_one_checkout_plan_side_by_side_and_every_one_is_recorded_then_released,
    a_command_waits_while_a_lifecycle_command_holds_the_project_and_plans_beside_others,
}

// ---- gc inside up ------------------------------------------------------------------------

fn up_skips_another_checkouts_busy_expired_session_instead_of_waiting_for_it(runtime: Runtime) {
    let fixture = Fixture::new(runtime);
    let other = fixture.add_project("other");
    fixture.ok_at(&other, &["up", "--ttl", "1s"]);
    thread::sleep(Duration::from_millis(2100));
    // Another command (a long `up`, say) holds the other checkout's lock throughout.
    let held = stack::state::project_lock(&fixture.path("state"), &other.canonicalize().unwrap()).unwrap();

    let started = Instant::now();
    let up = fixture.json(&["up", "--json", "--timeout", "20s"]);
    assert_eq!(up["ok"], true, "{up}");
    assert!(started.elapsed() < Duration::from_secs(10), "up waited for another checkout: {:?}", started.elapsed());
    let gc = gc_step(&up);
    assert_eq!(gc["status"], "ok", "{gc}");
    assert_eq!(gc["detail"]["skipped"][0]["project"], json!(other.canonicalize().unwrap()), "{gc}");
    assert_eq!(gc["detail"]["skipped"][0]["skipped"], "busy");
    assert!(gc["detail"]["skipped"][0]["reason"].as_str().unwrap().contains("lease expired"), "{gc}");
    assert_eq!(fixture.index_files().len(), 2, "the busy session was not touched");

    drop(held);
    let up = fixture.json(&["up", "--json"]);
    assert_eq!(up["data"]["reaped"][0]["project"], json!(other.canonicalize().unwrap()), "{up}");
    assert!(gc_step(&up).get("detail").is_none(), "a routine gc step stays compact: {up}");
    assert_eq!(fixture.index_files().len(), 1);
}

fn a_gc_problem_is_a_warning_of_up_never_its_failure(runtime: Runtime) {
    let fixture = Fixture::new(runtime);
    fs::create_dir_all(fixture.path("state/sessions")).unwrap();
    fs::write(fixture.path("state/sessions/broken.json"), "not json").unwrap();

    let up = fixture.json(&["up", "--json"]);
    assert_eq!(up["ok"], true, "{up}");
    let gc = gc_step(&up);
    assert_eq!(gc["status"], "warning", "{gc}");
    assert!(gc["detail"]["warnings"][0].as_str().unwrap().contains("broken.json"), "{gc}");
    assert!(up["data"]["warnings"].as_array().unwrap().iter().any(|w| w.as_str().unwrap().starts_with("gc: ")), "{up}");
    // The standalone collector still reports it, as a checkout it left alone.
    let (ok, result) = fixture.gc(&[]);
    assert!(!ok && result["error"]["code"] == "gc_incomplete", "{result}");
    assert_eq!(result["error"]["details"][0]["reason"], "session record unreadable", "{result}");
}

fn standalone_gc_never_locks_a_session_that_is_not_a_candidate(runtime: Runtime) {
    let fixture = Fixture::new(runtime);
    let other = fixture.add_project("other");
    fixture.ok_at(&other, &["up"]);
    let held = stack::state::project_lock(&fixture.path("state"), &other.canonicalize().unwrap()).unwrap();
    let mut child = fixture.command_at(&fixture.root, &["gc", "--json"]).stdout(Stdio::piped()).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "gc waited for the lock of a session it had no reason to reclaim");
        thread::sleep(Duration::from_millis(20));
    }
    let out = child.wait_with_output().unwrap();
    assert_eq!(fixture.reclaimed(&json_result(&out)), json!([]));
    drop(held);
}

// ---- gc --dry-run ------------------------------------------------------------------------

fn gc_dry_run_reports_what_would_be_reclaimed_and_changes_nothing(runtime: Runtime) {
    let fixture = Fixture::new(runtime);
    fixture.ok(&["up", "--ttl", "1s"]);
    fixture.edit_session(|s| s["services"] = json!({ "worker": { "port": 41234, "pid": 999_999, "identity": "liveness", "verified_at": 0, "provider_id": "app-x/worker" } }));
    // A deleted checkout with no session left: a port reservation and a data directory.
    let gone = fixture.add_project("gone");
    let gone = gone.canonicalize().unwrap();
    // Where it was, as `up` records it with each record (its device and mount).
    let at = serde_json::to_value(stack::checkout::Recorded::of(&gone)).unwrap();
    let with_at = |mut record: Value| {
        record.as_object_mut().unwrap().extend(at.as_object().unwrap().clone());
        record
    };
    // A checkout an earlier Stack recorded, with nothing of where it was: never shown deleted.
    let legacy = fixture.add_project("legacy").canonicalize().unwrap();
    let mut ports: Value = serde_json::from_slice(&fs::read(fixture.path("state/ports.json")).unwrap()).unwrap();
    ports["reservations"].as_array_mut().unwrap().push(with_at(json!({ "port": 41999, "project": gone, "service": "db" })));
    ports["reservations"].as_array_mut().unwrap().push(json!({ "port": 41998, "project": legacy, "service": "db" }));
    fs::write(fixture.path("state/ports.json"), ports.to_string()).unwrap();
    let data_dir = fixture.path("mise-state/daemons/x/data/db");
    fs::write(fixture.path("state/data.json"), json!({ "entries": [with_at(json!({ "project": gone, "service": "db", "dir": data_dir, "checkout": "token" }))] }).to_string()).unwrap();
    fs::remove_dir_all(&gone).unwrap();
    fs::remove_dir_all(&legacy).unwrap();
    thread::sleep(Duration::from_millis(2100));
    let state_files = || -> Vec<(PathBuf, Vec<u8>)> {
        let mut files: Vec<PathBuf> = fixture.index_files();
        files.extend([fixture.path("state/ports.json"), fixture.path("state/data.json"), fixture.path("app/.stack/session.json")]);
        files.into_iter().map(|p| (p.clone(), fs::read(&p).unwrap())).collect()
    };
    let before = state_files();

    let (ok, result) = fixture.gc(&["--dry-run"]);
    assert!(ok, "{result}");
    let data = &result["data"];
    assert_eq!(data["dry_run"], true);
    let planned = &data["would_reclaim"][0];
    assert_eq!(planned["project"], json!(fixture.path("app").canonicalize().unwrap()));
    assert_eq!(planned["action"], "stop");
    assert!(planned["reason"].as_str().unwrap().contains("lease expired"), "{planned}");
    assert!(planned["session"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(planned["services"][0], json!({ "service": "worker", "port": 41234, "pid": 999_999, "pid_alive": false, "provider_id": "app-x/worker" }));
    let deleted = data["deleted_checkouts"].as_array().unwrap().iter().find(|d| d["project"] == json!(gone)).cloned().unwrap_or_else(|| panic!("{data}"));
    assert!(deleted["ports"].as_array().unwrap().contains(&json!({ "service": "db", "port": 41999 })), "{deleted}");
    assert_eq!(deleted["data"], json!([{ "service": "db", "dir": data_dir, "action": "report" }]));
    assert!(deleted.get("after_session").is_none(), "{deleted}");
    assert!(data["deleted_checkouts"].as_array().unwrap().iter().all(|d| d["project"] != json!(legacy)), "{data}");
    let unavailable = data["unavailable"].as_array().unwrap().iter().find(|u| u["project"] == json!(legacy)).cloned().unwrap_or_else(|| panic!("{data}"));
    assert!(unavailable["reason"].as_str().unwrap().contains("recorded no filesystem"), "{unavailable}");
    // With --reclaim-data, what it would remove.
    let (ok, result) = fixture.gc(&["--dry-run", "--reclaim-data"]);
    assert!(ok, "{result}");
    let deleted = result["data"]["deleted_checkouts"].as_array().unwrap().iter().find(|d| d["project"] == json!(gone)).cloned().unwrap();
    assert_eq!(deleted["data"][0]["action"], "remove_if_safe", "{deleted}");
    assert_eq!(before, state_files(), "a dry run changed a record");
    let log = fixture.provider_calls();
    assert!(!log.contains("daemons stop"), "{log}");
    assert!(!fixture.path("pitchfork.log").exists(), "a dry run asked the supervisor");

    let out = fixture.command_at(&fixture.root, &["gc", "--dry-run"]).output().unwrap();
    let human = String::from_utf8_lossy(&out.stdout);
    assert!(human.contains("would stop") && human.contains("port 41999 would be released"), "{human}");
    let (ok, result) = fixture.gc(&["--dry-run", "--watch"]);
    assert!(!ok && result["error"]["code"] == "usage", "{result}");
    let results = fixture.mcp(&[("stack_gc", json!({ "dry_run": true, "dir": null }))]);
    assert_eq!(results[0]["data"]["would_reclaim"][0]["action"], "stop", "{}", results[0]);
    assert_eq!(before, state_files(), "a dry run over MCP changed a record");
}

// ---- gc --stop-orphans -------------------------------------------------------------------

const WEB: &str = "[bundle]\nname='test'\n[services.web]\nrun='true'\n";
/// A service command for Stack's supervisor that listens on `$PORT` until stopped.
const LISTEN: &str = r#"exec "$REVIEW_PYTHON" -c 'import os,socket,time; s=socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind(("127.0.0.1", int(os.environ["PORT"]))); s.listen(); time.sleep(600)'"#;
/// [`WEB`], listening.
fn listening_web() -> String {
    WEB.replace("run='true'", &format!("run='''{LISTEN}'''"))
}
const WEB_ID: &str = "app-0123456789abcdef/web";

/// A detached process standing in for a supervised service, killed when dropped.
struct Detached(u32);

impl Detached {
    fn spawn() -> Self {
        let out = Command::new("sh").args(["-c", "sleep 300 >/dev/null 2>&1 & echo $!"]).output().unwrap();
        Self(String::from_utf8_lossy(&out.stdout).trim().parse().unwrap())
    }

    fn alive(&self) -> bool {
        Command::new("kill").args(["-0", &self.0.to_string()]).stderr(Stdio::null()).status().unwrap().success()
    }
}

impl Drop for Detached {
    fn drop(&mut self) {
        let _ = Command::new("kill").arg(self.0.to_string()).stderr(Stdio::null()).status();
    }
}

struct Running {
    service: Detached,
    port: u16,
    /// Holds the service's port while the test runs.
    _listener: std::net::TcpListener,
}

impl Fixture {
    /// A session of one service as Stack 0.1.23 left it under Pitchfork (the fake `pitchfork`
    /// in `bin/`): a native `up` of a listening service gives the record its digests and
    /// directory identity and is stopped, then the record is rewritten to name a detached
    /// process as the service, Pitchfork as its supervisor and `WEB_ID` as its id, and the
    /// service's port is held by a listener of the test's.
    fn start_web(&self) -> Running {
        let inspect = json_result(&self.ok(&["inspect", "--json"]));
        let port = inspect["data"]["ports"]["web"].as_u64().unwrap() as u16;
        fs::write(self.path("bundle/bundle.toml"), listening_web()).unwrap();
        self.ok(&["compile"]);
        self.ok(&["up"]);
        let index = fs::read_dir(self.path("state/sessions")).unwrap().next().unwrap().unwrap().path();
        let mut session: Value = serde_json::from_slice(&fs::read(&index).unwrap()).unwrap();
        self.ok(&["down"]);
        let service = Detached::spawn();
        session["provider"] = json!({ "pitchfork": self.pitchfork(), "state_dir": self.path("pfs") });
        session["services"]["web"]["pid"] = json!(service.0);
        session["services"]["web"]["provider_id"] = json!(WEB_ID);
        for path in [index, self.path("app/.stack/session.json")] {
            fs::write(path, session.to_string()).unwrap();
        }
        let listener = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
        Running { service, port, _listener: listener }
    }

    /// What the supervisor says it tracks under the recorded id, and what `stop` kills.
    fn supervisor_tracks(&self, pid: u32, port: u16) {
        fs::write(self.path("pf-status.json"), json!({ "id": WEB_ID, "status": "running", "pid": pid, "active_port": port }).to_string()).unwrap();
        fs::write(self.path("pf-tracked-pid"), pid.to_string()).unwrap();
    }

    fn pitchfork_log(&self) -> String {
        fs::read_to_string(self.path("pitchfork.log")).unwrap_or_default()
    }

    /// Rewrite the index record of a checkout whose directory is gone.
    fn edit_index(&self, edit: impl Fn(&mut Value)) {
        for path in self.index_files() {
            let mut session: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            edit(&mut session);
            fs::write(&path, session.to_string()).unwrap();
        }
    }
}

/// A deleted checkout's session from Stack 0.1.23, its service alive and every recorded fact
/// matching it (start time, the pid its Pitchfork tracks, the port): `gc`, with or without
/// `--stop-orphans` (a no-op since 0.2.0), never asks the retired supervisor, never signals the
/// service and keeps the record, offering the command to inspect it.
fn stop_orphans_never_signals_a_retired_supervisors_service_even_when_every_recorded_fact_matches(runtime: Runtime) {
    let fixture = Fixture::with_bundle(runtime, WEB);
    let running = fixture.start_web();
    let pid = running.service.0;
    let started = stack::procinfo::process(pid).and_then(|p| p.started_unix_ms()).expect("start time readable");
    fixture.supervisor_tracks(pid, running.port);
    fixture.edit_index(|s| s["services"]["web"]["started_at_ms"] = json!(started));
    fs::remove_dir_all(fixture.path("app")).unwrap();
    for args in [&[][..], &["--stop-orphans"]] {
        let (ok, result) = fixture.gc(args);
        assert!(!ok && result["error"]["code"] == "gc_incomplete", "{args:?}: {result}");
        let service = &result["error"]["details"][0]["services"][0];
        let error = service["error"].as_str().unwrap_or_else(|| panic!("{args:?}: {result}"));
        assert!(error.contains("retired supervisor") && error.contains("not signalled"), "{args:?}: {error}");
        assert_eq!(service["recovery"]["recorded_pid"], pid, "{args:?}: {result}");
        assert!(service["recovery"]["inspect"].is_string(), "{args:?}: {result}");
        assert!(running.service.alive(), "{args:?}: signalled");
        assert!(fixture.pitchfork_log().is_empty(), "{args:?}: the retired supervisor was asked: {}", fixture.pitchfork_log());
        assert!(!fixture.index_files().is_empty(), "{args:?}: the record was dropped");
    }
}

fn stop_orphans_never_stops_a_service_whose_supervisor_reports_another_pid(runtime: Runtime) {
    let fixture = Fixture::with_bundle(runtime, WEB);
    let running = fixture.start_web();
    let other = Detached::spawn();
    fixture.supervisor_tracks(other.0, running.port);
    fs::remove_dir_all(fixture.path("app")).unwrap();
    let (ok, result) = fixture.gc(&["--stop-orphans"]);
    assert!(!ok && result["error"]["code"] == "gc_incomplete", "{result}");
    assert!(running.service.alive() && other.alive());
    assert!(!fixture.pitchfork_log().contains(" stop "));
    let (ok, result) = fixture.gc(&["--dry-run", "--stop-orphans"]);
    assert!(!ok && result["error"]["code"] == "usage", "{result}");
    let results = fixture.mcp(&[("stack_gc", json!({ "dry_run": true, "stop_orphans": true, "dir": null }))]);
    assert_eq!(results[0]["error"]["code"], "usage", "{}", results[0]);
}

// ---- leases ------------------------------------------------------------------------------

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

fn status_renews_a_lease_and_status_and_up_report_it_structured(runtime: Runtime) {
    let fixture = Fixture::new(runtime);
    let up = fixture.json(&["up", "--json", "--ttl", "30m"]);
    let lease = &up["data"]["lease"];
    assert_eq!((lease["kind"].as_str(), lease["ttl_secs"].as_u64(), lease["expired"].as_bool()), (Some("ttl"), Some(1800), Some(false)), "{up}");
    assert_eq!(lease["expires_at"].as_u64(), Some(lease["renewed_at"].as_u64().unwrap() + 1800), "{up}");

    // Make the lease look idle for ten minutes, then check: status counts as activity.
    let idle_since = unix_now() - 600;
    fixture.edit_session(|s| s["lease"]["renewed_at"] = json!(idle_since));
    let status = fixture.json(&["status", "--json"]);
    assert_eq!(status["data"]["lease"]["kind"], "ttl", "{status}");
    let renewed = status["data"]["lease"]["renewed_at"].as_u64().unwrap();
    assert!(renewed >= idle_since + 600, "status did not renew: {status}");
    assert_eq!(status["data"]["session"]["lease"]["renewed_at"], renewed);
    let saved: Value = serde_json::from_slice(&fs::read(fixture.path("app/.stack/session.json")).unwrap()).unwrap();
    assert_eq!(saved["lease"]["renewed_at"], renewed);
    let human = String::from_utf8_lossy(&fixture.command(&["status"]).output().unwrap().stdout).into_owned();
    assert!(human.contains("lease: ttl 1800s, "), "{human}");

    // An expired lease is reported, not revived.
    fixture.edit_session(|s| {
        s["lease"]["ttl_secs"] = json!(1);
        s["lease"]["renewed_at"] = json!(1_000);
    });
    let status = fixture.json(&["status", "--json"]);
    assert_eq!(status["data"]["lease"]["expired"], true, "{status}");
    assert_eq!(status["data"]["lease"]["expires_at"], 1_001);
    assert!(status["data"]["lease"]["expired_reason"].as_str().unwrap().contains("lease expired"), "{status}");
    assert!(status["data"]["lease_expired"].is_string());
    assert_eq!(status["data"]["session"]["lease"]["renewed_at"], 1_000);
    let human = String::from_utf8_lossy(&fixture.command(&["status"]).output().unwrap().stdout).into_owned();
    assert!(human.contains("lease: lease expired"), "{human}");

    // No lease: kind none.
    fixture.ok(&["down"]);
    fixture.ok(&["up"]);
    let status = fixture.json(&["status", "--json"]);
    assert_eq!(status["data"]["lease"], json!({ "kind": "none", "renewed_at": 0, "expired": false }), "{status}");
    let results = fixture.mcp(&[("stack_status", json!({}))]);
    assert_eq!(results[0]["data"]["lease"]["kind"], "none", "{}", results[0]);
}

fn renew_sets_the_ttl_and_a_session_without_a_lease_says_how_to_give_it_one(runtime: Runtime) {
    let fixture = Fixture::new(runtime);
    fixture.ok(&["up"]);
    let out = fixture.command(&["renew", "--json"]).output().unwrap();
    let error = &json_result(&out)["error"];
    assert_eq!(error["code"], "no_lease");
    assert!(error["hint"].as_str().unwrap().contains("stack renew --ttl"), "{error}");

    let renewed = json_result(&fixture.ok(&["renew", "--json", "--ttl", "45m"]));
    assert_eq!(renewed["data"]["lease"]["ttl_secs"], 2700, "{renewed}");
    let renewed = json_result(&fixture.ok(&["renew", "--json", "--ttl", "10m"]));
    assert_eq!(renewed["data"]["lease"]["ttl_secs"], 600, "{renewed}");
    let results = fixture.mcp(&[("stack_renew", json!({ "ttl": "2h" })), ("stack_status", json!({}))]);
    assert_eq!(results[0]["data"]["lease"]["ttl_secs"], 7200, "{}", results[0]);
    assert_eq!(results[1]["data"]["lease"]["ttl_secs"], 7200, "{}", results[1]);
    let results = fixture.mcp(&[("stack_renew", json!({ "ttl": "soon" }))]);
    assert_eq!(results[0]["error"]["code"], "usage", "{}", results[0]);
}

fn owner_pid_can_name_the_nearest_ancestor_by_command_name(runtime: Runtime) {
    let fixture = Fixture::new(runtime);
    // This test process is the parent of the stack command it runs.
    let me = stack::procinfo::named(std::process::id()).unwrap();
    let up = fixture.json(&["up", "--json", "--owner-pid", &format!("ancestor:{}", me.comm)]);
    assert_eq!(up["data"]["session"]["lease"]["owner_pid"], std::process::id(), "{up}");
    assert_eq!(up["data"]["lease"]["kind"], "owner_pid");
    assert_eq!(up["data"]["lease"]["owner_alive"], true);
    fixture.ok(&["down"]);

    let calls = fixture.provider_calls().lines().count();
    let out = fixture.command(&["up", "--json", "--owner-pid", "ancestor:no-such-runner"]).output().unwrap();
    let error = &json_result(&out)["error"];
    assert_eq!(error["code"], "owner_not_found", "{error}");
    assert!(error["message"].as_str().unwrap().contains(&format!("{} {}", std::process::id(), me.comm)), "{error}");
    assert!(error["hint"].as_str().unwrap().contains("--ttl"), "{error}");
    assert_eq!(fixture.provider_calls().lines().count(), calls, "lifecycle work ran");
    assert!(!fixture.path("app/.stack/session.json").exists());

    let out = fixture.command(&["up", "--json", "--owner-pid", "abc"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(json_result(&out)["error"]["code"], "usage");

    // Over MCP the server itself is the stack process; its parent is this test.
    let results = fixture.mcp(&[
        ("stack_up", json!({ "owner_ancestor": me.comm })),
        ("stack_up", json!({ "owner_ancestor": "x", "owner_pid": 5 })),
    ]);
    assert_eq!(results[0]["data"]["session"]["lease"]["owner_pid"], std::process::id(), "{}", results[0]);
    assert_eq!(results[1]["error"]["code"], "usage", "{}", results[1]);
    fixture.ok(&["down"]);
}

// ---- fewer round-trips -------------------------------------------------------------------

fn saved_session(fixture: &Fixture) -> Value {
    serde_json::from_slice(&fs::read(fixture.path("app/.stack/session.json")).unwrap()).unwrap()
}

fn exec_up_starts_the_stack_only_when_needed_and_keeps_the_lease(runtime: Runtime) {
    let fixture = Fixture::with_bundle(runtime, "[bundle]\nname='test'\n[tasks.t]\nrun='true'\n");
    let result = json_result(&fixture.ok(&["--json", "exec", "--up", "--ttl", "5m", "--", "true"]));
    assert_eq!(result["data"]["exit_code"], 0);
    assert_eq!(result["data"]["prepared"][0]["step"], "up", "{result}");
    assert!(result["data"]["prepared"][0]["reason"].as_str().unwrap().contains("no session"), "{result}");
    assert_eq!(result["data"]["prepared"][0]["lease"]["ttl_secs"], 300, "{result}");
    let session = saved_session(&fixture);
    assert_eq!(session["lease"]["ttl_secs"], 300);
    let id = session["id"].clone();

    // A healthy session: nothing more runs.
    let result = json_result(&fixture.ok(&["--json", "exec", "--up", "--", "true"]));
    assert!(result["data"].get("prepared").is_none(), "{result}");

    // A configuration change makes the session stale: up runs again, keeping the TTL.
    fs::write(fixture.path("app/stack.toml"), "[[use]]\nbundle='path:../bundle'\n[env]\nMODE='changed'\n").unwrap();
    let result = json_result(&fixture.ok(&["--json", "run", "--up", "t"]));
    assert_eq!(result["data"]["prepared"][0]["step"], "up", "{result}");
    assert!(result["data"]["prepared"][0]["reason"].as_str().unwrap().contains("configuration changed"), "{result}");
    let session = saved_session(&fixture);
    assert_ne!(session["id"], id);
    assert_eq!(session["lease"]["ttl_secs"], 300, "{session}");
    let out = fixture.command(&["exec", "--up", "--", "true"]).output().unwrap();
    assert!(out.status.success() && out.stderr.is_empty(), "{}", String::from_utf8_lossy(&out.stderr));

    // --ttl alone is refused, on both surfaces.
    let out = fixture.command(&["--json", "exec", "--ttl", "5m", "--", "true"]).output().unwrap();
    assert_eq!(json_result(&out)["error"]["code"], "usage");
    let results = fixture.mcp(&[
        ("stack_exec", json!({ "command": ["true"], "ttl": "5m" })),
        ("stack_run", json!({ "task": "t", "ttl": "5m" })),
        ("stack_exec", json!({ "command": ["true"], "up": true })),
    ]);
    assert_eq!(results[0]["error"]["code"], "usage", "{}", results[0]);
    assert!(results[0]["error"]["message"].as_str().unwrap().contains("`ttl` needs `up: true`"), "{}", results[0]);
    assert_eq!(results[1]["error"]["code"], "usage", "{}", results[1]);
    assert_eq!(results[2]["data"]["exit_code"], 0, "{}", results[2]);
    assert!(results[2]["data"].get("prepared").is_none(), "{}", results[2]);

    // Stopped: up runs again over MCP too.
    fixture.ok(&["down"]);
    let results = fixture.mcp(&[("stack_run", json!({ "task": "t", "up": true, "ttl": "1h" }))]);
    assert_eq!(results[0]["data"]["prepared"][0]["step"], "up", "{}", results[0]);
    assert_eq!(saved_session(&fixture)["lease"]["ttl_secs"], 3600);
    fixture.ok(&["down"]);
}

fn exec_up_and_run_up_never_start_a_session_that_lives_forever(runtime: Runtime) {
    let fixture = Fixture::with_bundle(runtime, "[bundle]\nname='test'\n[tasks.t]\nrun='true'\n");
    // No --ttl and no [session] default_ttl: 30 minutes, not a session until `stack down`.
    let result = json_result(&fixture.ok(&["--json", "exec", "--up", "--", "true"]));
    assert_eq!(result["data"]["prepared"][0]["step"], "up", "{result}");
    assert_eq!(result["data"]["prepared"][0]["lease"]["kind"], "ttl", "{result}");
    assert_eq!(result["data"]["prepared"][0]["lease"]["ttl_secs"], 1800, "{result}");
    assert_eq!(saved_session(&fixture)["lease"]["ttl_secs"], 1800);
    fixture.ok(&["down"]);
    let results = fixture.mcp(&[("stack_run", json!({ "task": "t", "up": true }))]);
    assert_eq!(results[0]["data"]["prepared"][0]["lease"]["ttl_secs"], 1800, "{}", results[0]);
    fixture.ok(&["down"]);

    // `stack up` alone still records no lease; a stale session without one gets the default
    // when `run --up` starts it again.
    fixture.ok(&["up"]);
    assert!(saved_session(&fixture).get("lease").is_none_or(Value::is_null), "{}", saved_session(&fixture));
    fs::write(fixture.path("app/stack.toml"), "[[use]]\nbundle='path:../bundle'\n[env]\nMODE='changed'\n").unwrap();
    let result = json_result(&fixture.ok(&["--json", "run", "--up", "t"]));
    assert!(result["data"]["prepared"][0]["reason"].as_str().unwrap().contains("configuration changed"), "{result}");
    assert_eq!(saved_session(&fixture)["lease"]["ttl_secs"], 1800, "{result}");
    fixture.ok(&["down"]);

    // [session] default_ttl: what `up` with no lease named, and `exec --up`, record.
    fs::write(fixture.path("app/stack.toml"), "[[use]]\nbundle='path:../bundle'\n[session]\ndefault_ttl='10m'\n").unwrap();
    let up = json_result(&fixture.ok(&["--json", "up"]));
    assert_eq!((up["data"]["lease"]["kind"].as_str(), up["data"]["lease"]["ttl_secs"].as_u64()), (Some("ttl"), Some(600)), "{up}");
    fixture.ok(&["down"]);
    let up = json_result(&fixture.ok(&["--json", "up", "--ttl", "1h"]));
    assert_eq!(up["data"]["lease"]["ttl_secs"], 3600, "--ttl wins: {up}");
    fixture.ok(&["down"]);
    let pid = std::process::id().to_string();
    let up = json_result(&fixture.ok(&["--json", "up", "--owner-pid", &pid]));
    assert_eq!(up["data"]["lease"]["kind"], "owner_pid", "an owner is a lease; no TTL is added: {up}");
    fixture.ok(&["down"]);
    let result = json_result(&fixture.ok(&["--json", "exec", "--up", "--", "true"]));
    assert_eq!(result["data"]["prepared"][0]["lease"]["ttl_secs"], 600, "{result}");
    let results = fixture.mcp(&[("stack_up", json!({}))]);
    assert_eq!(results[0]["data"]["lease"]["ttl_secs"], 600, "{}", results[0]);
    fixture.ok(&["down"]);

    // An invalid default is refused before anything starts.
    fs::write(fixture.path("app/stack.toml"), "[[use]]\nbundle='path:../bundle'\n[session]\ndefault_ttl='soon'\n").unwrap();
    let out = fixture.command(&["--json", "exec", "--up", "--", "true"]).output().unwrap();
    let error = &json_result(&out)["error"];
    assert_eq!(error["code"], "manifest_invalid", "{error}");
    assert!(error["message"].as_str().unwrap().contains("default_ttl"), "{error}");
}

fn exec_install_installs_missing_pins_instead_of_failing(runtime: Runtime) {
    let fixture = Fixture::with_tools(runtime, "[bundle]\nname='test'\n[tools]\njq='1.8.2'\n", vec![jq()]);
    let out = fixture.command(&["--json", "exec", "--", "true"]).output().unwrap();
    let error = &json_result(&out)["error"];
    assert_eq!(error["code"], "tools_not_installed");
    assert!(error["hint"].as_str().unwrap().contains("--install"), "{error}");

    let result = json_result(&fixture.ok(&["--json", "exec", "--install", "--", "true"]));
    assert_eq!(result["data"]["exit_code"], 0, "{result}");
    assert_eq!(result["data"]["prepared"][0]["step"], "install", "{result}");
    assert_eq!(result["data"]["prepared"][0]["missing"], json!(["jq@1.8.2"]));
    // Installed now: the flag does nothing more.
    let result = json_result(&fixture.ok(&["--json", "exec", "--install", "--", "true"]));
    assert!(result["data"].get("prepared").is_none(), "{result}");
    let results = fixture.mcp(&[("stack_exec", json!({ "command": ["true"], "install": true })), ("stack_run", json!({ "task": "t", "install": true }))]);
    assert_eq!(results[0]["data"]["exit_code"], 0, "{}", results[0]);
    assert_eq!(results[1]["error"]["code"], "usage", "stack_run installs a task's pins itself: {}", results[1]);
}

fn up_reassign_ports_moves_a_port_another_program_holds_and_leaves_the_program_alone(runtime: Runtime) {
    let fixture = Fixture::with_bundle(runtime, WEB);
    // web listens on whatever port it is assigned when it starts, as a real daemon would.
    fs::write(fixture.path("bundle/bundle.toml"), listening_web()).unwrap();
    fixture.ok(&["compile"]);
    let inspect = json_result(&fixture.ok(&["inspect", "--json"]));
    let port = inspect["data"]["ports"]["web"].as_u64().unwrap() as u16;
    let squatter = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();

    // Without the flag: the conflict, whose hint names it.
    let out = fixture.command(&["up", "--json"]).output().unwrap();
    let error = &json_result(&out)["error"];
    assert_eq!(error["code"], "port_conflict", "{error}");
    assert!(error["hint"].as_str().unwrap().contains("stack up --reassign-ports"), "{error}");

    let up = json_result(&fixture.ok(&["up", "--json", "--reassign-ports"]));
    let moved = &up["data"]["reassigned_ports"][0];
    assert_eq!((moved["service"].as_str(), moved["old"].as_u64()), (Some("web"), Some(u64::from(port))), "{up}");
    let new = moved["new"].as_u64().unwrap();
    assert_ne!(new, u64::from(port));
    assert_eq!(up["data"]["checks"][0]["ready"], true, "{up}");
    assert_eq!(up["data"]["checks"][0]["port"], new);
    // The other program still has its port.
    assert!(squatter.local_addr().is_ok());
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_ok());
    assert_eq!(json_result(&fixture.ok(&["inspect", "--json"]))["data"]["ports"]["web"], new);
    // Nothing to move: the flag changes nothing.
    let results = fixture.mcp(&[("stack_up", json!({ "reassign_ports": true }))]);
    assert!(results[0]["data"].get("reassigned_ports").is_none(), "{}", results[0]);
    fixture.ok(&["down"]);
}

fn a_repeated_up_skips_the_install_only_while_every_pin_is_installed(runtime: Runtime) {
    let fixture = Fixture::with_tools(runtime, "[bundle]\nname='test'\n[tools]\njq='1.8.2'\n", vec![jq()]);
    let step = |up: &Value| up["data"]["steps"].as_array().unwrap().iter().find(|s| s["step"] == "install").cloned().unwrap();
    // Installs so far: the downloads served.
    let installs = || fixture.sandbox.served();
    let first = fixture.json(&["up", "--json"]);
    assert_eq!(first["ok"], true, "{first}");
    let after_first = installs();
    assert!(after_first > 0, "the first up installs");
    let second = fixture.json(&["up", "--json"]);
    assert_eq!(second["ok"], true, "{second}");
    let (first, second) = (step(&first), step(&second));
    assert!(first["detail"]["skipped"].is_null(), "the first up installs: {first}");
    // The install has no step to skip: it leases what the store already holds, and `up`
    // reports that routine step without its detail. `stack install` says what it found.
    assert_eq!(second["status"], "ok", "{second}");
    let install = json_result(&fixture.ok(&["install", "--json"]));
    let detail = install["data"]["steps"].as_array().unwrap().iter().find(|s| s["step"] == "install").unwrap()["detail"].clone();
    assert_eq!(detail["installed"], json!([]), "{install}");
    assert!(detail["cached"].as_array().unwrap().iter().any(|c| c.as_str().unwrap().contains("jq")), "it names what it covers: {install}");
    assert_eq!(installs(), after_first, "nothing was downloaded again");

    // The release's store entry removed behind stack's back (sealed read-only, so made writable
    // first): the next up installs it again.
    let entries = fixture.sandbox.entries("jq", "1.8.2");
    assert!(!entries.is_empty(), "the first up installed jq into the store");
    for entry in entries {
        native::walk(&entry, &mut |_| {});
        fs::remove_dir_all(&entry).unwrap();
    }
    let third = fixture.json(&["up", "--json"]);
    assert_eq!(third["ok"], true, "{third}");
    assert!(step(&third)["detail"]["skipped"].is_null(), "{third}");
    assert!(installs() > after_first, "a missing pin installs");
}

/// The commands of the test below, let go when it ends: by writing the file they wait for,
/// and, if it is ending in a failure, by stopping and reaping each one it started.
struct Held {
    release: PathBuf,
    children: Vec<std::process::Child>,
}

impl Drop for Held {
    fn drop(&mut self) {
        let _ = fs::write(&self.release, "");
        if thread::panicking() {
            for child in &mut self.children {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

fn commands_in_one_checkout_plan_side_by_side_and_every_one_is_recorded_then_released(runtime: Runtime) {
    let fixture = Fixture::new(runtime);
    fixture.ok(&["up"]);
    let index = fixture.index_files().pop().unwrap();
    let session = || serde_json::from_str::<Value>(&fs::read_to_string(&index).unwrap()).unwrap();
    // Each command recorded as running: its token and the process that runs it.
    let recorded = || -> BTreeMap<String, u64> {
        session()["active_executions"].as_object().map_or(BTreeMap::new(), |a| a.iter().map(|(token, pid)| (token.clone(), pid.as_u64().unwrap())).collect())
    };

    // Eight commands at once, each alive until the test lets it go: however slowly they start,
    // all are recorded together. What a command runs outlives a command that is stopped, so it
    // ends as well once the test's directory is gone, or after two minutes whatever happens.
    let release = fixture.path("release");
    let wait = r#"i=0; until [ -e "$0" ] || [ ! -d "$1" ] || [ $i -ge 1200 ]; do sleep 0.1; i=$((i+1)); done; [ -e "$0" ]"#;
    let gate = [release.to_str().unwrap(), fixture.path("app").to_str().unwrap()].map(str::to_owned);
    let children: Vec<_> =
        (0..8).map(|_| fixture.command(&["exec", "--", "sh", "-c", wait, &gate[0], &gate[1]]).stdout(Stdio::null()).spawn().unwrap()).collect();
    let started: BTreeSet<u64> = children.iter().map(|child| u64::from(child.id())).collect();
    let mut held = Held { release: release.clone(), children };
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut seen = recorded();
    while seen.len() < 8 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
        seen = recorded();
    }
    assert_eq!(seen.values().copied().collect::<BTreeSet<u64>>(), started, "every running command is recorded in the session, none overwrote another: {seen:?}");
    assert_eq!(seen.len(), 8, "each under its own token: {seen:?}");

    // While they run, a lifecycle command still sees the session as busy.
    let busy = fixture.json(&["up", "--json", "--timeout", "30s"]);
    assert_eq!(busy["error"]["code"], "session_busy", "{busy}");

    fs::write(&release, "").unwrap();
    for child in &mut held.children {
        assert!(child.wait().unwrap().success());
    }
    // Each command removed its own record, or, having waited a second for the lock the others
    // were taking in turn, left a completion record for the next lifecycle command instead:
    // one that names this session, this execution and the process that ran it.
    let (id, left) = (session()["id"].clone(), recorded());
    let completed = fixture.path("state/completed").join(index.file_stem().unwrap());
    let finished: Vec<PathBuf> = left.keys().map(|token| completed.join(format!("{token}.json"))).collect();
    for ((token, pid), path) in left.iter().zip(&finished) {
        assert_eq!(seen.get(token), Some(pid), "{token} is still recorded as it was while it ran");
        let text = fs::read_to_string(path).unwrap_or_else(|e| panic!("{token} is neither removed nor recorded as finished ({e}), of {left:?}"));
        let record: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("the completion record of {token} is not JSON ({e}): {text}"));
        assert_eq!((&record["session"], &record["token"], &record["pid"]), (&id, &json!(token), &json!(pid)), "the completion record of {token}: {text}");
    }
    // And nothing is left that would keep the next lifecycle command out: it applied every
    // completion record and removed it.
    let up = fixture.json(&["up", "--json"]);
    assert_eq!(up["ok"], true, "{up}");
    assert_eq!(recorded(), BTreeMap::new(), "the next lifecycle command settled every record");
    let unapplied: Vec<&PathBuf> = finished.iter().filter(|path| path.exists()).collect();
    assert!(unapplied.is_empty(), "completion records the next lifecycle command did not apply: {unapplied:?}");
    fixture.ok(&["down"]);
}

fn a_command_waits_while_a_lifecycle_command_holds_the_project_and_plans_beside_others(runtime: Runtime) {
    let fixture = Fixture::new(runtime);
    let (state, root) = (fixture.path("state"), fixture.path("app").canonicalize().unwrap());
    fixture.ok(&["exec", "--", "true"]);
    let exec = || fixture.command(&["exec", "--", "true"]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();

    // Held alone, as `up`, `down` or `compile` hold it: a command waits until it is let go.
    let alone = stack::state::project_lock(&state, &root).unwrap();
    let mut waiting = exec();
    thread::sleep(Duration::from_millis(700));
    assert!(waiting.try_wait().unwrap().is_none(), "exec plans only once the lifecycle command is done");
    drop(alone);
    assert!(waiting.wait().unwrap().success());

    // Shared, as another command planning holds it: a command plans beside it.
    let planning = stack::state::project_lock_shared(&state, &root, true).unwrap();
    let mut beside = exec();
    let deadline = Instant::now() + Duration::from_secs(20);
    while beside.try_wait().unwrap().is_none() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(beside.try_wait().unwrap().is_some_and(|s| s.success()), "exec planned beside another planner");
    // A lifecycle command still waits for it.
    let (sent, got) = std::sync::mpsc::channel();
    let waiter = thread::spawn({
        let (state, root) = (state.clone(), root.clone());
        move || {
            let lock = stack::state::project_lock(&state, &root).unwrap();
            sent.send(()).unwrap();
            drop(lock);
        }
    });
    assert!(got.recv_timeout(Duration::from_millis(300)).is_err(), "the lifecycle lock waits for planners");
    drop(planning);
    got.recv_timeout(Duration::from_secs(10)).unwrap();
    waiter.join().unwrap();
}

