//! CLI and stdio MCP, with no developer HOME, credentials or project state.
//! STACK_TEST_BINARY selects the packaged artifact in the Services matrix.
#![cfg(unix)]

use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

struct Fixture {
    _dir: tempfile::TempDir,
    work: PathBuf,
    app: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().canonicalize().unwrap();
        for d in ["home", "state", "cache", "data", "app"] {
            fs::create_dir(work.join(d)).unwrap();
        }
        Self { _dir: dir, app: work.join("app"), work }
    }

    fn command(&self) -> Command {
        let path = std::env::var_os("STACK_TEST_BINARY").map(PathBuf::from).unwrap_or_else(|| env!("CARGO_BIN_EXE_stack").into());
        let mut cmd = Command::new(path.canonicalize().unwrap());
        cmd.current_dir(&self.app)
            .env_clear()
            .env("HOME", self.work.join("home"))
            .env("LC_NUMERIC", "C")
            .env("CI", "yes")
            .env("AWS_SECRET_ACCESS_KEY", "fixture-only")
            .env("SSH_AUTH_SOCK", "/nonexistent/test-agent")
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("STACK_STATE_DIR", self.work.join("state"))
            .env("STACK_CACHE_DIR", self.work.join("cache"))
            .env("STACK_DATA_DIR", self.work.join("data"));
        cmd
    }

    fn mcp(&self, args: &[&str], requests: &[Value]) -> Vec<Value> {
        let mut child = self.command().arg("mcp").args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        {
            let mut stdin = child.stdin.take().unwrap();
            writeln!(stdin, "{}", json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{}})).unwrap();
            for (i, r) in requests.iter().enumerate() {
                let mut r = r.clone();
                r["id"] = json!(i + 1);
                r["jsonrpc"] = json!("2.0");
                writeln!(stdin, "{r}").unwrap();
            }
        }
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        let mut replies: Vec<Value> = String::from_utf8(out.stdout).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        replies.sort_by_key(|v| v["id"].as_u64().unwrap());
        assert_eq!(replies.len(), requests.len() + 1);
        replies
    }
}

fn call(name: &str, args: Value) -> Value {
    json!({"method":"tools/call","params":{"name":name,"arguments":args}})
}

#[test]
fn advisory_security_check_is_read_only_and_passes_through_doctor_failures_and_mcp() {
    let f = Fixture::new();
    fs::set_permissions(&f.app, fs::Permissions::from_mode(0o500)).unwrap();
    let out = f.command().args(["doctor", "--json"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let checks = report["data"].as_array().unwrap();
    let names: Vec<_> = checks.iter().map(|v| v["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["git", "tar", "state_dir", "storage", "security", "stack"]);
    assert!(checks.iter().all(|v| v["ok"] == true && (v["name"] == "security") == v.get("security").is_some()));
    let row = &checks[4];
    assert_eq!(row.as_object().unwrap().len(), 4);
    let s = &row["security"];
    assert_eq!(s["platform"], std::env::consts::OS);
    assert_eq!(s["arch"], std::env::consts::ARCH);
    assert_eq!(s["stack_enforcing"], false);
    assert_eq!(s.as_object().unwrap().len(), 8 + usize::from(s.get("os_release").is_some()));
    for key in ["pidfd", "landlock", "seccomp", "user_namespaces", "seatbelt"] {
        for field in ["status", "support", "policy", "enforcement", "reason"] {
            assert!(s[key][field].as_str().is_some_and(|v| !v.is_empty()));
            if field != "reason" && ((key == "seatbelt") != cfg!(target_os = "macos")) {
                assert_eq!(s[key][field], "not_applicable");
            }
        }
    }
    if cfg!(target_os = "macos") && Path::new("/usr/bin/sandbox-exec").is_file() {
        let seatbelt = &s["seatbelt"];
        assert_eq!(seatbelt["support"], "available");
        assert_eq!(seatbelt["details"]["deprecated"], true);
        for field in ["enforcement", "policy", "status"] {
            assert_eq!(seatbelt[field], "unknown");
        }
    }
    if cfg!(target_os = "linux") {
        for key in ["pidfd", "landlock", "seccomp"] {
            assert!(matches!(s[key]["status"].as_str(), Some("available" | "unavailable" | "unknown")));
        }
        if s["landlock"]["status"] == "available" {
            let d = &s["landlock"]["details"];
            let abi = d["abi"].as_u64().unwrap();
            assert!(abi > 0);
            assert_eq!(d["scope"], abi >= 6);
        }
        if fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns").is_ok_and(|v| v.trim() == "1") {
            assert_eq!(s["user_namespaces"]["policy"], "unavailable");
        }
        if std::env::var_os("STACK_REQUIRE_M1").is_some() {
            assert_eq!(s["pidfd"]["status"], "available");
            for key in ["landlock", "seccomp"] {
                assert_ne!(s[key]["status"], "unknown", "{s}");
            }
        }
    }
    let plain = f.command().arg("doctor").output().unwrap();
    let plain = String::from_utf8(plain.stdout).unwrap();
    assert!(plain.contains("ok    security") && plain.contains("report only (no Stack containment active)"), "{plain}");
    let rpc = f.mcp(&[], &[call("stack_doctor", json!({"dir": f.app}))]);
    assert_eq!(&rpc[1]["result"]["structuredContent"]["data"][4], row);

    // The native runtime needs git and tar. Their absence alone should count.
    let out = f.command().env("PATH", f.work.join("empty")).args(["doctor", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(70));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["error"]["code"], "doctor_failed");
    assert_eq!(report["error"]["message"], "2 check(s) failed");
    assert_eq!(&report["error"]["details"][4], row);
    assert_eq!(fs::read_dir(&f.app).unwrap().count(), 0);
    fs::set_permissions(&f.app, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn scoped_mcp_keeps_shared_snapshot_and_fleet_operations_out_of_both_profiles() {
    let f = Fixture::new();
    let git = |args: &[&str]| {
        let status = Command::new("git").env_clear().env("HOME", f.work.join("home")).env("PATH", "/usr/bin:/bin")
            .current_dir(&f.app).args(args).status().unwrap();
        assert!(status.success(), "git {args:?}");
    };
    git(&["init", "-q"]);
    fs::write(f.app.join("stack.toml"), "[env]\nMARK = 'app'\n").unwrap();
    git(&["add", "stack.toml"]);
    git(&["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-qm", "fixture"]);
    let other = f.work.join("other");
    git(&["worktree", "add", "-q", "--detach", other.to_str().unwrap()]);
    std::os::unix::fs::symlink(&other, f.app.join("alias")).unwrap();
    let requests = [
        json!({"method":"tools/list"}),
        call("stack_status", json!({"dir": other})),
        call("stack_status", json!({"dir": f.app.join("alias")})),
        call("stack_down", json!({"labels":{"run":"1"},"purge":true})),
        call("stack_logs", json!({"project":true})),
        call("stack_status", json!({"all":true})),
        call("stack_ps", json!({"worktrees":true})),
        call("stack_gc", json!({})),
        call("stack_mv", json!({"from": other, "to": f.app})),
        call("stack_snapshot_save", json!({"name":"shared"})),
        call("stack_snapshot_list", json!({})),
        call("stack_snapshot_restore", json!({"name":"shared"})),
        call("stack_snapshot_rm", json!({"name":"shared"})),
        call("stack_up", json!({"from_snapshot":"shared"})),
    ];
    for profile in ["full", "core"] {
        let replies = f.mcp(&["--scope", ".", "--profile", profile], &requests);
        let instructions = replies[0]["result"]["instructions"].as_str().unwrap();
        assert!(instructions.contains("--scope") && !instructions.contains("project: true"));
        let list = replies[1]["result"]["tools"].as_array().unwrap();
        assert!(list.iter().any(|t| t["name"] == "stack_up"));
        for tool in list {
            let name = tool["name"].as_str().unwrap();
            assert!(!matches!(name, "stack_ps" | "stack_gc" | "stack_mv") && !name.starts_with("stack_snapshot_"));
            let props = &tool["inputSchema"]["properties"];
            for key in ["project", "all", "labels", "from_snapshot"] {
                if name != "stack_up" || key != "labels" {
                    assert!(props.get(key).is_none(), "{name}: {key}");
                }
            }
        }
        for reply in &replies[2..] {
            assert_eq!(reply["result"]["structuredContent"]["error"]["code"], "scope_denied", "{reply}");
        }
    }
    let inv = f.mcp(&["--scope", "."], &[call("stack_inspect", json!({})), call("stack_errors", json!({}))]);
    assert_eq!(inv[1]["result"]["structuredContent"]["project"], json!(f.app));
    assert_eq!(inv[1]["result"]["structuredContent"]["ok"], true);
    assert_eq!(inv[2]["result"]["structuredContent"]["ok"], true);
    assert!(f.command().arg("compile").output().unwrap().status.success());
    // Starting here must not run the normal machine-wide pre-start GC pass.
    fs::create_dir_all(f.work.join("state/sessions")).unwrap();
    fs::write(f.work.join("state/sessions/sibling.json"), b"{").unwrap();
    let launched = f.mcp(&["--scope", "."], &[call("stack_up", json!({})), call("stack_down", json!({}))]);
    assert_eq!(launched[1]["result"]["structuredContent"]["ok"], true, "{launched:?}");
    assert!(!launched[1].to_string().contains("sibling.json"));
    assert_eq!(launched[2]["result"]["structuredContent"]["ok"], true);
    fs::remove_file(f.app.join("stack.toml")).unwrap();
    std::os::unix::fs::symlink(other.join("stack.toml"), f.app.join("stack.toml")).unwrap();
    let inv = f.mcp(&["--scope", "."], &[call("stack_inspect", json!({}))]);
    assert_eq!(inv[1]["result"]["structuredContent"]["error"]["code"], "scope_denied");
}

#[test]
fn clean_env_is_opt_in_for_cli_and_mcp_and_a_project_can_require_it() {
    use std::os::unix::ffi::OsStringExt;
    let f = Fixture::new();
    let project = r#"[env]
MARK = "explicit"
[tasks.show]
run = "env"
services = []
"#;
    let manifest = f.app.join("stack.toml");
    fs::write(&manifest, project).unwrap();
    let clean = |text: &str| {
        for var in ["MARK=explicit", "HOME=", "PATH=", "CI=yes", "STACK_DATA_DIR=", "STACK_STATE_DIR="] {
            assert!(text.lines().any(|line| line.starts_with(var)), "{var} missing from {text}");
        }
        for var in ["AWS_SECRET_ACCESS_KEY", "SSH_AUTH_SOCK", "LC_NUMERIC", "FNOX_PROFILE", "NONUTF8"] {
            assert!(!text.contains(var), "{var} in {text}");
        }
    };
    let interactive = |args: &[&str]| {
        let out = f.command().args(args).env("NONUTF8", std::ffi::OsString::from_vec(vec![0xff])).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    assert!(f.command().arg("compile").output().unwrap().status.success());
    assert!(interactive(&["exec", "--", "env"]).contains("AWS_SECRET_ACCESS_KEY=fixture-only"));
    clean(&interactive(&["exec", "--clean-env", "--", "env"]));
    clean(&interactive(&["run", "--clean-env", "show"]));
    let replies = f.mcp(&["--scope", "."], &[
        call("stack_exec", json!({"command":["env"],"clean_env":true})),
        call("stack_run", json!({"task":"show","clean_env":true})),
        call("stack_exec", json!({"command":["env"],"clean_env":"true"})),
        call("stack_exec", json!({"command":["env"]})),
    ]);
    for v in &replies[1..=2] {
        clean(v["result"]["structuredContent"]["data"]["stdout"].as_str().unwrap());
    }
    assert_eq!(replies[3]["result"]["structuredContent"]["error"]["code"], "usage");
    assert!(replies[4].to_string().contains("AWS_SECRET_ACCESS_KEY=fixture-only"));
    fs::write(&manifest, format!("{project}\n[security]\nclean_env = true\n")).unwrap();
    clean(&interactive(&["exec", "--", "env"]));
    let replies = f.mcp(&["--scope", "."], &[call("stack_run", json!({"task":"show","clean_env":false}))]);
    clean(replies[1]["result"]["structuredContent"]["data"]["stdout"].as_str().unwrap());
    let out = f.command().args(["run", "--json", "show"]).output().unwrap();
    assert!(out.status.success());
    clean(serde_json::from_slice::<Value>(&out.stdout).unwrap()["data"]["stdout"].as_str().unwrap());

    fs::write(manifest, "[security]\nclean_en = true\n").unwrap();
    let bad = f.command().args(["exec", "--", "touch", "ran"]).output().unwrap();
    assert!(!bad.status.success() && !f.app.join("ran").exists());
}
