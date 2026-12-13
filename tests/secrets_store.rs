//! The built-in secret store end to end: `stack secrets`, grants resolved from it in linked
//! worktrees, its file boundaries, and that no stored value reaches a result, an error or a
//! file outside the store.
//!
//! Every value here is fake. Each test runs in its own temporary directory with the state,
//! cache, home and XDG state directories set to it, and real Git repositories (linked worktrees
//! need a real `.git`).
#![cfg(unix)]

use serde_json::{json, Value};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};
#[path = "support/native.rs"]
mod sandbox;

const FAKE_FNOX: &str = include_str!("fakes/fnox.sh");

/// The value no output, error or file outside the store may ever contain.
const SENTINEL: &str = "fake-sentinel-never-leak-9999";
const STRIPE: &str = "fake-stripe-key-0001";

/// Prints the two keys a test stores, nothing else of the environment.
const CHECK_ENV: &str = r#"printf "API_KEY=%s OTHER_KEY=%s" "${API_KEY-unset}" "${OTHER_KEY-unset}""#;

const TASKS: &str = r#"
[tasks.checkenv]
run = 'printf "API_KEY=%s\nOTHER_KEY=%s\n" "${API_KEY-unset}" "${OTHER_KEY-unset}"'
secrets = ["API_KEY"]
[tasks.leak]
run = '''
v=$API_KEY; head=${v%????????}; tail=${v#"$head"}
for i in 1 2; do
    printf '%s' "$head"; sleep 0.05; printf '%s\n' "$tail"
    printf 'err:%s' "$head" >&2; sleep 0.05; printf '%s\n' "$tail" >&2
done
'''
secrets = ["API_KEY"]
[tasks.leakhang]
run = 'echo "$API_KEY"; echo "$API_KEY" >&2; sleep 30'
secrets = ["API_KEY"]
[tasks.printkey]
run = 'printf %s "$API_KEY"'
secrets = ["API_KEY"]
"#;

/// The variables every subprocess gets: nothing of the caller's environment but `PATH`, so no
/// real value can reach a command, an output or a failure message.
fn clean<'a>(command: &'a mut Command, home: &Path) -> &'a mut Command {
    command.env_clear().env("PATH", std::env::var("PATH").unwrap()).env("HOME", home).env("LANG", "C")
}

fn git(dir: &Path, args: &[&str]) {
    let home = dir.parent().unwrap_or(dir).join("home");
    let mut command = Command::new("git");
    clean(&mut command, &home);
    let out = command
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

struct Fixture {
    sandbox: sandbox::Sandbox,
    ports: sandbox::FixturePorts,
    /// The state directory every command uses unless a test overrides it.
    state: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        Self::with_tools(Vec::new())
    }

    fn with_tools(tools: Vec<sandbox::Tool>) -> Self {
        let sandbox = sandbox::Sandbox::serving(tools);
        Self { state: sandbox.state(), sandbox, ports: sandbox::FixturePorts::default() }
    }

    fn root(&self) -> PathBuf {
        self.sandbox.work().to_owned()
    }

    /// A Git repository at `name` whose `sub` directory (`.` for the top) holds a stack.toml
    /// with `toml`, committed.
    fn repo(&self, name: &str, sub: &str, toml: &str) -> PathBuf {
        let repo = self.root().join(name);
        let project = if sub == "." { repo.clone() } else { repo.join(sub) };
        fs::create_dir_all(&project).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(project.join("stack.toml"), toml).unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "init"]);
        project.canonicalize().unwrap()
    }

    /// A linked worktree of `repo` at `name`.
    fn worktree(&self, repo: &Path, name: &str) -> PathBuf {
        let path = self.root().join(name);
        git(repo, &["worktree", "add", "-q", "-b", name, path.to_str().unwrap()]);
        path.canonicalize().unwrap()
    }

    fn command(&self, dir: &Path, args: &[&str]) -> Command {
        let mut command = self.sandbox.command_at(dir, args);
        command.env("XDG_STATE_HOME", self.root().join("xdg")).stdin(Stdio::null());
        command
    }

    fn run(&self, dir: &Path, args: &[&str]) -> Output {
        output_within(self.command(dir, args), None)
    }

    fn run_in(&self, dir: &Path, args: &[&str], input: &[u8]) -> Output {
        output_within(self.command(dir, args), Some(input))
    }

    fn ok(&self, dir: &Path, args: &[&str]) -> Output {
        let out = self.run(dir, args);
        assert!(out.status.success(), "{args:?}: {}", text(&out));
        out
    }

    fn compile_services(&self, dir: &Path) {
        self.ports.compile(&self.state, || {
            let (mut result, all) = self.json(dir, &["compile"], b"");
            assert_eq!(result["ok"], true, "{all}");
            result["data"].take()
        });
    }

    /// `stack --json <args>` with `input` on stdin: the envelope and both streams.
    fn json(&self, dir: &Path, args: &[&str], input: &[u8]) -> (Value, String) {
        let mut full = vec!["--json"];
        full.extend_from_slice(args);
        let out = self.run_in(dir, &full, input);
        let all = text(&out);
        let envelope = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{args:?}: {all}"));
        (envelope, all)
    }

    fn set(&self, dir: &Path, key: &str, value: &str) {
        let out = self.run_in(dir, &["secrets", "set", key], value.as_bytes());
        assert!(out.status.success(), "set {key}: {}", text(&out));
    }

    fn import(&self, dir: &Path, body: &str) -> (Value, String) {
        self.json(dir, &["secrets", "import", "-"], body.as_bytes())
    }

    fn list(&self, dir: &Path) -> Vec<String> {
        let (envelope, all) = self.json(dir, &["secrets", "list"], b"");
        assert_eq!(envelope["ok"], true, "{all}");
        envelope["data"]["keys"].as_array().unwrap().iter().map(|k| k.as_str().unwrap().to_string()).collect()
    }

    fn store_dir(&self) -> PathBuf {
        self.state.join("secrets")
    }

    /// The one store file under the state directory.
    fn store_file(&self) -> PathBuf {
        let files: Vec<PathBuf> = fs::read_dir(self.store_dir())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .collect();
        assert_eq!(files.len(), 1, "{files:?}");
        files[0].clone()
    }

    /// Run an MCP server and make `calls` in `dir`; the results, in order.
    fn mcp(&self, dir: &Path, profile: &str, calls: &[(&str, Value)]) -> (Vec<Value>, String) {
        let mut input = json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{}}).to_string() + "\n";
        for (i, (name, args)) in calls.iter().enumerate() {
            let mut args = args.clone();
            args["dir"] = json!(dir);
            let call = if *name == "tools/list" {
                json!({"jsonrpc":"2.0","id":i + 1,"method":"tools/list","params":{}})
            } else {
                json!({"jsonrpc":"2.0","id":i + 1,"method":"tools/call","params":{"name":name,"arguments":args}})
            };
            input.push_str(&format!("{call}\n"));
        }
        let out = output_within(self.command(dir, &["mcp", "--profile", profile]), Some(input.as_bytes()));
        assert!(out.status.success(), "MCP server failed: {}", text(&out));
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let responses: Vec<Value> = stdout.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let results = (1..=calls.len()).map(|id| responses.iter().find(|r| r["id"] == id).unwrap()["result"].clone()).collect();
        (results, text(&out))
    }
}

fn text(out: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

/// Run `command`, feeding `input`, killing it after 60 seconds.
fn output_within(mut command: Command, input: Option<&[u8]>) -> Output {
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    // Drain both pipes as we go. A full (1,000-name) result need not fit the OS pipe.
    let drain = |mut pipe: Box<dyn Read + Send>| std::thread::spawn(move || {
        let mut bytes = Vec::new();
        pipe.read_to_end(&mut bytes).unwrap();
        bytes
    });
    let stdout = drain(Box::new(child.stdout.take().unwrap()));
    let stderr = drain(Box::new(child.stderr.take().unwrap()));
    let status = std::thread::scope(|scope| {
        if let Some(input) = input {
            let mut stdin = child.stdin.take().unwrap();
            scope.spawn(move || { let _ = stdin.write_all(input); });
        }
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("command did not finish within 60 seconds");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    Output { status, stdout: stdout.join().unwrap(), stderr: stderr.join().unwrap() }
}

fn assert_clean(text: &str, values: &[&str], context: &str) {
    for v in values {
        assert!(!text.contains(v), "{context}: a stored value leaked into: {text}");
    }
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
}

/// Every regular file under `dir` (not following links), skipping directories named in `skip`.
fn files_under(dir: &Path, skip: &[&Path], out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() && !skip.iter().any(|s| *s == path) {
            files_under(&path, skip, out);
        } else if kind.is_file() {
            out.push(path);
        }
    }
}

fn assert_not_on_disk(dirs: &[&Path], skip: &[&Path], value: &str) {
    let mut files = Vec::new();
    for dir in dirs {
        files_under(dir, skip, &mut files);
    }
    assert!(!files.is_empty());
    for file in files {
        let bytes = fs::read(&file).unwrap();
        assert!(!bytes.windows(value.len()).any(|w| w == value.as_bytes()), "the value is in {}", file.display());
    }
}

#[test]
fn a_secret_imported_in_one_worktree_reaches_a_granted_task_in_another_and_nowhere_else() {
    let f = Fixture::new();
    let main = f.repo("repo", ".", TASKS);
    let other = f.worktree(&main, "wt2");
    let (envelope, all) = f.import(&main, &format!("API_KEY={SENTINEL}\nOTHER_KEY=fake-other-key-0002\n"));
    assert_eq!(envelope["ok"], true, "{all}");
    assert_eq!(envelope["data"]["keys"], json!(["API_KEY", "OTHER_KEY"]));
    assert_eq!((envelope["data"]["added"].as_u64(), envelope["data"]["updated"].as_u64(), envelope["data"]["unchanged"].as_u64()), (Some(2), Some(0), Some(0)));
    assert_clean(&all, &[SENTINEL, "fake-other-key"], "import");

    // The other worktree lists the names and its granted task gets the value (terminal mode).
    assert_eq!(f.list(&other), ["API_KEY", "OTHER_KEY"]);
    f.ok(&other, &["compile"]);
    let out = f.ok(&other, &["run", "printkey"]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), SENTINEL);

    // --json and exec --secret are redacted; only the granted key reaches the command.
    let (envelope, all) = f.json(&other, &["run", "checkenv"], b"");
    assert_eq!(envelope["ok"], true, "{all}");
    assert_clean(&all, &[SENTINEL], "run --json");
    // Only the granted key reaches the task: OTHER_KEY is stored but unset.
    assert_eq!(envelope["data"]["stdout"], "API_KEY=[redacted:API_KEY]\nOTHER_KEY=unset\n");
    assert_eq!(envelope["data"]["secrets"], json!(["API_KEY"]));
    let (envelope, all) = f.json(&other, &["exec", "--secret", "API_KEY", "--", "sh", "-c", CHECK_ENV], b"");
    assert_eq!(envelope["ok"], true, "{all}");
    assert_clean(&all, &[SENTINEL, "fake-other-key"], "exec --json");
    assert_eq!(envelope["data"]["stdout"], "API_KEY=[redacted:API_KEY] OTHER_KEY=unset");
    f.ok(&main, &["compile"]);
    let out = f.ok(&main, &["exec", "--secret", "API_KEY", "--", "true"]);
    assert_clean(&text(&out), &[SENTINEL], "exec terminal");
    let (envelope, all) = f.json(&main, &["env"], b"");
    assert_eq!(envelope["ok"], true, "{all}");
    assert_clean(&all, &[SENTINEL, "fake-other-key"], "env --json");

    // Nothing outside the store holds the value: both worktrees with .git, the state directory
    // except secrets/, the cache.
    let root = f.root();
    let store = f.store_dir();
    assert_not_on_disk(&[&main, &other, &f.state, &root.join("cache"), &root.join("home"), &root.join("xdg")], &[&store], SENTINEL);
    assert!(fs::read(f.store_file()).unwrap().windows(SENTINEL.len()).any(|w| w == SENTINEL.as_bytes()));
}

#[test]
fn a_task_printing_its_secret_is_redacted_everywhere_including_timeouts() {
    let f = Fixture::new();
    let app = f.repo("repo", ".", TASKS);
    f.set(&app, "API_KEY", SENTINEL);
    f.ok(&app, &["compile"]);
    let (envelope, all) = f.json(&app, &["run", "leak"], b"");
    assert_eq!(envelope["ok"], true, "{all}");
    assert_clean(&all, &[SENTINEL], "run --json leak");
    assert_eq!(envelope["data"]["stdout"], "[redacted:API_KEY]\n[redacted:API_KEY]\n");
    assert_eq!(envelope["data"]["stderr"], "err:[redacted:API_KEY]\nerr:[redacted:API_KEY]\n");

    let (envelope, all) = f.json(&app, &["run", "--timeout", "2s", "leakhang"], b"");
    assert_eq!(envelope["error"]["code"], "timed_out", "{all}");
    assert_clean(&all, &[SENTINEL], "run --json timeout");
    assert!(envelope.to_string().contains("[redacted:API_KEY]"), "{envelope}");

    let (results, all) = f.mcp(&app, "full", &[("stack_run", json!({ "task": "leak" })), ("stack_run", json!({ "task": "leakhang", "timeout_secs": 2 }))]);
    assert_clean(&all, &[SENTINEL], "MCP");
    let data = &results[0]["structuredContent"]["data"];
    assert_eq!(data["stdout"], "[redacted:API_KEY]\n[redacted:API_KEY]\n", "{}", results[0]);
    assert!(results[0]["content"].to_string().contains("[redacted:API_KEY]"));
    assert_eq!(results[1]["structuredContent"]["error"]["code"], "timed_out", "{}", results[1]);
    assert!(results[1].to_string().contains("[redacted:API_KEY]"), "{}", results[1]);
}

#[test]
fn clones_and_subprojects_have_their_own_stores_and_linked_worktrees_share_one() {
    let f = Fixture::new();
    let one = f.repo("clone-one", ".", TASKS);
    let two = f.repo("clone-two", ".", TASKS);
    f.set(&one, "API_KEY", STRIPE);
    assert_eq!(f.list(&one), ["API_KEY"]);
    assert!(f.list(&two).is_empty(), "a separate clone saw another's keys");

    let mono = f.root().join("mono");
    for sub in ["svc-a", "svc-b"] {
        fs::create_dir_all(mono.join(sub)).unwrap();
        fs::write(mono.join(sub).join("stack.toml"), TASKS).unwrap();
    }
    git(&mono, &["init", "-q", "-b", "main"]);
    git(&mono, &["add", "-A"]);
    git(&mono, &["commit", "-q", "-m", "init"]);
    let (a, b) = (mono.join("svc-a"), mono.join("svc-b"));
    f.set(&a, "OTHER_KEY", "fake-other-key-0002");
    assert_eq!(f.list(&a), ["OTHER_KEY"]);
    assert!(f.list(&b).is_empty(), "a sibling subproject saw another's keys");
    let linked = f.worktree(&mono, "mono-wt");
    assert_eq!(f.list(&linked.join("svc-a")), ["OTHER_KEY"]);
    assert!(f.list(&linked.join("svc-b")).is_empty());
}

fn fnox_project(extra: &str) -> (Fixture, PathBuf) {
    let tool = sandbox::Tool::artifact("fnox", "1.39.0", sandbox::Payload::tar_gz("fnox", FAKE_FNOX));
    let f = Fixture::with_tools(vec![tool]);
    let app = f.repo("repo", ".", &format!("{}[tools]\n{}{extra}", sandbox::lock_table(), f.sandbox.declarations()));
    f.sandbox.write_lock(&app);
    f.ok(&app, &["compile", "--locked"]);
    f.ok(&app, &["install"]);
    (f, app)
}

fn fnox_log(f: &Fixture) -> Vec<String> {
    fs::read_to_string(f.root().join("fnox.log")).unwrap_or_default().lines().map(String::from).collect()
}

#[test]
fn doctor_still_verifies_the_fnox_install_when_the_store_answers_every_grant() {
    let (f, app) = fnox_project("[tasks.check]\nrun='true'\nsecrets=['DEPLOY_KEY']\n");
    f.set(&app, "DEPLOY_KEY", SENTINEL);
    let (healthy, all) = f.json(&app, &["doctor"], b"");
    assert_eq!(healthy["ok"], true, "{all}");
    assert_clean(&all, &[SENTINEL], "healthy store");
    assert!(fnox_log(&f).is_empty());

    let exe = f.sandbox.entries("fnox", "1.39.0")[0].join("bin/fnox");
    let mode = fs::metadata(&exe).unwrap().permissions();
    let mut bytes = fs::read(&exe).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(&exe, bytes).unwrap();
    fs::set_permissions(&exe, mode).unwrap();
    let (damaged, all) = f.json(&app, &["doctor"], b"");
    assert_eq!(damaged["error"]["code"], "doctor_failed", "{all}");
    let checks = damaged["error"]["details"].as_array().unwrap();
    assert!(checks.iter().any(|c| c["name"] == "store" && c["ok"] == false), "{all}");
    assert!(checks.iter().any(|c| c["name"] == "secrets" && c["ok"] == true), "{all}");
    assert_clean(&all, &[SENTINEL], "damaged store");
    assert!(fnox_log(&f).is_empty());
}

#[test]
fn the_store_answers_before_fnox_which_is_asked_only_for_the_rest() {
    let (f, app) = fnox_project("");
    let script = r#"printf '%s|%s\n' "${DEPLOY_KEY-unset}" "${SENTRY_DSN-unset}""#;
    // No store: fnox answers as before.
    let out = f.ok(&app, &["exec", "--secret", "DEPLOY_KEY", "--", "sh", "-c", script]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "leak-sentinel-deploy-0001|unset\n");
    assert_eq!(fnox_log(&f).len(), 2);
    assert!(!f.store_dir().exists(), "resolving created the store");

    // A key in both comes from the store; fnox is asked only for the other.
    f.set(&app, "DEPLOY_KEY", STRIPE);
    let out = f.ok(&app, &["exec", "--secret", "DEPLOY_KEY", "--secret", "SENTRY_DSN", "--", "sh", "-c", script]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{STRIPE}|leak-sentinel-sentry-0002\n"));
    let log = fnox_log(&f);
    assert_eq!(log.len(), 4, "{log:?}");
    assert!(log[2].contains("--describe") && log[3].contains("--keys SENTRY_DSN|"), "{log:?}");

    // A grant the store fully satisfies never runs fnox.
    let (envelope, all) = f.json(&app, &["exec", "--secret", "DEPLOY_KEY", "--", "sh", "-c", script], b"");
    assert_eq!(envelope["ok"], true, "{all}");
    assert_eq!(envelope["data"]["stdout"], "[redacted:DEPLOY_KEY]|unset\n");
    assert_eq!(fnox_log(&f).len(), 4, "fnox ran for a grant the store satisfies");
    assert_clean(&all, &[STRIPE], "exec --json");

    // HIDDEN is on fnox's remove list. It remains available when the store answers it.
    f.set(&app, "HIDDEN", SENTINEL);
    let script = r#"printf '%s|%s|%s\n' "$DEPLOY_KEY" "$SENTRY_DSN" "$HIDDEN"; echo "$HIDDEN" >&2"#;
    let (envelope, all) = f.json(&app, &["exec", "--secret", "DEPLOY_KEY", "--secret", "HIDDEN", "--secret", "SENTRY_DSN", "--", "sh", "-c", script], b"");
    assert_eq!(envelope["data"]["stdout"], "[redacted:DEPLOY_KEY]|[redacted:SENTRY_DSN]|[redacted:HIDDEN]\n", "{all}");
    assert_eq!(envelope["data"]["stderr"], "[redacted:HIDDEN]\n");
    assert_clean(&all, &[STRIPE, SENTINEL, "leak-sentinel-"], "mixed capture");
    assert!(fnox_log(&f).last().unwrap().contains("--keys SENTRY_DSN|"));
    let calls = fnox_log(&f).len();
    let (results, all) = f.mcp(&app, "full", &[
        ("stack_exec", json!({"command":["true"], "secrets":["DEPLOY_KEY","SENTRY_DSN"]})),
        ("stack_exec", json!({"command":["sh","-c","echo $SENTRY_DSN"], "secrets":["SENTRY_DSN"]})),
    ]);
    assert_eq!(results[0]["structuredContent"]["error"]["code"], "secret_unsupported", "{all}");
    assert_eq!(results[1]["structuredContent"]["data"]["stdout"], "[redacted:SENTRY_DSN]\n", "{all}");
    assert_eq!(fnox_log(&f).len(), calls + 2);
    assert_clean(&all, &[STRIPE, SENTINEL, "leak-sentinel-"], "mixed MCP");
}

#[test]
fn a_damaged_store_never_falls_back_to_fnox_or_runs_the_consumer() {
    let (f, app) = fnox_project("[tasks.check]\nrun='touch ran'\nsecrets=['DEPLOY_KEY']\n");
    f.set(&app, "DEPLOY_KEY", SENTINEL);
    let file = f.store_file();
    let saved = fs::read(&file).unwrap();
    fs::write(&file, format!("{{bad-json:{SENTINEL}")).unwrap();
    for args in [&["run", "check"][..], &["exec", "--secret", "DEPLOY_KEY", "--", "touch", "ran"]] {
        let (v, all) = f.json(&app, args, b"");
        assert_eq!(v["error"]["code"], "secret_store_invalid", "{all}");
        assert_clean(&all, &[SENTINEL, "leak-sentinel-"], "damaged store");
    }
    let (check, all) = secrets_check(&f, &app);
    assert_eq!(check["ok"], false, "{all}");
    assert_clean(&all, &[SENTINEL], "damaged store in doctor");
    assert!(!app.join("ran").exists());
    assert!(fnox_log(&f).is_empty());
    fs::write(file, saved).unwrap();
    f.ok(&app, &["run", "check"]);
    assert!(app.join("ran").exists());
    assert!(fnox_log(&f).is_empty());
    // Intentional removal restores the fallback for the next launch.
    f.ok(&app, &["secrets", "rm", "DEPLOY_KEY"]);
    f.ok(&app, &["run", "check"]);
    assert_eq!(fnox_log(&f).len(), 2);
}

#[test]
fn a_pasted_assignment_or_malformed_mcp_item_is_never_echoed_as_a_grant_name() {
    let f = Fixture::new();
    let app = f.repo("repo", ".", "");
    f.ok(&app, &["compile"]);
    let assignment = format!("API_KEY={SENTINEL}");
    let (v, all) = f.json(&app, &["exec", "--secret", &assignment, "--", "touch", "ran"], b"");
    assert_eq!(v["error"]["code"], "invalid_secret", "{all}");
    assert_clean(&all, &[SENTINEL], "pasted CLI assignment");
    let (results, all) = f.mcp(&app, "full", &[
        ("stack_exec", json!({"command":["touch","ran"], "secrets":[assignment]})),
        ("stack_exec", json!({"command":["touch","ran"], "secrets":["VALID", {"API_KEY":SENTINEL}]})),
    ]);
    assert_eq!(results[0]["structuredContent"]["error"]["code"], "invalid_secret");
    assert_eq!(results[1]["structuredContent"]["error"]["code"], "usage");
    assert_clean(&all, &[SENTINEL], "pasted MCP assignment");
    assert!(!app.join("ran").exists());
}

#[test]
fn a_fresh_store_is_private_and_a_loosened_one_is_refused_and_never_rewritten() {
    let f = Fixture::new();
    let app = f.repo("repo", ".", TASKS);
    f.set(&app, "API_KEY", SENTINEL);
    f.ok(&app, &["compile"]);
    let dir = f.store_dir();
    let file = f.store_file();
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(mode(&file), 0o600);
    let names: Vec<String> = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(names.len(), 2, "a staging file was left behind: {names:?}");
    assert!(names.iter().all(|n| n.ends_with(".json") || n.ends_with(".lock")), "{names:?}");
    for n in &names {
        assert_eq!(mode(&dir.join(n)), 0o600, "{n}");
    }
    let before = fs::read(&file).unwrap();
    for (path, loose, tight) in [(&dir, 0o750, 0o700), (&file, 0o640, 0o600), (&file, 0o604, 0o600)] {
        fs::set_permissions(path, fs::Permissions::from_mode(loose)).unwrap();
        for args in [&["secrets", "list"][..], &["secrets", "set", "OTHER_KEY"], &["run", "printkey"]] {
            let (envelope, all) = f.json(&app, args, b"fake-other-key-0002");
            assert_eq!(envelope["error"]["code"], "secret_store_invalid", "{args:?} at {loose:o}: {all}");
            assert_clean(&all, &[SENTINEL], "refusal");
        }
        assert_eq!(fs::read(&file).unwrap(), before, "a refused store was rewritten");
        assert_eq!(mode(path), loose, "stack changed the mode");
        fs::set_permissions(path, fs::Permissions::from_mode(tight)).unwrap();
    }
    assert_eq!(f.list(&app), ["API_KEY"]);
}

#[test]
fn a_state_directory_inside_a_worktree_or_git_is_refused() {
    let f = Fixture::new();
    let app = f.repo("repo", ".", TASKS);
    let sibling = f.worktree(&app, "wt2");
    for state in [app.join("state"), sibling.join("nested/state"), app.join(".git/stack-state")] {
        let mut command = f.command(&app, &["--json", "secrets", "set", "API_KEY"]);
        command.env("STACK_STATE_DIR", &state);
        let out = output_within(command, Some(SENTINEL.as_bytes()));
        let envelope: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{}", text(&out)));
        assert_eq!(envelope["error"]["code"], "secret_store_invalid", "{}: {}", state.display(), text(&out));
        assert_clean(&text(&out), &[SENTINEL], "refusal");
        assert!(!state.exists(), "{} was created", state.display());
    }
}

#[test]
fn links_fifos_foreign_versions_and_corrupt_stores_are_refused_promptly_without_quoting_them() {
    let f = Fixture::new();
    let app = f.repo("repo", ".", TASKS);
    f.set(&app, "API_KEY", STRIPE);
    let dir = f.store_dir();
    let file = f.store_file();
    let saved = fs::read(&file).unwrap();
    let refused = |context: &str| {
        let start = Instant::now();
        for args in [&["secrets", "list"][..], &["secrets", "set", "OTHER_KEY"]] {
            let (envelope, all) = f.json(&app, args, b"fake-other-key-0002");
            assert_eq!(envelope["error"]["code"], "secret_store_invalid", "{context} {args:?}: {all}");
            assert_clean(&all, &[SENTINEL, STRIPE], context);
        }
        assert!(start.elapsed() < Duration::from_secs(20), "{context}: not refused promptly");
    };

    // A symlinked store file.
    let elsewhere = f.root().join("elsewhere.json");
    fs::rename(&file, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &file).unwrap();
    refused("symlinked store file");
    assert_eq!(fs::read(&elsewhere).unwrap(), saved, "the link's target was rewritten");
    fs::remove_file(&file).unwrap();

    // A FIFO in place of the store file: never opened for a blocking read.
    let made = f.sandbox.command_of("mkfifo", &[]).arg(&file).status().unwrap();
    assert!(made.success());
    refused("fifo store file");
    fs::remove_file(&file).unwrap();
    fs::write(&file, &saved).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();

    // Unknown version and corrupt JSON holding the sentinel.
    for body in [r#"{"schema_version":2,"secrets":{"API_KEY":"fake-sentinel-never-leak-9999"}}"#.to_string(), format!("{{\"schema_version\":1, {SENTINEL}")] {
        fs::write(&file, &body).unwrap();
        refused("foreign or corrupt store");
        assert_eq!(fs::read_to_string(&file).unwrap(), body, "a refused store was rewritten");
    }
    fs::write(&file, &saved).unwrap();

    // A symlinked store directory.
    let moved = f.root().join("moved-secrets");
    fs::rename(&dir, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &dir).unwrap();
    refused("symlinked store directory");
    fs::remove_file(&dir).unwrap();
    fs::rename(&moved, &dir).unwrap();
    assert_eq!(f.list(&app), ["API_KEY"]);
}

#[test]
fn concurrent_sets_and_imports_all_land() {
    let f = Fixture::new();
    let app = f.repo("repo", ".", TASKS);
    let children: Vec<std::process::Child> = (0..2)
        .map(|i| {
            let mut command = f.command(&app, &["secrets", "set", &format!("KEY_{i}")]);
            let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
            child.stdin.take().unwrap().write_all(format!("fake-concurrent-value-{i:04}").as_bytes()).unwrap();
            child
        })
        .collect();
    for child in children {
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", text(&out));
    }
    let want: Vec<String> = (0..2).map(|i| format!("KEY_{i}")).collect();
    assert_eq!(f.list(&app), want);
    assert_eq!(mode(&f.store_file()), 0o600);

    let imports: Vec<std::process::Child> = ["IMPORT_A", "IMPORT_B"]
        .iter()
        .map(|prefix| {
            let body: String = (0..50).map(|i| format!("{prefix}_{i}=fake-import-value-{i:04}\n")).collect();
            let mut command = f.command(&app, &["secrets", "import", "-"]);
            let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
            child.stdin.take().unwrap().write_all(body.as_bytes()).unwrap();
            child
        })
        .collect();
    for child in imports {
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", text(&out));
    }
    let keys = f.list(&app);
    assert_eq!(keys.len(), 2 + 100, "{keys:?}");
    let stored: Value = serde_json::from_slice(&fs::read(f.store_file()).unwrap()).unwrap();
    assert_eq!(stored["schema_version"], 1);
    assert_eq!(mode(&f.store_file()), 0o600);
}

/// The value of `key` as a granted, uncaptured command sees it.
fn value_of(f: &Fixture, app: &Path, key: &str) -> Vec<u8> {
    let script = format!("printf '%s' \"${key}\"");
    f.ok(app, &["exec", "--secret", key, "--", "sh", "-c", &script]).stdout
}

#[test]
fn import_parses_the_grammar_exactly_and_refuses_bad_files_whole() {
    let f = Fixture::new();
    let app = f.repo("repo", ".", "");
    f.ok(&app, &["compile"]);
    let file = f.root().join("dev.env");
    fs::write(
        &file,
        "\u{feff}# comment\r\nexport PLAIN = fake-plain-0001  # note\nSINGLE='a $HOME\nb'\nDOUBLE=\"t\\tq\\\"n\\n$X\"\nEXPORT_FOO=fake-export-0002\n",
    )
    .unwrap();
    let (envelope, all) = f.json(&app, &["secrets", "import", file.to_str().unwrap()], b"");
    assert_eq!(envelope["ok"], true, "{all}");
    assert_eq!(envelope["data"]["keys"], json!(["DOUBLE", "EXPORT_FOO", "PLAIN", "SINGLE"]));
    assert_eq!(value_of(&f, &app, "PLAIN"), b"fake-plain-0001");
    assert_eq!(value_of(&f, &app, "SINGLE"), b"a $HOME\nb");
    assert_eq!(value_of(&f, &app, "DOUBLE"), b"t\tq\"n\n$X");
    assert_eq!(value_of(&f, &app, "EXPORT_FOO"), b"fake-export-0002");
    // Re-importing reports every key unchanged.
    let (envelope, _) = f.json(&app, &["secrets", "import", file.to_str().unwrap()], b"");
    assert_eq!(envelope["data"]["unchanged"], 4);

    let store = f.store_file();
    let before = fs::read(&store).unwrap();
    let s = SENTINEL;
    let cases = [
        format!("NEW_KEY={s}\nbad-key={s}\n"),
        format!("NEW_KEY={s}\nNEW_KEY={s}2\n"),
        format!("NEW_KEY={s}\nEMPTY=\n"),
        format!("NEW_KEY='{s}\n"),
        format!("NEW_KEY=\"{s}\" trailing {s}\n"),
        format!("NEW_KEY={s}\nPGPASSWORD={s}\n"),
        format!("NEW_KEY={s}\nSTACK_X={s}\n"),
        format!("NEW_KEY={s}\n{s}\n"),
        format!("NEW_KEY={s}\nBIG={}\n", "y".repeat(64 * 1024 + 1)),
        format!("NEW_KEY={s}\u{0}\n"),
        format!("NEW_KEY={s}\r"),
    ];
    for body in &cases {
        let (envelope, all) = f.import(&app, body);
        assert_eq!(envelope["error"]["code"], "secret_import_invalid", "{body:.80}: {all}");
        assert!(envelope["error"]["details"][0]["line"].as_u64().is_some(), "{all}");
        assert_clean(&all, &[s, "bad-key", "yyyy"], "import refusal");
        assert_eq!(fs::read(&store).unwrap(), before, "a refused import changed the store");
    }
    let invalid_utf8 = [b"NEW_KEY=ok-value-1\nX=".as_slice(), &[0xff, 0xfe], b"\n"].concat();
    let out = f.run_in(&app, &["--json", "secrets", "import", "-"], &invalid_utf8);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("secret_import_invalid"));
    // Too many keys for the store.
    let many: String = (0..1001).map(|i| format!("MANY_{i}=fake-many-value-{i:04}\n")).collect();
    let (envelope, _) = f.import(&app, &many);
    assert_eq!(envelope["error"]["code"], "secret_import_invalid");
    assert_eq!(fs::read(&store).unwrap(), before);
}

#[test]
fn set_reads_only_stdin_and_rm_removes_once() {
    let f = Fixture::new();
    let app = f.repo("repo", ".", "");
    f.ok(&app, &["compile"]);
    // A value argument is a usage error: values never go in argv, and the error repeats none of
    // the arguments, as text or as JSON. A malformed `rm` name is not repeated either.
    let value_flag = format!("--value={SENTINEL}");
    let bad_name = format!("{SENTINEL}-as-a-name");
    let cases: [&[&str]; 5] = [
        &["secrets", "set", "API_KEY", SENTINEL],
        &["secrets", "set", "API_KEY", "--value", SENTINEL],
        &["secrets", "set", "API_KEY", &value_flag],
        &["secrets", "list", SENTINEL],
        &["secrets", "rm", &bad_name],
    ];
    for args in cases {
        let (envelope, all) = f.json(&app, args, b"");
        let want = if args[1] == "rm" { "invalid_secret" } else { "usage" };
        assert_eq!(envelope["error"]["code"], want, "{args:?}");
        assert!(!all.contains(SENTINEL), "{args:?}: an argument was repeated: {all}");
        let out = f.run(&app, args);
        assert!(!out.status.success());
        assert!(!text(&out).contains(SENTINEL), "{args:?}: an argument was repeated: {}", text(&out));
    }
    assert!(!f.store_dir().exists());

    // One trailing newline (or CRLF) is stripped, no more.
    let (envelope, all) = f.json(&app, &["secrets", "set", "API_KEY"], format!("{STRIPE}\n").as_bytes());
    assert_eq!(envelope["ok"], true, "{all}");
    assert_eq!(envelope["data"]["key"], "API_KEY");
    assert_eq!(envelope["data"]["change"], "added");
    assert_clean(&all, &[STRIPE], "set --json");
    assert_eq!(value_of(&f, &app, "API_KEY"), STRIPE.as_bytes());
    f.set(&app, "OTHER_KEY", "fake-two-lines\n\n");
    assert_eq!(value_of(&f, &app, "OTHER_KEY"), b"fake-two-lines\n");
    f.set(&app, "OTHER_KEY", "fake-crlf-value\r\n");
    assert_eq!(value_of(&f, &app, "OTHER_KEY"), b"fake-crlf-value");
    for (key, input) in [("EMPTY_KEY", "\n"), ("PGPASS", "fake-value-0001"), ("bad-name", "fake-value-0001")] {
        let (envelope, all) = f.json(&app, &["secrets", "set", key], input.as_bytes());
        assert!(envelope["ok"] == false, "{key}: {all}");
        assert!(!all.contains("bad-name"), "{all}");
    }

    let (envelope, all) = f.json(&app, &["secrets", "list"], b"");
    assert_eq!(envelope["data"]["keys"], json!(["API_KEY", "OTHER_KEY"]));
    assert_clean(&all, &[STRIPE, "fake-crlf"], "list");
    let (envelope, _) = f.json(&app, &["secrets", "rm", "OTHER_KEY"], b"");
    assert_eq!(envelope["ok"], true);
    let (envelope, _) = f.json(&app, &["secrets", "rm", "OTHER_KEY"], b"");
    assert_eq!(envelope["error"]["code"], "secret_missing");
    assert_eq!(f.list(&app), ["API_KEY"]);
}

#[test]
fn stdin_and_key_count_limits_apply_to_the_whole_update() {
    let f = Fixture::new();
    let app = f.repo("repo", ".", "");
    let full = format!("{SENTINEL}{}", "x".repeat(65536 - SENTINEL.len()));
    f.set(&app, "TOKEN", &format!("{full}\r\n"));
    let committed = fs::read(f.store_file()).unwrap();
    let v: Value = serde_json::from_slice(&committed).unwrap();
    assert_eq!(v["secrets"]["TOKEN"], full);
    for suffix in [&b"x"[..], b"x\n", b"x\r\n", b"xx\n", b"xxx\n"] {
        let (v, all) = f.json(&app, &["secrets", "set", "TOKEN"], &[full.as_bytes(), suffix].concat());
        assert_eq!(v["error"]["code"], "secret_import_invalid", "{all}");
        assert_clean(&all, &[SENTINEL], "oversize input");
        assert_eq!(fs::read(f.store_file()).unwrap(), committed);
    }
    for bad in [b'\0', 0xff] {
        let (v, all) = f.json(&app, &["secrets", "set", "TOKEN"], &[SENTINEL.as_bytes(), &[bad]].concat());
        assert_eq!(v["error"]["code"], "secret_import_invalid", "{all}");
        assert_clean(&all, &[SENTINEL], "invalid stdin");
    }
    let mut keys: String = (0..999).map(|n| format!("NAME_{n:04}={STRIPE}\n")).collect();
    let (v, all) = f.import(&app, &keys);
    assert_eq!(v["data"]["added"], 999, "{all}");
    assert_eq!(f.list(&app).len(), 1000);
    let committed = fs::read(f.store_file()).unwrap();
    keys.push_str("ONE_MORE=fake-other\n");
    for line in ["", "OVER_LIMIT=fake-further\n"] {
        keys.push_str(line);
        let (v, all) = f.import(&app, &keys);
        assert_eq!(v["error"]["code"], "secret_import_invalid", "{all}");
        assert_clean(&all, &[SENTINEL, STRIPE], "key count");
        assert_eq!(fs::read(f.store_file()).unwrap(), committed);
    }
}

#[test]
fn a_failed_write_leaves_the_committed_file_intact_and_can_be_retried() {
    use std::os::unix::process::CommandExt;
    let f = Fixture::new();
    let app = f.repo("repo", ".", "");
    let mut fresh = f.command(&app, &["secrets", "set", "TOKEN"]);
    // SAFETY: all changes are in the forked child only, using async-signal-safe functions.
    unsafe { fresh.pre_exec(|| { libc::umask(0); Ok(()) }); }
    assert!(output_within(fresh, Some(STRIPE.as_bytes())).status.success());
    let store = f.store_file();
    assert_eq!(mode(&store), 0o600);
    assert_eq!(mode(&store.with_extension("lock")), 0o600);
    assert_eq!(mode(&f.store_dir()), 0o700);
    let before = fs::read(&store).unwrap();
    let mut interrupted = f.command(&app, &["secrets", "set", "TOKEN"]);
    // Only the staging file can be partially written. Either SIGXFSZ or EFBIG can end
    // the write, depending on how the platform delivers the signal.
    unsafe {
        interrupted.pre_exec(|| {
            let limit = libc::rlimit { rlim_cur: 64, rlim_max: 64 };
            if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let out = output_within(interrupted, Some(SENTINEL.as_bytes()));
    assert!(!out.status.success());
    assert_clean(&text(&out), &[SENTINEL, STRIPE], "interrupted write");
    assert_eq!(fs::read(&store).unwrap(), before);
    for file in fs::read_dir(f.store_dir()).unwrap() {
        assert_eq!(mode(&file.unwrap().path()), 0o600);
    }
    f.set(&app, "TOKEN", SENTINEL);
    assert_eq!(fs::read_dir(f.store_dir()).unwrap().count(), 2);
    assert_eq!(f.list(&app), ["TOKEN"]);
}

#[test]
fn grants_give_only_their_keys_refuse_protected_names_and_apply_captured_rules() {
    let f = Fixture::new();
    let app = f.repo("repo", ".", "[services.db]\nrun = 'true'\n");
    f.ok(&app, &["compile"]);
    f.ok(&app, &["install"]);
    f.set(&app, "API_KEY", STRIPE);
    f.set(&app, "OTHER_KEY", SENTINEL);
    f.set(&app, "DB_URL", "postgresql://fake@example.invalid/db");
    let (envelope, all) = f.json(&app, &["exec", "--secret", "API_KEY", "--", "sh", "-c", CHECK_ENV], b"");
    assert_eq!(envelope["ok"], true, "{all}");
    assert_eq!(envelope["data"]["stdout"], "API_KEY=[redacted:API_KEY] OTHER_KEY=unset");
    assert!(!all.contains(SENTINEL));
    let (envelope, all) = f.json(&app, &["exec", "--secret", "DB_URL", "--", "true"], b"");
    assert_eq!(envelope["error"]["code"], "invalid_secret", "{all}");
    assert!(!all.contains("fake@example"), "{all}");
    let (envelope, all) = f.json(&app, &["env"], b"");
    assert_eq!(envelope["ok"], true, "{all}");
    assert_clean(&all, &[STRIPE, SENTINEL, "fake@example"], "env --json");

    for value in ["seven77", "redacted"] {
        f.set(&app, "SHORT_KEY", value);
        let (envelope, all) = f.json(&app, &["exec", "--secret", "SHORT_KEY", "--", "true"], b"");
        assert_eq!(envelope["error"]["code"], "secret_unsupported", "{value}: {all}");
        assert_eq!(envelope["error"]["details"][0]["key"], "SHORT_KEY");
        if value != "redacted" {
            assert!(!all.contains(value), "{all}");
        }
        assert_eq!(value_of(&f, &app, "SHORT_KEY"), value.as_bytes());
    }
}

#[test]
fn mcp_offers_no_secrets_tool_and_ad_hoc_exec_cannot_read_the_store() {
    let f = Fixture::new();
    let app = f.repo("repo", ".", TASKS);
    f.set(&app, "API_KEY", SENTINEL);
    f.ok(&app, &["compile"]);
    for profile in ["full", "core"] {
        let (results, _) = f.mcp(&app, profile, &[("tools/list", json!({}))]);
        let names: Vec<&str> = results[0]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert!(!names.is_empty());
        assert!(names.iter().all(|n| !n.contains("secret")), "{profile}: {names:?}");
    }
    let (results, all) = f.mcp(
        &app,
        "full",
        &[
            ("stack_exec", json!({ "command": ["sh", "-c", "echo $API_KEY"], "secrets": ["API_KEY"] })),
            ("stack_run", json!({ "task": "checkenv" })),
        ],
    );
    assert_clean(&all, &[SENTINEL], "MCP");
    let error = &results[0]["structuredContent"]["error"];
    assert_eq!(error["code"], "secret_unsupported", "{}", results[0]);
    assert!(error["hint"].as_str().unwrap().contains("stack_run"), "{error}");
    let data = &results[1]["structuredContent"]["data"];
    assert_eq!(data["stdout"], "API_KEY=[redacted:API_KEY]\nOTHER_KEY=unset\n", "{}", results[1]);
}

fn secrets_check(f: &Fixture, app: &Path) -> (Value, String) {
    let (envelope, all) = f.json(app, &["doctor"], b"");
    let checks = if envelope["ok"] == true { envelope["data"].clone() } else { Value::Array(envelope["error"]["details"].as_array().cloned().unwrap_or_default()) };
    let check = checks.as_array().unwrap().iter().find(|c| c["name"] == "secrets").cloned().unwrap_or_else(|| panic!("no secrets check: {all}"));
    (check, all)
}

#[test]
fn doctor_names_a_declared_secret_until_it_is_stored() {
    let f = Fixture::new();
    let app = f.repo("repo", ".", TASKS);
    let (check, all) = secrets_check(&f, &app);
    assert_eq!(check["ok"], false, "{all}");
    assert!(check["detail"].as_str().unwrap().contains("API_KEY"), "{check}");
    assert!(check["hint"].as_str().unwrap().contains("stack secrets set"), "{check}");
    f.set(&app, "API_KEY", SENTINEL);
    let (check, all) = secrets_check(&f, &app);
    assert_eq!(check["ok"], true, "{all}");
    assert_clean(&all, &[SENTINEL], "doctor");
}

/// `secrets set` (and, once a store directory exists there, `secrets list`) with the state
/// directory at `state` and `extra` variables: both must be `secret_store_invalid`, and nothing
/// may be written.
fn assert_placement_refused(f: &Fixture, app: &Path, state: &Path, extra: &[(&str, &str)], context: &str) {
    let mut command = f.command(app, &["--json", "secrets", "set", "API_KEY"]);
    command.env("STACK_STATE_DIR", state).envs(extra.iter().copied());
    let out = output_within(command, Some(SENTINEL.as_bytes()));
    let envelope: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{context}: {}", text(&out)));
    assert_eq!(envelope["error"]["code"], "secret_store_invalid", "{context}: {}", text(&out));
    assert_clean(&text(&out), &[SENTINEL], context);
    assert!(!state.join("secrets").exists(), "{context}: the store was created");
    // A reader refuses the same place once a store directory exists there.
    fs::create_dir_all(state).unwrap();
    fs::create_dir(state.join("secrets")).unwrap();
    fs::set_permissions(state.join("secrets"), fs::Permissions::from_mode(0o700)).unwrap();
    let mut command = f.command(app, &["--json", "secrets", "list"]);
    command.env("STACK_STATE_DIR", state).envs(extra.iter().copied());
    let out = output_within(command, None);
    let envelope: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{context}: {}", text(&out)));
    assert_eq!(envelope["error"]["code"], "secret_store_invalid", "{context} (list): {}", text(&out));
    fs::remove_dir(state.join("secrets")).unwrap();
}

#[test]
fn placement_inside_any_worktree_or_git_directory_is_refused_without_running_git() {
    let f = Fixture::new();
    let root = f.root();
    let app = f.repo("repo", ".", "");
    let sibling = f.worktree(&app, "wt2");
    let other = f.repo("other", ".", "");
    // Git's own environment cannot redirect the check, and it needs no git at all.
    let git_dir = other.join(".git");
    let state = sibling.join("nested/state");
    assert_placement_refused(&f, &app, &state, &[("GIT_DIR", git_dir.to_str().unwrap()), ("GIT_WORK_TREE", other.to_str().unwrap())], "GIT_DIR elsewhere");
    assert_placement_refused(&f, &app, &state, &[("PATH", "/nonexistent-bin")], "no git on PATH");

    // A linked worktree whose .git file is gone is still in the repository's inventory.
    let gone = f.worktree(&app, "wt3");
    fs::remove_file(gone.join(".git")).unwrap();
    assert_placement_refused(&f, &app, &gone.join("state"), &[], "linked worktree without .git");

    // A nested repository: the enclosing worktree is refused too.
    let outer = root.join("outer");
    fs::create_dir_all(&outer).unwrap();
    git(&outer, &["init", "-q", "-b", "main"]);
    let inner = f.repo("outer/inner", ".", "");
    assert_placement_refused(&f, &inner, &outer.join("state"), &[], "enclosing repository of a nested one");

    // A submodule: the superproject's worktree is refused.
    let source = f.repo("source", ".", "");
    let superproject = root.join("super");
    fs::create_dir_all(&superproject).unwrap();
    git(&superproject, &["init", "-q", "-b", "main"]);
    git(&superproject, &["-c", "protocol.file.allow=always", "submodule", "add", "-q", source.to_str().unwrap(), "sub"]);
    let sub = superproject.join("sub").canonicalize().unwrap();
    assert_placement_refused(&f, &sub, &superproject.join("state"), &[], "submodule's enclosing worktree");

    // A bare repository holding a project directory.
    let bare = root.join("bare.git");
    fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "-q", "--bare"]);
    fs::create_dir(bare.join("proj")).unwrap();
    fs::write(bare.join("proj/stack.toml"), "").unwrap();
    assert_placement_refused(&f, &bare.join("proj"), &bare.join("state"), &[], "bare repository");

    // An inventory that cannot be read is a refusal, not an empty list.
    let gitdir = app.join(".git/worktrees/wt2/gitdir");
    fs::set_permissions(&gitdir, fs::Permissions::from_mode(0o000)).unwrap();
    assert_placement_refused(&f, &app, &root.join("outside-state"), &[], "unreadable worktree inventory");
    fs::set_permissions(&gitdir, fs::Permissions::from_mode(0o644)).unwrap();
    // Outside every worktree it works.
    f.set(&app, "API_KEY", STRIPE);
}

#[test]
fn inventory_pointers_cannot_block_or_hide_a_linked_worktree() {
    let f = Fixture::new();
    let app = f.repo("repo", ".", "");
    let linked = f.root().join("line\nbreak");
    git(&app, &["worktree", "add", "-q", "--detach", linked.to_str().unwrap()]);
    fs::remove_file(linked.join(".git")).unwrap();
    let item = fs::read_dir(app.join(".git/worktrees")).unwrap().next().unwrap().unwrap().path();
    let pointer = item.join("gitdir");
    let original = fs::read(&pointer).unwrap();
    assert_placement_refused(&f, &app, &linked.join("state"), &[], "newline in linked path");
    let mut padded = original.clone();
    padded.extend_from_slice(b" \t\r\n");
    fs::write(&pointer, padded).unwrap();
    assert_placement_refused(&f, &app, &linked.join("state"), &[], "trailing Git whitespace");
    let bad = f.root().join("outside");
    for malformed in [vec![b' '; 4097], [b"wrong/.git\n".as_slice(), &vec![b' '; 4096]].concat(), b"non-marker".to_vec(), b"bad\0/.git\n".to_vec()] {
        fs::write(&pointer, malformed).unwrap();
        assert_placement_refused(&f, &app, &bad, &[], "unreadable worktree pointer");
    }
    fs::remove_file(&pointer).unwrap();
    assert!(f.sandbox.command_of("mkfifo", &[]).arg(&pointer).status().unwrap().success());
    let start = Instant::now();
    assert_placement_refused(&f, &app, &bad, &[], "inventory FIFO");
    assert!(start.elapsed() < Duration::from_secs(10));
    fs::remove_file(&pointer).unwrap();
    std::os::unix::fs::symlink(app.join("stack.toml"), &pointer).unwrap();
    assert_placement_refused(&f, &app, &bad, &[], "inventory symlink");
    fs::remove_file(&pointer).unwrap();
    fs::write(&pointer, original).unwrap();
    f.set(&app, "API_KEY", STRIPE);
    assert_eq!(f.list(&app), ["API_KEY"]);
}

#[test]
fn non_git_projects_cannot_be_their_own_store_even_via_filesystem_aliases() {
    let f = Fixture::new();
    let state = f.root().join("standalone");
    let project = state.join("Secrets");
    fs::create_dir_all(&project).unwrap();
    fs::set_permissions(&project, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(project.join("stack.toml"), "").unwrap();
    let alias = f.root().join("state-link");
    std::os::unix::fs::symlink(&project, &alias).unwrap();
    assert_placement_refused(&f, &project, &alias.join("state"), &[], "via a symlink");
    // On case-insensitive APFS, the existing project directory is also the exact
    // destination of <state>/secrets. Its mode and the lack of a .git marker pass.
    if state.join("secrets").is_dir() {
        for args in [&["--json", "secrets", "set", "API_KEY"][..], &["--json", "secrets", "list"]] {
            let mut command = f.command(&project, args);
            command.env("STACK_STATE_DIR", &state);
            let out = output_within(command, Some(SENTINEL.as_bytes()));
            let v: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(v["error"]["code"], "secret_store_invalid", "{}", text(&out));
            assert_clean(&text(&out), &[SENTINEL], "case alias");
        }
        assert!(fs::read_dir(&project).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().ends_with(".json")));
    }
    // A real store outside the project still works for a non-Git checkout.
    f.set(&project, "API_KEY", STRIPE);
    assert_eq!(f.list(&project), ["API_KEY"]);
}

/// `list` and `set` both refuse, and the store file is unchanged.
fn assert_store_refused(f: &Fixture, app: &Path, context: &str) {
    let before = fs::read(f.store_file()).unwrap();
    for args in [&["secrets", "list"][..], &["secrets", "set", "OTHER_KEY"]] {
        let (envelope, all) = f.json(app, args, b"fake-other-key-0002");
        assert_eq!(envelope["error"]["code"], "secret_store_invalid", "{context} {args:?}: {all}");
        assert_clean(&all, &[SENTINEL], context);
    }
    assert_eq!(fs::read(f.store_file()).unwrap(), before, "{context}: a refused store was rewritten");
}

#[cfg(target_os = "macos")]
#[test]
fn an_access_control_list_on_the_store_is_refused() {
    let f = Fixture::new();
    let app = f.repo("repo", ".", "");
    f.set(&app, "API_KEY", SENTINEL);
    for path in [f.store_dir(), f.store_file()] {
        let added = f.sandbox.command_of("/bin/chmod", &[]).args(["+a", "everyone allow read"]).arg(&path).status().unwrap();
        assert!(added.success());
        assert_eq!(mode(&path) & 0o077, 0, "the mode alone shows nothing");
        assert_store_refused(&f, &app, &format!("ACL on {}", path.display()));
        assert!(f.sandbox.command_of("/bin/chmod", &[]).arg("-N").arg(&path).status().unwrap().success());
    }
    assert_eq!(f.list(&app), ["API_KEY"]);
}

/// On Linux a POSIX ACL entry for another user sets the mask, which the mode's group bits show.
#[cfg(target_os = "linux")]
#[test]
fn a_posix_acl_on_the_store_shows_in_the_mode_and_is_refused() {
    let f = Fixture::new();
    let app = f.repo("repo", ".", "");
    f.set(&app, "API_KEY", SENTINEL);
    // Linux UAPI posix_acl_xattr.h: header version 2 followed by (tag, permissions,
    // uid/gid) entries. Exercise the ACL even on minimal hosts without the setfacl CLI.
    use std::os::fd::AsRawFd;
    let attr = c"system.posix_acl_access";
    // SAFETY: geteuid reads the effective user ID without changing any process state.
    let other = if unsafe { libc::geteuid() } == 65534 { 65533 } else { 65534 };
    for path in [f.store_dir(), f.store_file()] {
        let fd = fs::File::open(&path).unwrap();
        let owner: u16 = if path.is_dir() { 7 } else { 6 };
        let unset = u32::MAX;
        let mut acl = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in [(1u16, owner, unset), (2, 4, other), (4, 0, unset), (16, 4, unset), (32, 0, unset)] {
            acl.extend(tag.to_le_bytes());
            acl.extend(perm.to_le_bytes());
            acl.extend(id.to_le_bytes());
        }
        // SAFETY: fd and both buffers remain valid through each call.
        if unsafe { libc::fsetxattr(fd.as_raw_fd(), attr.as_ptr(), acl.as_ptr().cast(), acl.len(), 0) } != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EOPNOTSUPP) {
                eprintln!("filesystem does not support POSIX ACLs");
                return;
            }
            panic!("could not create a test ACL: {err}");
        }
        assert_ne!(mode(&path) & 0o070, 0, "the ACL mask must show in the group bits");
        assert_store_refused(&f, &app, &format!("ACL on {}", path.display()));
        // SAFETY: fd is still open and attr is a NUL-terminated name.
        assert_eq!(unsafe { libc::fremovexattr(fd.as_raw_fd(), attr.as_ptr()) }, 0);
        fs::set_permissions(&path, fs::Permissions::from_mode(if path.is_dir() { 0o700 } else { 0o600 })).unwrap();
    }
    assert_eq!(f.list(&app), ["API_KEY"]);
}

#[test]
fn a_write_that_would_make_the_store_unreadable_is_refused_before_anything_is_written() {
    const LIMIT: usize = 1024 * 1024;
    let f = Fixture::new();
    let app = f.repo("repo", ".", "");
    let big = |i: usize| format!("{STRIPE}{}", "x".repeat(65536 - STRIPE.len())).replace("0001", &format!("{i:04}"));
    let body: String = (0..15).map(|i| format!("K_{i:02}={}\n", big(i))).collect();
    let (envelope, all) = f.import(&app, &body);
    assert_eq!(envelope["ok"], true, "{all}");
    let store = f.store_file();
    let before = fs::read(&store).unwrap();
    // One more 64 KiB value would pass 1 MiB: refused, the file byte-identical, still readable.
    let (envelope, all) = f.json(&app, &["secrets", "set", "LAST_KEY"], big(99).as_bytes());
    assert_eq!(envelope["error"]["code"], "secret_import_invalid", "{all}");
    assert_eq!(fs::read(&store).unwrap(), before);
    assert_eq!(f.list(&app).len(), 15);
    assert!(fs::read_dir(f.store_dir()).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().ends_with(".staging")));

    // Exactly the limit is written and read back; one byte more is refused.
    f.set(&app, "ZZ", "x");
    let probe = fs::read(&store).unwrap().len();
    let n = 1 + (LIMIT - probe);
    assert!(n <= 65536, "{n}");
    f.set(&app, "ZZ", &"x".repeat(n));
    assert_eq!(fs::read(&store).unwrap().len(), LIMIT);
    assert_eq!(f.list(&app).len(), 16);
    let exact = fs::read(&store).unwrap();
    let (envelope, all) = f.json(&app, &["secrets", "set", "ZZ"], "x".repeat(n + 1).as_bytes());
    assert_eq!(envelope["error"]["code"], "secret_import_invalid", "{all}");
    assert_eq!(fs::read(&store).unwrap(), exact);
    assert_eq!(f.list(&app).len(), 16);

    // JSON escaping grows a valid import past the limit: refused, and no store is created.
    let other = f.repo("repo-escape", ".", "");
    let body: String = (0..3).map(|i| format!("CONTROL_{i}={}\n", "\u{1}".repeat(65536))).collect();
    assert!(body.len() < LIMIT);
    let before: Vec<_> = fs::read_dir(f.store_dir()).unwrap().map(|e| e.unwrap().file_name()).collect();
    let (envelope, all) = f.import(&other, &body);
    assert_eq!(envelope["error"]["code"], "secret_import_invalid", "{all}");
    let after: Vec<_> = fs::read_dir(f.store_dir()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(after.len(), before.len() + 1, "only the other project's lock may appear: {after:?}");
    assert!(f.list(&other).is_empty());
}

#[test]
fn hard_links_and_inexact_modes_are_refused() {
    let f = Fixture::new();
    let app = f.repo("repo", ".", "");
    f.set(&app, "API_KEY", SENTINEL);
    let file = f.store_file();
    let link = f.root().join("second-link.json");
    fs::hard_link(&file, &link).unwrap();
    assert_store_refused(&f, &app, "store file with two links");
    fs::remove_file(&link).unwrap();
    let lock = file.with_extension("lock");
    fs::hard_link(&lock, &link).unwrap();
    assert_store_refused(&f, &app, "lock file with two links");
    fs::remove_file(&link).unwrap();
    // Owner-only but not exactly 0700/0600.
    for (path, odd, exact) in [(f.store_dir(), 0o500, 0o700), (file.clone(), 0o400, 0o600), (lock.clone(), 0o400, 0o600)] {
        fs::set_permissions(&path, fs::Permissions::from_mode(odd)).unwrap();
        let (envelope, all) = f.json(&app, &["secrets", "list"], b"");
        assert_eq!(envelope["error"]["code"], "secret_store_invalid", "{} at {odd:o}: {all}", path.display());
        fs::set_permissions(&path, fs::Permissions::from_mode(exact)).unwrap();
    }
    assert_eq!(f.list(&app), ["API_KEY"]);
}

/// Hold an exclusive `flock` on `path` until the returned file is dropped.
fn hold_lock(path: &Path) -> fs::File {
    use std::os::fd::AsRawFd;
    let file = fs::OpenOptions::new().read(true).write(true).open(path).unwrap();
    // SAFETY: the descriptor is open.
    assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) }, 0);
    file
}

#[test]
fn a_lock_file_replaced_while_held_never_lets_two_writers_in() {
    let f = Fixture::new();
    let app = f.repo("repo", ".", "");
    f.set(&app, "API_KEY", STRIPE);
    let store = f.store_file();
    let lock = store.with_extension("lock");
    let before = fs::read(&store).unwrap();
    let old = hold_lock(&lock);
    let mut command = f.command(&app, &["secrets", "set", "OTHER_KEY"]);
    let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"fake-other-key-0002").unwrap();
    std::thread::sleep(Duration::from_millis(700));
    assert!(child.try_wait().unwrap().is_none(), "the writer must wait for the held lock");
    // Another program replaces the lock file and locks the new one, then lets the old one go.
    let fresh = lock.with_extension("fresh");
    fs::write(&fresh, "").unwrap();
    fs::set_permissions(&fresh, fs::Permissions::from_mode(0o600)).unwrap();
    let new = hold_lock(&fresh);
    fs::rename(&fresh, &lock).unwrap();
    drop(old);
    std::thread::sleep(Duration::from_millis(700));
    assert!(child.try_wait().unwrap().is_none(), "the writer went ahead holding only the replaced lock");
    assert_eq!(fs::read(&store).unwrap(), before, "written while another holder had the lock");
    drop(new);
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(f.list(&app), ["API_KEY", "OTHER_KEY"]);
}

#[test]
fn terminal_stdin_is_refused_without_a_prompt_or_an_edit() {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let f = Fixture::new();
    let app = f.repo("repo", ".", "");
    f.set(&app, "API_KEY", STRIPE);
    let saved = fs::read(f.store_file()).unwrap();
    let (mut master, mut slave) = (0, 0);
    // SAFETY: openpty initializes both descriptors. No terminal name or settings requested.
    let rc = unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) };
    assert_eq!(rc, 0, "openpty: {}", std::io::Error::last_os_error());
    // SAFETY: these descriptors are open and owned by this test.
    let (_master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    let flags = || {
        // SAFETY: tcgetattr fills the termios structure for the open terminal.
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::tcgetattr(slave.as_raw_fd(), &mut t) }, 0);
        (t.c_lflag, t.c_iflag)
    };
    let before = flags();
    for args in [&["secrets", "set", "API_KEY"][..], &["--json", "secrets", "set", "API_KEY"], &["secrets", "import", "-"]] {
        let mut command = f.command(&app, args);
        command.stdin(Stdio::from(slave.try_clone().unwrap()));
        let out = output_within(command, None);
        assert!(!out.status.success(), "{}", text(&out));
        assert!(text(&out).contains("terminal input"), "{}", text(&out));
        assert_eq!(before, flags());
        assert_eq!(fs::read(f.store_file()).unwrap(), saved);
    }
}

#[test]
fn a_runtime_only_tool_variable_cannot_be_overwritten_from_the_store() {
    let f = Fixture::new();
    let app = f.repo("repo", ".", "[tools]\ngo='path:.'\n[tasks.deploy]\nrun='touch ran'\nsecrets=['GOROOT']\n");
    f.ok(&app, &["compile"]);
    f.set(&app, "GOROOT", SENTINEL);
    let (envelope, all) = f.json(&app, &["run", "deploy"], b"");
    assert_eq!(envelope["error"]["code"], "invalid_secret", "{all}");
    assert_eq!(envelope["error"]["details"][0]["operation"], "set");
    assert_eq!(envelope["error"]["details"][0]["key"], "GOROOT");
    assert_clean(&all, &[SENTINEL], "runtime-only variable");
    assert!(!app.join("ran").exists());
}

// Exercise the real supervisor with a service whose output crosses reads and newlines.
// It reports names, redacted values and a PID, never writes the values to another file.
const SERVICE: &str = r#"
import os, socket, sys, time
for key in ("API_KEY", "OTHER_KEY", "SENTRY_DSN", "TASK_KEY"):
    value = os.environ.get(key, "unset")
    print(key + "=" + value[:5], end="", flush=True)
    time.sleep(.01)
    print(value[5:], file=sys.stderr, flush=True)
print("pid=" + str(os.getpid()), flush=True)
s = socket.socket()
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("127.0.0.1", int(os.environ["PORT"])))
s.listen()
time.sleep(120)
"#;

fn service_logs(f: &Fixture, app: &Path, name: &str) -> String {
    let (v, all) = f.json(app, &["logs", name, "--since-start"], b"");
    assert_eq!(v["ok"], true, "{all}");
    v["data"]["lines"].as_array().unwrap().iter().map(|l| l.as_str().unwrap()).collect::<Vec<_>>().join("\n")
}

#[test]
fn service_grants_are_isolated_redacted_and_reloaded_only_on_restart() {
    let f = Fixture::new();
    let main = f.repo("repo", ".", r#"
[services.api]
run = "exec python3 -I service.py"
setup = 'test -z "$API_KEY$OTHER_KEY$TASK_KEY"'
ready_cmd = 'test -z "$API_KEY$OTHER_KEY$TASK_KEY"'
secrets = ["API_KEY"]
[services.worker]
run = "exec python3 -I service.py"
depends_on = ["api"]
secrets = ["OTHER_KEY"]
[tasks.check]
run = 'printf "%s %s %s" "${API_KEY-unset}" "${OTHER_KEY-unset}" "$TASK_KEY"'
secrets = ["TASK_KEY"]
"#);
    let app = f.worktree(&main, "other");
    fs::write(app.join("service.py"), SERVICE).unwrap();
    f.compile_services(&app);
    let multiline = "fake-part-one-567\nfake-part-two-456";
    f.set(&main, "API_KEY", multiline);
    f.set(&main, "OTHER_KEY", STRIPE);
    f.set(&main, "TASK_KEY", SENTINEL);
    let stored = f.store_dir();
    let clean = |all: &str| {
        for secret in ["fake-part-one", "fake-part-two", STRIPE, SENTINEL, "fake-rotated-value", "fake-inherited-value"] {
            assert_clean(all, &[secret], "service grants");
            assert_not_on_disk(&[&f.root()], &[&stored], secret);
        }
    };
    // Same-name exports cannot bypass the scope, reach a setup/probe, or be saved
    // under the non-secret environment of the supervisor spec.
    let inherited = |args: &[&str]| {
        let mut command = f.command(&app, args);
        for k in ["API_KEY", "OTHER_KEY", "TASK_KEY"] {
            command.env(k, "fake-inherited-value");
        }
        let out = output_within(command, None);
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        (v, text(&out))
    };
    let (up, all) = inherited(&["--json", "up", "--timeout", "20s"]);
    assert_eq!(up["ok"], true, "{all}");
    clean(&all);
    let api = service_logs(&f, &app, "api");
    let worker = service_logs(&f, &app, "worker");
    assert!(api.contains("API_KEY=[redacted:API_KEY]\nOTHER_KEY=unset\nSENTRY_DSN=unset\nTASK_KEY=unset"), "{api}");
    assert!(worker.contains("API_KEY=unset\nOTHER_KEY=[redacted:OTHER_KEY]\nSENTRY_DSN=unset\nTASK_KEY=unset"), "{worker}");
    let (task, all) = inherited(&["--json", "run", "check"]);
    assert_eq!(task["data"]["stdout"], "unset unset [redacted:TASK_KEY]", "{all}");
    clean(&all);
    let (results, all) = f.mcp(&app, "full", &[
        ("stack_logs", json!({"service":"api"})), ("stack_env", json!({})), ("stack_status", json!({})),
    ]);
    assert!(results[0].to_string().contains("[redacted:API_KEY]"), "{all}");
    assert!(results.iter().all(|r| r["structuredContent"]["ok"] == true), "{all}");
    clean(&all);

    f.ok(&app, &["secrets", "rm", "API_KEY"]);
    // Rechecking the dependent wave does not need a fresh grant for a kept service.
    f.ok(&app, &["up", "--timeout", "15s"]);
    assert_eq!(service_logs(&f, &app, "api"), api);
    assert_eq!(service_logs(&f, &app, "worker"), worker);
    // Missing replacement credentials do not take down a healthy service.
    let (restart, all) = f.json(&app, &["restart", "api"], b"");
    assert_eq!(restart["error"]["code"], "secret_missing", "{all}");
    f.ok(&app, &["status"]);
    assert_eq!(service_logs(&f, &app, "api"), api);
    f.set(&main, "API_KEY", "fake-rotated-value");
    let (restart, all) = f.json(&app, &["restart", "api", "--timeout", "20s"], b"");
    assert_eq!(restart["ok"], true, "{all}");
    let second = service_logs(&f, &app, "api");
    assert_ne!(second, api, "the service must have restarted");
    assert!(second.contains("API_KEY=[redacted:API_KEY]"), "{second}");
    clean(&all);
    f.ok(&app, &["down"]);
    clean("");
}

#[test]
fn mixed_service_grants_and_diagnostics_never_expose_either_source() {
    let (f, app) = fnox_project(r#"
[services.api]
run = 'printf "api=%s\nsentry=%s\n" "$API_KEY" "$SENTRY_DSN"; exit 7'
secrets = ["API_KEY", "SENTRY_DSN"]
"#);
    f.compile_services(&app);
    f.set(&app, "API_KEY", SENTINEL);
    let (doctor, all) = f.json(&app, &["doctor"], b"");
    assert_eq!(doctor["ok"], true, "{all}");
    assert_eq!(fnox_log(&f).len(), 1);
    assert!(fnox_log(&f)[0].contains("--describe"));
    assert_clean(&all, &[SENTINEL, "leak-sentinel-"], "doctor");
    let (up, all) = f.json(&app, &["up", "--timeout", "15s"], b"");
    assert_eq!(up["error"]["code"], "start_failed", "{all}");
    assert!(all.contains("api=[redacted:API_KEY]") && all.contains("sentry=[redacted:SENTRY_DSN]"), "{all}");
    assert_clean(&all, &[SENTINEL, "leak-sentinel-"], "start failure");
    assert!(fnox_log(&f).last().unwrap().contains("--keys SENTRY_DSN|"));
    for v in [SENTINEL, "leak-sentinel-sentry-0002"] {
        assert_not_on_disk(&[&app, &f.state, &f.sandbox.cache()], &[&f.store_dir()], v);
    }
    let (logs, all) = f.json(&app, &["logs", "api"], b"");
    assert_eq!(logs["data"]["lines"], json!(["api=[redacted:API_KEY]", "sentry=[redacted:SENTRY_DSN]"]), "{all}");
    assert_clean(&all, &[SENTINEL, "leak-sentinel-"], "retained logs");
    f.ok(&app, &["down"]);
}

#[test]
fn invalid_service_grants_stop_before_setup_or_spawn() {
    let f = Fixture::new();
    let app = f.repo("repo", ".", "");
    let manifest = |keys: &[&str]| {
        fs::write(app.join("stack.toml"), format!(
            "[tools]\ngo='path:.'\n[services.api]\nrun='touch ran'\nsetup='touch setup'\nsecrets={keys:?}\n"
        )).unwrap();
    };
    for keys in [&["PORT"][..], &["API_URL"], &["STACK_DATA_DIR"], &["lower"], &["TOKEN", "TOKEN"]] {
        manifest(keys);
        let (v, all) = f.json(&app, &["compile"], b"");
        assert_eq!(v["error"]["code"], "invalid_secret", "{all}");
        assert_eq!(v["error"]["details"][0]["service"], "api");
    }
    for (name, value, code) in [
        ("GOROOT", Some(SENTINEL), "invalid_secret"),
        ("MISSING", None, "secret_missing"),
        ("SHORT", Some("short77"), "secret_unsupported"),
        ("MARKER", Some("redacted"), "secret_unsupported"),
    ] {
        manifest(&[name]);
        f.compile_services(&app);
        if let Some(v) = value { f.set(&app, name, v); }
        let (v, all) = f.json(&app, &["up", "--timeout", "10s"], b"");
        assert_eq!(v["error"]["code"], code, "{name}: {all}");
        assert_clean(&all, &[SENTINEL, "short77"], "refused service");
        assert!(!app.join("ran").exists() && !app.join("setup").exists());
        f.ok(&app, &["down"]);
    }
}

#[test]
fn a_kept_service_uses_no_new_socket_and_a_dead_supervisor_needs_a_fresh_grant() {
    use stack::supervisor;
    let f = Fixture::new();
    let manifest = "[services.api]\nrun='echo ran >> started; exec python3 -I service.py'\nsecrets=['API_KEY']\n";
    let app = f.repo("repo", ".", manifest);
    fs::write(app.join("service.py"), SERVICE).unwrap();
    f.compile_services(&app);
    f.set(&app, "API_KEY", SENTINEL);
    f.ok(&app, &["up", "--timeout", "20s"]);
    let dir = supervisor::dir(&f.state, &app);
    let spec_bytes = fs::read(dir.join("spec.json")).unwrap();
    let spec: Value = serde_json::from_slice(&spec_bytes).unwrap();
    assert_eq!(spec["schema_version"], 4);
    let api = &spec["services"]["api"];
    assert_eq!(api["secrets"], json!(["API_KEY"]));
    assert!(api["env"].get("API_KEY").is_none());
    let socket = Path::new(api["secret_socket"].as_str().unwrap());
    assert!(!socket.exists() && !socket.parent().unwrap().exists(), "grant listener outlived up");
    let starts = || fs::read_to_string(app.join("started")).unwrap();
    assert_eq!(starts(), "ran\n");

    // Changing a declaration changes the service configuration. Preflight fails before
    // stopping the previous generation and before publishing a new supervisor spec.
    fs::write(app.join("stack.toml"), manifest.replace("API_KEY", "MISSING")).unwrap();
    f.ok(&app, &["compile"]);
    let (v, all) = f.json(&app, &["up", "--timeout", "15s"], b"");
    assert_eq!(v["error"]["code"], "secret_missing", "{all}");
    assert_eq!(fs::read(dir.join("spec.json")).unwrap(), spec_bytes);
    let state = supervisor::read_state(&dir).unwrap().unwrap();
    assert!(state.services["api"].process.as_ref().unwrap().alive());
    fs::write(app.join("stack.toml"), manifest).unwrap();
    f.ok(&app, &["compile"]);
    f.ok(&app, &["up", "--timeout", "15s"]);
    assert_eq!(fs::read(dir.join("spec.json")).unwrap(), spec_bytes);

    // Start the supervisor directly on the last durable spec, after the original CLI
    // and supervisor are gone. It must refuse, never launch without the grant.
    let process = state.supervisor.unwrap();
    assert!(process.alive() && process.pid > 1);
    // SAFETY: the recorded start time and boot match this isolated checkout's supervisor.
    assert_eq!(unsafe { libc::kill(process.pid as i32, libc::SIGKILL) }, 0);
    let until = Instant::now() + Duration::from_secs(20);
    while process.alive() {
        assert!(Instant::now() < until, "supervisor never stopped");
        std::thread::sleep(Duration::from_millis(10));
    }
    let status = Command::new(env!("CARGO_BIN_EXE_stack")).env_clear()
        .arg("__supervise").arg(&dir).current_dir("/")
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap();
    assert!(status.success());
    loop {
        let state = supervisor::state_lossy(&dir);
        if supervisor::alive(&state) && state.services.get("api").is_some_and(|i| i.status == "failed") {
            break;
        }
        assert!(Instant::now() < until, "stale grant was not refused");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(starts(), "ran\n", "service started without a grant");
    let (_, all) = f.json(&app, &["logs", "api"], b"");
    assert!(all.contains("grant unavailable"), "{all}");
    assert_clean(&all, &[SENTINEL], "stale socket diagnostic");
    f.set(&app, "API_KEY", STRIPE);
    f.ok(&app, &["up", "--timeout", "20s"]);
    assert_eq!(starts(), "ran\nran\n");
    assert!(service_logs(&f, &app, "api").contains("[redacted:API_KEY]"));
    f.ok(&app, &["down"]);
    for value in [SENTINEL, STRIPE] {
        assert_not_on_disk(&[&f.root()], &[&f.store_dir()], value);
    }
}

#[test]
fn a_grant_waiting_for_a_writer_honors_the_command_deadline_then_recovers() {
    let f = Fixture::new();
    let app = f.repo("repo", ".", "");
    f.ok(&app, &["compile"]);
    f.set(&app, "API_KEY", SENTINEL);
    let lock = hold_lock(&f.store_file().with_extension("lock"));
    let args = ["exec", "--timeout", "1s", "--secret", "API_KEY", "--", "sh", "-c", "touch ran; printf %s \"$API_KEY\""];
    let start = Instant::now();
    let (v, all) = f.json(&app, &args, b"");
    assert!(matches!(v["error"]["code"].as_str(), Some("timed_out" | "lock_busy")), "{all}");
    assert!(start.elapsed() < Duration::from_secs(8));
    assert!(!app.join("ran").exists());
    assert_clean(&all, &[SENTINEL], "lock timeout");
    drop(lock);
    let (v, all) = f.json(&app, &args, b"");
    assert_eq!(v["data"]["stdout"], "[redacted:API_KEY]", "{all}");
    assert!(app.join("ran").exists());
}

#[test]
fn probes_of_a_service_with_rotated_credentials_do_not_quote_its_responses() {
    let f = Fixture::new();
    let app = f.repo("repo", ".", r#"
[services.api]
run = "exec python3 -I serve.py"
secrets = ["API_KEY"]
ready_cmd = "python3 -I probe.py ready"
identity = { command = "python3 -I probe.py identity" }
[services.worker]
run = "exec python3 -I service.py"
depends_on = ["api"]
"#);
    fs::write(app.join("service.py"), SERVICE).unwrap();
    fs::write(app.join("serve.py"), r#"
import os, socket
s = socket.socket()
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("127.0.0.1", int(os.environ["PORT"])))
s.listen()
while True:
    with s.accept()[0] as c:
        try:
            op = c.recv(32).decode()
            if op:
                key = "API_KEY" if os.path.exists(op) else "STACK_IDENTITY_API"
                c.sendall(os.environ[key].encode())
        except OSError:
            pass
"#).unwrap();
    fs::write(app.join("probe.py"), r#"
import os, socket, sys
assert "API_KEY" not in os.environ
op = sys.argv[1]
with socket.create_connection(("127.0.0.1", int(os.environ["API_PORT"])), 2) as c:
    c.sendall(op.encode())
    print(c.recv(1024).decode())
    sys.exit(int(op == "ready" and os.path.exists(op)))
"#).unwrap();
    f.compile_services(&app);
    f.set(&app, "API_KEY", SENTINEL);
    f.ok(&app, &["up", "--timeout", "20s"]);
    f.set(&app, "API_KEY", STRIPE);
    // The service still has its launch-time value. The current store cannot redact it.
    fs::write(app.join("identity"), "").unwrap();
    let (v, all) = f.json(&app, &["status"], b"");
    assert!(all.contains("output withheld") && v["ok"] == true && v["passed"] == false, "{all}");
    assert_clean(&all, &[SENTINEL, STRIPE], "identity response");
    fs::remove_file(app.join("identity")).unwrap();
    fs::write(app.join("ready"), "").unwrap();
    let (v, all) = f.json(&app, &["restart", "worker", "--timeout", "10s"], b"");
    assert!(all.contains("output_withheld") && v["ok"] == false, "{all}");
    assert_clean(&all, &[SENTINEL, STRIPE], "readiness response");
    for value in [SENTINEL, STRIPE] {
        assert_not_on_disk(&[&f.root()], &[&f.store_dir()], value);
    }
    f.ok(&app, &["down"]);
}
