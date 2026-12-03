//! `up` and `restart` timeouts, through the CLI and MCP: a registry host the system resolver
//! never answers for cannot hold startup past its timeout, and a timeout too long to track is
//! refused before any work.
#![cfg(unix)]

use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// A project in a directory of its own, run with every state, cache and config location inside
/// it and no provider on PATH.
struct Project {
    dir: TempDir,
}

impl Project {
    fn new(manifest: &str, lock: Option<&str>) -> Self {
        let dir = tempfile::Builder::new().prefix("stack-deadline-").tempdir().unwrap();
        let app = dir.path().join("app");
        fs::create_dir_all(&app).unwrap();
        for sub in ["bin", "home", "tmp"] {
            fs::create_dir_all(dir.path().join(sub)).unwrap();
        }
        fs::write(app.join("stack.toml"), manifest).unwrap();
        if let Some(lock) = lock {
            fs::write(app.join("stack.lock"), lock).unwrap();
        }
        Self { dir }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_stack"));
        command.arg("-C").arg(self.path("app")).args(args).env_clear();
        command.env("PATH", format!("{}:/usr/bin:/bin", self.path("bin").display()));
        for (var, rel) in [
            ("HOME", "home"),
            ("TMPDIR", "tmp"),
            ("XDG_CONFIG_HOME", "xdg/config"),
            ("XDG_DATA_HOME", "xdg/data"),
            ("XDG_CACHE_HOME", "xdg/cache"),
            ("XDG_STATE_HOME", "xdg/state"),
            ("STACK_STATE_DIR", "state"),
            ("STACK_DATA_DIR", "data"),
            ("STACK_CACHE_DIR", "cache"),
            ("MISE_DATA_DIR", "mise/data"),
            ("MISE_CONFIG_DIR", "mise/config"),
            ("MISE_CACHE_DIR", "mise/cache"),
            ("MISE_STATE_DIR", "mise/state"),
            ("MISE_GLOBAL_CONFIG_FILE", "mise/global.toml"),
            ("MISE_SYSTEM_CONFIG_FILE", "mise/system.toml"),
            ("PITCHFORK_CONFIG_DIR", "pitchfork/config"),
            ("PITCHFORK_STATE_DIR", "pitchfork/state"),
            ("PITCHFORK_LOGS_DIR", "pitchfork/logs"),
            ("UV_CACHE_DIR", "uv"),
        ] {
            command.env(var, self.path(rel));
        }
        command
    }

    /// Run `calls` through one MCP server; returns each call's result and how long it all took.
    fn mcp(&self, mut command: Command, calls: &[(&str, Value)]) -> (Vec<Value>, Duration) {
        let mut input = json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{}}).to_string() + "\n";
        for (i, (name, args)) in calls.iter().enumerate() {
            let mut args = args.clone();
            args["dir"] = json!(self.path("app"));
            input += &format!("{}\n", json!({"jsonrpc":"2.0","id":i + 1,"method":"tools/call","params":{"name":name,"arguments":args}}));
        }
        // As long as the CLI test's watchdog: the longest stall a test sets (40 s) and 20 s more.
        let (out, took) = bounded(&mut command, &input, "the MCP server", Duration::from_secs(60));
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let responses: Vec<Value> = String::from_utf8_lossy(&out.stdout).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let results = (1..=calls.len()).map(|id| responses.iter().find(|r| r["id"] == id).unwrap()["result"].clone()).collect();
        (results, took)
    }

    /// Every file anything wrote outside the project's own sources.
    fn written(&self) -> Vec<PathBuf> {
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, out);
                } else {
                    out.push(path);
                }
            }
        }
        let mut out = Vec::new();
        walk(self.dir.path(), &mut out);
        out.retain(|p| !["app/stack.toml", "app/stack.lock"].iter().any(|own| p.ends_with(own)));
        out
    }
}

/// `command` given `input` and waited for at most `limit`, its output going to files (which need
/// no reader to drain them): one still running then is killed, reaped and reported as `what`.
/// How it ended, and how long that took.
fn bounded(command: &mut Command, input: &str, what: &str, limit: Duration) -> (Output, Duration) {
    use std::io::{Read, Seek};
    let read = |file: &mut fs::File| {
        let mut bytes = Vec::new();
        file.rewind().unwrap();
        file.read_to_end(&mut bytes).unwrap();
        bytes
    };
    let mut stdin = tempfile::tempfile().unwrap();
    stdin.write_all(input.as_bytes()).unwrap();
    stdin.rewind().unwrap();
    let (mut out, mut err) = (tempfile::tempfile().unwrap(), tempfile::tempfile().unwrap());
    command.stdin(stdin).stdout(out.try_clone().unwrap()).stderr(err.try_clone().unwrap());
    let start = Instant::now();
    let mut child = command.spawn().unwrap();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() >= limit {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{what} did not end within {limit:?}; killed\nstderr:\n{}", String::from_utf8_lossy(&read(&mut err)));
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let took = start.elapsed();
    (Output { status, stdout: read(&mut out), stderr: read(&mut err) }, took)
}

fn json_result(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)))
}

#[test]
fn a_timeout_too_long_to_track_is_refused_before_any_work() {
    let project = Project::new("", None);
    let max = u64::MAX.to_string();
    for args in [&["up", "--timeout", &format!("{max}s")][..], &["restart", "--timeout", &max]] {
        let out = project.command(&[&["--json"][..], args].concat()).output().unwrap();
        assert!(!out.status.success() && out.status.code() != Some(124), "{args:?}");
        let error = &json_result(&out)["error"];
        assert_eq!(error["code"], "usage", "{args:?}: {error}");
        assert_eq!(error["message"], format!("a startup timeout of {max}s is too long"), "{error}");
    }
    let (results, _) = project.mcp(
        project.command(&["mcp"]),
        &[
            ("stack_up", json!({ "timeout_secs": u64::MAX })),
            ("stack_restart", json!({ "timeout_secs": u64::MAX })),
        ],
    );
    for result in &results {
        assert_eq!(result["isError"], true, "{result}");
        assert_eq!(result["structuredContent"]["error"]["code"], "usage", "{result}");
    }
    // No collection, lock, session or provider call happened.
    assert_eq!(project.written(), Vec::<PathBuf>::new());
}

/// Makes the system resolver stall for `STALLED_HOST`: each lookup of it is noted in
/// `STALL_MARKER` and answered only after `STALL_SECS`, with a temporary failure.
const STALLING_RESOLVER: &str = r#"
#define _GNU_SOURCE
#include <fcntl.h>
#include <netdb.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static int stall(const char *node) {
    const char *host = getenv("STALLED_HOST");
    if (!node || !host || strcmp(node, host) != 0) return 0;
    int fd = open(getenv("STALL_MARKER"), O_WRONLY | O_CREAT | O_APPEND, 0600);
    if (fd >= 0) { write(fd, "lookup\n", 7); close(fd); }
    sleep(atoi(getenv("STALL_SECS")));
    return 1;
}

#ifdef __APPLE__
static int stalling_getaddrinfo(const char *node, const char *service, const struct addrinfo *hints, struct addrinfo **res) {
    if (stall(node)) return EAI_AGAIN;
    return getaddrinfo(node, service, hints, res);
}
__attribute__((used)) static struct { const void *replacement; const void *replacee; } interpose
    __attribute__((section("__DATA,__interpose"))) = { (const void *)stalling_getaddrinfo, (const void *)getaddrinfo };
#else
#include <dlfcn.h>
int getaddrinfo(const char *node, const char *service, const struct addrinfo *hints, struct addrinfo **res) {
    if (stall(node)) return EAI_AGAIN;
    int (*real)(const char *, const char *, const struct addrinfo *, struct addrinfo **) = dlsym(RTLD_NEXT, "getaddrinfo");
    return real(node, service, hints, res);
}
#endif
"#;

const STALLED_HOST: &str = "stalled-registry.invalid";
const STALL_SECS: u64 = 8;

/// `command` with the system resolver stalling for STALLED_HOST.
fn with_stalled_resolver(project: &Project, mut command: Command) -> Command {
    let source = project.path("stall.c");
    fs::write(&source, STALLING_RESOLVER).unwrap();
    let (library, flags, preload) = if cfg!(target_os = "macos") {
        (project.path("stall.dylib"), &["-dynamiclib"][..], "DYLD_INSERT_LIBRARIES")
    } else {
        (project.path("stall.so"), &["-shared", "-fPIC"][..], "LD_PRELOAD")
    };
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".into());
    let built = Command::new(&cc).args(flags).arg("-o").arg(&library).arg(&source).arg("-ldl").output();
    let built = built.unwrap_or_else(|e| panic!("this test needs a C compiler ({cc}): {e}"));
    assert!(built.status.success(), "{}", String::from_utf8_lossy(&built.stderr));
    command
        .env(preload, &library)
        .env("STALLED_HOST", STALLED_HOST)
        .env("STALL_MARKER", project.path("lookups"))
        .env("STALL_SECS", STALL_SECS.to_string());
    command
}

fn stalled_registry_project() -> Project {
    let source = format!("oci:{STALLED_HOST}/team:latest");
    Project::new(
        &format!("[[use]]\nbundle = \"{source}\"\n"),
        Some(&format!(
            "version = 2\n[[bundle]]\nsource = \"{source}\"\nname = \"team\"\ndigest = \"sha256:{}\"\ncontent_hash = \"sha256:{}\"\n",
            "a".repeat(64),
            "b".repeat(64)
        )),
    )
}

fn lookups(project: &Project) -> usize {
    fs::read_to_string(project.path("lookups")).map_or(0, |s| s.lines().count())
}

#[test]
fn a_registry_host_the_resolver_never_answers_cannot_hold_up_past_its_timeout() {
    let project = stalled_registry_project();
    // Built first: compiling the stalling resolver is no part of what is timed.
    let mut command = with_stalled_resolver(&project, project.command(&["--json", "up", "--timeout", "1s"]));
    // The lookup stalls past Stack's own 30 s request timeout, so an ignored `--timeout` keeps
    // `up` waiting 30 s, where a correct run takes just over a second (four on a loaded
    // machine). The bound below sits far from both: a slow start is not taken for a timeout
    // that was ignored, and one that was ignored still fails.
    let stall = Duration::from_secs(40);
    command.env("STALL_SECS", stall.as_secs().to_string());
    // Bounded, so a `stack` that never ended is killed, reaped and reported instead of holding
    // the test.
    let (out, took) = bounded(&mut command, "", "`stack up --timeout 1s`", stall + Duration::from_secs(20));
    assert_eq!(lookups(&project), 1, "registry host lookups");
    assert!(took < Duration::from_secs(15), "{took:?}");
    assert_eq!(out.status.code(), Some(124));
    let error = &json_result(&out)["error"];
    assert_eq!(error["code"], "timed_out", "{error}");
    assert_eq!(error["message"], "`stack up` did not finish within 1s");
    assert!(error["hint"].as_str().unwrap().starts_with("nothing was started"), "{error}");
    assert_eq!(error["details"][0]["cause"]["code"], "oci_unreachable", "{error}");
    assert!(error["details"][0]["cause"]["message"].as_str().unwrap().contains("did not finish in time"), "{error}");
    assert_eq!(error["details"][1]["changed"], false, "{error}");
}

#[test]
fn mcp_up_against_a_registry_host_the_resolver_never_answers_ends_at_its_timeout() {
    let project = stalled_registry_project();
    let mut command = with_stalled_resolver(&project, project.command(&["mcp"]));
    // As in the test above: stalled past Stack's own 30 s request timeout, which an ignored
    // timeout waits out, and a bound far from both that and a correct run.
    command.env("STALL_SECS", "40");
    let (results, took) = project.mcp(command, &[("stack_up", json!({ "timeout_secs": 1 })), ("stack_gc", json!({}))]);
    assert_eq!(lookups(&project), 1, "registry host lookups");
    // Both calls were answered, and the server exited, well before one lookup would have finished.
    assert!(took < Duration::from_secs(15), "{took:?}");
    assert_eq!(results[0]["isError"], true, "{}", results[0]);
    let error = &results[0]["structuredContent"]["error"];
    assert_eq!(error["code"], "timed_out", "{error}");
    assert_eq!(error["message"], "`stack up` did not finish within 1s");
    assert_eq!(error["details"][0]["cause"]["code"], "oci_unreachable", "{error}");
    assert_eq!(results[1]["isError"], false, "{}", results[1]);
}
