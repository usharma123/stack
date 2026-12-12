#![cfg(unix)]
//! The shared native sandbox (`tests/support/native.rs`) against the binary: every artifact
//! format it builds installs and runs, each kind of pin it writes is one native compile keeps,
//! and its tripwire notices a provider run.

use serde_json::{json, Value};
use std::fs;

#[path = "support/native.rs"]
mod native;

use native::{Payload, Sandbox, Tool};

fn say(word: &str) -> String {
    format!("#!/bin/sh\necho \"{word} $*\"\n")
}

#[test]
fn inspecting_a_sandbox_leaves_the_store_sealed() {
    use std::os::unix::fs::PermissionsExt;
    let sandbox = Sandbox::new();
    let entry = sandbox.work().join("data/store/tool");
    fs::create_dir_all(&entry).unwrap();
    fs::set_permissions(&entry, fs::Permissions::from_mode(0o555)).unwrap();
    sandbox.assert_untouched();
    assert_eq!(fs::metadata(entry).unwrap().permissions().mode() & 0o777, 0o555);
}

#[test]
fn every_format_and_kind_of_pin_installs_and_runs_without_a_provider() {
    let sandbox = Sandbox::serving(vec![
        Tool::artifact("targz", "1.0.0", Payload::tar_gz("targz", &say("targz-ran"))),
        Tool::artifact("zipped", "2.0.0", Payload::zip("zipped", &say("zip-ran"))),
        Tool::artifact("rawexe", "3.0.0", Payload::raw("rawexe", &say("raw-ran"))),
        Tool::catalog("jq", "1.7.1", Payload::tar_gz("jq", &say("jq-ran"))).requested("1.7"),
        Tool::service("bus", "nats-server", "2.11.0", Payload::tar_gz("nats-server", &say("nats-ran"))),
    ]);
    let app = sandbox.work().join("app");
    fs::create_dir(&app).unwrap();
    fs::write(app.join("stack.toml"), format!("{}[tools]\n{}\n[services.bus]\npreset = 'nats'\n", native::lock_table(), sandbox.declarations())).unwrap();
    sandbox.write_lock(&app);

    // A compile on the hand-written pins keeps them and reaches no network.
    let compiled = sandbox.ok_at(&app, &["--json", "compile"]);
    assert_eq!(compiled["data"]["provider"], "native", "{compiled}");
    sandbox.ok_at(&app, &["--json", "compile", "--locked"]);
    assert_eq!(sandbox.served(), 0, "compile downloads nothing");

    let ran = sandbox.ok_at(&app, &["--json", "exec", "--install", "--", "sh", "-c", "targz a; zipped b; rawexe c; jq d; nats-server e"]);
    let stdout = ran["data"]["stdout"].as_str().unwrap();
    for line in ["targz-ran a", "zip-ran b", "raw-ran c", "jq-ran d", "nats-ran e"] {
        assert!(stdout.contains(line), "{line}: {ran}");
    }
    assert_eq!(sandbox.served(), 5, "one download per artifact");
    for (tool, version) in [("targz", "1.0.0"), ("zipped", "2.0.0"), ("rawexe", "3.0.0"), ("jq", "1.7.1"), ("nats-server", "2.11.0")] {
        assert_eq!(sandbox.entries(tool, version).len(), 1, "{tool}");
    }

    // The MCP route sees the same store, warm.
    let [env]: [Value; 1] = sandbox.mcp(&app, &[("stack_env", json!({}))]).try_into().unwrap();
    assert!(env["data"]["env"]["PATH"].as_str().unwrap().contains("/store/zipped/2.0.0/"), "{env}");
    assert_eq!(sandbox.served(), 5);
    sandbox.assert_untouched();
}

#[test]
fn a_stack_without_pinned_tools_compiles_offline_and_the_tripwire_notices_a_provider() {
    let sandbox = Sandbox::new();
    let app = sandbox.work().join("app");
    fs::create_dir(&app).unwrap();
    fs::write(app.join("stack.toml"), "[tasks.t]\nrun = 'echo ok'\nservices = []\n").unwrap();
    sandbox.ok_at(&app, &["--json", "compile"]);
    assert!(fs::read_to_string(app.join("stack.lock")).unwrap().contains("version = 4"));
    let ran = sandbox.ok_at(&app, &["--json", "run", "t"]);
    assert_eq!(ran["data"]["stdout"], "ok\n", "{ran}");
    sandbox.assert_untouched();

    // A provider run, as the default path would make one, trips it.
    let program = native::retired::PROGRAMS[0];
    let out = sandbox.command_at(&app, &["exec", "--", program, "--version"]).output().unwrap();
    assert!(!out.status.success());
    assert_eq!(sandbox.sentinel_log(), format!("{program} --version\n"));
    let tripped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sandbox.assert_untouched()));
    assert!(tripped.is_err(), "assert_untouched missed a provider run");
}

/// A provider run whose arguments are not UTF-8 still trips the tripwire.
#[test]
fn the_tripwire_notices_a_provider_run_whose_arguments_are_not_utf8() {
    let sandbox = Sandbox::new();
    let app = sandbox.work().join("app");
    fs::create_dir(&app).unwrap();
    fs::write(app.join("stack.toml"), "").unwrap();
    sandbox.ok_at(&app, &["--json", "compile"]);
    let script = format!("{} \"$(printf '\\377')\"", native::retired::PROGRAMS[0]);
    let out = sandbox.command_at(&app, &["exec", "--", "sh", "-c", &script]).output().unwrap();
    assert!(!out.status.success());
    let tripped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sandbox.assert_untouched()));
    assert!(tripped.is_err(), "assert_untouched missed a provider run with a non-UTF-8 argument");
}

/// Dropping an artifact server stops it: it no longer serves its file. The port itself may be
/// taken at once by another test's server, so the check is that this server's own file is gone,
/// not that the port refuses.
#[test]
fn a_dropped_server_stops_serving() {
    use std::io::{Read, Write};
    let path = format!("/only-this-server-{}", std::process::id());
    let fetch = |port: u16| -> Option<String> {
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).ok()?;
        stream.set_read_timeout(Some(std::time::Duration::from_secs(5))).ok()?;
        write!(stream, "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").ok()?;
        let mut answer = String::new();
        let _ = stream.read_to_string(&mut answer);
        Some(answer)
    };
    let server = native::ArtifactServer::start([(path.clone(), b"here".to_vec())].into());
    let port = server.port;
    assert!(fetch(port).is_some_and(|a| a.starts_with("HTTP/1.1 200")), "the server answers while it lives");
    drop(server);
    assert!(!fetch(port).is_some_and(|a| a.starts_with("HTTP/1.1 200")), "port {port} still serves {path}");
}
