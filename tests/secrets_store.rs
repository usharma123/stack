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
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

#[path = "support/python.rs"]
mod python;

const FAKE_MISE: &str = include_str!("fakes/mise.sh");
const FAKE_FNOX: &str = include_str!("fakes/fnox.sh");

/// The value no output, error or file outside the store may ever contain.
const SENTINEL: &str = "fake-sentinel-never-leak-9999";
const STRIPE: &str = "fake-stripe-key-0001";

/// Tasks the fake mise runs itself, then everything else as `tests/fakes/mise.sh` answers it.
/// `leak` prints `$API_KEY` split across writes, repeated, on both streams; `leakhang` prints
/// it and hangs.
const MISE_WRAPPER: &str = r#"#!/bin/sh
if test "$1 $2" = "run --skip-deps"; then
  case "$4" in
    leak)
      v=$API_KEY; head=${v%????????}; tail=${v#"$head"}
      for i in 1 2; do
        printf '%s' "$head"; sleep 0.05; printf '%s\n' "$tail"
        printf 'err:%s' "$head" >&2; sleep 0.05; printf '%s\n' "$tail" >&2
      done
      exit 0 ;;
    leakhang)
      printf 'out:%s\n' "$API_KEY"; printf 'err:%s\n' "$API_KEY" >&2; sleep 30; exit 0 ;;
    printkey)
      printf '%s' "$API_KEY"; exit 0 ;;
  esac
fi
exec "$REVIEW_FIXTURE/bin/mise-fake" "$@"
"#;

const TASKS: &str = "[tasks.showenv]\nrun = 'env'\nsecrets = ['API_KEY']\n\
[tasks.leak]\nrun = 'leak'\nsecrets = ['API_KEY']\n\
[tasks.leakhang]\nrun = 'leakhang'\nsecrets = ['API_KEY']\n\
[tasks.printkey]\nrun = 'printkey'\nsecrets = ['API_KEY']\n";

fn write_exe(path: &Path, script: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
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
    dir: TempDir,
    /// The state directory every command uses unless a test overrides it.
    state: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        write_exe(&root.join("bin/mise-fake"), FAKE_MISE);
        write_exe(&root.join("bin/mise"), MISE_WRAPPER);
        fs::write(root.join("daemons.json"), "[]").unwrap();
        let path = format!("{}:{}", root.join("bin").display(), std::env::var("PATH").unwrap());
        fs::write(root.join("env.json"), json!({ "PATH": path }).to_string()).unwrap();
        for d in ["home", "xdg"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        Self { state: root.join("state"), dir }
    }

    fn root(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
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
        let mut command = Command::new(env!("CARGO_BIN_EXE_stack"));
        let root = self.root();
        command
            .args(["-C", dir.to_str().unwrap()])
            .args(args)
            .env("PATH", format!("{}:{}", root.join("bin").display(), std::env::var("PATH").unwrap()))
            .env("REVIEW_FIXTURE", &root)
            .env("REVIEW_PYTHON", python::python())
            .env("STACK_STATE_DIR", &self.state)
            .env("STACK_CACHE_DIR", root.join("cache"))
            .env("HOME", root.join("home"))
            .env("XDG_STATE_HOME", root.join("xdg"))
            .env("MISE_STATE_DIR", root.join("mise-state"))
            .env("PITCHFORK_STATE_DIR", root.join("pfs"))
            .env_remove("API_KEY")
            .env_remove("OTHER_KEY")
            .stdin(Stdio::null());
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
    if let Some(input) = input {
        let mut stdin = child.stdin.take().unwrap();
        let _ = stdin.write_all(input);
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("command did not finish within 60 seconds");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.wait_with_output().unwrap()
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

// ---- 1, 2: worktrees share the store; nothing leaks to disk ------------------------------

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
    let (envelope, all) = f.json(&other, &["run", "showenv"], b"");
    assert_eq!(envelope["ok"], true, "{all}");
    assert_clean(&all, &[SENTINEL], "run --json");
    let stdout = envelope["data"]["stdout"].as_str().unwrap();
    assert!(stdout.contains("\nAPI_KEY=[redacted:API_KEY]\n"), "{stdout}");
    assert!(!stdout.contains("OTHER_KEY"), "an ungranted key reached the task: {stdout}");
    assert_eq!(envelope["data"]["secrets"], json!(["API_KEY"]));
    let (envelope, all) = f.json(&other, &["exec", "--secret", "API_KEY", "--", "sh", "-c", "env"], b"");
    assert_eq!(envelope["ok"], true, "{all}");
    assert_clean(&all, &[SENTINEL, "fake-other-key"], "exec --json");
    assert!(envelope["data"]["stdout"].as_str().unwrap().contains("API_KEY=[redacted:API_KEY]"));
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

// ---- 3: redaction in captured output, including timeouts and MCP -------------------------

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

// ---- 4: store scope -----------------------------------------------------------------------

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

// ---- 5: precedence over fnox --------------------------------------------------------------

/// A project with fnox 1.39.0 pinned and installed as `tests/fakes/fnox.sh`, outside Git.
fn fnox_project(f: &Fixture) -> PathBuf {
    let root = f.root();
    let install = root.join("installs/fnox/1.39.0");
    write_exe(&install.join("fnox"), FAKE_FNOX);
    fs::create_dir_all(install.join(".mise-bins")).unwrap();
    std::os::unix::fs::symlink(install.join("fnox"), install.join(".mise-bins/fnox")).unwrap();
    let rows = json!([{ "version": "1.39.0", "install_path": install, "installed": true, "active": true }]);
    fs::write(root.join("ls.json"), rows.to_string()).unwrap();
    let path = format!("{}:{}:{}", install.join(".mise-bins").display(), root.join("bin").display(), std::env::var("PATH").unwrap());
    fs::write(root.join("env.json"), json!({ "PATH": path }).to_string()).unwrap();
    let app = root.join("app");
    fs::create_dir_all(&app).unwrap();
    fs::write(app.join("stack.toml"), "[tools]\nfnox = \"1.39.0\"\n").unwrap();
    f.ok(&app, &["compile"]);
    f.ok(&app, &["install"]);
    app
}

fn fnox_log(f: &Fixture) -> Vec<String> {
    fs::read_to_string(f.root().join("fnox.log")).unwrap_or_default().lines().map(String::from).collect()
}

#[test]
fn the_store_answers_before_fnox_which_is_asked_only_for_the_rest() {
    let f = Fixture::new();
    let app = fnox_project(&f);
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
    // The fake fnox asks to remove HIDDEN; a store-supplied key is never removed.

    // A grant the store fully satisfies never runs fnox.
    let (envelope, all) = f.json(&app, &["exec", "--secret", "DEPLOY_KEY", "--", "sh", "-c", script], b"");
    assert_eq!(envelope["ok"], true, "{all}");
    assert_eq!(envelope["data"]["stdout"], "[redacted:DEPLOY_KEY]|unset\n");
    assert_eq!(fnox_log(&f).len(), 4, "fnox ran for a grant the store satisfies");
    assert_clean(&all, &[STRIPE], "exec --json");
}

// ---- 6, 7: file boundaries ----------------------------------------------------------------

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
    let made = Command::new("mkfifo").arg(&file).status().unwrap();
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

// ---- 8: concurrency -----------------------------------------------------------------------

#[test]
fn concurrent_sets_and_imports_all_land() {
    let f = Fixture::new();
    let app = f.repo("repo", ".", TASKS);
    let children: Vec<std::process::Child> = (0..8)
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
    let want: Vec<String> = (0..8).map(|i| format!("KEY_{i}")).collect();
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
    assert_eq!(keys.len(), 8 + 100, "{keys:?}");
    let stored: Value = serde_json::from_slice(&fs::read(f.store_file()).unwrap()).unwrap();
    assert_eq!(stored["schema_version"], 1);
    assert_eq!(mode(&f.store_file()), 0o600);
}

// ---- 9, 10: import and set ----------------------------------------------------------------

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
    // A value argument is a usage error: values never go in argv.
    let (envelope, all) = f.json(&app, &["secrets", "set", "API_KEY", SENTINEL], b"");
    assert_eq!(envelope["error"]["code"], "usage", "{all}");
    let (envelope, _) = f.json(&app, &["secrets", "set", "API_KEY", "--value", SENTINEL], b"");
    assert_eq!(envelope["error"]["code"], "usage");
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

// ---- 11, 12: grants -----------------------------------------------------------------------

#[test]
fn grants_give_only_their_keys_refuse_protected_names_and_apply_captured_rules() {
    let f = Fixture::new();
    let app = f.repo("repo", ".", "[services.db]\npreset = 'postgres'\nversion = '17'\n");
    f.ok(&app, &["compile"]);
    f.ok(&app, &["install"]);
    f.set(&app, "API_KEY", STRIPE);
    f.set(&app, "OTHER_KEY", SENTINEL);
    f.set(&app, "DATABASE_URL", "postgresql://fake@example.invalid/db");
    let (envelope, all) = f.json(&app, &["exec", "--secret", "API_KEY", "--", "sh", "-c", "env"], b"");
    assert_eq!(envelope["ok"], true, "{all}");
    assert!(!all.contains("OTHER_KEY") && !all.contains(SENTINEL), "{all}");
    let (envelope, all) = f.json(&app, &["exec", "--secret", "DATABASE_URL", "--", "true"], b"");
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

// ---- 13: MCP ------------------------------------------------------------------------------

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
            ("stack_run", json!({ "task": "showenv" })),
        ],
    );
    assert_clean(&all, &[SENTINEL], "MCP");
    let error = &results[0]["structuredContent"]["error"];
    assert_eq!(error["code"], "secret_unsupported", "{}", results[0]);
    assert!(error["hint"].as_str().unwrap().contains("stack_run"), "{error}");
    let data = &results[1]["structuredContent"]["data"];
    assert!(data["stdout"].as_str().unwrap().contains("API_KEY=[redacted:API_KEY]"), "{}", results[1]);
}

// ---- 14: doctor ---------------------------------------------------------------------------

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
