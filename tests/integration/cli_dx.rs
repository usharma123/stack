//! Project discovery and the other CLI ergonomics, in a native sandbox.

use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use crate::native;

use native::Sandbox;

/// `bundle/` and `app/` (its own Git worktree) in a [`Sandbox`].
struct Fixture {
    sandbox: Sandbox,
    root: PathBuf,
}

impl Fixture {
    fn new(bundle: &str) -> Self {
        let sandbox = Sandbox::new();
        let root = sandbox.work().to_path_buf();
        for name in ["bin", "bundle", "app/src/deep"] {
            fs::create_dir_all(root.join(name)).unwrap();
        }
        fs::create_dir(root.join("app/.git")).unwrap();
        fs::write(root.join("bundle/bundle.toml"), bundle).unwrap();
        fs::write(root.join("app/stack.toml"), "[[use]]\nbundle='path:../bundle'\n").unwrap();
        let fixture = Self { sandbox, root };
        fixture.ok(&["-C", fixture.app().to_str().unwrap(), "compile"]);
        fixture
    }

    /// The fixture's directory: `bin/`, `bundle/`, `app/`, `state/`, `cache/`.
    fn root(&self) -> &Path {
        &self.root
    }

    fn app(&self) -> PathBuf {
        self.root.join("app").canonicalize().unwrap()
    }

    /// The PATH `stack` gets, before any directory a test puts first.
    fn path_var(&self) -> String {
        format!("{}:/usr/bin:/bin", self.sandbox.bin().display())
    }

    /// Append `text`'s lines to what Stack's supervisor kept of `service`'s output, stamped now.
    fn logs(&self, service: &str, text: &str) {
        self.logs_in(&self.app(), service, text);
    }

    /// [`Fixture::logs`] of the checkout `at`.
    fn logs_in(&self, at: &Path, service: &str, text: &str) {
        let at = at.canonicalize().unwrap();
        let dir = self.root.join("state/supervisors").join(stack::state::project_key(&at)).join("logs");
        fs::create_dir_all(&dir).unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis();
        let stamped: String = text.lines().map(|l| format!("{now} {l}\n")).collect();
        let mut file = fs::OpenOptions::new().create(true).append(true).open(dir.join(format!("{service}.log"))).unwrap();
        std::io::Write::write_all(&mut file, stamped.as_bytes()).unwrap();
    }

    /// `stack <args>` run from `cwd`, without `-C` unless `args` gives one.
    fn command_in(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut command = self.sandbox.command_of(env!("CARGO_BIN_EXE_stack"), args);
        command.current_dir(cwd).stdin(Stdio::null());
        command
    }

    fn ok_in(&self, cwd: &Path, args: &[&str]) -> Output {
        let out = self.command_in(cwd, args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {} {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        out
    }

    fn ok(&self, args: &[&str]) -> Output {
        self.ok_in(&self.app(), args)
    }

    /// Answers to `calls` made over one MCP session started in `cwd`, in call order.
    fn mcp(&self, cwd: &Path, calls: &[(&str, Value)]) -> Vec<Value> {
        let mut input = json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{}}).to_string() + "\n";
        for (i, (name, args)) in calls.iter().enumerate() {
            input += &(json!({"jsonrpc":"2.0","id":i + 1,"method":"tools/call","params":{"name":name,"arguments":args}}).to_string() + "\n");
        }
        let mut child = self.command_in(cwd, &["mcp"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        use std::io::Write;
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        let mut answered: Vec<Value> = stdout(&out)
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|m| m["id"].as_u64().is_some_and(|id| id > 0))
            .collect();
        answered.sort_by_key(|m| m["id"].as_u64());
        answered.iter().map(|m| m["result"]["structuredContent"].clone()).collect()
    }

    /// What the failing provider sentinels logged: nothing, unless a provider ran.
    fn provider_calls(&self) -> String {
        self.sandbox.sentinel_log()
    }
}

impl Drop for Fixture {
    /// No provider ran and nothing of Stack 0.1's provider files was written.
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.sandbox.assert_untouched();
        }
    }
}

fn json_result(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)))
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn a_subdirectory_finds_its_project_and_exec_runs_where_it_was_called() {
    let fixture = Fixture::new("[bundle]\nname='test'\n");
    let deep = fixture.app().join("src/deep");
    let inspect = json_result(&fixture.ok_in(&deep, &["inspect", "--json"]));
    assert_eq!(inspect["ok"], true, "{inspect}");
    assert_eq!(inspect["project"], json!(fixture.app()));
    let out = fixture.ok_in(&deep, &["exec", "--", "sh", "-c", "pwd -P; echo $STACK_PROJECT"]);
    assert_eq!(stdout(&out), format!("{}\n{}\n", deep.display(), fixture.app().display()));
    let out = fixture.ok_in(&deep, &["--json", "exec", "--", "pwd", "-P"]);
    let result = json_result(&out);
    assert_eq!(result["project"], json!(fixture.app()));
    assert_eq!(result["data"]["stdout"], format!("{}\n", deep.display()));
    let out = fixture.ok_in(&deep, &["-C", fixture.app().to_str().unwrap(), "exec", "--", "pwd", "-P"]);
    assert_eq!(stdout(&out), format!("{}\n", fixture.app().display()));
}

#[test]
fn text_from_a_bundle_is_shown_without_its_control_characters_and_bounded() {
    let fixture = Fixture::new("[bundle]\nname='test'\n[services.web]\nrun='true'\n");
    let show = |rest: &str, args: &[&str]| {
        fs::write(fixture.root().join("bundle/bundle.toml"), format!("[bundle]\nname='test'\n{rest}")).unwrap();
        let _ = fs::remove_file(fixture.app().join("stack.lock"));
        fixture.command_in(&fixture.app(), args).output().unwrap()
    };
    for (rest, ok) in [
        ("[tools]\nfoo = \"path:missing\\u001b[31mMARK\"\n", true),
        ("[services.db]\npreset='redis'\nversion=\"x\\u001b[31mMARK\"\n", false),
        ("[services.db]\nrun='true'\nidentity={ command='true', timeout=\"1x\\u001b[31mMARK\" }\n", false),
    ] {
        let out = show(rest, &["inspect"]);
        assert_eq!(out.status.success(), ok, "{rest}: {out:?}");
        let shown = [stdout(&out), String::from_utf8(out.stderr).unwrap()];
        for text in &shown {
            assert!(!text.contains(|c: char| c.is_control() && c != '\n' && c != '\t'), "{rest}: {text:?}");
        }
        assert!(shown[1].contains("\\u{1b}[31mMARK") && shown[1].lines().count() > 1, "{rest}: {shown:?}");
        assert_eq!(shown[0].contains("\\u{1b}[31mMARK"), ok, "{rest}: {shown:?}");
    }
    let json = json_result(&show("[tools]\nfoo = \"path:missing\\u001b[31mMARK\"\n", &["inspect", "--json"]));
    assert_eq!(json["data"]["versions"][0]["requested"], "path:missing\u{1b}[31mMARK", "{json}");

    let long = "9".repeat(500);
    for (rest, why) in [
        (format!("[tools]\njq = 'ref:{long}'\n"), "uses the `ref:` selector"),
        (format!("[tools]\njq = 'sub-{long}:1'\n"), "which Stack's own runtime does not support"),
        (format!("[tools]\njq = 'x{long}'\n"), "is not a version: write an exact version"),
        (format!("[tools]\nt = {{ version = '1', github = '{long}', asset = 't' }}\n"), "is not owner/repo"),
        (format!("[tools]\nt = {{ version = '1', github = 'a/b', asset = '{long}/' }}\n"), "is not a file name"),
        (format!("[tools]\nt = {{ version = '1', github = 'a/b', asset = '{long}{{x}}' }}\n"), "uses a placeholder other than"),
        (format!("[tools]\nt = {{ version = '1', github = 'a/b', asset = '{long}.7z' }}\n"), "is packed in a format"),
        (format!("[tools]\nt = {{ version = '1', url = '{long}' }}\n"), "is not an https URL"),
        (format!("[tools]\nt = {{ version = '1', url = 'https://x/t', bin = ['../{long}'] }}\n"), "must not have empty"),
        (format!("[tools]\nt = {{ version = 'x{long}', url = 'https://x/t' }}\n"), "is not a version"),
        (format!("[services.db]\npreset = '{long}'\n"), "is longer than 200 characters"),
        (format!("[services.db]\npreset = 'redis'\nversion = '{long}'\n"), "is not available"),
        (format!("[services.db]\npreset = 'postgres'\nversion = 'x{long}'\n"), "is not a version"),
        (format!("[services.db]\nrun = 'true'\nport = '{long}'\n"), "use \"auto\" or 1-65535"),
        (format!("[services.db]\nrun = 'true'\nport = ['{long}']\n"), "use \"auto\" or 1-65535"),
        (format!("[services.db]\nrun = 'true'\nidentity = {{ command = 'true', timeout = '{long}x' }}\n"), "invalid duration"),
    ] {
        let out = show(&rest, &["inspect"]);
        let human = String::from_utf8(out.stderr).unwrap();
        let error = json_result(&show(&rest, &["inspect", "--json"]))["error"].clone();
        for text in [&human, error["message"].as_str().unwrap()] {
            assert!(text.contains("...") && text.contains(why) && !text.contains(&"9".repeat(201)), "{rest}: {text}");
        }
        if rest.contains("version") && rest.contains("preset") {
            assert!(error["details"][0]["requested"].as_str().unwrap().contains(&long), "{rest}: {error}");
        }
    }
    let error = json_result(&show("[services.db]\nrun = 'true'\nport = ['abc']\n", &["inspect", "--json"]))["error"].clone();
    assert_eq!(error["message"], "service 'db' in bundle:test has port [\"abc\"]; use \"auto\" or 1-65535");
}

#[test]
fn an_error_quotes_the_projects_own_text_whole_and_once() {
    let fixture = Fixture::new("[bundle]\nname='test'\n");
    let text = "a\r\n\"b\\c";
    let url = format!("https://example.com/{}#badEND", "u".repeat(210));
    let long = "9".repeat(500);
    for (manifest, message) in [
        (format!("[tools]\njq = {:?}\n", format!("ref:{text}")), format!("tools.jq (project) = {:?} uses the `ref:` selector, which Stack's own runtime does not support", format!("ref:{text}"))),
        (format!("[override.tools]\njq = {text:?}\n"), format!("tools.jq (override) = {text:?}: {text:?} is not a version: write an exact version, a prefix such as 3.13, or latest")),
        (format!("[tools]\njq = 'x{long}'\n"), format!("tools.jq (project) = \"x{long}\": \"x{long}\" is not a version: write an exact version, a prefix such as 3.13, or latest")),
        (format!("[services.db]\npreset = 'redis'\nversion = {text:?}\n"), format!("services.db (project): version = {text:?} is not available")),
        (format!("[tools]\nt = {{ version = '1', url = '{url}' }}\n"), format!("tools.t in project: tools.t: url = \"{url}\" may not hold #, spaces or control characters")),
        ("[services.db]\nrun = 'true'\nport = ['abc']\n".into(), "service 'db' in project has port [\"abc\"]; use \"auto\" or 1-65535".into()),
        ("[services.db]\nrun = 'true'\nidentity = { command = 'true', timeout = \"it's\" }\n".into(), "service 'db' in project: identity timeout: invalid duration 'it's'".into()),
    ] {
        fs::write(fixture.app().join("stack.toml"), &manifest).unwrap();
        let out = fixture.command_in(&fixture.app(), &["inspect", "--json"]).output().unwrap();
        assert_eq!(json_result(&out)["error"]["message"], message, "{manifest}");
        let out = fixture.command_in(&fixture.app(), &["inspect"]).output().unwrap();
        let human = String::from_utf8(out.stderr).unwrap();
        assert!(human.lines().next().unwrap().ends_with(&message), "{manifest}: {human}");
    }
}

#[test]
fn log_lines_have_an_escaped_prefix_and_the_services_own_bytes() {
    let fixture = Fixture::new("[bundle]\nname='test'\n[services.web]\nrun='true'\n");
    let dir = fixture.root().join("c\u{1b}[31mMARK");
    fs::create_dir_all(dir.join(".git")).unwrap();
    fs::write(dir.join("stack.toml"), "[[use]]\nbundle='path:../bundle'\n[services.\"w\\u001b[31mMARK\"]\nrun='true'\n").unwrap();
    fixture.ok_in(&dir, &["compile"]);
    let raw = "\u{1b}[31mred\u{1b}[0m";
    for service in ["web", "w\u{1b}[31mMARK"] {
        fixture.logs_in(&dir, service, raw);
    }
    let lines = |args: &[&str]| stdout(&fixture.ok_in(&dir, args)).lines().map(String::from).collect::<Vec<_>>();
    let logs = lines(&["logs"]);
    assert_eq!(logs.len(), 2, "{logs:?}");
    assert!(logs.iter().any(|l| l.starts_with("w\\u{1b}[31mMARK") && l.ends_with(&format!(" | {raw}"))), "{logs:?}");
    let mut fleet = lines(&["logs", "--project"]);
    fleet.sort();
    assert_eq!(fleet, [format!("[c\\u{{1b}}[31mMARK:w\\u{{1b}}[31mMARK] {raw}"), format!("[c\\u{{1b}}[31mMARK:web] {raw}")]);
}

#[test]
fn output_of_programs_and_services_keeps_its_control_characters() {
    let fixture = Fixture::new("[bundle]\nname='test'\n[services.web]\nrun='true'\n");
    let raw = "\u{1b}[31mred\u{1b}[0m\u{7}\r";
    let out = fixture.ok(&["exec", "--", "sh", "-c", "printf '\\033[31mred\\033[0m\\007\\r'; printf '\\033[1m' >&2"]);
    assert_eq!(stdout(&out), raw);
    assert!(out.stderr.ends_with(b"\x1b[1m"), "{out:?}");
    fixture.logs("web", &format!("{raw}|"));
    assert_eq!(stdout(&fixture.ok(&["logs", "web"])), format!("{raw}|\n"));
}

#[test]
fn without_a_manifest_the_error_says_where_it_looked_and_points_at_init() {
    let fixture = Fixture::new("[bundle]\nname='test'\n");
    fs::remove_file(fixture.app().join("stack.toml")).unwrap();
    let deep = fixture.app().join("src/deep");
    let out = fixture.command_in(&deep, &["inspect", "--json"]).output().unwrap();
    let result = json_result(&out);
    assert_eq!(result["project"], json!(deep));
    let error = &result["error"];
    assert_eq!(error["code"], "manifest_missing", "{error}");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains(&deep.display().to_string()) && message.contains(&format!("up to {}", fixture.app().display())), "{message}");
    assert!(error["hint"].as_str().unwrap().contains("stack init"), "{error}");
    fs::write(fixture.root().join("stack.toml"), "").unwrap();
    let out = fixture.command_in(&deep, &["inspect", "--json"]).output().unwrap();
    assert_eq!(json_result(&out)["error"]["code"], "manifest_missing");
    let out = fixture.command_in(fixture.root(), &["-C", deep.to_str().unwrap(), "inspect", "--json"]).output().unwrap();
    let error = &json_result(&out)["error"];
    assert_eq!(error["code"], "manifest_missing", "{error}");
    assert!(!error["message"].as_str().unwrap().contains("up to"), "{error}");
}

#[test]
fn machine_and_fleet_json_do_not_claim_the_callers_checkout() {
    let fixture = Fixture::new("[bundle]\nname='test'\n");
    for args in [
        &["ps"][..], &["gc", "--dry-run"], &["status", "--all"], &["status", "--project"],
        &["logs", "--label", "job=other"], &["down", "--label", "job=other"],
    ] {
        let out = fixture.command_in(&fixture.app(), args).arg("--json").output().unwrap();
        let result = json_result(&out);
        assert!(result.get("project").is_none(), "{args:?}: {result}");
        assert_ne!(result["error"]["code"], "usage", "{args:?}: {result}");
    }
}

#[test]
fn init_from_a_subdirectory_of_a_project_refuses_to_write_a_second_one() {
    let fixture = Fixture::new("[bundle]\nname='test'\n");
    let deep = fixture.app().join("src/deep");
    let out = fixture.command_in(&deep, &["init", "--json"]).output().unwrap();
    assert_eq!(json_result(&out)["error"]["code"], "project_exists");
    assert!(!deep.join("stack.toml").exists());
}

#[test]
fn mcp_dir_finds_its_project_like_the_cli_and_never_uses_the_servers_own() {
    let fixture = Fixture::new("[bundle]\nname='test'\n");
    let app = fixture.app();
    let deep = app.join("src/deep");
    fixture.ok(&["compile"]);
    let replies = fixture.mcp(
        &deep,
        &[
            ("stack_inspect", json!({ "dir": app })),
            ("stack_inspect", json!({ "dir": deep })),
            ("stack_inspect", json!({})),
            ("stack_exec", json!({ "dir": deep, "command": ["sh", "-c", "pwd -P; echo $STACK_PROJECT"] })),
        ],
    );
    assert_eq!(replies[0]["ok"], true, "{}", replies[0]);
    assert_eq!(replies[1]["ok"], true, "{}", replies[1]);
    assert_eq!(replies[1]["project"], app.to_str().unwrap());
    assert_eq!(replies[2]["error"]["code"], "usage", "{}", replies[2]);
    assert_eq!(replies[3]["data"]["stdout"], format!("{}\n{}\n", deep.display(), app.display()), "{}", replies[3]);
    assert_eq!(replies[3]["project"], app.to_str().unwrap());
    let init = fixture.mcp(&deep, &[("stack_init", json!({ "dir": deep }))]);
    assert_eq!(init[0]["ok"], true, "{}", init[0]);
    assert_eq!(init[0]["project"], deep.to_str().unwrap());
    assert!(deep.join("stack.toml").is_file());
    fs::remove_file(deep.join("stack.toml")).unwrap();
    fs::remove_file(app.join("stack.toml")).unwrap();
    let replies = fixture.mcp(&app, &[("stack_inspect", json!({ "dir": deep }))]);
    assert_eq!(replies[0]["error"]["code"], "manifest_missing", "{}", replies[0]);
    assert_eq!(replies[0]["project"], deep.to_str().unwrap());
    assert!(replies[0]["error"]["message"].as_str().unwrap().contains(&format!("up to {}", app.display())), "{}", replies[0]);
}

#[test]
fn lifecycle_progress_stays_off_pipes() {
    let fixture = Fixture::new("[bundle]\nname='test'\n");
    for args in [&["install"][..], &["compile"], &["--quiet", "install"], &["-q", "compile"]] {
        let out = fixture.ok(args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains("stack: install") && !stderr.contains("stack: compile"), "{args:?}: {stderr}");
    }
}

const TWO: &str = "[bundle]\nname='test'\n[services.web]\nrun='true'\n[services.worker]\nrun='true'\n";

pub(super) enum Stream {
    Stdout,
    Stderr,
}

/// Receive the same text as on a pipe, with a send buffer too small for a single
/// write of the whole message. Drain through the child's exit and check both streams.
pub(super) fn assert_datagrams(command: Command, stream: Stream, expected: Output) {
    let output = datagram_output(command, stream);
    assert_eq!(output.status, expected.status);
    assert_eq!(output.stdout.len(), expected.stdout.len());
    assert_eq!(output.stderr.len(), expected.stderr.len());
    assert!(output.stdout == expected.stdout, "stdout differed from pipe output");
    assert!(output.stderr == expected.stderr, "stderr differed from pipe output");
}

fn datagram_output(mut command: Command, stream: Stream) -> Output {
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::os::unix::net::UnixDatagram;
    use std::time::{Duration, Instant};

    let (reader, writer) = UnixDatagram::pair().unwrap();
    for (socket, option, size) in [(&writer, libc::SO_SNDBUF, 16_000i32), (&reader, libc::SO_RCVBUF, 1 << 20)] {
        let rc = unsafe { libc::setsockopt(socket.as_raw_fd(), libc::SOL_SOCKET, option, std::ptr::addr_of!(size).cast(), size_of_val(&size) as _) };
        assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
    }
    reader.set_nonblocking(true).unwrap();
    match stream {
        Stream::Stdout => command.stdout(OwnedFd::from(writer)).stderr(Stdio::piped()),
        Stream::Stderr => command.stderr(OwnedFd::from(writer)).stdout(Stdio::piped()),
    };
    let mut child = command.spawn().unwrap();
    drop(command);
    let start = Instant::now();
    let mut received = Vec::new();
    let mut packet = vec![0; 128 * 1024];
    loop {
        let exited = child.try_wait().unwrap().is_some();
        while let Ok(n) = reader.recv(&mut packet) {
            if n == 0 || received.len() + n > packet.len() {
                let _ = child.kill();
                let _ = child.wait();
                panic!("unexpected {n}-byte datagram after {} bytes", received.len());
            }
            received.extend_from_slice(&packet[..n]);
        }
        if exited {
            break;
        }
        if start.elapsed() > Duration::from_secs(15) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("sender stalled after {} bytes", received.len());
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let mut output = child.wait_with_output().unwrap();
    match stream {
        Stream::Stdout => output.stdout = received,
        Stream::Stderr => output.stderr = received,
    }
    output
}

#[test]
fn an_oversized_json_reply_is_never_split_after_a_datagram_refusal() {
    let fixture = Fixture::new(TWO);
    let args = ["--json", "exec", "--", "sh", "-c", "printf '%48000s' x"];
    assert!(fixture.ok(&args).stdout.len() > 48_000);
    let output = datagram_output(fixture.command_in(&fixture.app(), &args), Stream::Stdout);
    let said = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(70), "{said}");
    assert!(output.stdout.is_empty(), "{} bytes written after refusal", output.stdout.len());
    assert_eq!(said.matches("cannot write the JSON result to stdout").count(), 1, "{said}");
}

#[test]
fn fleet_logs_return_the_first_real_write_error_and_keep_later_diagnostics() {
    let fixture = Fixture::new(TWO);
    fixture.logs("web", "one\ntwo\n");
    let output = fixture.sandbox.command_of(std::env::current_exe().unwrap(), &[
        "--exact", "cli_dx::print_fleet_logs_child", "--ignored", "--test-threads=1", "--nocapture",
    ]).env("STACK_TEST_FLEET_OUTPUT", fixture.app()).stdout(fs::File::open("/dev/null").unwrap()).output().unwrap();
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{said}");
    assert_eq!(said.matches("error[io]").count(), 1, "{said}");
    assert!(said.contains("later diagnostic"), "{said}");
}

#[test]
#[ignore = "run by fleet_logs_return_the_first_real_write_error_and_keep_later_diagnostics with isolated stdout"]
fn print_fleet_logs_child() {
    use stack::fleet::{print_fleet_logs, FleetLogsEntry, FleetLogsReport, Target};
    let Some(path) = std::env::var_os("STACK_TEST_FLEET_OUTPUT").map(PathBuf::from) else { return };
    let ctx = stack::project::Ctx::new(path.clone());
    let query = stack::logs::Query { services: vec!["web".into()], tail: 10, ..Default::default() };
    let logs = stack::logs::fetch(&ctx, &query).unwrap();
    let checkout = Target { path, branch: None, labels: Default::default(), session_id: None };
    let report = FleetLogsReport { checkouts: vec![
        FleetLogsEntry { checkout: checkout.clone(), logs: Some(logs), error: None },
        FleetLogsEntry { checkout, logs: None, error: Some(stack::error::StackError::new("logs_failed", "later diagnostic")) },
    ] };
    assert_eq!(print_fleet_logs(&report).unwrap_err().raw_os_error(), Some(libc::EBADF));
}

#[test]
fn completions_and_long_log_lines_reach_a_datagram_socket_whole() {
    let fixture = Fixture::new(TWO);
    fixture.logs("web", &"x".repeat(48_000));
    for args in [["completions", "bash"], ["logs", "web"]] {
        let expected = fixture.ok(&args);
        assert!(expected.stdout.len() > 32_000);
        assert_datagrams(fixture.command_in(&fixture.app(), &args), Stream::Stdout, expected);
    }
}

#[test]
fn joining_a_diagnostic_line_cannot_lose_it_on_datagram_stderr() {
    let fixture = Fixture::new(TWO);
    for size in [15_979, 48_000] {
        let name = "x".repeat(size);
        let command = || fixture.command_in(&fixture.app(), &["logs", &name]);
        let expected = command().output().unwrap();
        assert_eq!(expected.status.code(), Some(70));
        assert!(String::from_utf8_lossy(&expected.stderr).contains(&name));
        assert_datagrams(command(), Stream::Stderr, expected);
    }
}

#[test]
fn follow_checks_all_names_but_reads_no_more_logs_after_losing_stdout() {
    use std::time::{Duration, Instant};

    let fixture = Fixture::new(TWO);
    fixture.logs("web", "one\n");
    let follow = |name, out: Stdio| {
        let mut child = fixture.command_in(&fixture.app(), &["logs", "--follow", "web", name])
            .stdout(out).stderr(Stdio::piped()).spawn().unwrap();
        let start = Instant::now();
        while child.try_wait().unwrap().is_none() {
            if start.elapsed() > Duration::from_secs(10) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("logs --follow did not stop");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        child.wait_with_output().unwrap()
    };
    let healthy = follow("nope", Stdio::piped());
    assert_eq!(healthy.status.code(), Some(70));
    assert_eq!(stdout(&healthy), "web  | one\n");
    assert!(String::from_utf8_lossy(&healthy.stderr).contains("error[unknown_service]"));

    for name in ["worker", "nope"] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        for (out, closed) in [(Stdio::from(writer), true), (Stdio::from(fs::File::open("/dev/null").unwrap()), false)] {
            let output = follow(name, out);
            let said = String::from_utf8_lossy(&output.stderr);
            let unknown = name == "nope";
            assert_eq!(output.status.code(), Some(if unknown || !closed { 70 } else { 0 }), "{said}");
            assert_eq!(said.contains("error[unknown_service]"), unknown, "{said}");
            assert!(!said.contains("# worker:"), "{said}");
            assert_eq!(said.matches("error[io]").count(), usize::from(!closed), "{said}");
        }
    }
}

#[test]
fn logs_of_every_service_are_prefixed_filtered_and_split_per_service() {
    let fixture = Fixture::new(TWO);
    fixture.logs("web", "web up\nGET / 200\nGET /x 500 Error\n");
    fixture.logs("worker", "worker up\nerror: retrying\n");
    let out = fixture.ok(&["logs"]);
    assert_eq!(stdout(&out), "web    | web up\nweb    | GET / 200\nweb    | GET /x 500 Error\nworker | worker up\nworker | error: retrying\n");
    let result = json_result(&fixture.ok(&["logs", "--json", "--grep", "error", "-i"]));
    assert_eq!(result["data"]["services"]["web"]["lines"], json!(["GET /x 500 Error"]), "{result}");
    assert_eq!(result["data"]["services"]["worker"]["lines"], json!(["error: retrying"]));
    let result = json_result(&fixture.ok(&["logs", "web", "--json", "--grep", "GET", "--tail", "1"]));
    assert_eq!(result["data"]["lines"], json!(["GET /x 500 Error"]), "{result}");
    let result = json_result(&fixture.ok(&["logs", "web", "--since", "10m", "--json"]));
    assert_eq!(result["data"]["lines"].as_array().unwrap().len(), 3, "{result}");
    let log = fixture.provider_calls();
    assert!(!log.contains("daemons"), "{log}");

    let out = fixture.command_in(&fixture.app(), &["logs", "nope", "worker", "--json"]).output().unwrap();
    assert_eq!(json_result(&out)["error"]["code"], "unknown_service");
    let out = fixture.command_in(&fixture.app(), &["logs", "--ignore-case"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "-i needs --grep");
}

#[test]
fn mcp_logs_of_every_service_filtered() {
    let fixture = Fixture::new(TWO);
    fixture.logs("web", "a\nboom\n");
    fixture.logs("worker", "b\n");
    let app = fixture.app();
    let replies = fixture.mcp(&app, &[("stack_logs", json!({ "dir": app, "grep": "BOOM", "ignore_case": true })), ("stack_logs", json!({ "dir": app, "service": "worker" }))]);
    assert_eq!(replies[0]["data"]["services"]["web"]["lines"], json!(["boom"]), "{}", replies[0]);
    assert_eq!(replies[0]["data"]["services"]["worker"]["lines"], json!([]));
    assert_eq!(replies[1]["data"]["lines"], json!(["b"]), "{}", replies[1]);
}

impl Fixture {
    fn log_file(&self, service: &str) -> PathBuf {
        self.root.join("state/supervisors").join(stack::state::project_key(&self.app())).join("logs").join(format!("{service}.log"))
    }

    fn logs_json(&self, args: &[&str]) -> Value {
        let mut all = vec!["logs", "--json"];
        all.extend_from_slice(args);
        let r = json_result(&self.ok(&all));
        assert_eq!(r["ok"], true, "{r}");
        r["data"].clone()
    }
}

#[test]
fn a_log_cursor_returns_each_line_once_with_its_time_and_says_what_it_missed() {
    let fixture = Fixture::new(TWO);
    let log = fixture.log_file("web");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    let begin_generation = |generation: u128| fs::write(&log, format!("# stack log {generation:032x}\n")).unwrap();
    begin_generation(1);
    fixture.logs("web", "one\n");
    let first = fixture.logs_json(&["web"]);
    assert_eq!(first["lines"], json!(["one"]), "{first}");
    assert!(first.get("timestamps").is_none(), "existing clients see what they saw: {first}");
    let cursor = first["cursor"].as_str().unwrap().to_string();
    fixture.logs("web", "same\nsame\n");
    let next = fixture.logs_json(&["web", "--cursor", &cursor]);
    assert_eq!(next["lines"], json!(["same", "same"]), "{next}");
    let stamps = next["timestamps"].as_array().unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    assert!(stamps.len() == 2 && stamps.iter().all(|t| t.as_u64().unwrap() <= now && t.as_u64().unwrap() + 60_000 > now), "{next}");
    let cursor = next["cursor"].as_str().unwrap().to_string();
    let none = fixture.logs_json(&["web", "--cursor", &cursor]);
    assert_eq!(none["lines"], json!([]), "{none}");
    assert!(none.get("gap").is_none() && none.get("more").is_none(), "{none}");
    let mut file = fs::OpenOptions::new().append(true).open(fixture.log_file("web")).unwrap();
    std::io::Write::write_all(&mut file, format!("{now} half").as_bytes()).unwrap();
    assert_eq!(fixture.logs_json(&["web", "--cursor", &cursor])["lines"], json!([]));
    std::io::Write::write_all(&mut file, b" done\n").unwrap();
    let whole = fixture.logs_json(&["web", "--cursor", &cursor]);
    assert_eq!(whole["lines"], json!(["half done"]), "{whole}");
    let cursor = whole["cursor"].as_str().unwrap().to_string();
    fixture.logs("web", "a\nb\nc\n");
    let capped = fixture.logs_json(&["web", "--tail", "2", "--cursor", &cursor]);
    assert_eq!((capped["lines"].clone(), capped["more"].clone()), (json!(["a", "b"]), json!(true)), "{capped}");
    let rest = fixture.logs_json(&["web", "--tail", "2", "--cursor", capped["cursor"].as_str().unwrap()]);
    assert_eq!(rest["lines"], json!(["c"]), "{rest}");
    let cursor = rest["cursor"].as_str().unwrap().to_string();
    let older = fixture.log_file("web").with_extension("log.1");
    fixture.logs("web", "before rotation\n");
    fs::rename(fixture.log_file("web"), &older).unwrap();
    begin_generation(2);
    fixture.logs("web", "after rotation\n");
    let rotated = fixture.logs_json(&["web", "--cursor", &cursor]);
    assert_eq!(rotated["lines"], json!(["before rotation", "after rotation"]), "{rotated}");
    assert!(rotated.get("gap").is_none(), "{rotated}");
    fs::rename(fixture.log_file("web"), &older).unwrap();
    begin_generation(3);
    fixture.logs("web", "x\n");
    fs::rename(fixture.log_file("web"), &older).unwrap();
    begin_generation(4);
    fixture.logs("web", "y\n");
    let lost = fixture.logs_json(&["web", "--cursor", rotated["cursor"].as_str().unwrap()]);
    assert_eq!((lost["lines"].clone(), lost["gap"].clone()), (json!(["x", "y"]), json!("rotated")), "{lost}");

    let cursor = lost["cursor"].as_str().unwrap().to_string();
    fixture.logs("web", "z\n");
    fs::write(fixture.app().join("stack.toml"), "this is not toml [[[").unwrap();
    assert_eq!(fixture.logs_json(&["web", "--cursor", &cursor])["lines"], json!(["z"]));
    let out = fixture.command_in(&fixture.app(), &["logs", "web", "--json"]).output().unwrap();
    assert_eq!(json_result(&out)["ok"], false, "a read without a cursor still checks the project");
    let out = fixture.command_in(&fixture.app(), &["logs", "web", "--json", "--cursor", "nonsense"]).output().unwrap();
    assert_eq!(json_result(&out)["error"]["code"], "usage");
}

#[test]
fn an_empty_cursor_begins_with_the_oldest_line_kept_and_pages_to_the_last() {
    let fixture = Fixture::new(TWO);
    let app = fixture.app();
    fixture.logs("web", "1\n2\n");
    fs::rename(fixture.log_file("web"), fixture.log_file("web").with_extension("log.1")).unwrap();
    fixture.logs("web", "3\n3\n5\n");
    fixture.logs("worker", "k1\nk2\n");
    let cli = |cursor: &str| fixture.logs_json(&["web", "--tail", "2", "--cursor", cursor]);
    let mcp = |cursor: &str| fixture.mcp(&app, &[("stack_logs", json!({ "dir": app, "service": "web", "tail": 2, "cursor": cursor }))])[0]["data"].clone();
    for read in [&cli as &dyn Fn(&str) -> Value, &mcp] {
        let (mut lines, mut cursor, mut more) = (Vec::new(), String::new(), true);
        while more {
            let page = read(&cursor);
            assert!(page.get("gap").is_none() && page["timestamps"].as_array().unwrap().len() == page["lines"].as_array().unwrap().len(), "{page}");
            lines.extend(page["lines"].as_array().unwrap().iter().map(|l| l.as_str().unwrap().to_string()));
            cursor = page["cursor"].as_str().unwrap().to_string();
            more = page["more"] == true;
        }
        assert_eq!(lines, ["1", "2", "3", "3", "5"]);
    }
    let both = fixture.logs_json(&["--tail", "1", "--cursor", ""]);
    for (service, line) in [("web", "1"), ("worker", "k1")] {
        assert_eq!((&both["services"][service]["lines"], &both["services"][service]["more"]), (&json!([line]), &json!(true)), "{both}");
    }
    let found = fixture.logs_json(&["web", "--grep", "3", "--tail", "1", "--cursor", ""]);
    assert_eq!((&found["lines"], &found["more"]), (&json!(["3"]), &json!(true)), "{found}");
    assert_eq!(fixture.logs_json(&["web", "--tail", "2"])["lines"], json!(["3", "5"]), "without a cursor, the last lines");

    fs::remove_file(fixture.log_file("web")).unwrap();
    fs::write(app.join("stack.toml"), "this is not toml [[[").unwrap();
    assert_eq!(fixture.logs_json(&["web", "--cursor", ""])["lines"], json!(["1", "2"]), "only the rotated file is left, and nothing is compiled");
}

#[test]
fn a_service_with_no_log_yet_stays_in_a_cursor_of_several() {
    let fixture = Fixture::new(TWO);
    fixture.logs("web", "w1\n");
    let begun = fixture.logs_json(&["--cursor", ""]);
    assert_eq!(begun["services"]["web"]["lines"], json!(["w1"]), "{begun}");
    assert_eq!(begun["errors"]["worker"]["code"], "logs_failed", "{begun}");
    let cursor = begun["cursor"].as_str().unwrap().to_string();
    let quiet = fixture.logs_json(&["--cursor", &cursor]);
    assert_eq!(quiet["services"]["worker"]["lines"], json!([]), "named by the cursor, read without a log: {quiet}");
    let cursor = quiet["cursor"].as_str().unwrap().to_string();
    fixture.logs("worker", "k1\n");
    fixture.logs("web", "w2\n");
    let later = fixture.logs_json(&["--cursor", &cursor]);
    assert_eq!((later["services"]["web"]["lines"].clone(), later["services"]["worker"]["lines"].clone()), (json!(["w2"]), json!(["k1"])), "{later}");
    let last = fixture.logs_json(&["--cursor", later["cursor"].as_str().unwrap()]);
    assert_eq!((last["services"]["web"]["lines"].clone(), last["services"]["worker"]["lines"].clone()), (json!([]), json!([])), "{last}");
}

#[test]
fn mcp_logs_read_from_a_cursor_across_services() {
    let fixture = Fixture::new(TWO);
    fixture.logs("web", "w1\n");
    fixture.logs("worker", "k1\n");
    let app = fixture.app();
    let begun = fixture.mcp(&app, &[("stack_logs", json!({ "dir": app, "cursor": "" }))]);
    let data = &begun[0]["data"];
    assert_eq!(data["services"]["web"]["lines"], json!(["w1"]), "{}", begun[0]);
    assert_eq!(data["services"]["web"]["timestamps"].as_array().unwrap().len(), 1, "{}", begun[0]);
    let cursor = data["cursor"].as_str().unwrap().to_string();
    fixture.logs("worker", "k2\nk2\n");
    let next = fixture.mcp(&app, &[
        ("stack_logs", json!({ "dir": app, "cursor": cursor })),
        ("stack_logs", json!({ "dir": app, "cursor": cursor, "service": "worker", "grep": "K2", "ignore_case": true, "tail": 1 })),
        ("stack_logs", json!({ "dir": app, "cursor": 7 })),
        ("stack_logs", json!({ "dir": app, "cursor": cursor, "project": true })),
    ]);
    assert_eq!(next[0]["data"]["services"]["web"]["lines"], json!([]), "{}", next[0]);
    assert_eq!(next[0]["data"]["services"]["worker"]["lines"], json!(["k2", "k2"]), "{}", next[0]);
    assert_eq!((next[1]["data"]["lines"].clone(), next[1]["data"]["more"].clone()), (json!(["k2"]), json!(true)), "{}", next[1]);
    assert_eq!(next[2]["error"]["code"], "usage", "{}", next[2]);
    assert_eq!(next[3]["error"]["code"], "usage", "{}", next[3]);
}

#[test]
fn follow_prints_new_lines_until_interrupted() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::ExitStatusExt;
    use std::time::Duration;

    let fixture = Fixture::new(TWO);
    let expected = ["one\n", "two\n", "two\n", "last\n"];
    fixture.logs("web", expected[0]);
    fixture.logs("worker", "");
    let mut child = fixture.command_in(&fixture.app(), &["logs", "web", "--follow"]).stdout(Stdio::piped()).spawn().unwrap();
    let mut pipe = BufReader::new(child.stdout.take().unwrap());
    let (printed, lines) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut output = String::new();
        while pipe.read_line(&mut output).unwrap() != 0 {
            printed.send(()).unwrap();
        }
        output
    });
    let mut seen = 0;
    for (i, line) in expected.iter().enumerate() {
        if i > 0 {
            fixture.logs("web", line);
        }
        if lines.recv_timeout(Duration::from_secs(5)).is_err() {
            break;
        }
        seen += 1;
    }
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) };
    let status = child.wait().unwrap();
    let output = reader.join().unwrap();
    assert_eq!(status.signal(), Some(libc::SIGINT), "{status:?}");
    assert_eq!(seen, expected.len(), "timed out waiting for live output: {output:?}");
    assert_eq!(output, expected.concat());

    let out = fixture.command_in(&fixture.app(), &["logs", "--follow", "--json"]).output().unwrap();
    assert_eq!(json_result(&out)["error"]["code"], "usage");
}

#[test]
fn env_withholds_exactly_what_exec_withholds() {
    let fixture = Fixture::new(TWO);
    fs::write(fixture.app().join("stack.toml"), "[[use]]\nbundle='path:../bundle'\n[env]\nPLAIN = \"it's\"\n").unwrap();
    fixture.ok(&["compile"]);
    fixture.ok(&["install"]);
    let exec = stdout(&fixture.ok(&["exec", "--", "sh", "-c", "echo \"$WEB_URL|${WEB_PORT-ABSENT}|$STACK_UNVERIFIED\""]));
    let env = json_result(&fixture.ok(&["env", "--json"]));
    let data = &env["data"];
    assert_eq!(exec, format!("{}|ABSENT|{}\n", data["env"]["WEB_URL"].as_str().unwrap(), data["env"]["STACK_UNVERIFIED"].as_str().unwrap()), "{env}");
    assert!(data["env"]["WEB_URL"].as_str().unwrap().contains("unverified.stack.invalid"), "{env}");
    assert!(data["unset"].as_array().unwrap().contains(&json!("WEB_PORT")), "{env}");
    let withheld: Vec<&str> = data["withheld"].as_array().unwrap().iter().map(|w| w["service"].as_str().unwrap()).collect();
    assert_eq!(withheld, ["web", "worker"], "{env}");
    assert!(data["env"].as_object().unwrap().keys().all(|k| !native::retired::VARIABLE_PREFIXES.iter().any(|p| k.starts_with(p))), "{env}");

    let out = fixture.ok(&["env", "--shell", "bash"]);
    let text = stdout(&out);
    assert!(text.contains("# stack: web not verified ("), "{text}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("not verified: web"));
    let script = format!("{text}\necho \"$WEB_URL|${{WEB_PORT-ABSENT}}|$PLAIN\"");
    let evaluated = Command::new("bash").args(["-c", &script]).env("WEB_PORT", "1").output().unwrap();
    assert_eq!(stdout(&evaluated), format!("{}|ABSENT|it's\n", data["env"]["WEB_URL"].as_str().unwrap()));
    let fish = stdout(&fixture.ok(&["env", "--shell", "fish"]));
    assert!(fish.contains("set -e WEB_PORT") && fish.contains("set -gx PATH (string split : -- "), "{fish}");
    let out = fixture.command_in(&fixture.app(), &["env", "--json", "--shell", "zsh"]).output().unwrap();
    assert_eq!(json_result(&out)["error"]["code"], "usage");
    assert_eq!(out.status.code(), Some(2));

    let app = fixture.app();
    let replies = fixture.mcp(&app, &[("stack_env", json!({ "dir": app }))]);
    assert_eq!(replies[0]["ok"], true, "{}", replies[0]);
    assert_eq!(replies[0]["data"]["env"]["WEB_URL"], data["env"]["WEB_URL"], "{}", replies[0]);
}

#[test]
fn the_direnv_hook_prints_without_a_project() {
    let fixture = Fixture::new("[bundle]\nname='test'\n");
    let elsewhere = fixture.root().join("bin");
    let hook = stdout(&fixture.ok_in(&elsewhere, &["hook", "direnv"]));
    assert!(hook.contains("eval \"$(stack env --shell bash)\"") && hook.contains("watch_file stack.toml stack.lock .stack/session.json"), "{hook}");
}

#[test]
fn completions_print_without_a_project() {
    let fixture = Fixture::new("[bundle]\nname='test'\n");
    let elsewhere = fixture.root().join("bin");
    for shell in ["bash", "zsh", "fish"] {
        let script = stdout(&fixture.ok_in(&elsewhere, &["completions", shell]));
        assert!(script.contains("stack") && script.contains("logs") && script.contains("completions"), "{shell}: {script}");
    }
}

#[test]
fn the_gc_agent_is_written_printed_and_removed_under_home_without_loading_anything() {
    let fixture = Fixture::new("[bundle]\nname='test'\n");
    let home = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let out = fixture.command_in(fixture.root(), args).env("HOME", home.path()).env_remove("XDG_CONFIG_HOME").output().unwrap();
        json_result(&out)
    };
    let expected = if cfg!(target_os = "macos") {
        home.path().join("Library/LaunchAgents/dev.stack.gc.plist")
    } else {
        home.path().join(".config/systemd/user/stack-gc.service")
    };
    let printed = run(&["setup", "--gc-agent", "--print", "--json"]);
    assert_eq!(printed["data"]["written"], false, "{printed}");
    assert!(printed["data"]["content"].as_str().unwrap().contains("--watch"));
    assert!(!expected.exists());

    let written = run(&["setup", "--gc-agent", "--json"]);
    assert_eq!(written["data"]["path"], expected.to_str().unwrap(), "{written}");
    assert_eq!(written["data"]["ran"], false);
    let content = fs::read_to_string(&expected).unwrap();
    assert!(content.contains("gc") && content.contains("--watch"), "{content}");
    assert!(content.contains(&fixture.root().join("state").display().to_string()), "{content}");
    let command = written["data"]["command"].as_str().unwrap();
    assert!(command.contains(if cfg!(target_os = "macos") { "launchctl bootstrap" } else { "systemctl --user" }), "{command}");

    let removed = run(&["setup", "--gc-agent", "--remove", "--json"]);
    assert_eq!(removed["data"]["removed"], true, "{removed}");
    assert!(!expected.exists());
    let error = run(&["setup", "--print", "--json"]);
    assert_eq!(error["error"]["code"], "usage", "--print needs --gc-agent: {error}");
}

#[test]
fn a_talkative_agent_loader_never_writes_into_the_json_result() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new("[bundle]\nname='test'\n");
    let home = tempfile::tempdir().unwrap();
    let shims = tempfile::tempdir().unwrap();
    for name in ["launchctl", "systemctl"] {
        let shim = shims.path().join(name);
        fs::write(&shim, "#!/bin/sh\necho \"loader says: $*\" || exit 1\nif test -n \"$LOADED\"; then touch \"$LOADED\"; else echo 'loader warns' >&2; fi\n").unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let run = |args: &[&str]| {
        let path = format!("{}:{}", shims.path().display(), fixture.path_var());
        fixture.command_in(fixture.root(), args).env("HOME", home.path()).env("PATH", path).env_remove("XDG_CONFIG_HOME").output().unwrap()
    };
    for args in [&["setup", "--gc-agent", "--enable", "--json"][..], &["setup", "--gc-agent", "--remove", "--enable", "--json"]] {
        let out = run(args);
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{args:?}: {text} {}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(text.matches('\n').count(), 1, "{args:?}: {text}");
        assert_eq!(json_result(&out)["data"]["ran"], true, "{args:?}: {text}");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(!text.contains("loader says:") && !said.contains("loader says:"), "{args:?}: {text} {said}");
        assert!(said.contains("loader warns"), "{args:?}: {said}");
    }
    for args in [&["setup", "--gc-agent", "--enable", "--json"][..], &["setup", "--gc-agent", "--remove", "--enable", "--json"]] {
        let marker = shims.path().join("loaded");
        let _ = fs::remove_file(&marker);
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let path = format!("{}:{}", shims.path().display(), fixture.path_var());
        let out = fixture
            .command_in(fixture.root(), args)
            .env("HOME", home.path())
            .env("PATH", path)
            .env("LOADED", &marker)
            .env_remove("XDG_CONFIG_HOME")
            .stderr(writer)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert_eq!(out.status.code(), Some(0), "{args:?}: {text}");
        assert_eq!(text.matches('\n').count(), 1, "{args:?}: {text}");
        assert_eq!(json_result(&out)["data"]["ran"], true, "{args:?}: {text}");
        assert!(marker.exists(), "{args:?}: the loader did not finish");
    }
    let out = run(&["setup", "--gc-agent", "--enable"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("loader says:"), "{}", String::from_utf8_lossy(&out.stdout));
}

#[test]
fn mcp_init_writes_a_project_in_dir_and_never_replaces_one() {
    let fixture = Fixture::new("[bundle]\nname='test'\n");
    fs::create_dir(fixture.root().join("fresh")).unwrap();
    let fresh = fixture.root().join("fresh").canonicalize().unwrap();
    let calls = [
        ("stack_init", json!({ "dir": fresh, "tools": ["python=3.13"], "services": ["redis@8"] })),
        ("stack_init", json!({ "dir": fresh })),
        ("stack_init", json!({ "dir": fixture.app(), "tools": [3] })),
    ];
    let replies = fixture.mcp(&fixture.app(), &calls);
    assert_eq!(replies[0]["data"]["services"], json!(["redis"]), "{}", replies[0]);
    assert_eq!(replies[0]["project"], fresh.to_str().unwrap());
    let written = fs::read_to_string(fresh.join("stack.toml")).unwrap();
    assert!(written.contains("python = \"3.13\""), "{written}");
    assert_eq!(replies[1]["error"]["code"], "project_exists", "{}", replies[1]);
    assert_eq!(replies[2]["error"]["code"], "usage", "{}", replies[2]);
}

#[test]
fn init_detect_adds_what_the_checkout_suggests_on_the_cli_and_over_mcp() {
    let fixture = Fixture::new("[bundle]\nname='test'\n");
    let make = |name: &str| {
        let dir = fixture.root().join(name);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(".python-version"), "3.12\n").unwrap();
        fs::write(dir.join("uv.lock"), "").unwrap();
        fs::write(dir.join("compose.yml"), "services:\n  db:\n    image: postgres:17\n").unwrap();
        dir.canonicalize().unwrap()
    };
    let cli = make("cli");
    let out = fixture.command_in(&cli, &["-C", cli.to_str().unwrap(), "init", "--detect", "--tool", "python=3.13", "--json"]).output().unwrap();
    let result = json_result(&out);
    assert_eq!(result["data"]["tools"], json!(["python", "uv"]), "{result}");
    assert_eq!(result["data"]["services"], json!(["postgres"]), "{result}");
    assert_eq!(
        result["data"]["detected"],
        json!([
            { "kind": "tool", "name": "uv", "value": "latest", "source": "uv.lock" },
            { "kind": "service", "name": "postgres", "value": "postgres@17", "source": "compose.yml" }
        ]),
        "{result}"
    );
    let written = fs::read_to_string(cli.join("stack.toml")).unwrap();
    assert!(written.contains("python = \"3.13\"") && written.contains("version = \"17\""), "{written}");

    let mcp = make("mcp");
    let plain = make("plain");
    let replies = fixture.mcp(&fixture.app(), &[("stack_init", json!({ "dir": mcp, "detect": true })), ("stack_init", json!({ "dir": plain }))]);
    assert_eq!(replies[0]["data"]["tools"], json!(["python", "uv"]), "{}", replies[0]);
    assert_eq!(replies[0]["data"]["detected"][0], json!({ "kind": "tool", "name": "python", "value": "3.12", "source": ".python-version" }), "{}", replies[0]);
    assert_eq!(replies[0]["data"]["images"], result["data"]["images"]);
    assert_eq!(replies[0]["data"]["images"][0]["proposed"], "postgres@17");
    for field in ["warnings", "images"] {
        assert!(replies[1]["data"].get(field).is_none(), "{}", replies[1]);
    }
    assert!(replies[1]["data"].get("detected").is_none(), "{}", replies[1]);
    assert_eq!(replies[1]["data"]["tools"], json!([]), "{}", replies[1]);
}

#[test]
fn detection_discloses_migration_gaps_on_both_transports_without_echoing_secrets() {
    const INPUT: &str = "mise.toml";
    const ORIGINAL: &str = "[env]\nACCESS_TOKEN='private-value'\n";
    let fixture = Fixture::new("[bundle]\nname='test'\n");
    let make = |name: &str| {
        let dir = fixture.root().join(name);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("package.json"), r#"{"engines":{"node":">=20 <23"},"packageManager":"pnpm@9.15.9"}"#).unwrap();
        fs::write(dir.join(INPUT), ORIGINAL).unwrap();
        fs::write(dir.join("compose.yml"), "services:\n  db:\n    image: pgvector/pgvector:pg17\n    environment:\n      POSTGRES_DB: search\n      POSTGRES_PASSWORD: private-value\n").unwrap();
        dir.canonicalize().unwrap()
    };
    let cli = make("cli");
    let mcp = make("mcp");
    let out = fixture.command_in(&cli, &["-C", cli.to_str().unwrap(), "init", "--detect", "--json"]).output().unwrap();
    let result = json_result(&out);
    let replies = fixture.mcp(&fixture.app(), &[("stack_init", json!({ "dir": mcp, "detect": true }))]);
    for field in ["warnings", "images", "detected"] {
        assert_eq!(replies[0]["data"][field], result["data"][field]);
    }
    assert!(result["data"]["warnings"][0].as_str().unwrap().contains("ACCESS_TOKEN"));
    let gaps = result["data"]["images"][0]["unsupported"].to_string();
    assert!(gaps.contains("pgvector") && gaps.contains("POSTGRES_DB=search"), "{gaps}");
    for (dir, reply) in [(&cli, &result), (&mcp, &replies[0])] {
        let written = fs::read_to_string(dir.join("stack.toml")).unwrap();
        assert!(written.contains("node = \">=20 <23\"") && written.contains("pnpm = \"9.15.9\""), "{written}");
        assert!(!reply.to_string().contains("private-value") && !written.contains("private-value"));
        assert_eq!(fs::read_to_string(dir.join(INPUT)).unwrap(), ORIGINAL);
        fs::remove_file(dir.join(INPUT)).unwrap();
    }
}
