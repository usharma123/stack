//! The Services matrix provisions a real packaged binary and a private
//! native store via scripts/ci/service-releases.sh and scripts/ci/prepare-m1.sh.
//! No system database, developer environment, system fnox or pre-existing
//! checkout is used.
use super::{call, releases, Fixture};
use serde_json::{json, Value};
use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const PREFIX: &str = "stack_m1_";
const DEPLOY: &str = "m1-local-plain-7cab6ded";

#[track_caller]
pub(super) fn safe(bytes: &[u8]) {
    let text = String::from_utf8_lossy(bytes);
    assert!(!text.contains(PREFIX) && !text.contains(DEPLOY), "secret in output or persistent record");
}

fn json_output(out: Output, success: bool) -> Value {
    safe(&out.stdout);
    safe(&out.stderr);
    let value: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("invalid response: {out:?}"));
    assert_eq!(out.status.success(), success, "{value} ({})", String::from_utf8_lossy(&out.stderr));
    value
}

fn packaged() -> Option<PathBuf> {
    let strict = std::env::var_os("STACK_REQUIRE_M1").is_some();
    let binary = std::env::var_os("STACK_TEST_BINARY").map(PathBuf::from);
    let root = releases::root_here();
    if !strict && (root.is_none() || binary.is_none()) {
        eprintln!("skipping packaged M1: set STACK_TEST_BINARY and STACK_TEST_RELEASES");
        return None;
    }
    let binary = binary.expect("STACK_REQUIRE_M1 needs a packaged STACK_TEST_BINARY");
    assert!(binary.is_absolute() && binary.is_file(), "missing packaged Stack binary");
    let root = root.expect("STACK_REQUIRE_M1 needs STACK_TEST_RELEASES").canonicalize().unwrap();
    for (tool, major, programs) in
        [("postgres", 17, &["postgres", "initdb", "psql"][..]), ("valkey", 8, &["valkey-server", "redis-server", "redis-cli"][..])]
    {
        let (_, release) = releases::newest(&root, tool, major, programs).unwrap_or_else(|| panic!("need Stack's {tool} {major} and clients"));
        for bin in programs {
            assert_ne!(release.join("bin").join(bin).metadata().unwrap().mode() & 0o111, 0, "{tool}/{bin} is not executable");
        }
    }
    let base = root.parent().unwrap();
    assert!(
        base.join("data/store").is_dir() && base.join("project/stack.lock").is_file(),
        "run scripts/ci/service-releases.sh to prepare the test store"
    );
    assert!(base.join("m1/stack.lock").is_file(), "run scripts/ci/prepare-m1.sh to provision the pinned fnox release");
    Some(base.to_path_buf())
}

struct Live {
    f: Fixture,
    // Occupied for the entire UDS lifecycle. Never accept a connection on
    // either. The reservation is just a number on this transport.
    occupied: Vec<TcpListener>,
}

impl Drop for Live {
    fn drop(&mut self) {
        let _ = self.f.command().arg("down").output();
    }
}

impl Live {
    fn new(base: &Path, mode: &str, long: bool, extra: &str) -> Self {
        let mut f = Fixture::new();
        f.data = base.join("data");
        if long {
            f.state = f.state.join(format!("reserved,space #?{}", "p".repeat(90)));
        }
        let mut occupied = Vec::new();
        let mut manifest = format!("[security]\nlocal_endpoints = '{mode}'\n");
        if extra == WORKER {
            manifest.push_str("clean_env = true\n");
        }
        for (name, version) in [("postgres", "17"), ("redis", "8")] {
            manifest.push_str(&format!("\n[services.{name}]\npreset = '{name}'\nversion = '{version}'\n"));
            if mode == "uds" {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let port = listener.local_addr().unwrap().port();
                manifest.push_str(&format!("port = {port}\n"));
                occupied.push(listener);
            }
        }
        manifest.push_str(extra);
        fs::write(f.app.join("stack.toml"), manifest).unwrap();
        fs::copy(base.join("project/stack.lock"), f.app.join("stack.lock")).unwrap();
        let live = Self { f, occupied };
        if extra.contains("path:guard") {
            fs::create_dir(live.f.app.join("guard")).unwrap();
            live.ok(&["compile"]);
        } else {
            live.ok(&["compile", "--locked"]);
        }
        live
    }

    fn json(&self, args: &[&str], success: bool) -> Value {
        json_output(self.f.command().arg("--json").args(args).output().unwrap(), success)
    }

    fn ok(&self, args: &[&str]) -> Value {
        let value = self.json(args, true);
        assert_eq!(value["ok"], true, "{value}");
        value["data"].clone()
    }

    fn supervisor(&self) -> PathBuf {
        let mut dirs = fs::read_dir(self.f.state.join("supervisors")).unwrap();
        let dir = dirs.next().unwrap().unwrap().path();
        assert!(dirs.next().is_none());
        dir
    }

    fn state(&self) -> Value {
        let data = fs::read(self.supervisor().join("state.json")).unwrap();
        safe(&data);
        serde_json::from_slice(&data).unwrap()
    }

    fn credential(&self, name: &str) -> PathBuf {
        let state = self.state();
        let generation = state["services"][name]["generation"].as_str().unwrap();
        assert_eq!(generation.len(), 64);
        fs::read_dir(self.supervisor().join("auth")).unwrap().map(|e| e.unwrap().path().join(generation)).find(|p| p.is_file()).unwrap()
    }

    fn inspect(&self, name: &str) {
        let file = self.credential(name);
        let slot = file.parent().unwrap();
        assert_eq!(slot.metadata().unwrap().mode() & 0o777, 0o700);
        assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o600);
        assert_eq!(slot.join("access.conf").metadata().unwrap().mode() & 0o777, 0o600);
        let data = fs::read(&file).unwrap();
        assert!(data.starts_with(PREFIX.as_bytes()));
        let access = fs::read_to_string(slot.join("access.conf")).unwrap();
        safe(access.as_bytes());
        assert!(if name == "redis" {
            access.contains("user default on #")
        } else {
            access.contains("scram-sha-256") && !access.contains("trust")
        });
        let pid = self.state()["services"][name]["process"]["pid"].to_string();
        let out = Command::new("ps").env_clear().env("PATH", "/usr/bin:/bin").args(["-ww", "-p", &pid, "-o", "command="]).output().unwrap();
        assert!(out.status.success() && !out.stdout.is_empty());
        safe(&out.stdout);
        assert!(!String::from_utf8_lossy(&out.stdout).contains("SCRAM-SHA-256$"));
    }

    fn sockets(&self, long: bool) -> Vec<PathBuf> {
        let env = self.ok(&["env"])["env"].clone();
        let pg = Path::new(env["PGHOST"].as_str().unwrap()).join(format!(".s.PGSQL.{}", env["PGPORT"].as_str().unwrap()));
        let redis = PathBuf::from(env["REDIS_SOCKET"].as_str().unwrap());
        let mut dirs = Vec::new();
        let expected = if long { Path::new("/tmp").canonicalize().unwrap() } else { self.f.state.clone() };
        for path in [pg, redis] {
            let meta = path.symlink_metadata().unwrap();
            assert!(meta.file_type().is_socket());
            assert_eq!(meta.mode() & 0o777, 0o700);
            let dir = path.parent().unwrap();
            assert_eq!(dir.metadata().unwrap().mode() & 0o777, 0o700);
            assert_eq!(dir.parent().unwrap(), expected);
            dirs.push(dir.to_path_buf());
        }
        assert_ne!(dirs[0], dirs[1]);
        dirs
    }

    fn check_occupied(&self) {
        for listener in &self.occupied {
            listener.set_nonblocking(true).unwrap();
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock,
                "a Unix-only action connected to the logical TCP port"
            );
        }
    }
}

fn check(data: &Value, name: &str) -> Value {
    data["checks"].as_array().unwrap().iter().find(|s| s["service"] == name).unwrap().clone()
}

// A terminal, like a file or pipe, is a possible destination for a
// transcript. Test both channels without ever including their bytes in a
// failure message. A raw write directly to /dev/tty is outside Stack.
fn terminal(live: &Live) {
    use std::io::{self, IsTerminal, Read};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::ptr::null_mut;

    // SAFETY: openpty writes both fresh descriptors on success. No name,
    // terminal settings or window size are requested. Each owner is unique.
    let (mut master, slave) = unsafe {
        let (mut master, mut slave) = (-1, -1);
        assert_eq!(libc::openpty(&mut master, &mut slave, null_mut(), null_mut(), null_mut()), 0, "{}", io::Error::last_os_error());
        (fs::File::from_raw_fd(master), fs::File::from_raw_fd(slave))
    };
    assert!(slave.is_terminal());
    let status = live
        .f
        .command()
        .args(["exec", "--require-all", "--", "sh", "-ec", r#"echo "$PGPASSWORD"; echo "$REDIS_URL" >&2"#])
        .stdout(slave.try_clone().unwrap())
        .stderr(slave.try_clone().unwrap())
        .status()
        .unwrap();
    assert!(status.success());
    // The command has exited. Do not block on an unrelated test process
    // that inherited an open descriptor during a concurrent spawn.
    // SAFETY: master remains open and fcntl takes only an integer flag.
    assert_eq!(unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) }, 0);
    let mut bytes = Vec::new();
    if let Err(e) = master.read_to_end(&mut bytes) {
        assert!(e.raw_os_error() == Some(libc::EIO) || e.kind() == io::ErrorKind::WouldBlock, "{e}");
    }
    drop(slave);
    assert!(!bytes.is_empty(), "no terminal output");
    safe(&bytes);
    let output = String::from_utf8_lossy(&bytes);
    assert!(output.contains("[redacted:PGPASSWORD]") && output.contains("[redacted:REDISCLI_AUTH]"));
}

fn clients(live: &Live, check_data: &Value, unix: bool) {
    let redis = check(check_data, "redis");
    let route = if unix { r#"-s "$REDIS_SOCKET""# } else { r#"-h 127.0.0.1 -p "${REDIS_URL##*:}""# };
    if !unix {
        assert!(redis["endpoints"]["REDIS_URL"].as_str().unwrap().ends_with(&format!(":{}", redis["port"])));
    }
    let app = format!(
        r#"
        set -eu
        test -n "$PGPASSWORD" && test -n "$REDISCLI_AUTH"
        test -z "${{PGHOSTADDR-}}${{PGSERVICE-}}${{REDISCLI_USER-}}"
        test "$(psql -X -w -Atc 'select current_user')" = postgres
        test "$(redis-cli {route} ping)" = PONG
        case "$DATABASE_URL" in *"$PGPASSWORD"*) ;; *) exit 4 ;; esac
        case "$REDIS_URL" in *"$REDISCLI_AUTH"*) ;; *) exit 5 ;; esac
        printf '%s\n' "$PGPASSWORD" "$REDIS_URL"
        printf '%s\n' "$DATABASE_URL" "$REDISCLI_AUTH" >&2
        unset PGPASSWORD REDISCLI_AUTH
        if psql -X -w -Atc 'select 1' 2>/dev/null; then exit 6; fi
        redis-cli {route} ping 2>&1 | grep -q NOAUTH
        if PGPASSWORD=synthetic-wrong psql -X -w -Atc 'select 1' 2>/dev/null; then exit 7; fi
        REDISCLI_AUTH=synthetic-wrong redis-cli {route} ping 2>&1 | grep -q WRONGPASS
    "#
    );
    let out = live
        .f
        .command()
        .env("PGHOSTADDR", "127.0.0.2")
        .env("PGSERVICE", "wrong")
        .env("REDISCLI_USER", "wrong")
        .args(["exec", "--json", "--require-all", "--", "sh", "-c", &app])
        .output()
        .unwrap();
    let captured = json_output(out, true);
    for stream in ["stdout", "stderr"] {
        let text = captured["data"][stream].as_str().unwrap();
        assert!(text.contains("[redacted:PGPASSWORD]") && text.contains("[redacted:REDISCLI_AUTH]"), "{captured}");
    }
    terminal(live);
    // Stream files and pipes without introducing a capture size limit.
    for args in [
        &["exec", "--require-all", "--", "sh", "-ec", r#"printf '%070000d%s' 1 "$PGPASSWORD"; echo "$REDIS_URL" >&2"#][..],
        &["exec", "--timeout", "10s", "--", "sh", "-ec", r#"printf '%070000d%s' 1 "$PGPASSWORD"; echo "$REDIS_URL" >&2"#][..],
    ] {
        let redirected = live.f.command().args(args).output().unwrap();
        safe(&redirected.stdout);
        safe(&redirected.stderr);
        assert!(redirected.status.success());
        assert_eq!(redirected.stdout.len(), 70000 + "[redacted:PGPASSWORD]".len());
        assert!(redirected.stdout.ends_with(b"[redacted:PGPASSWORD]"));
        assert!(String::from_utf8_lossy(&redirected.stderr).contains("[redacted:REDISCLI_AUTH]"));
    }

    let test = format!(
        r#"source "$1"; test -n "$PGPASSWORD"; test -n "$REDISCLI_AUTH"; psql -X -w -Atc 'select current_user'; redis-cli {route} ping"#
    );
    let fish_route = if unix { r#"-s "$REDIS_SOCKET""#.to_owned() } else { format!("-h 127.0.0.1 -p {}", redis["port"]) };
    let fish = format!(
        r#"source "$argv[1]"; and test -n "$PGPASSWORD"; and test -n "$REDISCLI_AUTH"; and psql -X -w -Atc 'select current_user'; and redis-cli {fish_route} ping"#
    );
    for (program, flags) in
        [("/bin/bash", vec!["-ec", &test, "_"]), ("/bin/zsh", vec!["-fec", &test, "_"]), ("/usr/bin/fish", vec!["--no-config", "-c", &fish])]
    {
        if !Path::new(program).is_file() && program != "/bin/bash" {
            continue;
        }
        let name = program.rsplit('/').next().unwrap();
        let shell = live.f.command().args(["env", "--shell", name]).output().unwrap();
        safe(&shell.stdout);
        safe(&shell.stderr);
        assert!(shell.status.success());
        let file = live.f.work.join(name);
        fs::write(&file, shell.stdout).unwrap();
        let out = Command::new(program).env_clear().env("HOME", live.f.work.join("home")).args(flags).arg(file).output().unwrap();
        safe(&out.stdout);
        safe(&out.stderr);
        assert!(out.status.success(), "{program} failed: {out:?}");
        assert_eq!(out.stdout, b"postgres\nPONG\n");
    }

    let print_connections = r#"
        test -z "$AWS_SECRET_ACCESS_KEY"
        printf '%s,%s' "$PGPASSWORD" "$REDIS_URL"
        printf %s "$REDISCLI_AUTH" >&2
    "#;
    let rpc = live.f.mcp(
        &["--scope", "."],
        &[
            call("stack_env", json!({})),
            call("stack_exec", json!({"command":["sh","-ec",print_connections], "clean_env":true, "require_all":true})),
            call("stack_run", json!({"task":"proof","clean_env":true})),
            call("stack_status", json!({})),
        ],
    );
    for result in &rpc[1..] {
        safe(result.to_string().as_bytes());
        assert_eq!(result["result"]["structuredContent"]["ok"], true, "{result}");
    }
    let expected = live.ok(&["env"]);
    assert_eq!(rpc[1]["result"]["structuredContent"]["data"], expected);
    for key in ["PGPASSWORD", "REDISCLI_AUTH"] {
        assert!(expected["env"].get(key).is_none());
    }
    assert_eq!(rpc[2]["result"]["structuredContent"]["data"]["stderr"], "[redacted:REDISCLI_AUTH]");
    for r in &rpc[2..=3] {
        let data = &r["result"]["structuredContent"]["data"];
        assert_eq!(data["exit_code"], 0, "{r}");
        assert!(data["stdout"].as_str().unwrap().contains("[redacted:PGPASSWORD]"));
    }
}

const PROOF: &str = r#"
[tasks.proof]
run = '''test -z "$AWS_SECRET_ACCESS_KEY" && test -n "$REDISCLI_AUTH" && export APP_DB="$DATABASE_URL" && printf %s "$APP_DB"'''
"#;

fn lost_credentials(live: &Live, name: &str) {
    let file = live.credential(name);
    let good = fs::read(&file).unwrap();
    for corrupt in ["missing", "truncated", "wrong generation", "wrong mode"] {
        match corrupt {
            "missing" => fs::remove_file(&file).unwrap(),
            "truncated" => fs::write(&file, b"bad").unwrap(),
            "wrong generation" => {
                let other = if name == "redis" { "postgres" } else { "redis" };
                fs::write(&file, fs::read(live.credential(other)).unwrap()).unwrap();
            }
            "wrong mode" => fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap(),
            _ => unreachable!(),
        }
        let result = live.json(&["status"], false);
        let failed = check(&result["data"], name);
        assert_eq!(failed["ready"], false, "{result}");
        assert_eq!(failed["reason_code"], "probe_failed", "{result}");
        assert!(failed.get("endpoints").is_none());
        let refused = live.json(&["exec", "--require", name, "--", "touch", "ran"], false);
        assert_eq!(refused["error"]["code"], "service_unavailable");
        assert!(!live.f.app.join("ran").exists());
        let env = live.ok(&["env"])["env"].clone();
        let (key, url) = if name == "redis" { ("REDISCLI_AUTH", "REDIS_URL") } else { ("PGPASSWORD", "DATABASE_URL") };
        assert!(env.get(key).is_none() && env[url].as_str().unwrap().contains("unverified.stack.invalid"));
        let cmd = format!(r#"test -z "${key}" && test "$STACK_UNVERIFIED" = {name}"#);
        let output = live.f.command().env(key, "inherited-synthetic").args(["--json", "exec", "--", "sh", "-c", &cmd]).output().unwrap();
        json_output(output, true);
        if !file.exists() {
            fs::File::create(&file).unwrap();
        }
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&file, &good).unwrap();
    }
    live.ok(&["status"]);
}

fn lifecycle(base: &Path, mode: &str, long: bool) {
    let unix = mode == "uds";
    let live = Live::new(base, mode, long, PROOF);
    let installed = live.ok(&["install"]);
    assert!(installed["versions"].as_array().unwrap().iter().any(|v| v["resolved"].as_str().is_some_and(|s| s.starts_with("17."))));
    assert!(!live.f.state.join("supervisors").exists(), "template warming must not prepare authentication");
    if unix {
        let before = live.ok(&["ps", "--no-size"]);
        assert!(before["checkouts"][0]["services"].as_array().unwrap().iter().all(|row| row["uds"] == true));
        live.check_occupied();
    }
    let up = live.ok(&["up", "--timeout", "45s"]);
    for name in ["postgres", "redis"] {
        let c = check(&up, name);
        assert_eq!(c["ready"], true, "{c}");
        assert_eq!(c["identity"], "instance");
        live.inspect(name);
    }
    let spec = fs::read(live.supervisor().join("spec.json")).unwrap();
    safe(&spec);
    assert_eq!(serde_json::from_slice::<Value>(&spec).unwrap()["schema_version"], 5);
    let dirs = if unix {
        let ps = live.ok(&["ps", "--no-size"]);
        let rows = ps["checkouts"][0]["services"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r["uds"] == true && r["port_accepting"] == false && r.get("endpoint").is_none()), "{ps}");
        live.sockets(long)
    } else {
        Vec::new()
    };
    let pg = live.credential("postgres");
    let redis = live.credential("redis");
    let again = live.ok(&["up", "--timeout", "15s"]);
    assert!(pg.is_file() && redis.is_file());
    assert_eq!(check(&up, "postgres")["pid"], check(&again, "postgres")["pid"]);
    clients(&live, &again, unix);
    lost_credentials(&live, "redis");
    lost_credentials(&live, "postgres");
    let old_pg = fs::read_to_string(&pg).unwrap();
    live.ok(&["restart", "postgres", "--timeout", "30s"]);
    reject_previous(&live, "postgres", old_pg.lines().next().unwrap());
    assert!(!pg.exists() && redis.is_file());
    assert_ne!(live.credential("postgres"), pg);
    let stale = Command::new("/bin/bash")
        .env_clear()
        .args([
            "-ec",
            r#"source "$1"; test -z "${PGPASSWORD-}"; test "$DATABASE_URL" = postgresql://unverified.stack.invalid; test -n "$REDISCLI_AUTH""#,
            "_",
        ])
        .arg(live.f.work.join("bash"))
        .output()
        .unwrap();
    safe(&stale.stdout);
    safe(&stale.stderr);
    assert!(stale.status.success());
    if unix {
        assert!(!dirs[0].exists() && dirs[1].is_dir());
        live.check_occupied();
    }
    live.ok(&["status"]);
    if unix && !long {
        snapshot(&live);
    }
    if !unix {
        inherited_credentials(&live, base);
    }
    let remaining = if unix { live.sockets(long) } else { Vec::new() };
    // A down must use the recorded transport, even with no manifest and
    // even after losing the password the service used.
    let lost = live.credential("postgres");
    fs::remove_file(&lost).unwrap();
    if unix && long {
        fs::remove_file(lost.with_file_name("socket.json")).unwrap();
    }
    fs::remove_file(live.f.app.join("stack.toml")).unwrap();
    let down = live.ok(&["down"]);
    assert_eq!(down["confirmed"], true);
    assert!(!live.supervisor().join("auth").exists());
    assert!(remaining.iter().all(|d| !d.exists()));
    live.ok(&["ps", "--no-size"]);
    live.check_occupied();
}

fn switch_modes(base: &Path) {
    let live = Live::new(base, "auth", false, "");
    let file = live.f.app.join("stack.toml");
    let original = fs::read_to_string(&file).unwrap();
    live.ok(&["up"]);
    live.ok(&["exec", "--require-all", "--", "psql", "-X", "-w", "-c", "create table m1_proof as select 70 as id"]);
    let old = live.credential("postgres");
    let retired = fs::read_to_string(&old).unwrap();
    let old_redis = live.credential("redis");
    let previous = fs::read_to_string(&old_redis).unwrap();
    live.ok(&["restart", "redis"]);
    assert!(old.is_file() && !old_redis.exists());
    reject_previous(&live, "redis", previous.lines().next().unwrap());

    fs::write(&file, original.replace("'auth'", "'legacy'")).unwrap();
    live.ok(&["compile", "--locked"]);
    let stale = live.json(&["status"], false);
    assert_eq!(stale["data"]["stale"], true, "{stale}");
    live.ok(&["up"]);
    assert!(!old.exists());
    let legacy = live.ok(&["exec", "--require-all", "--", "sh", "-ec",
        r#"test -z "$PGPASSWORD$REDISCLI_AUTH"; pg="${DATABASE_URL%/*}"; psql -U postgres -h 127.0.0.1 -p "${pg##*:}" -d postgres -X -w -Atc 'select id from m1_proof'; redis-cli -p "${REDIS_URL##*:}" ping"#]);
    assert_eq!(legacy["stdout"], "70\nPONG\n");
    let spec = fs::read(live.supervisor().join("spec.json")).unwrap();
    safe(&spec);
    assert_ne!(serde_json::from_slice::<Value>(&spec).unwrap()["schema_version"], 5);

    fs::write(file, original).unwrap();
    live.ok(&["compile", "--locked"]);
    let denied = live.json(&["exec", "--require-all", "--", "true"], false);
    assert_eq!(denied["ok"], false);
    live.ok(&["up"]);
    let restored = live.ok(&["exec", "--require-all", "--", "psql", "-X", "-w", "-Atc", "select id from m1_proof"]);
    assert_eq!(restored["stdout"], "70\n");
    reject_previous(&live, "postgres", retired.lines().next().unwrap());
    live.ok(&["down"]);
}

fn native_fnox(base: &Path) {
    let mut f = Fixture::new();
    f.data = base.join("data");
    fs::write(f.app.join("stack.toml"), include_str!("project.toml")).unwrap();
    fs::copy(base.join("m1/stack.lock"), f.app.join("stack.lock")).expect("run scripts/ci/prepare-m1.sh first");
    fs::write(
        f.app.join("fnox.toml"),
        format!("[providers.plain]\ntype = 'plain'\n[secrets]\nDEPLOY_KEY = {{ provider = 'plain', value = '{DEPLOY}' }}\n"),
    )
    .unwrap();
    let live = Live { f, occupied: Vec::new() };
    live.ok(&["compile", "--locked"]);
    for key in ["REDISCLI_AUTH", "REDIS_SOCKET", "VALKEYCLI_AUTH"] {
        let blocked = live.json(&["exec", "--secret", key, "--", "true"], false);
        assert_eq!(blocked["error"]["code"], "invalid_secret", "{blocked}");
        assert_eq!(blocked["error"]["details"][0]["operation"], "declare");
    }
    live.ok(&["up"]);
    let rpc = live.f.mcp(&["--scope", "."], &[call("stack_doctor", json!({})), call("stack_run", json!({"task":"deploy","clean_env":true}))]);
    safe(serde_json::to_string(&rpc).unwrap().as_bytes());
    let checks = rpc[1]["result"]["structuredContent"]["data"].as_array().unwrap();
    for name in ["security", "fnox", "project"] {
        assert!(checks.iter().any(|c| c["name"] == name && c["ok"] == true), "{checks:?}");
    }
    let output = &rpc[2]["result"]["structuredContent"];
    assert_eq!(output["data"]["stdout"], "[redacted:DEPLOY_KEY],[redacted:REDISCLI_AUTH]", "{output}");
    live.ok(&["down"]);
}

#[test]
fn packaged_m1() {
    let Some(base) = packaged() else { return };
    native_fnox(&base);
    dependency_waves(&base);
    no_fallback_clients(&base);
    garbage_collection_and_move(&base);
    switch_modes(&base);
    lifecycle(&base, "auth", false);
    lifecycle(&base, "uds", false);
    lifecycle(&base, "uds", true);
    eprintln!("M1 verified with packaged Stack, PostgreSQL 17 and Valkey 8");
}

const WORKER: &str = r#"
ready_cmd = '''test -z "$PGPASSWORD$DATABASE_URL" && test -n "$REDISCLI_AUTH" && test "$(redis-cli -s "$REDIS_SOCKET" ping)" = PONG'''

[services.worker]
depends_on = ["redis"]
setup = '''
test -z "$PGPASSWORD$DATABASE_URL$AWS_SECRET_ACCESS_KEY" && test -n "$REDISCLI_AUTH" || exit 41
test "$(redis-cli -s "$REDIS_SOCKET" ping)" = PONG || exit 42
printf 'setup %s\n' "$REDIS_URL" >&2
test -f allow
'''
run = "exec ./helper --exact live::fixture_worker --ignored --nocapture --test-threads=1"
ready_cmd = '''test -z "$PGPASSWORD$DATABASE_URL$AWS_SECRET_ACCESS_KEY" && test -n "$REDISCLI_AUTH" && test -f started'''
[services.worker.identity]
command = '''
test -z "$PGPASSWORD$DATABASE_URL$STACK_IDENTITY_WORKER" && test -n "$REDISCLI_AUTH" || exit 43
if test -f break-probe; then printf 'probe %s\n' "$REDIS_URL" >&2; exit 44; fi
cat started
'''
"#;

// A real custom service. It deliberately prints its demo connection in both
// streams and splits a password across the supervisor's record size.
#[test]
#[ignore = "subprocess for the packaged test"]
fn fixture_worker() {
    use std::io::Write;
    assert!(Path::new("allow").is_file());
    for key in ["PGPASSWORD", "DATABASE_URL", "AWS_SECRET_ACCESS_KEY"] {
        assert!(std::env::var_os(key).is_none(), "unrelated {key}");
    }
    let password = std::env::var("REDISCLI_AUTH").unwrap();
    assert!(password.starts_with(PREFIX));
    let url = std::env::var("REDIS_URL").unwrap();
    assert!(url.contains(&password));
    eprintln!("worker stderr {url}");
    println!("worker stdout {password}");
    if let Ok(value) = std::env::var("WORKER_KEY") {
        assert!(value == DEPLOY, "wrong service grant");
        println!("both {value} {password}");
    }
    let mut output = std::io::stdout().lock();
    output.write_all(&vec![b'X'; 65536 - 3]).unwrap();
    output.write_all(&password.as_bytes()[..3]).unwrap();
    output.flush().unwrap();
    writeln!(output, "{}", &password[3..]).unwrap();
    drop(output);
    if Path::new("crash").exists() {
        eprintln!("startup failed {password}");
        std::process::exit(45);
    }
    let listener = TcpListener::bind(("127.0.0.1", std::env::var("PORT").unwrap().parse::<u16>().unwrap())).unwrap();
    fs::write("started", std::env::var("STACK_IDENTITY_WORKER").unwrap()).unwrap();
    for stream in listener.incoming() {
        drop(stream.unwrap());
    }
}

fn assert_redacted(log: &str) {
    safe(log.as_bytes());
    assert!(!log.contains("ck_m1_"));
    assert!(log.contains("worker stderr") && log.contains("worker stdout"));
    assert!(log.matches("[redacted:REDISCLI_AUTH]").count() >= 3);
}

fn retained_logs(live: &Live) {
    let path = live.supervisor().join("logs/worker.log");
    assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o600);
    assert_redacted(&fs::read_to_string(&path).unwrap());
    for args in [&["logs", "worker"][..], &["logs", "worker", "--cursor", ""]] {
        assert_redacted(&live.ok(args).to_string());
    }
    let rpc = live
        .f
        .mcp(&["--scope", "."], &[call("stack_logs", json!({"service":"worker"})), call("stack_logs", json!({"service":"worker","cursor":""}))]);
    for reply in &rpc[1..] {
        safe(reply.to_string().as_bytes());
        assert_redacted(&reply["result"]["structuredContent"].to_string());
    }
}

fn dependency_waves(base: &Path) {
    let live = Live::new(base, "uds", false, WORKER);
    std::os::unix::fs::symlink(std::env::current_exe().unwrap(), live.f.app.join("helper")).unwrap();
    let exec = ["exec", "--up", "--clean-env", "--require-all", "--", "true"];
    let failed = live.json(&exec, false);
    assert_eq!(failed["error"]["code"], "setup_failed", "{failed}");
    assert!(failed.to_string().contains("[redacted:REDISCLI_AUTH]"), "{failed}");
    let pg = live.credential("postgres");
    let redis = live.credential("redis");
    fs::write(live.f.app.join("allow"), "").unwrap();
    fs::write(live.f.app.join("crash"), "").unwrap();
    let crash = live.json(&exec, false);
    assert_eq!(crash["error"]["code"], "start_failed", "{crash}");
    assert!(crash.to_string().contains("startup failed [redacted:REDISCLI_AUTH]"));
    fs::remove_file(live.f.app.join("crash")).unwrap();
    live.ok(&exec);
    let first = live.state()["services"]["worker"]["process"].clone();
    live.ok(&exec);
    assert!(pg.is_file() && redis.is_file());
    assert_eq!(live.state()["services"]["worker"]["process"], first);
    safe(&fs::read(live.supervisor().join("spec.json")).unwrap());
    fs::write(live.f.app.join("break-probe"), "").unwrap();
    let wrong = live.json(&["status"], false);
    assert!(check(&wrong["data"], "worker")["reason"].as_str().unwrap().contains("[redacted:REDISCLI_AUTH]"), "{wrong}");
    fs::remove_file(live.f.app.join("break-probe")).unwrap();
    // Restarting a dependency restarts its consumer with a new grant.
    // A surviving sibling must keep its original generation.

    let old = fs::read_to_string(&redis).unwrap();
    live.ok(&["restart", "redis", "--timeout", "30s"]);
    reject_previous(&live, "redis", old.lines().next().unwrap());
    assert!(!redis.exists() && pg.is_file());
    assert_ne!(live.state()["services"]["worker"]["process"], first);
    live.ok(&["status"]);
    retained_logs(&live);
    live.ok(&["down"]);
    assert!(!live.supervisor().join("auth").exists());
    retained_logs(&live);
    live.check_occupied();

    // One service needs both a stored secret and its managed dependency.
    // Injecting the grant must preserve the existing connection redactor.
    let manifest = live.f.app.join("stack.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(manifest, text.replace("[services.worker]", "[services.worker]\nsecrets = ['WORKER_KEY']")).unwrap();
    let dotenv = live.f.app.join(".env");
    fs::write(&dotenv, format!("WORKER_KEY={DEPLOY}\n")).unwrap();
    live.ok(&["secrets", "import", ".env"]);
    fs::remove_file(dotenv).unwrap();
    fs::remove_file(live.f.app.join("started")).unwrap();
    live.ok(&exec);
    safe(&fs::read(live.supervisor().join("spec.json")).unwrap());
    live.ok(&["down"]);
    let log = fs::read_to_string(live.supervisor().join("logs/worker.log")).unwrap();
    assert_redacted(&log);
    assert!(log.contains("both [redacted:WORKER_KEY] [redacted:REDISCLI_AUTH]"));
    live.ok(&["secrets", "rm", "WORKER_KEY"]);
}

fn inherited_credentials(live: &Live, base: &Path) {
    // Simulate launching a second, legacy checkout from a shell using
    // this checkout's exported endpoints, plus a user-defined alias.
    let other = Live::new(base, "legacy", false, "");
    let mut up = other.f.command();
    for (name, key) in [("postgres", "PGPASSWORD"), ("redis", "REDISCLI_AUTH")] {
        let data = fs::read_to_string(live.credential(name)).unwrap();
        let password = data.lines().next().unwrap();
        up.env(key, password).env(format!("COPY_{name}"), format!("local://:{password}@localhost/"));
    }
    let output = up.args(["--json", "up", "--timeout", "30s"]).output().unwrap();
    json_output(output, true);
    let spec = fs::read(other.supervisor().join("spec.json")).unwrap();
    safe(&spec);
    let spec = serde_json::from_slice::<Value>(&spec).unwrap();
    assert!(spec["schema_version"].as_u64().unwrap() < 3);
    assert!(spec["services"]["redis"]["env"].get("COPY_redis").is_none());
    other.ok(&["down"]);
}

fn snapshot(live: &Live) {
    let before = fs::read_to_string(live.credential("postgres")).unwrap();
    let old = before.lines().next().unwrap();
    let dirs = live.sockets(false);
    live.ok(&["snapshot", "save", "base"]);
    assert!(dirs.iter().all(|p| !p.exists()));
    live.ok(&["snapshot", "restore", "base"]);
    live.ok(&["status"]);
    let current = fs::read_to_string(live.credential("postgres")).unwrap();
    assert!(current.lines().next().unwrap() != old);
    reject_previous(live, "postgres", old);
    live.check_occupied();
}

fn reject_previous(live: &Live, name: &str, old: &str) {
    let env = live.ok(&["env"])["env"].clone();
    let pg = name == "postgres";
    let bin = if pg { "psql" } else { "redis-cli" };
    let path = stack::session::which_in(env["PATH"].as_str(), bin).unwrap();
    let mut client = Command::new(path);
    client.env_clear().env("HOME", live.f.work.join("home"));
    if pg {
        for key in ["PGPORT", "PGHOST", "PGUSER", "PGDATABASE"] {
            client.env(key, env[key].as_str().unwrap());
        }
        client.env("PGPASSWORD", old).args(["-X", "-w", "-Atc", "select 1"]);
    } else {
        client.env("REDISCLI_AUTH", old);
        if let Some(path) = env["REDIS_SOCKET"].as_str() {
            client.args(["-s", path]);
        } else {
            let port = live.state()["services"]["redis"]["port"].as_u64().unwrap();
            client.arg("-p").arg(port.to_string());
        }
        client.arg("ping");
    }
    let output = client.output().unwrap();
    safe(&output.stdout);
    safe(&output.stderr);
    if pg {
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("password authentication failed"));
    } else {
        assert!(String::from_utf8_lossy(&output.stderr).contains("WRONGPASS"));
        assert!(!String::from_utf8_lossy(&output.stdout).contains("PONG"));
    }
}

fn garbage_collection_and_move(base: &Path) {
    let mut live = Live::new(base, "uds", true, "");
    live.ok(&["up", "--timeout", "45s"]);
    let first = live.sockets(true);
    let original = live.f.app.clone();
    let renamed = live.f.work.join("renamed");
    live.ok(&["down"]);
    assert!(first.iter().all(|p| !p.exists()));
    fs::rename(&original, &renamed).unwrap();
    live.f.app = renamed;
    live.ok(&["mv", original.to_str().unwrap(), "."]);
    live.ok(&["up", "--timeout", "45s"]);
    let second = live.sockets(true);
    let supervisor = live.supervisor();
    // Reclaim a deleted checkout, including a private /tmp directory
    // whose password file has been lost.
    fs::remove_file(live.credential("redis")).unwrap();
    let removed = live.f.work.join("removed");
    fs::rename(&live.f.app, &removed).unwrap();
    let out = live.f.command().current_dir(&live.f.work).args(["gc", "--json"]).output().unwrap();
    fs::rename(&removed, &live.f.app).unwrap();
    json_output(out, true);
    assert!(second.iter().all(|p| !p.exists()));
    assert!(!supervisor.join("auth").exists());
    live.check_occupied();
}

/// A real executable first on the command's PATH would catch even a
/// short-lived encoding query that polling the process list could miss.
fn no_fallback_clients(base: &Path) {
    let live = Live::new(base, "auth", false, "\n[tools]\ntripwire = 'path:guard'\n");
    let shims = live.f.app.join("guard");
    for name in ["psql", "redis-cli"] {
        let path = shims.join(name);
        fs::write(
            &path,
            r#"#!/bin/sh
# Never record the arguments themselves.
case "$*" in *stack_m1_*) touch "$HOME/unsafe-args" ;; esac
touch "$HOME/invoked"
exit 73
"#,
        )
        .unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let up = live
        .f
        .command()
        .env("PGSERVICE", "synthetic-no-fallback")
        .env("REDISCLI_AUTH", "wrong")
        .args(["--json", "up", "--timeout", "45s"])
        .output()
        .unwrap();
    json_output(up, true);
    let env = live.ok(&["env"]);
    for name in ["psql", "redis-cli"] {
        let client = stack::session::which_in(env["env"]["PATH"].as_str(), name).unwrap();
        assert_eq!(client, shims.join(name));
    }
    lost_credentials(&live, "redis");
    lost_credentials(&live, "postgres");
    assert!(!live.f.work.join("home/unsafe-args").exists());
    assert!(!live.f.work.join("home/invoked").exists());
    live.ok(&["down"]);
}
