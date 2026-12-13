use super::*;
use crate::mcp::tests::checkout;
use std::io::Read;

fn call(params: &Value, target: Target) -> Value {
    call_at(Profile::Full, &Policy::default(), params, target)
}

/// Input fed line by line from a test, ending when the sender is dropped.
struct Feed {
    lines: mpsc::Receiver<String>,
    pending: Vec<u8>,
}

impl Read for Feed {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pending.is_empty() {
            match self.lines.recv() {
                Ok(line) => self.pending = format!("{line}\n").into_bytes(),
                Err(_) => return Ok(0),
            }
        }
        let n = buf.len().min(self.pending.len());
        buf[..n].copy_from_slice(&self.pending[..n]);
        self.pending.drain(..n);
        Ok(n)
    }
}

/// Output delivered to the test message by message.
struct Sink {
    buffer: Vec<u8>,
    messages: mpsc::Sender<Value>,
}

impl Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.buffer.extend_from_slice(buf);
        while let Some(end) = self.buffer.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.buffer.drain(..=end).collect();
            let _ = self.messages.send(serde_json::from_slice(&line).expect("one JSON message per line"));
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) struct Session {
    input: Option<mpsc::Sender<String>>,
    output: mpsc::Receiver<Value>,
    server: Option<std::thread::JoinHandle<std::io::Result<()>>>,
}

impl Session {
    pub(super) fn start(caller: Caller) -> Self {
        Self::start_with(caller, Profile::Full)
    }

    pub(super) fn start_with(caller: Caller, profile: Profile) -> Self {
        Self::with_policy(caller, profile, Policy::default())
    }

    fn with_policy(caller: Caller, profile: Profile, policy: Policy) -> Self {
        let (input, lines) = mpsc::channel();
        let (messages, output) = mpsc::channel();
        let feed = std::io::BufReader::new(Feed { lines, pending: Vec::new() });
        let server = std::thread::spawn(move || serve_with(feed, Sink { buffer: Vec::new(), messages }, caller, profile, policy));
        Session { input: Some(input), output, server: Some(server) }
    }

    pub(super) fn send(&self, message: Value) {
        self.input.as_ref().unwrap().send(message.to_string()).unwrap();
    }

    pub(super) fn recv(&self) -> Value {
        self.output.recv_timeout(Duration::from_secs(20)).expect("the server answers")
    }

    /// Messages up to and including the response to `id`.
    pub(super) fn until(&self, id: Value) -> Vec<Value> {
        let mut seen = Vec::new();
        loop {
            let message = self.recv();
            let done = message["id"] == id && message.get("method").is_none();
            seen.push(message);
            if done {
                return seen;
            }
        }
    }

    /// Close input and collect what the server still writes before it exits.
    pub(super) fn close(mut self) -> Vec<Value> {
        drop(self.input.take());
        self.server.take().unwrap().join().unwrap().unwrap();
        self.output.try_iter().collect()
    }
}

fn tool_call(id: u64, name: &str, arguments: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": name, "arguments": arguments } })
}

fn initialize(version: &str, capabilities: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": version, "capabilities": capabilities, "clientInfo": { "name": "test", "version": "0" } } })
}

/// A caller that sleeps for `ms` (beside the arguments), or until cancelled, recording when it ran.
fn sleeper(log: Arc<Mutex<Vec<(String, Instant, Instant)>>>) -> Caller {
    Arc::new(move |params: &Value, _: Target| {
        let start = Instant::now();
        // Outside `arguments`, which are checked against the tool's schema.
        let ms = params["ms"].as_u64().unwrap_or(0);
        while start.elapsed() < Duration::from_millis(ms) && !crate::process::cancelled() {
            std::thread::sleep(Duration::from_millis(5));
        }
        let dir = params["arguments"]["dir"].as_str().unwrap_or_default().to_string();
        log.lock().unwrap().push((dir, start, Instant::now()));
        json!({ "slept": ms })
    })
}

#[test]
fn initialize_offers_the_requested_revision_or_the_newest() {
    let session = Session::start(Arc::new(call));
    for (asked, offered) in [("2025-11-25", "2025-11-25"), ("2025-06-18", "2025-06-18"), ("2024-11-05", "2024-11-05"), ("2099-01-01", "2025-11-25")] {
        session.send(initialize(asked, json!({})));
        let result = &session.recv()["result"];
        assert_eq!(result["protocolVersion"], offered, "{result}");
        assert!(result["capabilities"]["tools"].is_object() && result["capabilities"]["resources"].is_object() && result["capabilities"]["logging"].is_object());
        assert_eq!(result["serverInfo"]["name"], "stack");
    }
    session.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    session.send(json!({ "jsonrpc": "2.0", "id": 1, "method": "nope" }));
    let reply = session.recv();
    assert_eq!((reply["id"].clone(), reply["error"]["code"].clone()), (json!(1), json!(-32601)), "the notification got no reply: {reply}");
    session.send(json!({ "jsonrpc": "2.0", "id": 2, "method": "logging/setLevel", "params": { "level": "debug" } }));
    assert_eq!(session.recv()["result"], json!({}));
    session.send(json!({ "jsonrpc": "2.0", "id": 3, "method": "logging/setLevel", "params": { "level": "loud" } }));
    assert_eq!(session.recv()["error"]["code"], -32602);
    session.send(json!({ "jsonrpc": "2.0", "id": 4 }));
    assert_eq!(session.recv()["error"]["code"], -32600);
    session.send(json!(5));
    assert_eq!(session.recv()["error"]["code"], -32600);
    session.input.as_ref().unwrap().send("{not json".into()).unwrap();
    let reply = session.recv();
    assert_eq!((reply["id"].clone(), reply["error"]["code"].clone()), (Value::Null, json!(-32700)));
    assert!(session.close().is_empty());
}

#[test]
fn the_guide_is_a_resource() {
    let session = Session::start(Arc::new(call));
    session.send(json!({ "jsonrpc": "2.0", "id": 1, "method": "resources/list" }));
    let listed = session.recv();
    assert_eq!(listed["result"]["resources"][0]["uri"], GUIDE_URI, "{listed}");
    session.send(json!({ "jsonrpc": "2.0", "id": 2, "method": "resources/read", "params": { "uri": GUIDE_URI } }));
    let text = session.recv()["result"]["contents"][0]["text"].as_str().unwrap().to_string();
    assert!(text.starts_with("# Coding agents"), "{text}");
    assert!(text.contains("stack://guide"), "the guide names itself");
    session.send(json!({ "jsonrpc": "2.0", "id": 3, "method": "resources/read", "params": { "uri": "stack://nope" } }));
    assert_eq!(session.recv()["error"]["code"], -32002);
    session.close();
}

#[test]
fn batches_are_answered_together_only_in_the_revision_that_has_them() {
    let session = Session::start(Arc::new(call));
    session.send(initialize("2025-06-18", json!({})));
    session.recv();
    session.send(json!([{ "jsonrpc": "2.0", "id": 1, "method": "ping" }]));
    assert_eq!(session.recv()["error"]["code"], -32600);
    session.send(initialize("2025-03-26", json!({})));
    session.recv();
    session.send(json!([
        { "jsonrpc": "2.0", "id": 1, "method": "ping" },
        { "jsonrpc": "2.0", "method": "notifications/initialized" },
        { "jsonrpc": "2.0", "id": 2, "method": "tools/list" },
        { "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "stack_down", "arguments": {} } },
    ]));
    let batch = session.recv();
    let ids: BTreeSet<u64> = batch.as_array().unwrap().iter().map(|r| r["id"].as_u64().unwrap()).collect();
    assert_eq!(ids, [1, 2, 3].into());
    session.send(json!([]));
    assert_eq!(session.recv()["error"]["code"], -32600);
    session.close();
}

#[test]
fn a_client_whose_roots_fail_is_warned_that_calls_must_pass_dir() {
    let session = Session::start(Arc::new(call));
    session.send(initialize("2025-06-18", json!({ "roots": {} })));
    session.recv();
    session.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    let ask = session.recv();
    session.send(json!({ "jsonrpc": "2.0", "id": ask["id"], "error": { "code": -32601, "message": "no roots here" } }));
    session.send(json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }));
    let seen = session.until(json!(1));
    let warning = seen.iter().find(|m| m["method"] == "notifications/message").expect("a warning about roots");
    assert_eq!(warning["params"]["level"], "warning");
    assert!(warning["params"]["data"]["message"].as_str().unwrap().contains("calls must pass `dir`"), "{warning}");
    session.close();
}

#[test]
fn ping_is_answered_while_a_call_runs() {
    let log = Arc::default();
    let session = Session::start(sleeper(Arc::clone(&log)));
    session.send(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "stack_status", "arguments": { "dir": "/" }, "ms": 1500 } }));
    session.send(json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }));
    let first = session.recv();
    assert_eq!((first["id"].clone(), first["result"].clone()), (json!(2), json!({})), "ping waited for the call: {first}");
    assert_eq!(session.recv()["result"]["slept"], 1500);
    session.close();
}

#[test]
fn calls_on_one_checkout_take_turns_and_others_run_alongside() {
    let (a, b) = (checkout(), checkout());
    let (a, b) = (a.path().canonicalize().unwrap(), b.path().canonicalize().unwrap());
    let log: Arc<Mutex<Vec<(String, Instant, Instant)>>> = Arc::default();
    let session = Session::start(sleeper(Arc::clone(&log)));
    for (id, dir) in [(1, &a), (2, &a), (3, &b)] {
        session.send(json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": "stack_status", "arguments": { "dir": dir }, "ms": 400 } }));
    }
    let answered: BTreeSet<u64> = session.close().iter().map(|m| m["id"].as_u64().unwrap()).collect();
    assert_eq!(answered, [1, 2, 3].into());
    let log = log.lock().unwrap();
    let runs = |dir: &PathBuf| log.iter().filter(|(d, _, _)| d == dir.to_str().unwrap()).collect::<Vec<_>>();
    let (in_a, in_b) = (runs(&a), runs(&b));
    assert_eq!((in_a.len(), in_b.len()), (2, 1));
    assert!(in_a[1].1 >= in_a[0].2, "two calls on one checkout overlapped");
    assert!(in_b[0].1 < in_a[0].2, "a call on another checkout waited for the first");
}

#[test]
fn a_cancelled_call_stops_its_command_and_gets_no_response() {
    // The caller runs a command that would sleep for a minute, through the same deadline
    // machinery the lifecycle uses.
    let caller: Caller = Arc::new(|_: &Value, _: Target| {
        let start = Instant::now();
        let ran = crate::process::output(std::process::Command::new("sleep").arg("60"));
        json!({ "elapsed_ms": start.elapsed().as_millis() as u64, "success": ran.is_ok_and(|o| o.status.success()) })
    });
    let session = Session::start(caller);
    session.send(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "stack_status", "arguments": { "dir": "/" }, "_meta": { "progressToken": "p1" } } }));
    let started = session.recv();
    assert_eq!(started["method"], "notifications/progress", "{started}");
    let cancelled_at = Instant::now();
    session.send(json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": 1, "reason": "test" } }));
    session.send(json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }));
    assert_eq!(session.until(json!(2)).last().unwrap()["result"], json!({}));
    let rest = session.close();
    assert!(cancelled_at.elapsed() < Duration::from_secs(10), "the command was not stopped");
    assert!(rest.iter().all(|m| m["id"] != 1), "a cancelled call was answered: {rest:?}");
}

/// S3 regression: when an explicit `notifications/cancelled` discards a `stack_exec` or
/// `stack_run` result whose session cleanup was `unverifiable` or `still_running`, the server
/// must still send no JSON-RPC reply AND emit a bounded best-effort warning. A `confirmed`
/// cleanup emits no warning.
#[test]
fn a_cancelled_call_with_unconfirmed_cleanup_warns_without_replying() {
    let warnings: Arc<Mutex<Vec<String>>> = Arc::default();
    let warnings_sink = Arc::clone(&warnings);
    let (entered_tx, entered_rx) = mpsc::channel();
    let entered_tx = Mutex::new(entered_tx);
    let caller: Caller = Arc::new(move |params: &Value, _: Target| {
        let mode = params["arguments"]["mode"].as_str().unwrap_or("unverifiable");
        let _ = entered_tx.lock().unwrap().send(mode.to_string());
        let deadline = Instant::now() + Duration::from_secs(10);
        while !crate::process::cancelled() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let envelope = match mode {
            "unverifiable" => json!({
                "ok": false,
                "error": {
                    "code": "timed_out",
                    "message": "command did not finish within 600s; cleanup could not be confirmed",
                    "details": [{
                        "timed_out": true,
                        "cleanup": { "status": "unverifiable", "reason": "pidfd_open denied (EPERM)", "pids": [4242] },
                        "reap_error": "wait failed (EINVAL)"
                    }]
                }
            }),
            "still_running" => json!({
                "ok": true,
                "data": {
                    "exit_code": null,
                    "signal": 15,
                    "cleanup": { "status": "still_running", "reason": "cleanup budget elapsed", "pids": [5151] }
                }
            }),
            _ => json!({
                "ok": false,
                "error": {
                    "code": "timed_out",
                    "details": [{
                        "timed_out": true,
                        "cleanup": { "status": "confirmed" }
                    }]
                }
            }),
        };
        json!({
            "content": [{ "type": "text", "text": envelope.to_string() }],
            "structuredContent": envelope,
            "isError": envelope["ok"] == false,
        })
    });

    let (events, received) = mpsc::channel();
    let written: Arc<Mutex<Vec<u8>>> = Arc::default();
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);
    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut server = Server::new(Arc::new(Out(Mutex::new(Box::new(SharedBuf(Arc::clone(&written)))))), caller, events, Profile::Full, Policy::default());
    server.on_cancelled_warning = Some(Arc::new(move |line: &str| {
        warnings_sink.lock().unwrap().push(line.to_string());
    }));

    for (id, mode) in [(1, "unverifiable"), (2, "still_running"), (3, "confirmed")] {
        server.line(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": "stack_exec", "arguments": { "dir": "/", "mode": mode } }
        }).to_string());
        let seen = entered_rx.recv_timeout(Duration::from_secs(5)).expect("worker entered");
        assert_eq!(seen, mode);
        server.line(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": id, "reason": "client cancelled" }
        }).to_string());
        // Drain the single worker's Done event before starting the next.
        match received.recv_timeout(Duration::from_secs(5)).expect("worker finished") {
            Event::Done(p) => server.done(p),
            other => panic!("unexpected event: {:?}", std::mem::discriminant(&other)),
        }
    }
    server.finish(&received);

    let raw_out = String::from_utf8(written.lock().unwrap().clone()).unwrap();
    assert!(raw_out.trim().is_empty(), "cancelled calls must produce no JSON-RPC reply, got: {raw_out:?}");
    let emitted = warnings.lock().unwrap();
    assert_eq!(emitted.len(), 2, "expected warnings only for unverifiable and still_running, got: {emitted:?}");
    assert!(
        emitted[0].contains("cancelled stack_exec")
            && emitted[0].contains("4242")
            && emitted[0].contains("pidfd_open denied")
            && emitted[0].contains("child reap failed (wait failed (EINVAL))"),
        "unexpected unverifiable warning: {:?}",
        emitted[0]
    );
    assert!(
        emitted[1].contains("cancelled stack_exec")
            && emitted[1].contains("5151")
            && emitted[1].contains("last observed running"),
        "unexpected still_running warning: {:?}",
        emitted[1]
    );
}

/// S2 regression: if an explicitly cancelled call retires and is forgotten before an unrelated
/// later provider-overlap signal claims deferred shutdown, the shutdown dispatcher never
/// received this command's report, so the server worker must still emit its warning.
#[cfg(unix)]
#[test]
fn a_cancelled_call_warns_when_later_shutdown_never_owned_its_report() {
    use std::os::unix::process::ExitStatusExt;
    // The cancelled command is a Perl one-liner: without Perl it would only never start.
    let perl = std::process::Command::new("perl").args(["-e", "exit 0"]).stdin(std::process::Stdio::null()).status();
    assert!(perl.as_ref().is_ok_and(std::process::ExitStatus::success), "this fixture needs perl on PATH: {perl:?}");
    let dir = tempfile::tempdir().unwrap();
    let name = "mcp::server::tests::cancelled_call_later_shutdown_child";
    // Output goes to regular files and the wait is bounded here, independently of the
    // child's own watchdog: a stalled call or a descendant holding inherited output cannot
    // hold this test. The budget covers that watchdog plus the deferred shutdown after it.
    let logs = tempfile::tempdir().unwrap();
    let (out_log, err_log) = (logs.path().join("stdout"), logs.path().join("stderr"));
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([name, "--exact", "--ignored", "--test-threads=1", "--nocapture"])
        .env("STACK_TEST_S2_DIR", dir.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::fs::File::create(&out_log).unwrap())
        .stderr(std::fs::File::create(&err_log).unwrap())
        .spawn()
        .unwrap();
    let budget = Instant::now() + Duration::from_secs(120);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() >= budget {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let shown = format!(
        "status: {status:?}\nstdout:\n{}\nstderr:\n{}",
        std::fs::read_to_string(&out_log).unwrap_or_default(),
        std::fs::read_to_string(&err_log).unwrap_or_default()
    );
    let status = status.unwrap_or_else(|| panic!("the fixture child did not end within its budget\n{shown}"));
    // The child ends through the deferred shutdown its second SIGTERM completes, which
    // terminates it with that signal.
    assert_eq!(
        (status.code(), status.signal()),
        (None, Some(libc::SIGTERM)),
        "the fixture child must be terminated by SIGTERM\n{shown}"
    );
    let leader = std::fs::read_to_string(dir.path().join("launched")).unwrap_or_default();
    let leader = leader.trim();
    assert!(!leader.is_empty(), "the cancelled command never started\n{shown}");
    let warnings = std::fs::read_to_string(dir.path().join("warnings.log")).unwrap_or_default();
    let lines: Vec<&str> = warnings.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "cancelled call whose command retired before later deferred shutdown must emit exactly one warning\nwarnings: {warnings:?}\n{shown}"
    );
    assert!(
        lines[0].contains("cancelled stack_exec") && lines[0].contains(&format!("[{leader}]")),
        "the warning must name the cancelled command's own unconfirmed cleanup (leader {leader})\nwarnings: {warnings:?}\n{shown}"
    );
}

#[cfg(unix)]
#[test]
#[ignore = "run by a_cancelled_call_warns_when_later_shutdown_never_owned_its_report"]
fn cancelled_call_later_shutdown_child() {
    let Some(dir) = std::env::var_os("STACK_TEST_S2_DIR").map(PathBuf::from) else { return };
    let warnings_file = dir.join("warnings.log");
    // One watchdog bounds every gate below, the worker's included, so a slow start cannot
    // spend the time a later gate needs.
    let watchdog = Instant::now() + Duration::from_secs(60);
    let left = move || watchdog.saturating_duration_since(Instant::now());
    let launched = dir.join("launched");
    // The cancelled command runs only while `hold` exists, and writes `ended` whenever it
    // ends by itself. Removing `hold` (here on any failure, and by the parent test when it
    // removes this directory) ends the command, so no failure leaves it running.
    let (hold, ended) = (dir.join("hold"), dir.join("ended"));
    std::fs::write(&hold, "").unwrap();
    struct Release(PathBuf);
    impl Drop for Release {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let release = Release(hold.clone());
    let (retired_tx, retired_rx) = mpsc::channel();
    let retired_tx = Mutex::new(Some(retired_tx));
    let (shutdown_claimed_tx, shutdown_claimed_rx) = mpsc::channel();
    let shutdown_claimed_rx = Mutex::new(shutdown_claimed_rx);

    let command_args = [launched.clone(), hold.clone(), ended.clone()];
    let caller: Caller = Arc::new(move |_params: &Value, _: Target| {
        // Run a real command under this call's cancellation scope, so it retires and is
        // forgotten via `forget_settled` before any signal arrives. The process that names
        // itself leader is the one that then waits, which is when the test cancels it,
        // and it starts no other: the warning names the leader alone. Both of its
        // consuming waits fail, so its actual retirement cannot confirm cleanup. Its own
        // lifetime (the 120-second failsafe of its loop) and timeout far outlast the
        // retirement gate below, and however it ends by itself it says so: only
        // cancellation can end it in time and silently.
        let mut cmd = std::process::Command::new("perl");
        cmd.args([
            "-e",
            r#"my ($launched, $hold, $ended) = @ARGV;
                END { open(my $said, ">", $ended) if defined $ended; }
                open(my $out, ">", "$launched.tmp") or die;
                print $out $$;
                close($out) or die;
                rename("$launched.tmp", $launched) or die;
                my $i = 0;
                select(undef, undef, undef, 0.1) while -e $hold && $i++ < 1200;"#,
        ])
        .args(&command_args);
        crate::process::TEST_REAP_ERRORS.lock().unwrap().extend([libc::EINVAL, libc::EINVAL]);
        let captured = crate::process::capture_redacted(&mut cmd, Duration::from_secs(120), 1024, None);
        // No injected error may reach the later, unrelated commands.
        let unused = crate::process::TEST_REAP_ERRORS.lock().unwrap().drain(..).count();
        let result = match captured {
            Ok(out) => {
                let mut data = json!({ "exit_code": out.exit_code, "timed_out": out.timed_out });
                if let Some(signal) = out.signal {
                    data["signal"] = json!(signal);
                }
                if out.timed_out || !out.cleanup.confirmed() {
                    data["cleanup"] = out.cleanup.json();
                }
                if let Some(reap_err) = &out.reap_error {
                    data["reap_error"] = json!(reap_err);
                }
                Ok(data)
            }
            Err(e) => Err(crate::run::exec_failed(std::path::Path::new("perl"), "execute", e)),
        };
        let envelope = crate::contract::Call::new("exec").outcome(result);
        let warns = crate::mcp::cancelled_unconfirmed_warning("stack_exec", &envelope).is_some();
        if let Some(tx) = retired_tx.lock().unwrap().take() {
            let _ = tx.send((unused, warns, envelope.clone()));
        }
        // Wait until an unrelated later provider-overlap SIGTERM has claimed deferred shutdown
        // BEFORE returning the unconfirmed result to `Server::start`.
        shutdown_claimed_rx
            .lock()
            .unwrap()
            .recv_timeout(left())
            .expect("later deferred shutdown did not claim in time");
        json!({
            "content": [{ "type": "text", "text": envelope.to_string() }],
            "structuredContent": envelope,
            "isError": envelope["ok"] == false,
        })
    });

    let (events, received) = mpsc::channel();
    let written: Arc<Mutex<Vec<u8>>> = Arc::default();
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);
    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut server = Server::new(Arc::new(Out(Mutex::new(Box::new(SharedBuf(Arc::clone(&written)))))), caller, events, Profile::Full, Policy::default());
    let warnings_path = warnings_file.clone();
    server.on_cancelled_warning = Some(Arc::new(move |line: &str| {
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&warnings_path).unwrap();
        let _ = writeln!(f, "{}", line.trim_end());
    }));

    server.line(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": "stack_exec", "arguments": { "dir": "/" } }
    }).to_string());
    while !launched.exists() {
        assert!(!left().is_zero(), "the cancelled command never started");
        std::thread::sleep(Duration::from_millis(10));
    }
    server.line(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": { "requestId": 1, "reason": "client cancelled" }
    }).to_string());
    // Cancellation must end the command well before its own 120-second lifetime.
    let Ok((unused, warns, envelope)) = retired_rx.recv_timeout(left().min(Duration::from_secs(10))) else {
        // Let the command end and its call reap it before failing.
        drop(release);
        let reaped = retired_rx.recv_timeout(Duration::from_secs(10)).is_ok();
        panic!("cancellation did not retire the command within 10 s (released since; its call returned: {reaped})");
    };
    // It was cancellation that ended it: the command never ended by itself, and its call
    // reports a command cut short, which its 120-second timeout cannot have done yet.
    assert!(!ended.exists() && hold.exists(), "the command ended by itself, not by cancellation: {envelope}");
    assert_eq!(envelope["data"]["timed_out"], true, "the command's call must report it cut short: {envelope}");
    assert_eq!(unused, 0, "the cancelled command must consume both injected reap errors: {envelope}");
    assert!(warns, "the cancelled command's retirement must leave cleanup unconfirmed: {envelope}");

    // Now start an unrelated overlapping user command (ignoring SIGTERM so deferred shutdown
    // stays active long enough for worker #1 to finish) and provider command, then send SIGTERM.
    let other_ready = dir.join("other_ready");
    let prov_ready = dir.join("prov_ready");
    let other_arg = other_ready.clone();
    let _other_user = std::thread::spawn(move || {
        let mut cmd = std::process::Command::new("sh");
        cmd.args([
            "-c",
            r#"trap '' TERM; echo $$ > "$1.tmp" && mv "$1.tmp" "$1"; exec sleep 30"#,
            "sh",
        ])
        .arg(&other_arg);
        let _ = crate::process::capture_redacted(&mut cmd, Duration::from_secs(30), 1024, None);
    });
    let prov_arg = prov_ready.clone();
    let _provider = std::thread::spawn(move || {
        let _deadline = crate::process::deadline_scope(Some(Instant::now() + Duration::from_secs(30)));
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", r#"echo $$ > "$1.tmp" && mv "$1.tmp" "$1"; exec sleep 30"#, "sh"])
            .arg(&prov_arg);
        let _ = crate::process::output(&mut cmd);
    });
    while (!other_ready.exists() || !prov_ready.exists()) && !left().is_zero() {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(other_ready.exists() && prov_ready.exists(), "overlap commands did not start");

    // Send SIGTERM to trigger deferred shutdown on the later overlapping commands.
    // SAFETY: sending SIGTERM to self in an isolated test child.
    unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
    while !crate::process::deferred_shutdown_claimed_for_test() && !left().is_zero() {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(crate::process::deferred_shutdown_claimed_for_test(), "deferred shutdown was not claimed");

    // Release worker #1 so `Server::start` evaluates its cancelled-warning branch now that an
    // unrelated deferred shutdown is active.
    shutdown_claimed_tx.send(()).unwrap();
    match received.recv_timeout(left()).expect("worker #1 finished") {
        Event::Done(p) => server.done(p),
        other => panic!("unexpected event: {:?}", std::mem::discriminant(&other)),
    }
    // Send a second SIGTERM so the ignoring user command ends promptly without waiting 10s.
    // SAFETY: sending SIGTERM to self in an isolated test child.
    unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
    crate::process::wait_for_deferred_shutdown();
}

#[test]
fn a_pipelined_call_waits_for_init_instead_of_running_in_the_parent_project() {
    for valid in [true, false] {
        pipelined_init(valid);
    }
}

fn nested_project() -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let parent = tmp.path().canonicalize().unwrap();
    let child = parent.join("nested");
    std::fs::create_dir_all(child.join("src")).unwrap();
    std::fs::write(parent.join("stack.toml"), "[tools]\n").unwrap();
    (tmp, child)
}

#[test]
fn cancelling_a_queued_init_keeps_accepted_calls_off_the_parent() {
    let (_tmp, child) = nested_project();
    let gate = Arc::new(Gate::default());
    let wait = gate.caller();
    let session = Session::start(Arc::new(move |params, target| {
        if params["name"] == "stack_ps" { wait(params, target) } else { call(params, target) }
    }));
    for id in 10..10 + MAX_RUNNING as u64 {
        session.send(tool_call(id, "stack_ps", json!({})));
    }
    gate.running(MAX_RUNNING);
    session.send(tool_call(1, "stack_init", json!({"dir": child})));
    session.send(tool_call(2, "stack_inspect", json!({"dir": child.join("src")})));
    session.send(json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 1}}));
    session.send(json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}));
    let ping = session.recv();
    gate.open();
    let replies = session.close();
    assert_eq!(ping["id"], 3);
    assert!(replies.iter().all(|r| r["id"] != 1), "{replies:?}");
    assert!(!child.join("stack.toml").exists());
    let inspect = &replies.iter().find(|r| r["id"] == 2).unwrap()["result"]["structuredContent"];
    assert_eq!(inspect["project"], json!(child), "{inspect}");
    assert_eq!(inspect["error"]["code"], "manifest_missing", "{inspect}");
}

fn pipelined_init(valid: bool) {
    let (_tmp, child) = nested_project();
    let gate = Arc::new(Gate::default());
    let wait = gate.caller();
    let session = Session::start(Arc::new(move |params, target| {
        if params["name"] == "stack_init" {
            wait(params, Ok(None));
        }
        call(params, target)
    }));
    let services = if valid { vec![] } else { vec!["no-such-preset"] };
    session.send(tool_call(1, "stack_init", json!({"dir": child, "services": services})));
    gate.running(1);
    session.send(tool_call(2, "stack_inspect", json!({"dir": child.join("src")})));
    session.send(json!({"jsonrpc":"2.0", "id":3, "method":"ping"}));
    let first = session.recv();
    gate.open();
    let mut replies = session.close();
    replies.push(first);
    let result = |id: u64| &replies.iter().find(|r| r["id"] == id).unwrap()["result"]["structuredContent"];
    assert_eq!(result(1)["ok"], valid, "{replies:?}");
    assert_eq!(result(2)["project"], json!(child), "{replies:?}");
    assert_eq!(result(2)["ok"], valid, "{replies:?}");
    if !valid {
        assert_eq!(result(2)["error"]["code"], "manifest_missing");
    }
}

#[cfg(unix)]
#[test]
fn a_queued_call_stays_with_the_checkout_it_waited_for_when_an_alias_moves() {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (first, second, alias) = (root.join("first"), root.join("second"), root.join("current"));
    for dir in [&first, &second] {
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join("stack.toml"), "").unwrap();
    }
    symlink(&first, &alias).unwrap();

    let gate = Arc::new(Gate::default());
    let wait = gate.caller();
    let session = Session::start(Arc::new(move |params, target| {
        if params["name"] == "stack_status" { wait(params, target) } else { call(params, target) }
    }));
    session.send(tool_call(1, "stack_status", json!({"dir": first})));
    gate.running(1);
    session.send(tool_call(2, "stack_inspect", json!({"dir": alias})));
    // Ping bypasses the waiting queue and confirms the loop accepted the inspect.
    session.send(json!({"jsonrpc":"2.0", "id":3, "method":"ping"}));
    let ping = session.recv();
    std::fs::remove_file(&alias).unwrap();
    symlink(&second, &alias).unwrap();
    gate.open();
    assert_eq!(ping["id"], 3, "{ping}");
    let responses = session.close();
    let reply = responses.iter().find(|r| r["id"] == 2).unwrap();
    assert_eq!(reply["result"]["structuredContent"]["ok"], true, "{reply}");
    assert_eq!(reply["result"]["structuredContent"]["project"], json!(first));
}

#[test]
fn a_call_cancelled_while_waiting_its_turn_never_runs() {
    let dir = tempfile::tempdir().unwrap();
    let log: Arc<Mutex<Vec<(String, Instant, Instant)>>> = Arc::default();
    let session = Session::start(sleeper(Arc::clone(&log)));
    for (id, ms) in [(1, 600), (2, 0), (3, 0)] {
        session.send(json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": "stack_status", "arguments": { "dir": dir.path() }, "ms": ms } }));
    }
    session.send(json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": 2 } }));
    let answered: Vec<u64> = session.close().iter().map(|m| m["id"].as_u64().unwrap()).collect();
    assert_eq!(answered, [1, 3], "the call after the cancelled one still got its turn");
    assert_eq!(log.lock().unwrap().len(), 2);
}

/// A caller that holds every call until opened, counting how many run at once.
#[derive(Default)]
struct Gate {
    /// Open, running now, most ever running, calls run.
    state: Mutex<(bool, usize, usize, usize)>,
    changed: std::sync::Condvar,
}

impl Gate {
    fn caller(self: &Arc<Self>) -> Caller {
        let gate = Arc::clone(self);
        Arc::new(move |params: &Value, _: Target| {
            let mut state = gate.state.lock().unwrap();
            state.1 += 1;
            state.2 = state.2.max(state.1);
            state.3 += 1;
            gate.changed.notify_all();
            while !state.0 && !crate::process::cancelled() {
                state = gate.changed.wait_timeout(state, Duration::from_millis(20)).unwrap().0;
            }
            state.1 -= 1;
            json!({ "ran": params["arguments"] })
        })
    }

    fn open(&self) {
        self.state.lock().unwrap().0 = true;
        self.changed.notify_all();
    }

    /// Wait until `n` calls are running.
    fn running(&self, n: usize) {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut state = self.state.lock().unwrap();
        while state.1 != n {
            assert!(Instant::now() < deadline, "{} running, not {n}", state.1);
            state = self.changed.wait_timeout(state, Duration::from_millis(20)).unwrap().0;
        }
    }

    fn counts(&self) -> (usize, usize) {
        let state = self.state.lock().unwrap();
        (state.2, state.3)
    }
}

/// A call on no checkout (`stack_ps` without `project`), so only the worker bound holds it.
fn anywhere(id: u64) -> String {
    tool_call(id, "stack_ps", json!({})).to_string()
}

#[test]
fn calls_past_the_worker_bound_wait_without_a_thread_and_past_the_waiting_bound_are_refused() {
    let gate = Arc::new(Gate::default());
    let (events, received) = mpsc::channel();
    let (messages, output) = mpsc::channel();
    let out = Arc::new(Out(Mutex::new(Box::new(Sink { buffer: Vec::new(), messages }))));
    let mut server = Server::new(out, gate.caller(), events, Profile::Full, Policy::default());
    let total = (MAX_RUNNING + MAX_WAITING + 1) as u64;
    for id in 1..=total {
        server.line(&anywhere(id));
    }
    // Only the bound got a thread; the rest wait as data, and the one past both is refused.
    gate.running(MAX_RUNNING);
    assert_eq!((server.workers.len(), server.running, server.waiting.len()), (MAX_RUNNING, MAX_RUNNING, MAX_WAITING));
    let refused = output.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!((refused["id"].as_u64(), refused["error"]["code"].as_i64()), (Some(total), Some(BUSY)), "{refused}");
    assert_eq!(refused["error"]["data"]["retryable"], true, "{refused}");
    // A waiting call cancelled never runs and is not answered.
    let cancelled = (MAX_RUNNING + 1) as u64;
    server.line(&json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": cancelled } }).to_string());
    assert_eq!(server.waiting.len(), MAX_WAITING - 1);
    // Input ends; every accepted call still runs, never more at once than the bound.
    gate.open();
    server.finish(&received);
    let answered: Vec<Value> = output.try_iter().collect();
    let ids: BTreeSet<u64> = answered.iter().map(|m| m["id"].as_u64().unwrap()).collect();
    let expected: BTreeSet<u64> = (1..total).filter(|id| *id != cancelled).collect();
    assert_eq!(ids, expected);
    assert!(answered.iter().all(|m| m["result"]["ran"].is_object()), "every accepted call was answered by its result");
    assert_eq!(gate.counts(), (MAX_RUNNING, (total - 2) as usize), "never more than the bound at once, and the cancelled call never ran");
    assert!(server.workers.is_empty() && server.busy.is_empty());
}

/// A server writing to a channel, with a signal the test raises, and the loop's events.
fn signalled_server(caller: Caller) -> (Server, mpsc::Receiver<Event>, mpsc::Receiver<Value>, Arc<std::sync::atomic::AtomicBool>) {
    let (events, received) = mpsc::channel();
    let (messages, output) = mpsc::channel();
    let out = Arc::new(Out(Mutex::new(Box::new(Sink { buffer: Vec::new(), messages }))));
    let mut server = Server::new(out, caller, events, Profile::Full, Policy::default());
    let signal = Arc::new(std::sync::atomic::AtomicBool::new(false));
    server.signalled = {
        let signal = Arc::clone(&signal);
        Arc::new(move || signal.load(std::sync::atomic::Ordering::SeqCst))
    };
    (server, received, output, signal)
}

/// Handle `n` calls ending as the loop does.
fn ended(server: &mut Server, received: &mpsc::Receiver<Event>, n: usize) {
    for _ in 0..n {
        match received.recv_timeout(Duration::from_secs(20)).expect("a call ends") {
            Event::Done(project) => server.done(project),
            _ => panic!("only calls ending were expected"),
        }
    }
}

#[test]
fn after_a_signal_a_call_ending_admits_no_waiting_call() {
    let gate = Arc::new(Gate::default());
    let (mut server, received, output, signal) = signalled_server(gate.caller());
    let total = (MAX_RUNNING + 3) as u64;
    for id in 1..=total {
        server.line(&anywhere(id));
    }
    gate.running(MAX_RUNNING);
    // The signal comes while the loop waits; the calls running then end, each freeing a
    // worker a waiting call would have taken.
    signal.store(true, std::sync::atomic::Ordering::SeqCst);
    gate.open();
    ended(&mut server, &received, MAX_RUNNING);
    assert_eq!(gate.counts().1, MAX_RUNNING, "a waiting call started after the signal");
    assert!(server.waiting.is_empty() && server.running == 0);
    // Nor does anything else start one: roots arriving, input ending.
    server.line(&anywhere(total + 1));
    server.roots_failed("test");
    server.finish(&received);
    assert_eq!(gate.counts().1, MAX_RUNNING);
    let answered: BTreeSet<u64> = output.try_iter().map(|m| m["id"].as_u64().unwrap()).collect();
    assert_eq!(answered, (1..=MAX_RUNNING as u64).collect(), "only the calls running were answered");
}

#[test]
fn a_batch_whose_held_calls_a_signal_drops_still_gets_its_other_responses() {
    let gate = Arc::new(Gate::default());
    let (mut server, received, output, signal) = signalled_server(gate.caller());
    // The revision with batches, and a client with roots it has not given yet.
    server.line(&initialize(BATCH_VERSION, json!({ "roots": {} })).to_string());
    server.line(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string());
    let (init, ask) = (output.recv().unwrap(), output.recv().unwrap());
    assert_eq!((init["id"].clone(), ask["method"].clone()), (json!(0), json!("roots/list")));
    for id in 1..=MAX_RUNNING as u64 {
        server.line(&anywhere(id));
    }
    gate.running(MAX_RUNNING);
    // One batch with a call waiting for a worker, one with a call held for the roots.
    server.line(&json!([{ "jsonrpc": "2.0", "id": "a1", "method": "ping" }, tool_call(100, "stack_ps", json!({}))]).to_string());
    server.line(&json!([{ "jsonrpc": "2.0", "id": "b1", "method": "ping" }, tool_call(200, "stack_status", json!({}))]).to_string());
    assert_eq!((server.waiting.len(), server.deferred.len()), (1, 1));
    assert!(output.try_recv().is_err(), "a batch went out before its calls were answered");
    signal.store(true, std::sync::atomic::Ordering::SeqCst);
    gate.open();
    ended(&mut server, &received, MAX_RUNNING);
    server.finish(&received);
    let messages: Vec<Value> = output.try_iter().collect();
    let mut batches: Vec<&Value> = messages.iter().filter(|m| m.is_array()).collect();
    batches.sort_by_key(|b| b[0]["id"].to_string());
    assert_eq!(batches.len(), 2, "{messages:?}");
    for (batch, ping) in batches.iter().zip(["a1", "b1"]) {
        assert_eq!(**batch, json!([{ "jsonrpc": "2.0", "id": ping, "result": {} }]), "the dropped call's batch kept only its answered sibling");
    }
    assert_eq!(gate.counts().1, MAX_RUNNING, "a dropped call ran");
}

/// A signal seen after `admit`'s scan gave a call a worker and before that worker reaches
/// the call's tool: the seam raises it there, on the worker, every time.
#[test]
fn a_signal_after_a_call_got_its_worker_and_before_its_tool_runs_drops_it_and_holds_up_nothing() {
    for batched in [false, true] {
        let gate = Arc::new(Gate::default());
        let (mut server, received, output, signal) = signalled_server(gate.caller());
        server.line(&initialize(BATCH_VERSION, json!({})).to_string());
        assert_eq!(output.recv().unwrap()["id"], 0);
        let reached = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        server.before_admission = Some(Arc::new({
            let (signal, reached) = (Arc::clone(&signal), Arc::clone(&reached));
            move || {
                signal.store(true, std::sync::atomic::Ordering::SeqCst);
                reached.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }));
        let call = tool_call(1, "stack_ps", json!({}));
        if batched {
            server.line(&json!([{ "jsonrpc": "2.0", "id": "p1", "method": "ping" }, call]).to_string());
        } else {
            server.line(&call.to_string());
        }
        // `admit`'s scan saw no signal: the call got a worker.
        assert_eq!((server.running, server.workers.len()), (1, 1), "batched {batched}");
        ended(&mut server, &received, 1);
        assert_eq!(reached.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(gate.counts().1, 0, "batched {batched}: the tool was called after the signal");
        assert!(server.inflight.lock().unwrap().is_empty());
        // The batch is owed nothing more for the dropped call: its sibling goes out.
        if batched {
            assert_eq!(output.recv_timeout(Duration::from_secs(5)).unwrap(), json!([{ "jsonrpc": "2.0", "id": "p1", "result": {} }]));
        }
        // Nothing starts after the signal, and input ending finishes at once.
        server.line(&anywhere(2));
        server.finish(&received);
        assert_eq!(gate.counts().1, 0, "batched {batched}");
        assert!(server.workers.is_empty() && server.waiting.is_empty() && server.busy.is_empty() && server.running == 0, "batched {batched}");
        assert!(output.try_recv().is_err(), "batched {batched}: a dropped call was answered");
    }
}

/// Without the signal, the seam changes nothing: the call runs and is answered.
#[test]
fn a_call_with_no_signal_at_its_admission_runs() {
    let gate = Arc::new(Gate::default());
    gate.open();
    let (mut server, received, output, _signal) = signalled_server(gate.caller());
    server.before_admission = Some(Arc::new(|| {}));
    server.line(&anywhere(1));
    ended(&mut server, &received, 1);
    server.finish(&received);
    assert_eq!(gate.counts().1, 1);
    assert_eq!(output.recv_timeout(Duration::from_secs(5)).unwrap()["id"], 1);
}

#[test]
fn a_reader_holds_at_most_the_pending_bound_and_a_call_ending_still_reaches_the_loop() {
    let (events, received) = mpsc::channel();
    let credit = Arc::new(Credit::default());
    let total = MAX_PENDING_FRAMES * 3;
    let input: String = (0..total).map(|n| format!("{{\"n\":{n}}}\n")).collect();
    let reader = {
        let (events, credit) = (events.clone(), Arc::clone(&credit));
        std::thread::spawn(move || read_frames(std::io::Cursor::new(input.into_bytes()), &events, &credit))
    };
    let line = |event: Event| match event {
        Event::Line(Ok(line)) => serde_json::from_str::<Value>(&line).unwrap()["n"].as_u64().unwrap() as usize,
        _ => panic!("a line was expected"),
    };
    let mut seen: Vec<usize> = (0..MAX_PENDING_FRAMES).map(|_| line(received.recv_timeout(Duration::from_secs(5)).unwrap())).collect();
    // Saturated: nothing more is read until a line is handled.
    std::thread::sleep(Duration::from_millis(100));
    assert!(received.try_recv().is_err(), "the reader went past the bound");
    // A call ending is never held behind the input.
    events.send(Event::Done(None)).unwrap();
    assert!(matches!(received.recv_timeout(Duration::from_secs(5)), Ok(Event::Done(None))));
    // Each line handled makes room for one more: every line, in order, then the end.
    loop {
        credit.give();
        match received.recv_timeout(Duration::from_secs(5)).unwrap() {
            Event::End => break,
            event => seen.push(line(event)),
        }
    }
    assert_eq!(seen, (0..total).collect::<Vec<_>>());
    reader.join().unwrap();
}

#[test]
fn a_line_past_the_frame_bound_is_refused_and_nothing_else_changes() {
    let session = Session::start(Arc::new(call));
    session.send(initialize(BATCH_VERSION, json!({})));
    assert_eq!(session.recv()["result"]["protocolVersion"], BATCH_VERSION);
    let refused = |message: Value| {
        assert_eq!((message["id"].clone(), message["error"]["code"].clone()), (Value::Null, json!(-32600)), "{message}");
        assert_eq!(message["error"]["data"]["limit"], MAX_FRAME);
    };
    // Not JSON, and JSON naming an id: neither is read, so neither is answered as a request.
    session.input.as_ref().unwrap().send("x".repeat(MAX_FRAME + 1)).unwrap();
    refused(session.recv());
    session.send(json!({ "jsonrpc": "2.0", "id": 7, "method": "ping", "params": { "pad": "y".repeat(MAX_FRAME) } }));
    refused(session.recv());
    // A line of exactly the bound is read.
    let base = json!({ "jsonrpc": "2.0", "id": 8, "method": "ping", "params": { "pad": "" } }).to_string().len();
    session.send(json!({ "jsonrpc": "2.0", "id": 8, "method": "ping", "params": { "pad": "z".repeat(MAX_FRAME - base) } }));
    assert_eq!(session.recv(), json!({ "jsonrpc": "2.0", "id": 8, "result": {} }));
    // The revision negotiated before still holds: batches are still answered.
    session.send(json!([{ "jsonrpc": "2.0", "id": 9, "method": "ping" }]));
    assert_eq!(session.recv(), json!([{ "jsonrpc": "2.0", "id": 9, "result": {} }]));
    session.close();
}

#[test]
fn input_that_ends_at_once_or_mid_line_still_has_every_accepted_call_answered() {
    // More calls than run at once plus the reader's bound, all in input that has ended
    // before the first runs; the last line has no newline.
    let gate = Arc::new(Gate::default());
    let total = (MAX_RUNNING + 2 * MAX_PENDING_FRAMES) as u64;
    let mut input: String = (1..=total).map(|id| format!("{}\n", anywhere(id))).collect();
    input.push_str(&json!({ "jsonrpc": "2.0", "id": "last", "method": "ping" }).to_string());
    let (messages, output) = mpsc::channel();
    let server = {
        let caller = gate.caller();
        std::thread::spawn(move || serve_signalled(std::io::Cursor::new(input.into_bytes()), Sink { buffer: Vec::new(), messages }, caller, Profile::Full, Policy::default(), Arc::new(|| false)))
    };
    gate.running(MAX_RUNNING);
    gate.open();
    server.join().unwrap().unwrap();
    let answered: BTreeSet<String> = output.try_iter().map(|m| m["id"].to_string()).collect();
    let expected: BTreeSet<String> = (1..=total).map(|id| id.to_string()).chain(["\"last\"".to_string()]).collect();
    assert_eq!(answered, expected);
    assert_eq!(gate.counts(), (MAX_RUNNING, total as usize));
    // A line past the bound that input ends in is refused as well.
    let (messages, output) = mpsc::channel();
    serve_signalled(std::io::Cursor::new("y".repeat(MAX_FRAME + 1).into_bytes()), Sink { buffer: Vec::new(), messages }, Arc::new(call), Profile::Full, Policy::default(), Arc::new(|| false)).unwrap();
    assert_eq!(output.try_iter().map(|m| m["error"]["code"].clone()).collect::<Vec<_>>(), [json!(-32600)]);
}

#[test]
fn calls_waiting_for_a_worker_are_answered_after_input_ends() {
    let gate = Arc::new(Gate::default());
    let session = Session::start(gate.caller());
    let total = (MAX_RUNNING + 5) as u64;
    for id in 1..=total {
        session.input.as_ref().unwrap().send(anywhere(id)).unwrap();
    }
    gate.running(MAX_RUNNING);
    let opener = std::thread::spawn({
        let gate = Arc::clone(&gate);
        move || {
            std::thread::sleep(Duration::from_millis(200));
            gate.open();
        }
    });
    let answered: BTreeSet<u64> = session.close().iter().map(|m| m["id"].as_u64().unwrap()).collect();
    opener.join().unwrap();
    assert_eq!(answered, (1..=total).collect());
    assert_eq!(gate.counts().0, MAX_RUNNING);
}

/// The admission model's accounting (verify-stack-ports-mcp) on the real loop, step by step:
/// a direct call on each of two checkouts and one on none, then a batch with a ping and calls
/// on both checkouts that wait their turn, one of them cancelled while waiting. Calls on an
/// idle checkout or on none never wait behind a busy one; a cancelled waiting call never runs
/// and is owed nothing; once input ends every other accepted call runs in its checkout's
/// arrival order and is answered once, the batch together, exactly once.
#[test]
fn a_batch_across_checkouts_with_a_cancelled_waiting_call_is_answered_once_in_order_after_input_ends() {
    let (a, b) = (checkout(), checkout());
    let (a, b) = (a.path().canonicalize().unwrap(), b.path().canonicalize().unwrap());
    let gate = Arc::new(Gate::default());
    let order: Arc<Mutex<Vec<u64>>> = Arc::default();
    let caller: Caller = {
        let (inner, order) = (gate.caller(), Arc::clone(&order));
        Arc::new(move |params: &Value, target| {
            order.lock().unwrap().push(params["n"].as_u64().unwrap_or(0));
            inner(params, target)
        })
    };
    let (events, received) = mpsc::channel();
    let (messages, output) = mpsc::channel();
    let out = Arc::new(Out(Mutex::new(Box::new(Sink { buffer: Vec::new(), messages }))));
    let mut server = Server::new(out, caller, events, Profile::Full, Policy::default());
    server.line(&initialize(BATCH_VERSION, json!({})).to_string());
    assert_eq!(output.recv().unwrap()["id"], 0);
    // A call on a checkout, tagged beside its arguments (outside the tool's schema) so the
    // caller records the order calls reach their tools.
    let call = |id: u64, dir: &PathBuf| json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": "stack_status", "arguments": { "dir": dir }, "n": id } });
    server.line(&call(1, &a).to_string());
    server.line(&call(2, &b).to_string());
    server.line(&json!({ "jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": { "name": "stack_ps", "arguments": {}, "n": 6 } }).to_string());
    server.line(&json!([call(3, &a), { "jsonrpc": "2.0", "id": "p", "method": "ping" }, call(4, &b), call(5, &a)]).to_string());
    gate.running(3);
    // Work-conserving: a worker is free, and every waiting call waits for its own checkout.
    assert_eq!((server.running, server.waiting.len()), (3, 3));
    assert!(server.running < MAX_RUNNING && server.waiting.iter().all(|w| w.project().is_some_and(|p| server.busy.contains_key(p))));
    server.line(&json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": 4 } }).to_string());
    assert_eq!(server.waiting.iter().map(|w| w.message["id"].as_u64().unwrap()).collect::<Vec<_>>(), [3, 5]);
    assert!(output.try_recv().is_err(), "nothing answered while every call is held");
    // Input ends.
    gate.open();
    server.finish(&received);
    let messages: Vec<Value> = output.try_iter().collect();
    let direct: BTreeSet<u64> = messages.iter().filter_map(|m| m["id"].as_u64()).collect();
    assert_eq!(direct, [1, 2, 6].into(), "{messages:?}");
    let batches: Vec<&Value> = messages.iter().filter(|m| m.is_array()).collect();
    assert_eq!(batches.len(), 1, "the batch went out exactly once: {messages:?}");
    let in_batch: BTreeSet<String> = batches[0].as_array().unwrap().iter().map(|r| r["id"].to_string()).collect();
    assert_eq!(in_batch, ["3", "5", "\"p\""].map(String::from).into(), "the cancelled call is owed nothing");
    let order = order.lock().unwrap();
    assert!(!order.contains(&4), "a cancelled waiting call ran: {order:?}");
    let on_a: Vec<u64> = order.iter().copied().filter(|n| [1, 3, 5].contains(n)).collect();
    assert_eq!(on_a, [1, 3, 5], "one checkout's calls ran in arrival order");
    assert_eq!(order.len(), 5);
    assert!(server.workers.is_empty() && server.busy.is_empty() && server.running == 0);
}

#[test]
fn a_busy_checkout_holds_only_its_own_calls_and_keeps_their_order() {
    let (a, b) = (checkout(), checkout());
    let log: Arc<Mutex<Vec<(String, Instant, Instant)>>> = Arc::default();
    let session = Session::start(sleeper(Arc::clone(&log)));
    // Many calls on `a` wait for one another without taking a worker each, so `b` still runs.
    for id in 1..=(MAX_RUNNING as u64 + 2) {
        session.send(json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": "stack_status", "arguments": { "dir": a.path() }, "ms": 20 } }));
    }
    session.send(json!({ "jsonrpc": "2.0", "id": 100, "method": "tools/call", "params": { "name": "stack_status", "arguments": { "dir": b.path() }, "ms": 0 } }));
    let answered: Vec<u64> = session.close().iter().map(|m| m["id"].as_u64().unwrap()).collect();
    let on_a: Vec<u64> = answered.iter().copied().filter(|id| *id != 100).collect();
    assert_eq!(on_a, (1..=(MAX_RUNNING as u64 + 2)).collect::<Vec<_>>(), "one checkout's calls run in arrival order");
    assert!(answered.iter().position(|id| *id == 100).unwrap() < 3, "the other checkout did not wait behind them: {answered:?}");
    let log = log.lock().unwrap();
    let on_a: Vec<_> = log.iter().filter(|(d, _, _)| *d == a.path().to_str().unwrap()).collect();
    assert!(on_a.windows(2).all(|w| w[1].1 >= w[0].2), "two calls on one checkout overlapped");
}

#[test]
fn progress_reports_each_step_before_the_response() {
    let caller: Caller = Arc::new(|_: &Value, _: Target| {
        crate::progress::notify(crate::progress::Event { step: "gc", phase: crate::progress::Phase::Ok, code: None, detail: None });
        crate::progress::started("install");
        crate::progress::notify(crate::progress::Event { step: "install", phase: crate::progress::Phase::Ok, code: None, detail: None });
        json!({ "done": true })
    });
    let session = Session::start(caller);
    session.send(json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": { "name": "stack_up", "arguments": { "dir": "/" }, "_meta": { "progressToken": 42 } } }));
    let seen = session.until(json!(7));
    let progress: Vec<&Value> = seen.iter().filter(|m| m["method"] == "notifications/progress").collect();
    let messages: Vec<&str> = progress.iter().map(|m| m["params"]["message"].as_str().unwrap()).collect();
    assert_eq!(messages, ["stack_up: started", "stack_up: gc ok", "stack_up: install started", "stack_up: install ok"]);
    assert!(progress.iter().all(|m| m["params"]["progressToken"] == 42));
    let counts: Vec<u64> = progress.iter().map(|m| m["params"]["progress"].as_u64().unwrap()).collect();
    assert!(counts.windows(2).all(|w| w[0] < w[1]), "{counts:?}");
    assert_eq!(seen.last().unwrap()["result"]["done"], true);
    // Without a token, nothing but the response.
    session.send(tool_call(8, "stack_up", json!({ "dir": "/" })));
    assert_eq!(session.until(json!(8)).len(), 1);
    session.close();
}

#[test]
fn a_call_without_dir_uses_the_clients_only_root() {
    let dir = checkout();
    let root = dir.path().canonicalize().unwrap();
    let session = Session::start(Arc::new(call));
    session.send(initialize("2025-06-18", json!({ "roots": { "listChanged": true } })));
    session.recv();
    // Held until the roots are known.
    session.send(tool_call(1, "stack_status", json!({})));
    session.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    let ask = session.recv();
    assert_eq!(ask["method"], "roots/list", "{ask}");
    let uri = format!("file://{}", root.to_str().unwrap().replace(' ', "%20"));
    session.send(json!({ "jsonrpc": "2.0", "id": ask["id"], "result": { "roots": [{ "uri": uri, "name": "checkout" }] } }));
    let reply = session.recv();
    assert_eq!(reply["id"], 1);
    assert_eq!(reply["result"]["structuredContent"]["project"], json!(root), "{reply}");
    // Two roots: no guess.
    session.send(json!({ "jsonrpc": "2.0", "method": "notifications/roots/list_changed" }));
    let ask = session.recv();
    assert_eq!(ask["method"], "roots/list");
    session.send(tool_call(2, "stack_status", json!({})));
    session.send(json!({ "jsonrpc": "2.0", "id": ask["id"], "result": { "roots": [{ "uri": "file:///a" }, { "uri": "file:///b" }] } }));
    let error = &session.recv()["result"]["structuredContent"]["error"];
    assert_eq!(error["code"], "usage");
    assert!(error["hint"].as_str().unwrap().contains("absolute path"), "{error}");
    session.close();
}

#[test]
fn a_client_that_never_answers_roots_gets_a_usage_error_not_the_cwd() {
    let session = Session::start(Arc::new(call));
    session.send(initialize("2025-06-18", json!({ "roots": {} })));
    session.recv();
    session.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    assert_eq!(session.recv()["method"], "roots/list");
    let asked = Instant::now();
    session.send(tool_call(1, "stack_down", json!({})));
    let reply = session.until(json!(1)).pop().unwrap();
    assert!(asked.elapsed() >= ROOTS_WAIT - Duration::from_millis(500), "answered before the wait for roots ended: {reply}");
    assert_eq!(reply["result"]["structuredContent"]["error"]["code"], "usage", "{reply}");
    session.close();
}

#[test]
fn without_roots_a_call_must_name_its_checkout() {
    let session = Session::start(Arc::new(call));
    session.send(initialize("2025-06-18", json!({})));
    session.recv();
    session.send(tool_call(1, "stack_down", json!({})));
    let error = session.recv()["result"]["structuredContent"]["error"].clone();
    assert_eq!(error["code"], "usage");
    assert!(error["hint"].as_str().unwrap().contains("pass `dir` as the absolute path"), "{error}");
    session.send(tool_call(2, "stack_down", json!({ "dir": "relative/checkout" })));
    let error = session.recv()["result"]["structuredContent"]["error"].clone();
    assert!(error["message"].as_str().unwrap().contains("must be an absolute path"), "{error}");
    session.close();
}

#[test]
fn the_core_profile_lists_and_answers_only_its_tools() {
    let session = Session::start_with(Arc::new(|params: &Value, target| call_at(Profile::Core, &Policy::default(), params, target)), Profile::Core);
    session.send(initialize("2025-06-18", json!({})));
    let instructions = session.recv()["result"]["instructions"].as_str().unwrap().to_string();
    assert!(instructions.contains("--profile core"), "{instructions}");
    for name in ["stack_init", "stack_skill", "stack_inspect"] {
        assert!(!instructions.contains(name), "core suggests {name}: {instructions}");
    }
    session.send(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }));
    let listed = session.recv();
    let names: Vec<&str> = listed["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["stack_up", "stack_restart", "stack_logs", "stack_status", "stack_exec", "stack_run", "stack_down", "stack_ps"]);
    assert!(listed["result"].to_string().len() < 10_000, "{} bytes", listed["result"].to_string().len());
    session.send(tool_call(2, "stack_doctor", json!({ "dir": "/" })));
    let error = session.recv()["result"]["structuredContent"]["error"].clone();
    assert_eq!(error["code"], "unknown_tool", "{error}");
    assert!(error["hint"].as_str().unwrap().contains("--profile full"), "{error}");
    // A core tool still refuses a relative `dir`.
    session.send(tool_call(3, "stack_status", json!({ "dir": "relative" })));
    assert_eq!(session.recv()["result"]["structuredContent"]["error"]["code"], "usage");
    session.close();
}

#[test]
fn the_full_profile_lists_every_tool_with_its_output_schema() {
    let session = Session::start(Arc::new(call));
    session.send(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }));
    let listed = session.recv();
    let tools = listed["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 23);
    assert!(tools.iter().all(|t| t["outputSchema"]["required"].is_array()), "{listed}");
    assert!(listed["result"].to_string().len() < 26_800, "{} bytes", listed["result"].to_string().len());
    session.close();
}

#[test]
fn a_root_inside_a_checkout_finds_its_stack_toml() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().canonicalize().unwrap();
    let deep = repo.join("src/deep");
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::create_dir(repo.join(".git")).unwrap();
    std::fs::write(repo.join("stack.toml"), "[env]\nA = 'b'\n").unwrap();
    let session = Session::start(Arc::new(call));
    session.send(initialize("2025-06-18", json!({ "roots": {} })));
    session.recv();
    session.send(tool_call(1, "stack_inspect", json!({})));
    session.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    let ask = session.recv();
    session.send(json!({ "jsonrpc": "2.0", "id": ask["id"], "result": { "roots": [{ "uri": format!("file://{}", deep.display()) }] } }));
    let reply = session.recv();
    assert_eq!(reply["result"]["structuredContent"]["ok"], true, "{reply}");
    assert_eq!(reply["result"]["structuredContent"]["project"], json!(repo), "{reply}");
    session.close();
}

#[test]
fn file_uris_become_paths() {
    assert_eq!(file_uri_path("file:///home/a%20b/c"), Some(PathBuf::from("/home/a b/c")));
    assert_eq!(file_uri_path("file://localhost/x"), Some(PathBuf::from("/x")));
    assert_eq!(file_uri_path("https://example.com/x"), None);
    assert_eq!(file_uri_path("file://host/x"), None);
}

#[test]
fn scoped_roots_negotiation_cannot_redirect_an_implicit_checkout() {
    let allowed = checkout();
    let elsewhere = checkout();
    let dir = allowed.path().canonicalize().unwrap();
    std::fs::write(dir.join("stack.toml"), "").unwrap();
    let policy = Policy::new(false, Some(&dir)).unwrap();
    let guarded = policy.clone();
    let session = Session::with_policy(Arc::new(move |p, t| call_at(Profile::Full, &guarded, p, t)), Profile::Full, policy);
    session.send(initialize("2025-11-25", json!({"roots": {}})));
    session.until(json!(0));
    for (i, root) in [Some(dir.as_path()), Some(elsewhere.path()), None].into_iter().enumerate() {
        let notification = if i == 0 { "notifications/initialized" } else { "notifications/roots/list_changed" };
        session.send(json!({"jsonrpc":"2.0","method":notification}));
        let ask = session.recv();
        assert_eq!(ask["method"], "roots/list");
        session.send(tool_call(1, "stack_inspect", json!({})));
        let uri = root.map_or_else(|| "https://invalid.example/".into(), |p| format!("file://{}", p.display()));
        session.send(json!({"jsonrpc":"2.0","id":ask["id"],"result":{"roots":[{"uri":uri}]}}));
        let reply = session.until(json!(1)).pop().unwrap();
        let envelope = &reply["result"]["structuredContent"];
        if i == 0 {
            assert_eq!(envelope["project"], json!(dir));
            assert_eq!(envelope["ok"], true, "{reply}");
        } else {
            assert_eq!(envelope["error"]["code"], "scope_denied", "{reply}");
        }
    }
    session.close();
}
