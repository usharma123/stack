//! Exercise the real server loop with an open input pipe, real supervised
//! commands, and a client that can leave output completely full.
use super::*;
use crate::mcp::{serve_for_test, Policy, Profile};
use serde_json::json;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::SeqCst;
use std::sync::mpsc;

fn ping(input: &mut impl Write) {
    writeln!(input, "{}", json!({"jsonrpc":"2.0","method":"ping","id":71})).unwrap();
}

fn read_message(output: &mut impl BufRead) -> serde_json::Value {
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

#[test]
fn idle_mcp_installs_signal_handling_before_the_first_call_and_preserves_ignored_term() {
    let dir = tempfile::tempdir().unwrap();
    let run = run_alone("mcp::cold_server", dir.path());
    assert_eq!((run.exit_code, run.signal), (Some(143), None), "{} {}", run.stdout, run.stderr);
    assert!(dir.path().join("ping").exists());
    passes_alone("mcp::ignored_term");
}

#[test]
#[ignore = "run by idle_mcp_installs_signal_handling_before_the_first_call_and_preserves_ignored_term"]
fn cold_server() {
    let Some(dir) = std::env::var_os(ALONE).map(PathBuf::from) else { return };
    SIMULATE_NON_TERMINATING_RAISE.store(true, SeqCst);
    idle_server(&dir, false);
}

#[test]
#[ignore = "run by idle_mcp_installs_signal_handling_before_the_first_call_and_preserves_ignored_term"]
fn ignored_term() {
    let Some(dir) = std::env::var_os(ALONE).map(PathBuf::from) else { return };
    // SAFETY: this isolated child runs only this test.
    unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
    idle_server(&dir, true);
}

/// Also invoked by the real Linux PID 1 launcher, without simulating raise.
pub(super) fn idle_server(dir: &Path, ignored: bool) {
    let (input, mut feed) = io::pipe().unwrap();
    let (reader, output) = io::pipe().unwrap();
    let marker = dir.join("ping");
    let client = std::thread::spawn(move || {
        let mut replies = BufReader::new(reader);
        ping(&mut feed);
        assert_eq!(read_message(&mut replies)["id"], 71);
        std::fs::write(marker, b"").unwrap();
        // SAFETY: signal this isolated process only, while input is still open.
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
        if ignored {
            ping(&mut feed);
            assert_eq!(read_message(&mut replies)["id"], 71);
            assert_eq!(ARRIVALS.load(SeqCst), 0);
        } else {
            std::thread::sleep(Duration::from_secs(5));
            panic!("idle MCP ignored SIGTERM");
        }
    });
    serve_for_test(BufReader::new(input), output, Profile::Full, Policy::default()).unwrap();
    client.join().unwrap();
    assert!(ignored, "a cold signal must end the server");
}

const LIMIT: Duration = Duration::from_secs(2);

#[test]
fn signalled_mcp_bounds_a_blocked_worker_or_server_loop_and_allows_replies_to_resume() {
    for case in ["worker", "loop", "resume"] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join(".git")).unwrap();
        std::fs::write(root.join("stack.toml"), "[env]\nFIXTURE='true'\n").unwrap();
        std::fs::write(root.join("case"), case).unwrap();
        let name = format!("{}::blocked_output", module_path!().split_once("::").unwrap().1);
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([&name, "--exact", "--ignored", "--test-threads=1", "--nocapture"])
            .env_clear()
            .env("HOME", root)
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("STACK_STATE_DIR", root.join("state"))
            .env("STACK_CACHE_DIR", root.join("cache"))
            .env("STACK_DATA_DIR", root.join("data"))
            .env(ALONE, root)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut start = None;
        let init = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if start.is_none() && root.join("ready").exists() {
                start = Some(Instant::now());
                drop(child.stdin.take());
            }
            if start.is_some_and(|t| t.elapsed() > Duration::from_secs(5)) || init.elapsed() > Duration::from_secs(30) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{case}: server stalled");
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let elapsed = start.map(|t| t.elapsed());
        let mut stderr = String::new();
        child.stderr.take().unwrap().read_to_string(&mut stderr).unwrap();
        assert!(root.join("retired").exists(), "{case}: cleanup never finished, {status:?}, {stderr}");
        assert!(ends_soon(pid_in(&root.join("worker")).unwrap() as u32));
        let elapsed = elapsed.unwrap();
        if case == "resume" {
            assert!(status.success() && stderr.is_empty(), "{status:?} {stderr}");
            assert!(root.join("answered").exists());
        } else {
            assert_eq!(status.code(), Some(143), "{case}: {status:?} {stderr}");
            assert_eq!(stderr.matches("abandoning pending MCP work or replies").count(), 1, "{stderr}");
            // The worker case sends another signal 800 ms in. Renewing the
            // deadline would be observable even with this scheduling margin.
            let drain = LIMIT - shutdown_diagnostic_budget(LIMIT);
            assert!(elapsed >= drain && elapsed < drain + Duration::from_millis(600), "{case}: {elapsed:?}");
        }
    }
}

/// The notification tells the test that Out::send already holds the output
/// mutex. The actual write blocks in the kernel until the client drains it.
struct Blocked {
    pipe: io::PipeWriter,
    entered: mpsc::Sender<()>,
}

impl Write for Blocked {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let _ = self.entered.send(());
        self.pipe.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.pipe.flush()
    }
}

#[test]
#[ignore = "run by signalled_mcp_bounds_a_blocked_worker_or_server_loop_and_allows_replies_to_resume"]
fn blocked_output() {
    let Some(dir) = std::env::var_os(ALONE).map(PathBuf::from) else { return };
    let case = std::fs::read_to_string(dir.join("case")).unwrap();
    crate::project::Ctx::new(dir.canonicalize().unwrap())
        .compile(crate::source::Mode::for_compile(false, false), false)
        .unwrap();
    *SHUTDOWN_LIMIT_OVERRIDE.lock().unwrap() = Some(LIMIT);
    let (input, mut feed) = io::pipe().unwrap();
    let (mut reader, mut pipe) = io::pipe().unwrap();
    nonblocking(&pipe).unwrap();
    let mut filled = 0;
    for chunk in [&[b'x'; 4096][..], &[b'x'][..]] {
        loop {
            match pipe.write(chunk) {
                Ok(n) if n > 0 => filled += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                other => panic!("filling pipe: {other:?}"),
            }
        }
    }
    // SAFETY: the test owns the pipe, which had no other mutable status flags.
    assert_eq!(unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, 0) }, 0);
    let (entered, writing) = mpsc::channel();
    let client = std::thread::spawn(move || {
        let command = r#"
            $SIG{TERM} = "IGNORE" if $ARGV[1] eq "worker";
            open my $out, ">", $ARGV[0] or die;
            print $out $$;
            close $out or die;
            sleep 20;
        "#;
        writeln!(
            feed,
            "{}",
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
                "name":"stack_exec","arguments":{"dir":dir,"command":["perl","-e",command,dir.join("worker"),case]}
            }})
        )
        .unwrap();
        wait_for("MCP command running", || pid_in(&dir.join("worker")).is_some());
        if case == "loop" {
            ping(&mut feed);
            writing.recv_timeout(Duration::from_secs(5)).expect("loop writing the ping");
        } else if case == "worker" {
            // EOF has already sent the server into its drain path. A later
            // signal must still bound the worker's blocked reply.
            drop(feed);
        }
        std::fs::write(dir.join("ready"), b"").unwrap();
        assert_eq!(io::stdin().read(&mut [0]).unwrap(), 0);
        terminate_self(1);
        wait_for("first signal dispatched", || HANDLED.load(SeqCst) == 1);
        let err = capture_redacted(&mut Command::new("true"), Duration::from_secs(2), 1024, None)
            .err()
            .expect("new admission rejected");
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        if case == "worker" {
            std::thread::sleep(Duration::from_millis(800));
            terminate_self(2);
        }
        wait_for("user command retired", || registry().commands.is_empty());
        if case != "loop" {
            writing.recv_timeout(Duration::from_secs(5)).expect("worker writing the reply");
        }
        std::fs::write(dir.join("retired"), b"").unwrap();
        if case == "resume" {
            reader.read_exact(&mut vec![0; filled]).unwrap();
            let reply = read_message(&mut BufReader::new(reader));
            assert_eq!(reply["result"]["structuredContent"]["data"]["signal"], libc::SIGTERM, "{reply}");
            std::fs::write(dir.join("answered"), b"").unwrap();
        } else {
            std::thread::sleep(Duration::from_secs(10));
            panic!("output still blocked");
        }
    });
    serve_for_test(BufReader::new(input), Blocked { pipe, entered }, Profile::Full, Policy::default()).unwrap();
    wait_for_deferred_shutdown();
    client.join().unwrap();
    assert_eq!(passed_on(), Some(libc::SIGTERM));
}
