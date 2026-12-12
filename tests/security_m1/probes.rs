//! Signal behavior of CLI probes, and the supervisor's Linux socket loop.
use super::{Fixture, Stdio};
use std::fs;
use std::path::Path;
use std::process::Child;
use std::time::{Duration, Instant};

fn wait_for(child: &mut Child, path: &Path) -> bool {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !path.is_file() && child.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    path.is_file()
}

/// Only signal our own child, still unreaped. Bound even the failing path.
fn terminate(mut child: Child, arrived: bool) -> std::process::Output {
    if child.try_wait().unwrap().is_none() {
        // SAFETY: the child handle retains the PID until we reap it.
        assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    if child.try_wait().unwrap().is_none() {
        child.kill().unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(arrived, "the probe never started: {out:?}");
    out
}

#[test]
#[ignore = "listener subprocess for readiness signal tests"]
fn listener() {
    let port = std::env::var("PORT").unwrap().parse::<u16>().unwrap();
    let server = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    fs::write("listening", "").unwrap();
    for stream in server.incoming() {
        drop(stream.unwrap());
    }
}

#[test]
fn sigterm_during_legacy_dependency_and_diagnostic_probes_still_ends_the_cli() {
    use std::os::unix::process::ExitStatusExt;
    for diagnostic in [false, true] {
        let f = Fixture::new();
        std::os::unix::fs::symlink(std::env::current_exe().unwrap(), f.app.join("helper")).unwrap();
        let run = if diagnostic { "exit 42" } else { "exec ./helper --exact probes::listener --ignored --nocapture --test-threads=1" };
        let manifest = format!(
            r#"
[services.first]
run = '{run}'
ready_cmd = '''
if test "$PPID" = "$(cat caller)"; then
    trap 'exit 0' TERM
    touch checking
    sleep 20
else
    test -f listening
fi
'''
[services.later]
depends_on = ['first']
run = 'touch must-not-run'
"#
        );
        fs::write(f.app.join("stack.toml"), manifest).unwrap();
        let compile = f.command().arg("compile").output().unwrap();
        assert!(compile.status.success(), "{compile:?}");
        let mut child = f.command().args(["up", "--json", "--timeout", "30s"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        fs::write(f.app.join("caller"), child.id().to_string()).unwrap();
        let arrived = wait_for(&mut child, &f.app.join("checking"));
        let out = terminate(child, arrived);
        let _ = f.command().arg("down").output().unwrap();
        assert_eq!(out.status.signal(), Some(libc::SIGTERM), "diagnostic={diagnostic}: {out:?}");
        assert!(out.stdout.is_empty(), "{out:?}");
        assert!(!f.app.join("must-not-run").exists());
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "subprocess for the full socket queue test"]
fn saturated() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};

    let arg = std::env::var("RECORD").unwrap();
    let path = Path::new(arg.strip_prefix("auth-record=").unwrap());
    let ownership = fs::read(path.with_file_name("socket.json")).unwrap();
    let dir: serde_json::Value = serde_json::from_slice(&ownership).unwrap();
    let socket = Path::new(dir["path"].as_str().unwrap()).join("valkey.sock");
    // The supervisor will not try this socket until its mode is 0700.
    let listener = UnixListener::bind(&socket).unwrap();
    rustix::net::listen(&listener, 0).unwrap();
    let _full = UnixStream::connect(&socket).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write("full", "").unwrap();
    std::thread::sleep(Duration::from_secs(20));
}

#[cfg(target_os = "linux")]
#[test]
fn a_full_unix_queue_does_not_block_supervisor_shutdown() {
    use serde_json::json;
    let f = Fixture::new();
    let dir = f.state.join("supervisors/queue");
    fs::create_dir_all(dir.join("logs")).unwrap();
    std::os::unix::fs::symlink(std::env::current_exe().unwrap(), f.app.join("helper")).unwrap();
    let spec = json!({
        "schema_version":5, "revision":1, "shutdown":false, "project":f.app,
        "services":{"redis":{
            "managed":{"kind":"redis","mode":"uds"}, "port":23456, "want":true, "start_seq":1,
            "ready":{"kind":"unix_socket"}, "env":{}, "cwd":f.app, "stop_signal":libc::SIGTERM,
            "argv":["/bin/sh","-c",r#"export RECORD="$0"; exec ./helper --exact probes::saturated --ignored --nocapture --test-threads=1"#]
        }}
    });
    fs::write(dir.join("spec.json"), serde_json::to_vec(&spec).unwrap()).unwrap();
    // The packaged launcher forks the supervisor and returns immediately.
    // It must not leave an output pipe open that our test is waiting for.
    let launcher = f.command().arg("__supervise").arg(&dir).stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap();
    assert!(launcher.success());
    let full = f.app.join("full");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !full.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    // Allow multiple supervisor readiness ticks with the queue saturated.
    std::thread::sleep(Duration::from_millis(500));
    let before = fs::read(dir.join("state.json"));
    let started = Instant::now();
    stack::supervisor::shutdown(&dir).unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(full.is_file());
    let state: serde_json::Value = serde_json::from_slice(&before.unwrap()).unwrap();
    assert_eq!(state["services"]["redis"]["status"], "starting");
    let after: serde_json::Value = serde_json::from_slice(&fs::read(dir.join("state.json")).unwrap()).unwrap();
    assert_eq!(after["services"]["redis"]["status"], "stopped");
    assert!(after["supervisor"].is_null());
    assert!(!dir.join("auth").exists());
}
