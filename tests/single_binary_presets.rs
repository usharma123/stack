//! Exercise Mailpit's launcher and connection variables from a loopback fixture release.
//! The opt-in live test uses all four upstream services in two simultaneous checkouts.
#![cfg(unix)]

#[path = "support/native.rs"]
mod native;
#[path = "support/python.rs"]
mod python;

use native::{json_of, FixturePorts, Format, Payload, Sandbox, Tool};
use serde_json::{json, Value};
use std::fs;
use std::net::TcpStream;
use std::path::Path;
use std::time::{Duration, Instant};

const MAIL: &str = "[services.mail]\npreset='mailpit'\n";

/// Refuse the wrong version invocation, inherited configuration, the checkout as the
/// working directory, and missing loopback or safety flags. The SMTP port is open before
/// the first /readyz fails. The UI can later go away with SMTP still running.
const MAILPIT: &str = r#"
import os, sys
from pathlib import Path
exe, *args = sys.argv[1:]
assert not any(k.upper().startswith("MP_") for k in os.environ)
assert not Path("checkout").exists()
if args == ["version", "--no-release-check"]:
    print(exe + " v1.35.0 compiled with go1.27.5 on test")
    sys.exit(0)
import http.server, socket, threading
sys.path.insert(0, os.environ["NATIVE_WORK"])
from loopback_http import HTTPServer
def flag(name):
    return args[args.index(name) + 1]
def listener(name):
    host, port = flag(name).split(":")
    assert host == "127.0.0.1"
    return (host, int(port))
assert {"--smtp-auth-accept-any", "--smtp-auth-allow-insecure", "--smtp-disable-rdns", "--disable-version-check"} <= set(args)
db = Path(flag("--database"))
assert db == Path.cwd() / "mailpit.db"
db.touch()
Path("server").write_text(exe)
if "STACK_IDENTITY_MAIL" in os.environ:
    Path(os.environ["NATIVE_WORK"], "observed").write_text(os.environ["STACK_IDENTITY_MAIL"])
smtp = socket.create_server(listener("--smtp"))
def greet():
    while True:
        conn, _ = smtp.accept()
        with conn:
            try: conn.sendall(b"220 fixture ESMTP\r\n")
            except OSError: pass
threading.Thread(target=greet, daemon=True).start()
class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path != "/readyz":
            self.send_error(404)
        elif not Path("first").exists():
            Path("first").touch()
            self.send_error(503)
        else:
            Path("ready").touch()
            self.send_response(200)
            self.end_headers()
with HTTPServer(listener("--listen"), Handler) as httpd:
    httpd.timeout = 0.1
    while not Path("close-ui").exists():
        httpd.handle_request()
Path("closed").touch()
threading.Event().wait()
"#;

fn mailpit_sandbox() -> Sandbox {
    let script = format!("#!/bin/sh\nexec '{}' - \"$0\" \"$@\" <<'PY'\n{MAILPIT}\nPY\n", python::python().display());
    let release = Payload { format: Format::TarGz, bytes: native::tar_gz(&[("mailpit", &script)]), bin: vec![".".into()], name: None };
    let os = if cfg!(target_os = "macos") { "darwin" } else { "linux" };
    let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "amd64" };
    let tool = Tool::service("mail", "mailpit", "1.35.0", release)
        .published(&format!("https://github.com/axllent/mailpit/releases/download/v1.35.0/mailpit-{os}-{arch}.tar.gz"), 0);
    let s = Sandbox::serving(vec![tool]);
    // Neither HTTP listener should wait for reverse DNS before it can answer on loopback.
    fs::write(s.work().join("loopback_http.py"), include_str!("e2e/loopback_http.py")).unwrap();
    s
}

fn compile(s: &Sandbox, dir: &Path, manifest: &str, ports: &FixturePorts) -> Value {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("checkout"), "").unwrap();
    fs::write(dir.join("stack.toml"), format!("{}{manifest}", native::lock_table())).unwrap();
    s.write_lock(dir);
    ports.compile(&s.state(), || s.ok_at(dir, &["--json", "compile", "--locked"])["data"].take())
}

fn status(s: &Sandbox, dir: &Path) -> Value {
    json_of(&s.command_at(dir, &["--json", "status"]).output().unwrap())["data"]["checks"].take()
}

#[test]
fn mailpit_is_ready_on_its_own_http_port_and_loses_its_endpoints_if_the_ui_closes() {
    let s = mailpit_sandbox();
    let dir = s.work().join("checkout 9.8.7 compiled with test");
    let ports = FixturePorts::default();
    let plan = compile(&s, &dir, &format!("[env]\nMP_DATABASE='project.db'\n{MAIL}"), &ports);
    let smtp = plan["ports"]["mail"].as_u64().unwrap() as u16;
    let http = plan["secondary_ports"]["mail.http"].as_u64().unwrap() as u16;
    assert_ne!(smtp, http);
    native::write_exe(&s.bin().join("curl"), "#!/bin/sh\ntouch \"$NATIVE_WORK/curl-ran\"; exit 1\n");
    native::write_exe(&s.bin().join("mailpit"), "#!/bin/sh\nexit 1\n");
    fs::write(s.work().join("home/.curlrc"), "proxy = http://127.0.0.1:1\n").unwrap();
    // The CLI starts outside the checkout. Its supervisor starts in / and the
    // server in the data directory. All three must use the very same state.
    let out = s.command_at(&dir, &["--json", "up"])
        .current_dir(s.work()).env("STACK_STATE_DIR", "./state")
        .env("MP_SMTP_RELAY_ALL", "true").env("mp_pop3_bind_addr", "127.0.0.1:1")
        .env("http_proxy", "http://127.0.0.1:1").output().unwrap();
    let up = json_of(&out);
    assert!(out.status.success(), "{up}");
    let data = stack::supervisor::new_data_dir(&s.state(), &dir, "mail");
    assert!(data.join("first").exists() && data.join("ready").exists() && data.join("mailpit.db").exists());
    assert_eq!(fs::read_to_string(data.join(".stack-daemon-version")).unwrap(), "mailpit:1");
    assert_eq!(Path::new(&fs::read_to_string(data.join("server")).unwrap()), s.entries("mailpit", "1.35.0")[0].join("mailpit"));
    assert!(!s.work().join("curl-ran").exists());
    let check = &up["data"]["checks"][0];
    assert_eq!(check["identity"], "liveness");
    assert_eq!(check["endpoints"], json!({
        "SMTP_URL": format!("smtp://127.0.0.1:{smtp}"), "SMTP_HOST": "127.0.0.1", "SMTP_PORT": smtp.to_string(),
        "MAILPIT_URL": format!("http://127.0.0.1:{http}"), "MAILPIT_HTTP_PORT": http.to_string(),
    }));
    let app = s.ok_at(&dir, &["--json", "exec", "--require-all", "--", "sh", "-c", "echo \"$MP_DATABASE $SMTP_PORT $MAILPIT_HTTP_PORT\""]);
    assert_eq!(app["data"]["stdout"], format!("project.db {smtp} {http}\n"));

    fs::write(data.join("close-ui"), "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !data.join("closed").exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(TcpStream::connect(("127.0.0.1", smtp)).is_ok());
    let check = &status(&s, &dir)[0];
    assert_eq!(check["reason_code"], "port_closed", "{check}");
    assert!(check.get("endpoints").is_none());
    assert_eq!(check["withheld"].as_array().unwrap().len(), 5);
    let e = s.error_at(&dir, &["--json", "exec", "--require", "mail", "--", "true"]);
    assert_eq!(e["code"], "service_unavailable", "{e}");
    let env = s.ok_at(&dir, &["--json", "env"]);
    let values = &env["data"]["env"];
    assert_eq!(values["SMTP_HOST"], "unverified.stack.invalid");
    assert_eq!(values["SMTP_URL"], format!("smtp://unverified.stack.invalid:{smtp}"));
    assert_eq!(values["MAILPIT_URL"], format!("http://unverified.stack.invalid:{http}/"));
    assert!(values.get("SMTP_PORT").is_none() && values.get("MAILPIT_HTTP_PORT").is_none());
    s.ok_at(&dir, &["--json", "down", "--purge"]);
    assert!(!data.exists());
    assert!(TcpStream::connect(("127.0.0.1", smtp)).is_err());
    s.assert_untouched();
}

#[test]
fn a_custom_service_named_mailpit_cannot_withhold_a_running_inbox() {
    let s = mailpit_sandbox();
    let dir = s.work().join("app");
    let ports = FixturePorts::default();
    let manifest = format!(r#"[services.mailpit]
run = 'echo "$STACK_IDENTITY_MAILPIT" > "$NATIVE_WORK/proof"; exec "{}" "$NATIVE_WORK/loopback_http.py" "$PORT"'
[services.mailpit.identity]
command = 'cat "$NATIVE_WORK/proof"'
{MAIL}"#, python::python().display());
    let plan = compile(&s, &dir, &manifest, &ports);
    let http = plan["secondary_ports"]["mail.http"].as_u64().unwrap();
    let ui = format!("http://127.0.0.1:{http}");
    let up = s.ok_at(&dir, &["--json", "up"]);
    assert!(up["data"]["checks"][0]["endpoints"].get("MAILPIT_URL").is_none());
    fs::write(s.work().join("proof"), "another-instance").unwrap();
    let checks = status(&s, &dir);
    assert_eq!(checks[0]["withheld"], json!(["MAILPIT_PORT"]), "{checks}");
    assert_eq!(checks[1]["endpoints"]["MAILPIT_URL"], ui);
    let result = s.ok_at(&dir, &["--json", "exec", "--require", "mail", "--", "sh", "-c", "echo \"$MAILPIT_URL $STACK_UNVERIFIED\""]);
    assert_eq!(result["data"]["stdout"], format!("{ui} mailpit\n"));
    s.ok_at(&dir, &["--json", "down", "--purge"]);
}

#[test]
fn a_wrong_instance_fails_the_probe_and_preserves_an_independent_relay_and_ui() {
    let s = mailpit_sandbox();
    let dir = s.work().join("app");
    let ports = FixturePorts::default();
    let plan = compile(&s, &dir, MAIL, &ports);
    let port = plan["ports"]["mail"].as_u64().unwrap();
    let manifest = format!(r#"{MAIL}
[services.mail.identity]
command = 'test -z "$STACK_IDENTITY_MAIL" && cat "$NATIVE_WORK/observed"'
[env]
SMTP_HOST = "relay.example"
SMTP_URL = "smtp://sender:placeholder@127.0.0.1:0{port}"
MAILPIT_URL = "https://inbox.example:{port}"
MAIL_ALIAS = "smtp://localhost:0{port}"
"#);
    fs::write(dir.join("stack.toml"), format!("{}{manifest}", native::lock_table())).unwrap();
    s.ok_at(&dir, &["--json", "compile", "--locked"]);
    let up = s.ok_at(&dir, &["--json", "up"]);
    let check = &up["data"]["checks"][0];
    assert_eq!(check["identity"], "instance", "{check}");
    assert_eq!(check["endpoints"]["SMTP_URL"], format!("smtp://sender:***@127.0.0.1:{port}"));
    for other in ["SMTP_HOST", "SMTP_PORT", "MAILPIT_URL"] {
        assert!(check["endpoints"].get(other).is_none(), "{check}");
    }
    fs::write(s.work().join("observed"), "a-different-checkout").unwrap();
    let check = &status(&s, &dir)[0];
    assert_eq!(check["reason_code"], "wrong_instance", "{check}");
    assert_eq!(check["withheld"], json!(["SMTP_URL", "MAILPIT_HTTP_PORT", "MAIL_ALIAS"]));
    let app = s.ok_at(&dir, &["--json", "exec", "--", "sh", "-c", "echo \"$SMTP_HOST $SMTP_PORT $MAILPIT_URL $MAIL_ALIAS\""]);
    assert_eq!(app["data"]["stdout"], format!("relay.example {port} https://inbox.example:{port} smtp://unverified.stack.invalid:{port}\n"));
    s.ok_at(&dir, &["--json", "down", "--purge"]);
}

/// Executed with the environment an application sees. All client traffic stays on loopback.
const CLIENT: &str = r#"
import json, os, smtplib, socket, subprocess, sys, time, urllib.request
e = os.environ
mode, db = sys.argv[1:]
http = urllib.request.build_opener(urllib.request.ProxyHandler({}))
def call(url, method="GET", obj=None):
    data = None if obj is None else json.dumps(obj).encode()
    req = urllib.request.Request(url, method=method, data=data, headers={"Content-Type":"application/json"})
    with http.open(req, timeout=5) as response:
        return json.load(response)

mail, search, vectors = e["MAILPIT_URL"], e["MEILI_URL"], e["QDRANT_URL"]
assert call(mail + "/api/v1/info")["Database"] == db
assert e["SMTP_URL"] == "smtp://" + e["SMTP_HOST"] + ":" + e["SMTP_PORT"]
assert mail == "http://127.0.0.1:" + e["MAILPIT_HTTP_PORT"]
assert search == "http://" + e["MEILI_HTTP_ADDR"] == "http://127.0.0.1:" + e["MEILI_PORT"]
assert vectors == "http://127.0.0.1:" + e["QDRANT_PORT"]
with socket.create_connection(("127.0.0.1", int(e["QDRANT_GRPC_PORT"])), timeout=5): pass
for role in ["HTTP", "UI"]:
    assert e["TEMPORAL_" + role + "_URL"] == "http://127.0.0.1:" + e["TEMPORAL_" + role + "_PORT"]
assert http.open("http://127.0.0.1:" + e["TEMPORAL_METRICS_PORT"] + "/metrics", timeout=5).status == 200
assert http.open(e["TEMPORAL_UI_URL"], timeout=5).status == 200
if mode == "write":
    with smtplib.SMTP(e["SMTP_HOST"], int(e["SMTP_PORT"]), timeout=5) as client:
        client.login("fixture", "placeholder")
        client.sendmail("sender@example.invalid", "inbox@example.invalid", "Subject: synthetic message\r\n\r\nhello\r\n")
    task = call(search + "/indexes/books/documents?primaryKey=id", "POST", [{"id":1,"title":"zebra"}])
    for _ in range(100):
        state = call(search + "/tasks/" + str(task["taskUid"]))["status"]
        if state in ("succeeded", "failed"): break
        time.sleep(0.1)
    assert state == "succeeded", state
    call(vectors + "/collections/books", "PUT", {"vectors":{"size":2,"distance":"Cosine"}})
    call(vectors + "/collections/books/points?wait=true", "PUT", {"points":[{"id":1,"vector":[0.1,0.2]}]})
    subprocess.run(["temporal", "operator", "namespace", "create", "--namespace", "synthetic"], check=True, timeout=20)

present = mode != "empty"
assert [m["Subject"] for m in call(mail + "/api/v1/messages")["messages"]] == (["synthetic message"] if present else [])
assert ("books" in [i["uid"] for i in call(search + "/indexes")["results"]]) == present
assert ("books" in [c["name"] for c in call(vectors + "/collections")["result"]["collections"]]) == present
ns = call(e["TEMPORAL_HTTP_URL"] + "/api/v1/namespaces")["namespaces"]
assert ("synthetic" in [n["namespaceInfo"]["name"] for n in ns]) == present
if present:
    assert call(search + "/indexes/books/search?q=zebra")["hits"][0]["id"] == 1
    assert call(vectors + "/collections/books/points/query", "POST", {"query":[0.1,0.2]})["result"]["points"][0]["id"] == 1
"#;

#[test]
#[ignore = "downloads upstream releases and runs them in two isolated checkouts"]
fn real_presets_round_trip_data_and_purge_only_their_own_checkout() {
    let s = Sandbox::new();
    let ports = FixturePorts::default();
    let manifest = format!(r#"[lock]
platforms = ["{}"]
artifacts = "required"
[services.mail]
preset = "mailpit"
version = "1.35.0"
[services.search]
preset = "meilisearch"
version = "1.60.1"
[services.vectors]
preset = "qdrant"
version = "1.20.3"
[services.jobs]
preset = "temporal"
version = "1.10.2"
"#, native::platform());
    let run = |dir: &Path, args: &[&str]| {
        let mut cmd = s.command_at(dir, args);
        cmd.env_remove("STACK_TEST_ARTIFACT_ORIGIN");
        if args.contains(&"up") {
            cmd.env("MP_UI_AUTH_FILE", "missing").env("MEILI_ENV", "production")
                .env("qdrant__service__api_key", "placeholder").env("TEMPORAL_ADDRESS", "127.0.0.1:1");
        }
        let out = cmd.output().unwrap();
        let value = json_of(&out);
        assert!(out.status.success() && value["ok"] == true, "{args:?} {value}");
        value["data"].clone()
    };
    let data = |dir: &Path, service: &str| stack::supervisor::new_data_dir(&s.state(), dir, service);
    let client = |dir: &Path, mode: &str| {
        let db = data(dir, "mail").join("mailpit.db");
        let r = run(dir, &["--json", "exec", "--require-all", "--", python::python().to_str().unwrap(), "-c", CLIENT, mode, db.to_str().unwrap()]);
        assert_eq!(r["exit_code"], 0, "{r}");
    };
    let a = s.work().join("alpha");
    let b = s.work().join("beta");
    let mut used = std::collections::BTreeSet::new();
    for dir in [&a, &b] {
        fs::create_dir_all(dir.join("config")).unwrap();
        fs::write(dir.join("config/config.yaml"), "broken: [").unwrap();
        fs::write(dir.join("config.toml"), "invalid config").unwrap();
        fs::write(dir.join("stack.toml"), &manifest).unwrap();
        if dir == &b {
            fs::copy(a.join("stack.lock"), b.join("stack.lock")).unwrap();
        }
        let plan = ports.compile(&s.state(), || run(dir, &["--json", "compile"]));
        let lock = fs::read(dir.join("stack.lock")).unwrap();
        run(dir, &["--json", "compile", "--locked"]);
        run(dir, &["--json", "install"]);
        let up = run(dir, &["--json", "up"]);
        assert_eq!(fs::read(dir.join("stack.lock")).unwrap(), lock);
        for group in ["ports", "secondary_ports"] {
            for port in plan[group].as_object().unwrap().values() {
                assert!(used.insert(port.as_u64().unwrap() as u16));
            }
        }
        assert_eq!(up["checks"].as_array().unwrap().len(), 4);
        assert!(up["checks"].as_array().unwrap().iter().all(|c| c["ready"] == true && c["identity"] == "liveness"));
        assert!(data(dir, "search").join("data.ms").is_dir());
        assert!(data(dir, "vectors").join("storage").is_dir());
        assert!(data(dir, "jobs").join("temporal.db").is_file());
        client(dir, if dir == &a { "write" } else { "empty" });
    }
    assert_eq!(used.len(), 18);
    run(&a, &["--json", "down"]);
    run(&a, &["--json", "up"]);
    client(&a, "read");
    for dir in [&a, &b] {
        run(dir, &["--json", "down", "--purge"]);
        for name in ["mail", "search", "vectors", "jobs"] {
            assert!(!data(dir, name).exists());
        }
        if dir == &a {
            client(&b, "empty");
        }
    }
    for port in used {
        assert!(TcpStream::connect(("127.0.0.1", port)).is_err(), "port {port} still open");
    }
}
