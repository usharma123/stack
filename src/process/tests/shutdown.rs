use super::*;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;

const LIMIT: Duration = Duration::from_millis(1200);

/// Start timing only after initialization. The parent owns the direct child
/// until try_wait succeeds, including on a watchdog failure.
#[test]
fn busy_registry_and_exit_fallback_share_the_dispatch_deadline() {
    for case in ["first", "later", "pending", "exit"] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("case"), case).unwrap();
        let name = format!("{}::stalled_dispatch", module_path!().split_once("::").unwrap().1);
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([&name, "--exact", "--ignored", "--test-threads=1", "--nocapture"])
            .env(ALONE, dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        wait_for("dispatcher ready", || dir.path().join("ready").exists());
        let start = Instant::now();
        drop(child.stdin.take());
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if start.elapsed() > Duration::from_secs(5) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{case}: shutdown stuck");
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let elapsed = start.elapsed();
        let mut stderr = String::new();
        child.stderr.take().unwrap().read_to_string(&mut stderr).unwrap();
        assert_eq!(status.signal(), Some(libc::SIGTERM), "{case}: {status:?}, {stderr}");
        // Reserve 300 ms for diagnostics. The stalled exit fallback has to spend
        // the full 1200 ms but cannot restart that clock on entering main.
        let fallback = matches!(case, "exit" | "pending");
        let earliest = if fallback { LIMIT } else { LIMIT - shutdown_diagnostic_budget(LIMIT) };
        assert!(elapsed >= earliest, "{case}: premature exit at {elapsed:?}");
        assert!(elapsed < LIMIT + Duration::from_millis(500), "{case}: overran the shared cutoff at {elapsed:?}");
        if fallback {
            assert_eq!(dir.path().join("parked").exists(), case == "exit", "unexpected shutdown claim");
            assert!(stderr.is_empty(), "{stderr}");
        } else {
            let signal = libc::SIGTERM;
            let warning = format!("stack: shutdown limit elapsed after signal {signal}; cleanup could not be confirmed");
            assert_eq!(stderr, format!("{warning} (process registry busy)\n"));
        }
    }
}

#[test]
#[ignore = "run by busy_registry_and_exit_fallback_share_the_dispatch_deadline"]
fn stalled_dispatch() {
    let Some(dir) = std::env::var_os(ALONE).map(PathBuf::from) else { return };
    let case = std::fs::read_to_string(dir.join("case")).unwrap();
    *SHUTDOWN_LIMIT_OVERRIDE.lock().unwrap() = Some(LIMIT);
    #[cfg(target_os = "macos")]
    macos_pipe::FORCE_FIFO.with(|flag| flag.set(case == "later"));
    forwarder().unwrap();
    if case == "pending" {
        // Even if the reader never publishes HANDLED, main has a cutoff
        // and knows which signal to raise without acquiring the registry.
        std::mem::forget(READER_GATE.lock().unwrap());
    } else if case == "first" {
        std::mem::forget(registry());
    } else {
        // A mixed shutdown with two unretired commands. Neither Sweeping
        // entry has a numeric signalling target.
        let mut reg = registry();
        for passing in [true, false] {
            reg.commands.push(Named {
                group: 0,
                program: "fixture".into(),
                passing,
                since: 0,
                phase: Phase::Sweeping,
                leader: false,
                forwarded: 0,
                unconfirmed: None,
            });
        }
        let exit = case == "exit";
        *SHUTDOWN_WAIT_HOOK.lock().unwrap() = Some(Box::new(move || {
            // Both branches deliberately keep the registry unavailable.
            std::mem::forget(registry());
            if exit {
                std::thread::sleep(Duration::from_secs(20));
            }
        }));
    }
    let marker = dir.join("parked");
    *SHUTDOWN_EXIT_WAIT_HOOK.lock().unwrap() = Some(Box::new(move || std::fs::write(marker, b"").unwrap()));
    std::fs::write(dir.join("ready"), b"").unwrap();
    assert_eq!(std::io::stdin().read(&mut [0]).unwrap(), 0);
    terminate_self(1);
    if matches!(case.as_str(), "later" | "exit") {
        wait_for("deferred shutdown", || deferred_signal().is_some());
        std::thread::sleep(Duration::from_millis(700));
        terminate_self(2);
    }
    wait_for_deferred_shutdown();
    panic!("exit waiter returned during shutdown");
}

#[test]
fn a_delayed_diagnostic_writer_gets_only_the_remaining_time() {
    passes_alone("shutdown::delayed_diagnostic_writer");
}

#[test]
#[ignore = "run by a_delayed_diagnostic_writer_gets_only_the_remaining_time"]
fn delayed_diagnostic_writer() {
    if std::env::var_os(ALONE).is_none() {
        return;
    }
    // An already expired cutoff does not even start a writer.
    *SHUTDOWN_DIAG_BUDGET_GATE.lock().unwrap() = Some(Box::new(|| panic!("started an expired diagnostic")));
    write_bounded_stderr(b"too late", Instant::now(), None);
    // A positive allowance can also expire during setup. Keep the sink
    // unavailable through the cutoff. The post-spawn gate must never fire.
    let held = SHUTDOWN_DIAGNOSTIC_SINK.lock().unwrap();
    let cutoff = Instant::now() + Duration::from_millis(100);
    let preparing = std::thread::spawn(move || write_bounded_stderr(b"setup stalled", cutoff, None));
    std::thread::sleep(cutoff.saturating_duration_since(Instant::now()));
    drop(held);
    preparing.join().unwrap();
    assert!(SHUTDOWN_DIAG_BUDGET_GATE.lock().unwrap().take().is_some());

    let (entered, started) = std::sync::mpsc::channel();
    let (release, paused) = std::sync::mpsc::channel();
    let paused = std::sync::Mutex::new(paused);
    *SHUTDOWN_DIAGNOSTIC_SINK.lock().unwrap() = Some(std::sync::Arc::new(move |_| {
        entered.send(()).unwrap();
        paused.lock().unwrap().recv_timeout(Duration::from_secs(10)).unwrap();
    }));
    let cutoff = Instant::now() + LIMIT;
    *SHUTDOWN_DIAG_BUDGET_GATE.lock().unwrap() = Some(Box::new(move || {
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        // Most of the allowance elapses after spawn, before the first wait.
        std::thread::sleep((cutoff - Duration::from_millis(150)).saturating_duration_since(Instant::now()));
    }));
    write_bounded_stderr(b"delayed", cutoff, None);
    let returned = Instant::now();
    release.send(()).unwrap();
    assert!(returned >= cutoff, "gave up early");
    assert!(returned < cutoff + Duration::from_millis(350), "overran by {:?}", returned - cutoff);
}
