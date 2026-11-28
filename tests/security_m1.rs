#![cfg(unix)]
//! M1 cross-platform local security foundation regression tests:
//! - read-only `stack doctor` OS security capability reporting;
//! - `--clean-env` / `[security] clean_env = true` / MCP `clean_env: true`;
//! - `stack mcp --scope <dir>` authorization across paths, symlinks, roots, upward discovery,
//!   machine-wide tools, and fleet selectors;
//! - live Postgres + Redis `[security] local_endpoints = "auth"` (ephemeral TCP auth, zero
//!   credential leakage, rotation on restart, snapshot save/restore, cross-mode legacy<->auth);
//! - live Postgres + Redis `[security] local_endpoints = "uds"` (`0700` Unix domain sockets,
//!   zero TCP listener, ephemeral auth required, cleanup on `down`).

use serde_json::{json, Value};
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

fn stack_bin() -> PathBuf {
    std::env::var_os("STACK_TEST_BINARY")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_stack")))
}

fn mise_data_dir(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let set = |name: &str| var(name).filter(|v| !v.is_empty());
    set("MISE_DATA_DIR")
        .map(PathBuf::from)
        .or_else(|| set("XDG_DATA_HOME").map(|d| PathBuf::from(d).join("mise")))
        .or_else(|| set("HOME").map(|h| PathBuf::from(h).join(".local/share/mise")))
}

fn live_installs() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join("mise")).find(|m| m.is_file())?;
    let installs = mise_data_dir(|name| std::env::var_os(name))?.join("installs");
    let has = |tool: &str, major: &str, bin: &str| {
        fs::read_dir(installs.join(tool)).into_iter().flatten().flatten().any(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            (name == major || name.starts_with(&format!("{major}.")))
                && e.path().join("bin").join(bin).is_file()
        })
    };
    (has("postgres", "17", "postgres")
        && has("postgres", "17", "psql")
        && has("redis", "8", "redis-server")
        && has("redis", "8", "redis-cli"))
    .then_some(installs)
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn tcp_accepting(port: u16) -> bool {
    TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_millis(250)).is_ok()
}

struct Harness {
    dir: tempfile::TempDir,
    project: PathBuf,
}

impl Harness {
    fn new(manifest: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("app");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("stack.toml"), manifest).unwrap();
        git(&project, &["init", "-q", "-b", "main"]);
        git(&project, &["config", "user.email", "test@example.invalid"]);
        git(&project, &["config", "user.name", "Test"]);
        git(&project, &["add", "stack.toml"]);
        git(&project, &["commit", "-q", "-m", "init"]);
        Self { dir, project }
    }

    fn state_dir(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    fn cache_dir(&self) -> PathBuf {
        self.dir.path().join("cache")
    }

    fn supervisor_dir(&self) -> PathBuf {
        let canon = self.project.canonicalize().unwrap();
        stack::supervisor::dir(&self.state_dir(), &canon)
    }

    fn run_with_env(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        let mut stdout = tempfile::tempfile().unwrap();
        let mut stderr = tempfile::tempfile().unwrap();
        let mut cmd = Command::new(stack_bin());
        cmd.args(["-C", self.project.to_str().unwrap()])
            .args(args)
            .env("STACK_STATE_DIR", self.state_dir())
            .env("STACK_CACHE_DIR", self.cache_dir())
            .env_remove("STACK_COMMAND_MARK")
            .env_remove("STACK_SESSION")
            .env_remove("DATABASE_URL")
            .env_remove("PGHOST")
            .env_remove("PGPORT")
            .env_remove("PGUSER")
            .env_remove("PGDATABASE")
            .env_remove("PGPASSWORD")
            .env_remove("REDIS_URL")
            .env_remove("REDIS_SOCKET")
            .env_remove("REDISCLI_AUTH")
            .stdin(Stdio::null())
            .stdout(stdout.try_clone().unwrap())
            .stderr(stderr.try_clone().unwrap())
            .process_group(0);
        for &(k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().unwrap();
        let timeout = Duration::from_secs(if args.contains(&"up") { 150 } else { 90 });
        let started = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if started.elapsed() >= timeout {
                // SAFETY: still-unreaped child leading its own process group.
                unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                let _ = child.kill();
                break child.wait().unwrap();
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let read = |file: &mut fs::File| {
            let mut bytes = Vec::new();
            file.rewind().unwrap();
            file.read_to_end(&mut bytes).unwrap();
            bytes
        };
        Output { status, stdout: read(&mut stdout), stderr: read(&mut stderr) }
    }

    fn ok_with_env(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Value {
        let full: Vec<&str> = std::iter::once("--json").chain(args.iter().copied()).collect();
        let out = self.run_with_env(&full, extra_env);
        let text = String::from_utf8_lossy(&out.stdout);
        let parsed: Value = serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("{args:?}: {e}\nstdout: {text}\nstderr: {}", String::from_utf8_lossy(&out.stderr)));
        assert!(
            out.status.success() && parsed["ok"] == true,
            "{args:?} failed:\nstdout: {parsed}\nstderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        parsed["data"].clone()
    }

    fn ok(&self, args: &[&str]) -> Value {
        self.ok_with_env(args, &[])
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = self.run_with_env(&["down"], &[]);
    }
}

/// Assert `needle` does not appear in any public/persisted metadata file of `h` (excluding
/// `<supervisor_dir>/auth/`, which holds the `0600` runtime session auth store).
fn assert_no_metadata_leak(h: &Harness, needles: &[&str]) {
    let auth_dir = h.supervisor_dir().join("auth");
    let mut files = vec![
        h.project.join("stack.lock"),
        h.project.join(".config/mise/conf.d/stack.toml"),
        h.project.join(".stack/session.json"),
    ];
    let mut walk = vec![h.state_dir()];
    while let Some(dir) = walk.pop() {
        if dir == auth_dir {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let p = entry.path();
            if p == auth_dir {
                continue;
            }
            if p.is_dir() {
                // Skip Postgres/Redis binary data directories.
                if p.file_name().and_then(|n| n.to_str()) == Some("data") && p.parent() == Some(&h.state_dir()) {
                    continue;
                }
                walk.push(p);
            } else if p.is_file() {
                files.push(p);
            }
        }
    }
    for path in files {
        let Ok(bytes) = fs::read(&path) else { continue };
        let text = String::from_utf8_lossy(&bytes);
        for &needle in needles {
            assert!(
                !text.contains(needle),
                "ephemeral credential leaked into {}",
                path.display()
            );
        }
    }
}

fn check_ps_no_leak(pids: &[u32], needles: &[&str]) {
    let pid_list = pids.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
    let out = Command::new("ps")
        .args(["-ww", "-p", &pid_list, "-o", "args="])
        .output()
        .unwrap();
    let argv = String::from_utf8_lossy(&out.stdout);
    for &needle in needles {
        assert!(!argv.contains(needle), "ephemeral credential appeared in process argv: {argv}");
    }
}

#[test]
fn doctor_reports_read_only_security_capabilities() {
    let h = Harness::new("[env]\nAPP_MODE = 'test'\n");
    let before: Vec<_> = fs::read_dir(&h.project)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    let data = h.ok(&["doctor"]);
    let checks = data.as_array().expect("doctor returns check array");
    let sec = checks
        .iter()
        .find(|c| c["name"] == "security")
        .expect("doctor includes security check");
    assert_eq!(sec["ok"], true, "{sec}");
    let caps = &sec["capabilities"];
    assert_eq!(caps["uds_supported"], true, "{caps}");
    assert_eq!(caps["local_auth_presets"], json!(["postgres", "redis"]));
    assert!(caps["uds_permission_limits"].as_str().unwrap().contains("0700"));
    #[cfg(target_os = "macos")]
    {
        assert_eq!(caps["macos"]["seatbelt_deprecated"], true);
        assert_eq!(caps["macos"]["pidfd_supported"], false);
        assert_eq!(caps["macos"]["namespaces_supported"], false);
        assert_eq!(caps["macos"]["platform_binary_env_hidden"], true);
    }
    #[cfg(target_os = "linux")]
    {
        assert!(caps["linux"].is_object());
        assert!(caps["linux"]["seccomp_supported"].is_boolean());
        assert!(caps["linux"]["pidfd_supported"].is_boolean());
    }
    let after: Vec<_> = fs::read_dir(&h.project)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(before, after, "doctor must stay read-only in project dir");
}

#[test]
fn clean_env_strips_ambient_vars_for_exec_and_policy() {
    if live_installs().is_none() && std::env::var_os("PATH").is_none_or(|p| !std::env::split_paths(&p).any(|d| d.join("mise").is_file())) {
        eprintln!("skipping clean_env test: mise not on PATH");
        return;
    }
    let h = Harness::new("[env]\nSTACK_KEPT = 'from-stack'\n\n[tasks.dump]\nrun = 'env'\n");
    h.ok(&["compile"]);
    let dummy_env = [
        ("AWS_SECRET_ACCESS_KEY", "dummy-aws-secret-value"),
        ("SSH_AUTH_SOCK", "/tmp/dummy-ssh-agent.sock"),
        ("AMBIENT_DUMMY_VAR", "ambient-should-strip"),
    ];

    // Default (without --clean-env): ambient vars pass through for backward compatibility.
    let default_out = h.ok_with_env(&["exec", "--", "env"], &dummy_env);
    let stdout = default_out["stdout"].as_str().unwrap();
    assert!(stdout.contains("AMBIENT_DUMMY_VAR=ambient-should-strip"), "{stdout}");
    assert!(stdout.contains("STACK_KEPT=from-stack"), "{stdout}");

    // With --clean-env: ambient secrets stripped; stack [env] and PATH preserved.
    let clean_out = h.ok_with_env(&["exec", "--clean-env", "--", "env"], &dummy_env);
    let stdout = clean_out["stdout"].as_str().unwrap();
    assert!(!stdout.contains("AWS_SECRET_ACCESS_KEY="), "{stdout}");
    assert!(!stdout.contains("SSH_AUTH_SOCK="), "{stdout}");
    assert!(!stdout.contains("AMBIENT_DUMMY_VAR="), "{stdout}");
    assert!(stdout.contains("STACK_KEPT=from-stack"), "{stdout}");
    assert!(stdout.contains("PATH="), "{stdout}");

    // With [security] clean_env = true in stack.toml: applies automatically to both exec and run.
    fs::write(
        h.project.join("stack.toml"),
        "[security]\nclean_env = true\n\n[env]\nSTACK_KEPT = 'from-stack'\n\n[tasks.dump]\nrun = 'env'\n",
    )
    .unwrap();
    h.ok(&["compile"]);
    let policy_exec = h.ok_with_env(&["exec", "--", "env"], &dummy_env);
    let stdout = policy_exec["stdout"].as_str().unwrap();
    assert!(!stdout.contains("AWS_SECRET_ACCESS_KEY="), "{stdout}");
    assert!(!stdout.contains("AMBIENT_DUMMY_VAR="), "{stdout}");
    assert!(stdout.contains("STACK_KEPT=from-stack"), "{stdout}");

    let policy_run = h.ok_with_env(&["run", "dump"], &dummy_env);
    let stdout = policy_run["stdout"].as_str().unwrap();
    assert!(!stdout.contains("AWS_SECRET_ACCESS_KEY="), "{stdout}");
    assert!(!stdout.contains("AMBIENT_DUMMY_VAR="), "{stdout}");
    assert!(stdout.contains("STACK_KEPT=from-stack"), "{stdout}");
}

#[test]
fn scoped_mcp_enforces_scope_across_paths_symlinks_roots_discovery_and_fleet() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let parent_with_manifest = root.join("parent");
    let scoped = parent_with_manifest.join("scoped");
    let sub = scoped.join("sub");
    let outside = root.join("outside");
    fs::create_dir_all(&sub).unwrap();
    fs::create_dir_all(&outside).unwrap();
    // Place a stack.toml ABOVE `scoped` to test upward discovery clamping.
    fs::write(parent_with_manifest.join("stack.toml"), "[env]\nPARENT = '1'\n").unwrap();
    fs::write(outside.join("stack.toml"), "[env]\nOUTSIDE = '1'\n").unwrap();
    // Symlink inside `scoped` pointing to `outside`.
    std::os::unix::fs::symlink(&outside, scoped.join("escape-link")).unwrap();

    let mut child = Command::new(stack_bin())
        .args(["mcp", "--scope", scoped.to_str().unwrap()])
        .env("STACK_STATE_DIR", root.join("state"))
        .env("STACK_CACHE_DIR", root.join("cache"))
        .env("AMBIENT_MCP_SECRET", "must-strip-in-mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let mut send = |msg: Value| -> Value {
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("invalid JSON {line:?}: {e}"))
    };

    // 1. Initialize advertises --scope restriction.
    let init = send(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "test", "version": "1" } }
    }));
    assert!(
        init["result"]["instructions"].as_str().unwrap().contains("--scope"),
        "{init}"
    );

    // 2. Upward discovery from `sub` MUST stop at `scoped`, NEVER finding `parent/stack.toml`.
    let res = send(json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": { "name": "stack_inspect", "arguments": { "dir": sub } }
    }));
    assert_eq!(res["result"]["structuredContent"]["error"]["code"], "manifest_missing", "{res}");

    // 3. Now put stack.toml inside `scoped` and verify in-scope inspect (explicit dir and omitted dir).
    fs::write(scoped.join("stack.toml"), "[env]\nIN_SCOPE = 'yes'\n").unwrap();
    let ok_explicit = send(json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": { "name": "stack_inspect", "arguments": { "dir": sub } }
    }));
    assert_eq!(ok_explicit["result"]["structuredContent"]["ok"], true, "{ok_explicit}");
    assert_eq!(ok_explicit["result"]["structuredContent"]["project"], json!(scoped));

    let ok_default = send(json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": { "name": "stack_inspect", "arguments": {} }
    }));
    assert_eq!(ok_default["result"]["structuredContent"]["ok"], true, "{ok_default}");
    assert_eq!(ok_default["result"]["structuredContent"]["project"], json!(scoped));

    // 4. Outside dir, non-existent outside path, `..` traversal, and symlink escape -> scope_denied.
    let escape_cases = [
        ("outside dir", outside.display().to_string()),
        ("nonexistent outside", root.join("does-not-exist-outside").display().to_string()),
        ("dotdot traversal", format!("{}/../outside", scoped.display())),
        ("symlink escape", scoped.join("escape-link").display().to_string()),
    ];
    for (idx, (label, bad_dir)) in escape_cases.iter().enumerate() {
        let res = send(json!({
            "jsonrpc": "2.0",
            "id": 10 + idx,
            "method": "tools/call",
            "params": { "name": "stack_inspect", "arguments": { "dir": bad_dir } }
        }));
        assert_eq!(
            res["result"]["structuredContent"]["error"]["code"], "scope_denied",
            "{label}: {res}"
        );
    }

    // 5. Machine-wide tools and fleet selectors -> scope_denied.
    let denied_calls = [
        ("stack_gc", json!({})),
        ("stack_ps", json!({})),
        ("stack_ps", json!({ "dir": scoped, "project": true })),
        ("stack_mv", json!({ "from": scoped, "to": outside })),
        ("stack_status", json!({ "all": true })),
        ("stack_status", json!({ "dir": scoped, "project": true })),
        ("stack_status", json!({ "dir": scoped, "labels": { "a": "b" } })),
        ("stack_down", json!({ "dir": scoped, "project": true })),
        ("stack_down", json!({ "dir": scoped, "labels": { "a": "b" } })),
        ("stack_logs", json!({ "dir": scoped, "project": true })),
        ("stack_logs", json!({ "dir": scoped, "labels": { "a": "b" } })),
    ];
    for (idx, (tool, args)) in denied_calls.iter().enumerate() {
        let res = send(json!({
            "jsonrpc": "2.0",
            "id": 30 + idx,
            "method": "tools/call",
            "params": { "name": tool, "arguments": args }
        }));
        assert_eq!(
            res["result"]["structuredContent"]["error"]["code"], "scope_denied",
            "{tool} {args}: {res}"
        );
    }

    // 6. Static stack_errors still works under --scope.
    let errs = send(json!({
        "jsonrpc": "2.0",
        "id": 90,
        "method": "tools/call",
        "params": { "name": "stack_errors", "arguments": {} }
    }));
    assert_eq!(errs["result"]["structuredContent"]["ok"], true, "{errs}");

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());
}

#[test]
fn local_endpoints_auth_live_postgres_redis_lifecycle_rotation_and_snapshots() {
    if live_installs().is_none() {
        eprintln!("skipping live auth test: mise with Postgres 17 and Redis 8 not installed");
        return;
    }
    let auth_manifest = "\
[security]
local_endpoints = 'auth'

[services.postgres]
preset = 'postgres'
version = '17'

[services.redis]
preset = 'redis'
version = '8'
";
    let legacy_manifest = "\
[services.postgres]
preset = 'postgres'
version = '17'

[services.redis]
preset = 'redis'
version = '8'
";
    let h = Harness::new(auth_manifest);
    h.ok(&["compile"]);
    let up = h.ok(&["up", "--ttl", "5m"]);
    let checks = up["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 2);
    for c in checks {
        assert_eq!(c["ready"], true, "{c}");
        assert_eq!(c["identity"], "instance", "{c}");
    }

    // Verify 0700 auth dir and 0600 session-auth.json.
    let auth_dir = h.supervisor_dir().join("auth");
    let auth_file = auth_dir.join("session-auth.json");
    assert_eq!(fs::metadata(&auth_dir).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(fs::metadata(&auth_file).unwrap().permissions().mode() & 0o777, 0o600);
    let auth_json: Value = serde_json::from_slice(&fs::read(&auth_file).unwrap()).unwrap();
    let pg_pw = auth_json["services"]["postgres"]["password"].as_str().unwrap().to_string();
    let redis_pw = auth_json["services"]["redis"]["password"].as_str().unwrap().to_string();
    assert!(pg_pw.len() >= 32 && redis_pw.len() >= 32);

    // Status endpoints mask credentials and never expose PGPASSWORD / REDISCLI_AUTH.
    let status = h.ok(&["status"]);
    let status_text = status.to_string();
    assert!(!status_text.contains(&pg_pw), "status leaked pg password: {status_text}");
    assert!(!status_text.contains(&redis_pw), "status leaked redis password: {status_text}");
    let pg_check = status["checks"].as_array().unwrap().iter().find(|c| c["service"] == "postgres").unwrap();
    let redis_check = status["checks"].as_array().unwrap().iter().find(|c| c["service"] == "redis").unwrap();
    let pg_port = pg_check["port"].as_u64().unwrap() as u16;
    let redis_port = redis_check["port"].as_u64().unwrap() as u16;
    let pg_pid = pg_check["pid"].as_u64().unwrap() as u32;
    let redis_pid = redis_check["pid"].as_u64().unwrap() as u32;
    assert!(pg_check["endpoints"]["DATABASE_URL"].as_str().unwrap().contains("***"));
    assert!(pg_check["endpoints"].get("PGPASSWORD").is_none());
    assert!(redis_check["endpoints"]["REDIS_URL"].as_str().unwrap().contains("***"));
    assert!(redis_check["endpoints"].get("REDISCLI_AUTH").is_none());

    // Zero credential leakage in metadata files, logs, process argv, and captured exec output.
    assert_no_metadata_leak(&h, &[&pg_pw, &redis_pw]);
    check_ps_no_leak(&[pg_pid, redis_pid], &[&pg_pw, &redis_pw]);
    let logs = h.ok(&["logs"]);
    assert!(!logs.to_string().contains(&pg_pw));
    assert!(!logs.to_string().contains(&redis_pw));
    let echo = h.ok(&["exec", "--require-all", "--", "sh", "-c", "echo pg=$PGPASSWORD redis=$REDISCLI_AUTH"]);
    let echo_out = echo["stdout"].as_str().unwrap();
    assert!(!echo_out.contains(&pg_pw), "exec stdout leaked pg pw: {echo_out}");
    assert!(!echo_out.contains(&redis_pw), "exec stdout leaked redis pw: {echo_out}");
    assert!(echo_out.contains("[redacted:PGPASSWORD]"), "{echo_out}");
    assert!(echo_out.contains("[redacted:REDISCLI_AUTH]"), "{echo_out}");

    // Unauthenticated connections to both Postgres and Redis MUST be rejected.
    let unauth_pg = h.ok(&[
        "exec",
        "--require-all",
        "--",
        "sh",
        "-c",
        &format!("unset PGPASSWORD; psql -X -w 'postgresql://postgres@127.0.0.1:{pg_port}/postgres' -Atc 'select 1' >/dev/null 2>&1 && echo OPEN || echo DENIED"),
    ]);
    assert_eq!(unauth_pg["stdout"].as_str().unwrap().trim(), "DENIED", "{unauth_pg}");

    let mut raw_redis = TcpStream::connect(("127.0.0.1", redis_port)).unwrap();
    raw_redis.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    raw_redis.write_all(b"*1\r\n$4\r\nPING\r\n").unwrap();
    let mut buf = [0u8; 128];
    let n = raw_redis.read(&mut buf).unwrap();
    let reply = String::from_utf8_lossy(&buf[..n]);
    assert!(reply.contains("NOAUTH"), "expected NOAUTH from Redis, got {reply:?}");

    // Authenticated stack exec writes and reads data cleanly.
    let write_pg = h.ok(&[
        "exec",
        "--require-all",
        "--",
        "sh",
        "-c",
        "psql -X -w -q \"$DATABASE_URL\" -Atc \"create table t(v text); insert into t values ('v1');\" && psql -X -w \"$DATABASE_URL\" -Atc \"select v from t;\"",
    ]);
    assert_eq!(write_pg["exit_code"], 0, "{write_pg}");
    assert_eq!(write_pg["stdout"].as_str().unwrap().trim(), "v1");

    let write_redis = h.ok(&[
        "exec",
        "--require-all",
        "--",
        "sh",
        "-c",
        "redis-cli -u \"$REDIS_URL\" --no-auth-warning SET k1 v1 >/dev/null && redis-cli -u \"$REDIS_URL\" --no-auth-warning GET k1",
    ]);
    assert_eq!(write_redis["exit_code"], 0, "{write_redis}");
    assert_eq!(write_redis["stdout"].as_str().unwrap().trim(), "v1");

    // Restart rotates ephemeral credentials: old passwords fail, new passwords work and keep data.
    h.ok(&["restart"]);
    let auth_after: Value = serde_json::from_slice(&fs::read(&auth_file).unwrap()).unwrap();
    let new_pg_pw = auth_after["services"]["postgres"]["password"].as_str().unwrap().to_string();
    let new_redis_pw = auth_after["services"]["redis"]["password"].as_str().unwrap().to_string();
    assert_ne!(new_pg_pw, pg_pw, "postgres password must rotate on restart");
    assert_ne!(new_redis_pw, redis_pw, "redis password must rotate on restart");

    let old_pg_denied = h.ok(&[
        "exec",
        "--require-all",
        "--",
        "sh",
        "-c",
        &format!("PGPASSWORD='{pg_pw}' psql -X -w 'postgresql://postgres@127.0.0.1:{pg_port}/postgres' -Atc 'select 1' >/dev/null 2>&1 && echo OLD_OK || echo OLD_DENIED"),
    ]);
    assert_eq!(old_pg_denied["stdout"].as_str().unwrap().trim(), "OLD_DENIED");

    let mut old_redis = TcpStream::connect(("127.0.0.1", redis_port)).unwrap();
    old_redis.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    old_redis
        .write_all(format!("*2\r\n$4\r\nAUTH\r\n${}\r\n{redis_pw}\r\n", redis_pw.len()).as_bytes())
        .unwrap();
    let n = old_redis.read(&mut buf).unwrap();
    assert!(String::from_utf8_lossy(&buf[..n]).contains("WRONGPASS"));

    // Snapshot save -> mutate -> restore in auth mode.
    h.ok(&["snapshot", "save", "seeded"]);
    let mutate = h.ok(&[
        "exec",
        "--require-all",
        "--",
        "sh",
        "-c",
        "psql -X \"$DATABASE_URL\" -Atc \"insert into t values ('v2')\" && redis-cli -u \"$REDIS_URL\" --no-auth-warning SET k1 v2 >/dev/null",
    ]);
    assert_eq!(mutate["exit_code"], 0, "{mutate}");
    h.ok(&["snapshot", "restore", "seeded"]);
    let verify_restore = h.ok(&[
        "exec",
        "--require-all",
        "--",
        "sh",
        "-c",
        "printf '%s:%s' \"$(psql -X \"$DATABASE_URL\" -Atc 'select count(*) from t')\" \"$(redis-cli -u \"$REDIS_URL\" --no-auth-warning GET k1)\"",
    ]);
    assert_eq!(verify_restore["stdout"].as_str().unwrap().trim(), "1:v1", "{verify_restore}");

    // Cross-mode compatibility: switch auth -> legacy -> auth with existing data & snapshot.
    fs::write(h.project.join("stack.toml"), legacy_manifest).unwrap();
    h.ok(&["compile"]);
    h.ok(&["up", "--ttl", "5m"]);
    let verify_legacy = h.ok(&[
        "exec",
        "--require-all",
        "--",
        "sh",
        "-c",
        "printf '%s:%s' \"$(psql -X \"$DATABASE_URL\" -Atc 'select v from t')\" \"$(redis-cli -u \"$REDIS_URL\" --no-auth-warning GET k1)\"",
    ]);
    assert_eq!(verify_legacy["stdout"].as_str().unwrap().trim(), "v1:v1", "{verify_legacy}");
    h.ok(&["snapshot", "restore", "seeded"]);

    // Upgrade pre-existing legacy data dir back to auth mode.
    fs::write(h.project.join("stack.toml"), auth_manifest).unwrap();
    h.ok(&["compile"]);
    h.ok(&["up", "--ttl", "5m"]);
    let verify_reauth = h.ok(&[
        "exec",
        "--require-all",
        "--",
        "sh",
        "-c",
        "printf '%s:%s' \"$(psql -X \"$DATABASE_URL\" -Atc 'select v from t')\" \"$(redis-cli -u \"$REDIS_URL\" --no-auth-warning GET k1)\"",
    ]);
    assert_eq!(verify_reauth["stdout"].as_str().unwrap().trim(), "v1:v1", "{verify_reauth}");

    // Down removes ephemeral auth directory.
    h.ok(&["down"]);
    assert!(!auth_dir.exists(), "stack down must remove auth dir");
}

#[test]
fn local_endpoints_uds_live_postgres_redis_no_tcp_listener() {
    if live_installs().is_none() {
        eprintln!("skipping live uds test: mise with Postgres 17 and Redis 8 not installed");
        return;
    }
    let uds_manifest = "\
[security]
local_endpoints = 'uds'

[services.postgres]
preset = 'postgres'
version = '17'

[services.redis]
preset = 'redis'
version = '8'
";
    let h = Harness::new(uds_manifest);
    h.ok(&["compile"]);
    let up = h.ok(&["up", "--ttl", "5m"]);
    for c in up["checks"].as_array().unwrap() {
        assert_eq!(c["ready"], true, "{c}");
        assert_eq!(c["identity"], "instance", "{c}");
    }

    let status = h.ok(&["status"]);
    let pg_check = status["checks"].as_array().unwrap().iter().find(|c| c["service"] == "postgres").unwrap();
    let redis_check = status["checks"].as_array().unwrap().iter().find(|c| c["service"] == "redis").unwrap();
    let pg_port = pg_check["port"].as_u64().unwrap() as u16;
    let redis_port = redis_check["port"].as_u64().unwrap() as u16;
    let pg_pid = pg_check["pid"].as_u64().unwrap() as u32;
    let redis_pid = redis_check["pid"].as_u64().unwrap() as u32;

    // Zero TCP listener on reserved loopback ports.
    assert!(!tcp_accepting(pg_port), "Postgres UDS mode must not listen on TCP port {pg_port}");
    assert!(!tcp_accepting(redis_port), "Redis UDS mode must not listen on TCP port {redis_port}");

    // Verify 0700 socket directory and sockets exist.
    let auth_dir = h.supervisor_dir().join("auth");
    let auth_json: Value = serde_json::from_slice(&fs::read(auth_dir.join("session-auth.json")).unwrap()).unwrap();
    let pg_pw = auth_json["services"]["postgres"]["password"].as_str().unwrap().to_string();
    let redis_pw = auth_json["services"]["redis"]["password"].as_str().unwrap().to_string();
    let sock_dir = PathBuf::from(auth_json["services"]["postgres"]["socket_dir"].as_str().unwrap());
    let pg_sock = PathBuf::from(auth_json["services"]["postgres"]["socket_path"].as_str().unwrap());
    let redis_sock = PathBuf::from(auth_json["services"]["redis"]["socket_path"].as_str().unwrap());
    assert_eq!(fs::metadata(&sock_dir).unwrap().permissions().mode() & 0o777, 0o700);
    assert!(pg_sock.exists(), "missing postgres UDS {}", pg_sock.display());
    assert!(redis_sock.exists(), "missing redis UDS {}", redis_sock.display());

    // Zero credential leakage in metadata, argv, or status.
    assert!(!status.to_string().contains(&pg_pw));
    assert!(!status.to_string().contains(&redis_pw));
    assert_no_metadata_leak(&h, &[&pg_pw, &redis_pw]);
    check_ps_no_leak(&[pg_pid, redis_pid], &[&pg_pw, &redis_pw]);

    // Unauthenticated UDS connections MUST be rejected.
    let mut raw_redis = UnixStream::connect(&redis_sock).unwrap();
    raw_redis.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    raw_redis.write_all(b"*1\r\n$4\r\nPING\r\n").unwrap();
    let mut buf = [0u8; 128];
    let n = raw_redis.read(&mut buf).unwrap();
    assert!(String::from_utf8_lossy(&buf[..n]).contains("NOAUTH"));

    let unauth_pg = h.ok(&[
        "exec",
        "--require-all",
        "--",
        "sh",
        "-c",
        "unset PGPASSWORD; psql -X -w -h \"$PGHOST\" -p \"$PGPORT\" -U postgres -d postgres -Atc 'select 1' >/dev/null 2>&1 && echo OPEN || echo DENIED",
    ]);
    assert_eq!(unauth_pg["stdout"].as_str().unwrap().trim(), "DENIED", "{unauth_pg}");

    // Authenticated UDS connections via stack exec succeed.
    let pg_ok = h.ok(&["exec", "--require-all", "--", "sh", "-c", "psql -X \"$DATABASE_URL\" -Atc 'select 42'"]);
    assert_eq!(pg_ok["exit_code"], 0, "{pg_ok}");
    assert_eq!(pg_ok["stdout"].as_str().unwrap().trim(), "42");

    let redis_ok = h.ok(&[
        "exec",
        "--require-all",
        "--",
        "sh",
        "-c",
        "redis-cli -s \"$REDIS_SOCKET\" --no-auth-warning PING",
    ]);
    assert_eq!(redis_ok["exit_code"], 0, "{redis_ok}");
    assert_eq!(redis_ok["stdout"].as_str().unwrap().trim(), "PONG");

    // Down cleans up sockets and auth dir.
    h.ok(&["down"]);
    assert!(!pg_sock.exists(), "postgres UDS should be removed on down");
    assert!(!redis_sock.exists(), "redis UDS should be removed on down");
    assert!(!auth_dir.exists(), "auth dir should be removed on down");
}
