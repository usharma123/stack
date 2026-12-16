//! CLI and stdio MCP, with no developer HOME, credentials or project state.
//! STACK_TEST_BINARY selects the packaged artifact in the Services matrix.
#![cfg(unix)]

#[path = "support/releases.rs"]
mod releases;
#[path = "security_m1/live.rs"]
mod live;
#[path = "security_m1/probes.rs"]
mod probes;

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
    data: PathBuf,
    state: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let work = dir.path().canonicalize().unwrap();
        for d in ["home", "state", "cache", "data", "app"] {
            fs::create_dir(work.join(d)).unwrap();
        }
        Self { _dir: dir, app: work.join("app"), data: work.join("data"), state: work.join("state"), work }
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
            .env("STACK_STATE_DIR", &self.state)
            .env("STACK_CACHE_DIR", self.work.join("cache"))
            .env("STACK_DATA_DIR", &self.data);
        cmd
    }

    fn mcp(&self, args: &[&str], requests: &[Value]) -> Vec<Value> {
        let mut child = self.command().arg("mcp").args(args)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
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
        // Cover the entire transcript, including the server's diagnostics
        // and the text mirror, before parsing or displaying any reply.
        live::safe(&out.stdout);
        live::safe(&out.stderr);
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
    fs::write(f.app.join("stack.toml"), "[env]\nMARK = 'explicit'\n").unwrap();
    let rpc = f.mcp(&["--scope", "."], &[call("stack_doctor", json!({}))]);
    let sample = &rpc[1]["result"]["structuredContent"]["data"];
    let names: Vec<_> = sample.as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["git", "tar", "state_dir", "storage", "security", "stack", "project"]);
    assert_eq!(sample[6]["ok"], true);
    fs::write(f.app.join("stack.toml"), "[security]\nlocal_endpoints = 'unknown'\n").unwrap();
    let invalid = f.command().args(["doctor", "--json"]).output().unwrap();
    let reply: Value = serde_json::from_slice(&invalid.stdout).unwrap();
    assert_eq!(reply["error"]["code"], "doctor_failed");
    assert_eq!(reply["error"]["details"][4]["ok"], true);
    assert_eq!(reply["error"]["details"][6]["name"], "project");
    assert_eq!(reply["error"]["details"][6]["ok"], false);
    assert!(!f.app.join("stack.lock").exists());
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
        call("stack_up", json!({"prepared":true})),
        call("stack_run", json!({"task":"test","up":true,"prepared":true})),
        call("stack_up", json!({"replace_stale":true})),
        call("stack_run", json!({"task":"test","replace_stale":true})),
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
            for key in ["project", "all", "labels", "from_snapshot", "prepared", "replace_stale"] {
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

#[test]
fn incompatible_managed_endpoints_are_refused_before_locks_or_data() {
    let f = Fixture::new();
    for (mode, service, extra, code) in [
        ("auth", "preset = 'postgres'\nversion = '16'", "", "invalid_service"),
        ("uds", "preset = 'postgres'\nversion = '17'\nready_port = 9876", "", "invalid_service"),
        ("auth", "preset = 'redis'\nversion = '8'", "[tools]\nfnox = '1.39.0'\n[tasks.test]\nrun = 'true'\nsecrets = ['REDISCLI_AUTH']", "invalid_secret"),
        ("auth", "preset = 'redis'\nversion = '8'", "[services.worker]\nrun = 'true'\nsecrets = ['REDISCLI_AUTH']", "invalid_secret"),
        ("uds", "preset = 'redis'\nversion = '8'", "[services.worker]\nrun = 'true'\nsecrets = ['VALKEYCLI_AUTH']", "invalid_secret"),
        ("uds", "preset = 'redis'\nversion = '8'", "[tools]\nfnox = '1.39.0'\n[tasks.test]\nrun = 'true'\nsecrets = ['REDIS_SOCKET']", "invalid_secret"),
        ("auth", "preset = 'redis'\nversion = '6'", "", "invalid_service"),
        ("auth", "preset = 'redis'\nversion = '8'", "[services.redis]\nrun = 'true'", "invalid_service"),
        ("auth", "preset = 'postgres'\nversion = '17'", "[services.database]\nrun = 'true'", "invalid_service"),
        ("auth", "preset = 'redis'\nversion = '8'", "[env]\nVALKEYCLI_AUTH='synthetic'", "invalid_env"),
        ("auth", "preset = 'nats'\nversion = 'latest'", "", "invalid_service"),
        ("auth", "run = 'sleep 1'", "", "invalid_service"),
        ("auth", "preset = 'postgres'\nversion = '17'", "[env]\nDATABASE_URL='postgresql://localhost/other'", "invalid_env"),
        ("uds", "preset = 'postgres'\nversion = '17'", "[env]\nPGHOSTADDR='127.0.0.2'", "invalid_env"),
        ("auth", "preset = 'redis'\nversion = '8'", "[env]\nREDISCLI_AUTH='synthetic'", "invalid_env"),
        ("uds", "preset = 'redis'\nversion = '8'", "[env]\nREDIS_SOCKET='/tmp/other'", "invalid_env"),
    ] {
        let manifest = format!("[security]\nlocal_endpoints = '{mode}'\n[services.db]\n{service}\n{extra}\n");
        fs::write(f.app.join("stack.toml"), manifest).unwrap();
        let out = f.command().args(["compile", "--json"]).output().unwrap();
        let result: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(!out.status.success(), "{result}");
        assert_eq!(result["error"]["code"], code, "{result}");
        assert!(!f.app.join("stack.lock").exists());
        assert!(!f.state.join("data").exists());
        assert!(!f.state.join("supervisors").exists());
    }
}

#[test]
fn legacy_keeps_explicit_endpoint_settings_and_caller_redis_variables() {
    let f = Fixture::new();
    fs::write(f.app.join("stack.toml"), "[env]\nREDIS_URL='redis://user:disposable%21@localhost:65000'\n").unwrap();
    assert!(f.command().arg("compile").output().unwrap().status.success());
    let result = f.command().env("REDISCLI_AUTH", "synthetic").env("REDIS_SOCKET", "/fixture")
        .args(["exec", "--json", "--", "sh", "-c", r#"printf '%s:%s:%s' "$REDIS_URL" "$REDISCLI_AUTH" "$REDIS_SOCKET""#]).output().unwrap();
    assert!(result.status.success(), "{result:?}");
    let result: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(result["data"]["stdout"], "redis://user:disposable%21@localhost:65000:synthetic:/fixture");
}
