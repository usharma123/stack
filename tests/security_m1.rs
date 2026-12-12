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
