//! A `mailpit` service against the real Mailpit, installed by the real mise on `PATH`: `stack up`
//! starts it, a message sent to `$SMTP_HOST:$SMTP_PORT` with dummy credentials is read back from
//! `$MAILPIT_URL/api/v1/messages`, and `stack down` stops it. It downloads Mailpit, so it runs
//! only with `STACK_TEST_REAL_MAILPIT=1` (and is skipped otherwise):
//!
//! ```sh
//! STACK_TEST_REAL_MAILPIT=1 cargo test --locked --test mailpit_preset -- --nocapture
//! ```
//!
//! mise keeps its installs where it does for you unless `MISE_DATA_DIR` says otherwise; Stack's
//! state, caches and the project are temporary. `STACK_TEST_BINARY` runs a packaged binary in
//! place of this build's.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

fn stack_bin() -> PathBuf {
    std::env::var_os("STACK_TEST_BINARY").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_stack")))
}

fn stack(root: &Path, args: &[&str]) -> Output {
    let out = Command::new(stack_bin())
        .args(["-C", root.join("app").to_str().unwrap()])
        .args(args)
        .env("STACK_STATE_DIR", root.join("state"))
        .env("STACK_CACHE_DIR", root.join("cache"))
        .output()
        .unwrap();
    eprintln!("$ stack {}\n{}{}", args.join(" "), String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    out
}

fn ok(root: &Path, args: &[&str]) -> String {
    let out = stack(root, args);
    assert!(out.status.success(), "stack {args:?} failed");
    String::from_utf8(out.stdout).unwrap()
}

/// Send one message over SMTP, logging in with credentials Mailpit was never given.
fn send(host: &str, port: u16, subject: &str) {
    let stream = TcpStream::connect((host, port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut writer = stream;
    let mut reply = |expect: &str| {
        // A multiline reply ends with the line whose code is followed by a space.
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(line.starts_with(expect), "expected {expect}, got {line:?}");
            if line.as_bytes().get(3) == Some(&b' ') {
                break;
            }
        }
    };
    reply("220");
    let mut say = |line: &str, expect: &str| {
        writer.write_all(format!("{line}\r\n").as_bytes()).unwrap();
        reply(expect);
    };
    say("EHLO stack.test", "250");
    // `\0dummy\0dummy`
    say("AUTH PLAIN AGR1bW15AGR1bW15", "235");
    say("MAIL FROM:<app@example.test>", "250");
    say("RCPT TO:<user@example.test>", "250");
    say("DATA", "354");
    say(&format!("Subject: {subject}\r\nFrom: app@example.test\r\nTo: user@example.test\r\n\r\nsent through stack\r\n."), "250");
    say("QUIT", "221");
}

#[test]
fn a_real_mailpit_receives_mail_and_serves_it_back() {
    if std::env::var("STACK_TEST_REAL_MAILPIT").as_deref() != Ok("1") {
        eprintln!("skipped: set STACK_TEST_REAL_MAILPIT=1 to run Mailpit (downloads it through mise)");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir(root.join("app")).unwrap();
    std::fs::write(root.join("app/stack.toml"), "[services.mail]\npreset = 'mailpit'\n").unwrap();
    ok(root, &["compile"]);
    let lock = std::fs::read_to_string(root.join("app/stack.lock")).unwrap();
    for platform in ["linux-x64", "linux-arm64", "macos-arm64"] {
        assert!(lock.contains(&format!("[provider_lock.tools.mailpit.\"platforms.{platform}\"]")), "no {platform} checksum: {lock}");
    }
    ok(root, &["install"]);
    ok(root, &["up"]);
    let env = ok(root, &["exec", "--", "sh", "-c", "printf '%s\\n' \"$SMTP_HOST\" \"$SMTP_PORT\" \"$MAILPIT_URL\""]);
    let [host, port, url]: [&str; 3] = env.lines().collect::<Vec<_>>().try_into().unwrap();
    assert_eq!(host, "127.0.0.1");
    let port: u16 = port.parse().unwrap();
    assert!(url.starts_with("http://127.0.0.1:") && !url.ends_with(":8025"), "{url}");

    let subject = format!("hello from stack {}", std::process::id());
    send(host, port, &subject);
    let messages = Command::new("curl").args(["-fsS", &format!("{url}/api/v1/messages")]).output().unwrap();
    assert!(messages.status.success(), "{messages:?}");
    let messages: serde_json::Value = serde_json::from_slice(&messages.stdout).unwrap();
    let subjects: Vec<&str> = messages["messages"].as_array().unwrap().iter().filter_map(|m| m["Subject"].as_str()).collect();
    assert_eq!(subjects, [subject.as_str()], "{messages}");

    ok(root, &["down"]);
    assert!(TcpStream::connect((host, port)).is_err(), "Mailpit still accepts SMTP after down");
}
