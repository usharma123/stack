#![cfg(unix)]
//! Agent skills through the stack binary, against a fake mise that answers `ls --json` and
//! `skills ls --json` from files and logs the configuration each query could see.
//!
//! The scenarios about what Stack lists, returns, links and ignores also run on the native
//! runtime ([`both_runtimes!`]): there the sandbox serves releases of fnox, mbx and jq whose
//! lock targets name a `skills_dir`, installed before the scenario starts, and no provider may
//! run. The scenarios about the provider's discovery (its queries, scratch roots, generated
//! configuration and failures) are the default path's alone.

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

use native::{Runtime, Sandbox};

#[path = "support/native.rs"]
mod native;

const FAKE_MISE: &str = r#"#!/bin/sh
echo "$*" >>"$SKILLS_FIXTURE/mise.log"
case "$1 $2" in
  'latest '*)
    v=${2#*@}
    case "$2" in fnox@1.39) v=1.39.0 ;; postgres@17) v=17.11 ;; esac
    echo "$v" ;;
  'version ') echo '2026.10.3 macos-arm64 (2026-10-05)' ;;
  'env --json') printf '{"PATH":"%s","PITCHFORK_STATE_DIR":"/tmp/stack-skills-pf"}\n' "$PATH" ;;
  'daemons --json') echo '[]' ;;
  'ls --json'|'skills ls')
    kind=$1
    mkdir -p "$SKILLS_FIXTURE/queries"
    { echo "call=$kind dir=$(pwd -P) trusted=${MISE_TRUSTED_CONFIG_PATHS-unset} filenames=${MISE_OVERRIDE_CONFIG_FILENAMES-unset}"; cat .config/mise/conf.d/stack.toml; echo '--end'; } >"$SKILLS_FIXTURE/queries/$kind-$$"
    if test -f "$SKILLS_FIXTURE/$kind-sleep"; then sleep "$(cat "$SKILLS_FIXTURE/$kind-sleep")"; fi
    if test -f "$SKILLS_FIXTURE/$kind-hang"; then echo $$ >"$SKILLS_FIXTURE/$kind-hang-pid"; exec sleep 60; fi
    if test -f "$SKILLS_FIXTURE/$kind-fail"; then echo "error: unrecognized subcommand '$kind' PROVIDER-NOISE" >&2; echo PROVIDER-NOISE; exit 2; fi
    if test -f "$SKILLS_FIXTURE/$kind-garbage"; then echo 'PROVIDER-NOISE not json'; exit 0; fi
    sed "s|@STORE@|$SKILLS_FIXTURE/store|g" "$SKILLS_FIXTURE/$kind.json" ;;
esac
"#;

/// A project using fnox, mbx and jq, with a postgres service (so stack adds Pitchfork), and
/// an `[env]` template that must never be evaluated by discovery.
const PROJECT: &str = r#"[tools]
fnox = "1.39"
mbx = "1.22.0"
jq = "1.7.1"

[services.db]
preset = "postgres"
version = "17"

[env]
SENTINEL = "{{ exec(command='touch SENTINEL-RAN') }}"
"#;

struct Fixture {
    /// The default path's directory.
    _dir: Option<TempDir>,
    /// The native path's sandbox (which holds the directory).
    sandbox: Option<Sandbox>,
    /// Everything the fixture writes is under it.
    root: PathBuf,
}

/// The releases a native fixture serves: each as the default path's store holds it, a skills
/// directory beside its executable (fnox 1.39.0: `fnox`; mbx 1.22.0: `mbx`, `mbx-advanced`;
/// jq 1.7.1: none), and the PostgreSQL the `db` service runs.
fn native_tools() -> Vec<native::Tool> {
    let release = |exe: &str, version: &str, skills: &[&str]| {
        let script = format!("#!/bin/sh\necho {exe} {version}\n");
        let texts: Vec<(String, String)> = skills.iter().map(|name| (format!("skills/{name}/SKILL.md"), skill_text(name, version))).collect();
        let mut files = vec![(format!("bin/{exe}"), script)];
        files.extend(texts);
        let files: Vec<(&str, &str)> = files.iter().map(|(p, b)| (p.as_str(), b.as_str())).collect();
        native::Payload { format: native::Format::TarGz, bytes: native::tar_gz(&files), bin: vec!["bin".into()], name: None }
    };
    let platform = native::platform();
    let top = format!("postgresql-17.11-{platform}");
    let postgres = native::Payload { format: native::Format::TarGz, bytes: native::tar_gz(&[(&format!("{top}/bin/postgres"), "#!/bin/sh\nexit 1\n")]), bin: vec!["bin".into()], name: None };
    vec![
        native::Tool::catalog("fnox", "1.39.0", release("fnox", "1.39.0", &["fnox"])).requested("1.39"),
        native::Tool::artifact("mbx", "1.22.0", release("mbx", "1.22.0", &["mbx", "mbx-advanced"])),
        native::Tool::catalog("jq", "1.7.1", release("jq", "1.7.1", &[])),
        native::Tool::service("db", "postgres", "17.11", postgres)
            .requested("17")
            .published(&format!("https://github.com/usharma123/stack-binaries/releases/download/postgres-17.11/{top}.tar.gz"), 1),
    ]
}

/// The text of skill `name` at `version`, on either path.
fn skill_text(name: &str, version: &str) -> String {
    format!("# {name} {version}\nDocumentation only. SENTINEL-DOC\n")
}

impl Fixture {
    fn new(project: &str) -> Self {
        Self::on(Runtime::Default, project)
    }

    /// The fixture on `runtime`. Natively: the sandbox's lock, with each release that ships
    /// skills naming its `skills_dir`, compiled and installed (`[skills]` left out, so nothing
    /// is linked yet), then `project` as it is written; the `db` release is removed again, so
    /// one pinned release is not installed, as on the default path.
    fn on(runtime: Runtime, project: &str) -> Self {
        if runtime.is_native() {
            let sandbox = Sandbox::serving(native_tools());
            let root = sandbox.work().to_path_buf();
            fs::create_dir(root.join("app")).unwrap();
            let lock: Vec<String> = sandbox
                .lock()
                .split("\n[[tool]]\n")
                .map(|row| match row.starts_with("name = \"fnox\"") || row.starts_with("name = \"mbx\"") {
                    true => row.replacen("bin = [\"bin\"]\n\n  ", "bin = [\"bin\"]\nskills_dir = \"skills\"\n\n  ", 1),
                    false => row.to_string(),
                })
                .collect();
            fs::write(root.join("app/stack.lock"), lock.join("\n[[tool]]\n")).unwrap();
            let f = Self { _dir: None, sandbox: Some(sandbox), root };
            let unlinked = project.find("[skills]").map_or(project, |at| &project[..at]);
            f.write_project(&f.path("app"), unlinked);
            f.ok(&["compile"]);
            f.ok(&["install"]);
            let sandbox = f.sandbox.as_ref().unwrap();
            for entry in sandbox.entries("postgres", "17.11") {
                native::walk(&entry, &mut |_| {});
                fs::remove_dir_all(&entry).unwrap();
            }
            f.write_project(&f.path("app"), project);
            f.ok(&["compile"]);
            return f;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let f = Self { _dir: Some(dir), sandbox: None, root };
        for sub in ["bin", "app", "home"] {
            fs::create_dir(f.path(sub)).unwrap();
        }
        let mise = f.path("bin/mise");
        fs::write(&mise, FAKE_MISE).unwrap();
        fs::set_permissions(&mise, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(f.path("app/stack.toml"), project).unwrap();
        // Installed releases: the pinned ones, plus another fnox and a tool nobody pins.
        let store = f.path("store");
        for (tool, version, skills) in [
            ("fnox", "1.39.0", &["fnox"][..]),
            ("fnox", "1.38.0", &["fnox-old"][..]),
            ("mbx", "1.22.0", &["mbx", "mbx-advanced"][..]),
            ("jq", "1.7.1", &[][..]),
            ("pitchfork", "2.29.0", &["pitchfork"][..]),
            ("other", "1.0.0", &["other"][..]),
        ] {
            let install = store.join(tool).join(version);
            fs::create_dir_all(&install).unwrap();
            for name in skills {
                let skill = install.join(".mise-packslip/repo/skills").join(name);
                fs::create_dir_all(&skill).unwrap();
                fs::write(skill.join("SKILL.md"), skill_text(name, version)).unwrap();
            }
        }
        let release = |tool: &str, version: &str, installed: bool| {
            json!({ "version": version, "requested_version": version, "install_path": format!("@STORE@/{tool}/{version}"), "installed": installed, "active": installed })
        };
        let ls = json!({
            "fnox": [release("fnox", "1.38.0", true), release("fnox", "1.39.0", true)],
            "mbx": [release("mbx", "1.22.0", true)],
            "jq": [release("jq", "1.7.1", true)],
            "pitchfork": [release("pitchfork", "2.29.0", true)],
            "postgres": [release("postgres", "17.11", false)],
            "other": [release("other", "1.0.0", true)],
        });
        fs::write(f.path("ls.json"), ls.to_string()).unwrap();
        let row = |tool: &str, version: &str, name: &str| {
            json!({ "name": name, "tool": tool, "version": version, "path": format!("@STORE@/{tool}/{version}/.mise-packslip/repo/skills/{name}") })
        };
        let skills = json!([
            row("fnox", "1.38.0", "fnox-old"),
            row("fnox", "1.39.0", "fnox"),
            row("mbx", "1.22.0", "mbx"),
            row("mbx", "1.22.0", "mbx-advanced"),
            row("pitchfork", "2.29.0", "pitchfork"),
            row("other", "1.0.0", "other"),
        ]);
        fs::write(f.path("skills.json"), skills.to_string()).unwrap();
        f.ok(&["compile"]);
        f
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    /// Writes `project` as `dir`'s stack.toml. Natively, after the `[lock]` table, with mbx
    /// declared where it is requested (it is not in Stack's catalog), and without the `[env]`
    /// template: native `[env]` is literal text and refuses one, so there is none to evaluate.
    fn write_project(&self, dir: &Path, project: &str) {
        let Some(sandbox) = &self.sandbox else {
            fs::write(dir.join("stack.toml"), project).unwrap();
            return;
        };
        let mbx = sandbox.tools().iter().find(|t| t.name == "mbx").unwrap().declaration();
        let project = project.replace("mbx = \"1.22.0\"\n", &mbx).replace("\n[env]\nSENTINEL = \"{{ exec(command='touch SENTINEL-RAN') }}\"\n", "");
        fs::write(dir.join("stack.toml"), format!("{}{project}", native::lock_table())).unwrap();
    }

    /// The directory of `tool`'s skill `name` at `version`: under the default path's store
    /// entry, or under the native store entry's `skills_dir`.
    fn skill(&self, tool: &str, version: &str, name: &str) -> PathBuf {
        let Some(sandbox) = &self.sandbox else { return self.path(&format!("store/{tool}/{version}/.mise-packslip/repo/skills/{name}")) };
        let entries = sandbox.entries(tool, version);
        assert_eq!(entries.len(), 1, "{entries:?}");
        entries[0].canonicalize().unwrap().join("skills").join(name)
    }

    /// Makes the file at `path`, in a store entry, writable and removable: native entries are
    /// sealed read-only. The entry's own directory stays sealed, as a lookup requires.
    fn unseal(&self, path: &Path) {
        if self.sandbox.is_some() {
            fs::set_permissions(path.parent().unwrap(), fs::Permissions::from_mode(0o755)).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        self.command_at(&self.path("app"), args)
    }

    fn command_at(&self, dir: &Path, args: &[&str]) -> Command {
        if let Some(sandbox) = &self.sandbox {
            return sandbox.command_at(dir, args);
        }
        let mut command = Command::new(env!("CARGO_BIN_EXE_stack"));
        command
            .args(["-C", dir.to_str().unwrap()])
            .args(args)
            .env("PATH", format!("{}:/usr/bin:/bin", self.path("bin").display()))
            .env("HOME", self.path("home"))
            .env("SKILLS_FIXTURE", &self.root)
            .env("STACK_DATA_DIR", self.path("data"))
            .env("STACK_STATE_DIR", self.path("state"))
            .env("STACK_CACHE_DIR", self.path("cache"));
        command
    }

    fn ok(&self, args: &[&str]) -> Output {
        let out = self.command(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {} {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        out
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut all = vec!["--json"];
        all.extend(args);
        let out = self.command(&all).output().unwrap();
        let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{args:?}: {e}: {}", String::from_utf8_lossy(&out.stdout)));
        assert_eq!(out.status.success(), v["ok"] == true, "{v}");
        v
    }

    /// What the provider was asked; natively, what the sentinels logged.
    fn mise_log(&self) -> String {
        if let Some(sandbox) = &self.sandbox {
            return sandbox.sentinel_log();
        }
        fs::read_to_string(self.path("mise.log")).unwrap_or_default()
    }

    /// What each provider query saw, one record per call.
    fn queries(&self) -> String {
        let Ok(dir) = fs::read_dir(self.path("queries")) else { return String::new() };
        dir.map(|e| fs::read_to_string(e.unwrap().path()).unwrap()).collect()
    }

    fn forget_queries(&self) {
        fs::remove_dir_all(self.path("queries")).ok();
    }

    fn touch(&self, name: &str) {
        fs::write(self.path(name), "").unwrap();
    }

    /// Every path under the project, with file contents and link targets.
    fn snapshot(&self) -> BTreeMap<PathBuf, String> {
        fn walk(dir: &Path, base: &Path, out: &mut BTreeMap<PathBuf, String>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let meta = fs::symlink_metadata(&path).unwrap();
                let rel = path.strip_prefix(base).unwrap().to_path_buf();
                if meta.file_type().is_symlink() {
                    out.insert(rel, format!("-> {}", fs::read_link(&path).unwrap().display()));
                } else if meta.is_dir() {
                    out.insert(rel, "dir".into());
                    walk(&path, base, out);
                } else {
                    out.insert(rel, format!("{:?} {}", meta.modified().unwrap(), String::from_utf8_lossy(&fs::read(&path).unwrap())));
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(&self.path("app"), &self.path("app"), &mut out);
        out
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(sandbox) = &self.sandbox {
            if !std::thread::panicking() {
                sandbox.assert_untouched();
            }
        }
    }
}

fn statuses(list: &Value) -> Vec<String> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|s| format!("{}@{} {} {}", s["tool"].as_str().unwrap(), s["version"].as_str().unwrap_or("-"), s["status"].as_str().unwrap(), s["name"].as_str().unwrap_or("-")))
        .collect()
}

const EXPECTED: [&str; 5] = [
    "fnox@1.39.0 available fnox",
    "mbx@1.22.0 available mbx",
    "mbx@1.22.0 available mbx-advanced",
    "jq@1.7.1 no_skill -",
    "postgres@17.11 not_installed -",
];

fn inspect_lists_the_skills_of_exactly_the_locked_releases(runtime: Runtime) {
    let f = Fixture::on(runtime, PROJECT);
    let v = f.json(&["inspect"]);
    let data = &v["data"];
    assert_eq!(statuses(&data["skills"]), EXPECTED, "{data}");
    assert!(data.get("provider_skills").is_none(), "provider skills listed without asking");
    assert!(data["warnings"].as_array().is_none_or(|w| w.iter().all(|w| !w.as_str().unwrap().starts_with("skills_"))), "{data}");
    let fnox = &data["skills"][0];
    assert_eq!(fnox["origin"], "project");
    let dir = f.skill("fnox", "1.39.0", "fnox");
    assert_eq!(fnox["directory"], dir.to_str().unwrap());
    assert_eq!(fnox["entrypoint"], dir.join("SKILL.md").to_str().unwrap());
    let db = &data["skills"][4];
    assert_eq!(db["services"], json!(["db"]));
    assert!(db["reason"].as_str().unwrap().contains("stack install"));

    // People can ask for the provider's too; they are listed apart. Stack adds no provider
    // tool any more (services are its own), so there are none.
    let all = f.json(&["inspect", "--all-skills"]);
    assert!(all["data"]["provider_skills"].as_array().is_none_or(|a| a.is_empty()), "{all}");
    assert_eq!(statuses(&all["data"]["skills"]), EXPECTED);

    // compile --json reports them too.
    assert_eq!(statuses(&f.json(&["compile"])["data"]["skills"]), EXPECTED);
}

#[test]
fn discovery_sees_only_the_locks_pins_in_a_scratch_root_and_writes_nothing() {
    let f = Fixture::new(PROJECT);
    let before = f.snapshot();
    let calls = f.mise_log().lines().count();
    f.forget_queries();
    let v = f.json(&["inspect"]);
    assert_eq!(statuses(&v["data"]["skills"]), EXPECTED);
    assert_eq!(f.snapshot(), before, "inspect changed the project");
    let new_calls: Vec<String> = f.mise_log().lines().skip(calls).map(String::from).collect();
    assert_eq!(new_calls.len(), 2, "{new_calls:?}");
    assert!(new_calls.iter().all(|c| c == "ls --json" || c == "skills ls --json"), "{new_calls:?}");
    let log = f.queries();
    let configs: Vec<&str> = log.split("--end\n").filter(|c| !c.trim().is_empty()).collect();
    assert_eq!(configs.len(), 2, "{log}");
    for c in configs {
        let (head, config) = c.split_once('\n').unwrap();
        let dir = head.split(" dir=").nth(1).unwrap().split(' ').next().unwrap();
        assert!(dir.starts_with(f.path("cache/skills").canonicalize().unwrap().to_str().unwrap()), "{head}");
        assert!(head.contains(&format!("trusted={}", Path::new(dir).display())) || head.contains("trusted=/"), "{head}");
        assert!(head.contains("filenames=.config/mise/conf.d/stack.toml"), "{head}");
        let doc: toml::Table = toml::from_str(config).unwrap();
        assert_eq!(doc.keys().collect::<Vec<_>>(), ["tools"], "{config}");
        let tools = doc["tools"].as_table().unwrap();
        assert_eq!(tools["fnox"].as_str(), Some("1.39.0"), "exact pin, not the request: {config}");
        assert_eq!(tools["postgres"].as_str(), Some("17.11"), "service pins under their preset tool: {config}");
        assert!(tools.get("pitchfork").is_none(), "{config}");
        assert!(!config.contains("SENTINEL") && !config.contains("exec("), "{config}");
    }
    assert!(!f.path("app/SENTINEL-RAN").exists());
    assert_eq!(fs::read_dir(f.path("cache/skills")).unwrap().count(), 0, "scratch roots left behind");
}

#[test]
fn a_fresh_or_stale_generated_config_gives_the_same_answer() {
    let f = Fixture::new(PROJECT);
    let generated = f.path("app/.config/mise/conf.d/stack.toml");
    // Stale: names other releases than stack.lock pins.
    fs::write(&generated, "[tools]\nfnox = \"1.38.0\"\nother = \"1.0.0\"\n").unwrap();
    assert_eq!(statuses(&f.json(&["inspect"])["data"]["skills"]), EXPECTED);
    assert_eq!(fs::read_to_string(&generated).unwrap(), "[tools]\nfnox = \"1.38.0\"\nother = \"1.0.0\"\n", "inspect rewrote it");
    // Fresh worktree: stack.lock committed, nothing generated.
    fs::remove_dir_all(f.path("app/.config")).unwrap();
    assert_eq!(statuses(&f.json(&["inspect"])["data"]["skills"]), EXPECTED);
    assert!(!f.path("app/.config").exists());
}

#[test]
fn concurrent_inspects_use_distinct_scratch_roots() {
    let f = Fixture::new(PROJECT);
    fs::write(f.path("ls-sleep"), "1").unwrap();
    f.forget_queries();
    let children: Vec<_> = (0..2).map(|_| f.command(&["--json", "inspect"]).stdout(Stdio::piped()).spawn().unwrap()).collect();
    for child in children {
        let out = child.wait_with_output().unwrap();
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(statuses(&v["data"]["skills"]), EXPECTED);
    }
    let log = f.queries();
    let mut dirs: Vec<&str> = log.lines().filter_map(|l| l.split(" dir=").nth(1)?.split(' ').next()).collect();
    assert_eq!(dirs.len(), 4, "{log}");
    dirs.sort();
    dirs.dedup();
    assert_eq!(dirs.len(), 2, "each inspect shares one root between its two queries: {log}");
    assert!(dirs.iter().all(|d| !Path::new(d).exists()));
}

fn assert_unavailable(f: &Fixture, why: &str) -> Duration {
    let start = Instant::now();
    let out = f.command(&["--json", "inspect"]).output().unwrap();
    let elapsed = start.elapsed();
    assert!(out.status.success(), "{why}: {}", String::from_utf8_lossy(&out.stdout));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let skills = v["data"]["skills"].as_array().unwrap();
    assert_eq!(skills.len(), 4, "{why}: one entry per pinned release: {v}");
    assert!(skills.iter().all(|s| s["status"] == "unavailable"), "{why}: {v}");
    let warnings: Vec<&str> = v["data"]["warnings"].as_array().unwrap().iter().filter_map(|w| w.as_str()).filter(|w| w.starts_with("skills_unavailable: ")).collect();
    assert_eq!(warnings.len(), 1, "{why}: {v}");
    assert!(!out.stdout.windows(14).any(|w| w == b"PROVIDER-NOISE"), "{why}: provider output forwarded: {v}");
    assert_eq!(fs::read_dir(f.path("cache/skills")).unwrap().count(), 0, "{why}: scratch root left behind");
    elapsed
}

#[test]
fn a_provider_that_cannot_answer_makes_skills_unavailable_not_the_command_fail() {
    let f = Fixture::new(PROJECT);
    f.touch("skills-fail");
    assert_unavailable(&f, "mise without skills");
    fs::remove_file(f.path("skills-fail")).unwrap();
    f.touch("ls-garbage");
    assert_unavailable(&f, "garbage from ls");
    fs::remove_file(f.path("ls-garbage")).unwrap();
    f.touch("skills-garbage");
    assert_unavailable(&f, "garbage from skills");
    fs::remove_file(f.path("skills-garbage")).unwrap();
    f.touch("skills-hang");
    let elapsed = assert_unavailable(&f, "hanging skills");
    assert!(elapsed < Duration::from_secs(20), "{elapsed:?}");
    let pid = fs::read_to_string(f.path("skills-hang-pid")).unwrap();
    let alive = Command::new("kill").args(["-0", pid.trim()]).stderr(Stdio::null()).status().unwrap().success();
    assert!(!alive, "the hanging query outlived its deadline");
    fs::remove_file(f.path("skills-hang")).unwrap();
    // No mise at all.
    let mut command = f.command(&["--json", "inspect"]);
    command.env("PATH", "/usr/bin:/bin");
    let out = command.output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(v["data"]["skills"].as_array().unwrap().iter().all(|s| s["status"] == "unavailable"));
    assert!(v["data"]["warnings"].to_string().contains("skills_unavailable: cannot run mise"), "{v}");
}

fn an_unlocked_checkout_never_asks_about_whatever_release_is_active(runtime: Runtime) {
    let f = Fixture::on(runtime, PROJECT);
    fs::remove_file(f.path("app/stack.lock")).unwrap();
    f.forget_queries();
    let v = f.json(&["inspect"]);
    assert!(f.queries().is_empty(), "queried without a lock");
    let skills = v["data"]["skills"].as_array().unwrap();
    assert!(!skills.is_empty() && skills.iter().all(|s| s["status"] == "unavailable" && s["version"].is_null()), "{v}");
    assert!(v["data"]["warnings"].to_string().contains("skills_unavailable: stack.lock pins no release"), "{v}");
}

struct Mcp {
    child: std::process::Child,
    stdout: BufReader<std::process::ChildStdout>,
    id: u64,
    /// The checkout every call names: the server never acts on its own working directory.
    dir: PathBuf,
}

impl Mcp {
    fn start(f: &Fixture) -> Self {
        let mut command = f.command(&["mcp"]);
        command.current_dir(f.path("app")).stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self { child, stdout, id: 0, dir: f.path("app").canonicalize().unwrap() }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        let line = json!({ "jsonrpc": "2.0", "id": self.id, "method": method, "params": params });
        writeln!(self.child.stdin.as_mut().unwrap(), "{line}").unwrap();
        let mut reply = String::new();
        self.stdout.read_line(&mut reply).unwrap();
        serde_json::from_str(&reply).unwrap()
    }

    fn call(&mut self, tool: &str, mut args: Value) -> Value {
        args["dir"] = json!(self.dir);
        self.request("tools/call", json!({ "name": tool, "arguments": args }))["result"]["structuredContent"].clone()
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn mcp_lists_and_returns_skills_but_never_the_providers(runtime: Runtime) {
    let f = Fixture::on(runtime, PROJECT);
    let mut mcp = Mcp::start(&f);
    let init = mcp.request("initialize", json!({ "protocolVersion": "2025-06-18" }));
    assert!(init["result"]["instructions"].as_str().unwrap().contains(
        "Tools in this stack may ship agent skills; `stack_inspect` lists them under `skills` and `stack_skill` returns one."
    ));
    let tools = mcp.request("tools/list", json!({}));
    let skill_tool = tools["result"]["tools"].as_array().unwrap().iter().find(|t| t["name"] == "stack_skill").unwrap().clone();
    assert_eq!(skill_tool["inputSchema"]["required"], json!(["tool"]));

    let inspect = mcp.call("stack_inspect", json!({}));
    assert_eq!(statuses(&inspect["data"]["skills"]), EXPECTED);
    assert!(inspect["data"].get("provider_skills").is_none());
    let all = mcp.call("stack_inspect", json!({ "all_skills": true }));
    assert!(all["data"]["provider_skills"].as_array().is_none_or(|a| a.is_empty()), "{all}");

    let text = mcp.call("stack_skill", json!({ "tool": "mbx", "name": "mbx-advanced" }));
    assert_eq!(text["ok"], true, "{text}");
    assert_eq!(text["data"]["version"], "1.22.0");
    assert_eq!(text["data"]["text"], "# mbx-advanced 1.22.0\nDocumentation only. SENTINEL-DOC\n");

    for (tool, name, why) in [
        ("postgres", "postgres", "not installed"),
        ("fnox", "fnox-old", "another release's skill"),
        ("other", "other", "a tool the stack does not pin"),
        ("jq", "jq", "a release without skills"),
    ] {
        let r = mcp.call("stack_skill", json!({ "tool": tool, "name": name }));
        assert_eq!(r["error"]["code"], "skill_not_found", "{why}: {r}");
    }
    // Without a name: a tool's one available skill, or the choice when it has several.
    let r = mcp.call("stack_skill", json!({ "tool": "fnox" }));
    assert_eq!((r["data"]["name"].as_str(), r["data"]["version"].as_str()), (Some("fnox"), Some("1.39.0")), "{r}");
    let r = mcp.call("stack_skill", json!({ "tool": "mbx" }));
    assert_eq!(r["error"]["code"], "usage", "{r}");
    assert_eq!(r["error"]["details"][0]["names"], json!(["mbx", "mbx-advanced"]), "{r}");
    assert!(r["error"]["hint"].as_str().unwrap().contains("mbx, mbx-advanced"), "{r}");
    for tool in ["jq", "pitchfork", "postgres"] {
        let r = mcp.call("stack_skill", json!({ "tool": tool }));
        assert_eq!(r["error"]["code"], "skill_not_found", "{tool}: {r}");
    }
    let r = mcp.call("stack_skill", json!({ "tool": "fnox", "name": "" }));
    assert_eq!(r["error"]["code"], "usage");

    let entry = f.skill("fnox", "1.39.0", "fnox").join("SKILL.md");
    f.unseal(&entry);
    fs::write(&entry, vec![b'#'; 65 * 1024]).unwrap();
    let r = mcp.call("stack_skill", json!({ "tool": "fnox", "name": "fnox" }));
    assert_eq!(r["error"]["code"], "skill_too_large", "{r}");
    assert!(!r.to_string().contains("####"), "text of an oversized skill returned");
    fs::remove_file(&entry).unwrap();
    let r = mcp.call("stack_skill", json!({ "tool": "fnox", "name": "fnox" }));
    assert_eq!(r["error"]["code"], "skill_not_found", "an entrypoint gone before discovery: {r}");
}

fn the_cli_prints_the_same_skill_stack_skill_returns(runtime: Runtime) {
    let f = Fixture::on(runtime, PROJECT);
    let out = f.ok(&["skill", "mbx", "--name", "mbx-advanced"]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "# mbx-advanced 1.22.0\nDocumentation only. SENTINEL-DOC\n");
    assert!(String::from_utf8_lossy(&out.stderr).starts_with("# mbx 1.22.0 skill mbx-advanced ("), "{}", String::from_utf8_lossy(&out.stderr));
    let mut cli = f.json(&["skill", "fnox"]);
    let mut mcp = Mcp::start(&f);
    mcp.request("initialize", json!({ "protocolVersion": "2025-06-18" }));
    let mut over_mcp = mcp.call("stack_skill", json!({ "tool": "fnox" }));
    over_mcp.as_object_mut().unwrap().remove("project");
    // How long each call took is the one field that may differ.
    assert!(cli.as_object_mut().unwrap().remove("duration_ms").is_some_and(|d| d.is_u64()), "{cli}");
    assert!(over_mcp.as_object_mut().unwrap().remove("duration_ms").is_some_and(|d| d.is_u64()), "{over_mcp}");
    assert_eq!(cli, over_mcp);
    // The same refusals, with the CLI's exit codes.
    let several = f.json(&["skill", "mbx"]);
    assert_eq!(several["error"]["code"], "usage", "{several}");
    assert_eq!(several["error"]["details"][0]["names"], json!(["mbx", "mbx-advanced"]), "{several}");
    assert_eq!(f.json(&["skill", "pitchfork"])["error"]["code"], "skill_not_found");
    let out = f.command(&["skill", "fnox", "--name", ""]).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "an empty name is a usage error");
}

const SYNC_PROJECT: &str = "[tools]\nfnox = \"1.39\"\nmbx = \"1.22.0\"\n\n[services.db]\npreset = \"postgres\"\nversion = \"17\"\n\n[skills]\ndir = \".claude/skills\"\n";

fn step<'a>(report: &'a Value, name: &str) -> &'a Value {
    report["data"]["steps"].as_array().unwrap_or_else(|| panic!("no steps: {report}")).iter().find(|s| s["step"] == name).unwrap_or_else(|| panic!("no {name} step: {report}"))
}

fn install_links_available_skills_into_the_configured_directory(runtime: Runtime) {
    let f = Fixture::on(runtime, SYNC_PROJECT);
    let v = f.json(&["install"]);
    let skills = step(&v, "skills");
    assert_eq!(skills["status"], "ok", "{v}");
    let linked: Vec<&str> = skills["detail"]["linked"].as_array().unwrap().iter().map(|l| l["name"].as_str().unwrap()).collect();
    assert_eq!(linked, ["fnox", "mbx", "mbx-advanced"]);
    let dir = f.path("app/.claude/skills");
    assert_eq!(fs::read_link(dir.join("fnox")).unwrap(), f.skill("fnox", "1.39.0", "fnox"));
    assert!(fs::symlink_metadata(dir.join("pitchfork")).is_err(), "the provider's skill was linked");
    let registry: Value = serde_json::from_slice(&fs::read(dir.join(".stack-skills.json")).unwrap()).unwrap();
    assert_eq!(registry["links"].as_object().unwrap().len(), 3);
    assert!(!f.mise_log().contains("skills sync"), "mise skills sync links the provider's skill too");
    // A user's own directory under a skill's name is kept; a second install changes nothing.
    fs::remove_file(dir.join("mbx")).unwrap();
    fs::create_dir(dir.join("mbx")).unwrap();
    let v = f.json(&["install"]);
    let detail = &step(&v, "skills")["detail"];
    assert_eq!(detail["kept"][0]["name"], "mbx", "{detail}");
    assert_eq!(detail["unchanged"], json!(["fnox", "mbx-advanced"]));
    assert!(dir.join("mbx").is_dir());
}

fn skill_links_and_their_registry_are_excluded_from_git_but_a_users_own_skills_are_not(runtime: Runtime) {
    let f = Fixture::on(runtime, SYNC_PROJECT);
    let git = |args: &[&str]| {
        let out = Command::new("git").arg("-C").arg(f.path("app")).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    git(&["init", "-q"]);
    let dir = f.path("app/.claude/skills");
    fs::create_dir_all(dir.join("mine")).unwrap();
    fs::write(dir.join("mine/SKILL.md"), "mine\n").unwrap();
    f.json(&["install"]);
    let untracked = || -> Vec<String> {
        git(&["status", "--porcelain", "--untracked-files=all"]).lines().filter_map(|l| l.strip_prefix("?? ")).filter(|p| p.starts_with(".claude/")).map(String::from).collect()
    };
    assert!(dir.join("fnox").exists() && dir.join(".stack-skills.json").exists());
    assert_eq!(untracked(), [".claude/skills/mine/SKILL.md"]);
    // A name stack no longer links is no longer excluded: a user's own skill there shows.
    fs::remove_file(dir.join("mbx")).unwrap();
    fs::create_dir(dir.join("mbx")).unwrap();
    fs::write(dir.join("mbx/SKILL.md"), "mine too\n").unwrap();
    f.json(&["install"]);
    assert_eq!(untracked(), [".claude/skills/mbx/SKILL.md", ".claude/skills/mine/SKILL.md"]);
}

/// `git <args>` in `dir`, which must succeed; its stdout.
fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "init.defaultBranch=main"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

/// Untracked paths under `dir` starting with `under`, ignored ones left out.
fn untracked_in(dir: &Path, under: &str) -> Vec<String> {
    git_in(dir, &["status", "--porcelain", "--untracked-files=all"]).lines().filter_map(|l| l.strip_prefix("?? ")).filter(|p| p.starts_with(under)).map(String::from).collect()
}

fn a_link_made_in_one_checkout_never_hides_the_same_path_in_another(runtime: Runtime) {
    let f = Fixture::on(runtime, SYNC_PROJECT);
    let app = f.path("app");
    git_in(&app, &["init", "-q"]);
    // An earlier release's block in the shared exclude, naming this link for checkout A.
    let exclude = app.join(".git/info/exclude");
    fs::create_dir_all(exclude.parent().unwrap()).unwrap();
    fs::write(&exclude, format!("*.log\n\n# stack: generated files of {a}\n/.claude/skills/fnox\n# stack: end of {a}\n", a = app.display())).unwrap();
    f.json(&["install"]);
    assert!(app.join(".claude/skills/fnox").exists());
    assert_eq!(untracked_in(&app, ".claude/"), Vec::<String>::new());
    assert_eq!(fs::read_to_string(&exclude).unwrap(), "*.log\n", "the shared block is gone");
    let ignore = fs::read_to_string(app.join(".claude/skills/.gitignore")).unwrap();
    assert!(ignore.contains("\n/.stack-skills.json\n") && ignore.contains("\n/fnox\n") && !ignore.contains("\n/*\n"), "{ignore}");

    // Checkout B, a linked worktree without [skills]: a skill the user writes at the same path.
    git_in(&app, &["add", "stack.toml", "stack.lock"]);
    git_in(&app, &["commit", "-qm", "stack"]);
    let b = f.path("b");
    git_in(&app, &["worktree", "add", "-q", b.to_str().unwrap()]);
    f.write_project(&b, &SYNC_PROJECT.replace("\n[skills]\ndir = \".claude/skills\"\n", ""));
    let out = f.command_at(&b, &["compile"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    fs::create_dir_all(b.join(".claude/skills/fnox")).unwrap();
    fs::write(b.join(".claude/skills/fnox/SKILL.md"), "the user's\n").unwrap();
    assert_eq!(untracked_in(&b, ".claude/"), [".claude/skills/fnox/SKILL.md"]);
    // And in A, still ignored.
    assert_eq!(untracked_in(&app, ".claude/"), Vec::<String>::new());
}

#[test]
fn a_skills_dir_linked_into_another_checkout_leaves_that_checkouts_files_alone() {
    let f = Fixture::new(SYNC_PROJECT);
    let app = f.path("app");
    git_in(&app, &["init", "-q"]);
    f.json(&["install"]);
    let theirs = app.join(".config/mise/.gitignore");
    let original = fs::read_to_string(&theirs).unwrap();
    git_in(&app, &["add", "stack.toml", "stack.lock"]);
    git_in(&app, &["commit", "-qm", "stack"]);
    // Checkout B's skills dir is a link to A's generated provider directory.
    let b = f.path("b");
    git_in(&app, &["worktree", "add", "-q", b.to_str().unwrap()]);
    std::os::unix::fs::symlink(app.join(".config/mise"), b.join("linked-skills")).unwrap();
    fs::write(b.join("stack.toml"), SYNC_PROJECT.replace("dir = \".claude/skills\"", "dir = \"linked-skills\"")).unwrap();
    let out = f.command_at(&b, &["--json", "compile"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("symbolic link"), "an honest warning: {text}");
    assert_eq!(fs::read_to_string(&theirs).unwrap(), original, "A's generated .gitignore is untouched");
    assert_eq!(untracked_in(&app, ".config/"), Vec::<String>::new());
    // The same for a provider directory that is itself a link into A.
    let c = f.path("c");
    git_in(&app, &["worktree", "add", "-q", c.to_str().unwrap()]);
    fs::create_dir_all(c.join(".config")).unwrap();
    std::os::unix::fs::symlink(app.join(".config/mise"), c.join(".config/mise")).unwrap();
    fs::write(c.join("stack.toml"), SYNC_PROJECT.replace("\n[skills]\ndir = \".claude/skills\"\n", "")).unwrap();
    let _ = f.command_at(&c, &["--json", "compile"]).output().unwrap();
    assert_eq!(fs::read_to_string(&theirs).unwrap(), original, "A's generated .gitignore is untouched");
}

#[test]
fn a_skills_dir_that_is_the_provider_directory_gets_one_ignore_file_naming_both() {
    use std::os::unix::fs::MetadataExt;
    let project = |dir: &str| SYNC_PROJECT.replace("dir = \".claude/skills\"", &format!("dir = {dir:?}"));
    // Installed under each spelling, and a working install changed to the other spelling only.
    // `.Config/mise` is `.config/mise` where the file system ignores case (macOS's default).
    for (first, then) in [(".config/mise", None), (".Config/mise", None), (".config/mise", Some(".Config/mise"))] {
        let case = format!("{first} then {then:?}");
        let f = Fixture::new(&project(first));
        let app = f.path("app");
        git_in(&app, &["init", "-q"]);
        let v = f.json(&["install"]);
        assert_eq!(step(&v, "skills")["status"], "ok", "{case}: {v}");
        let mut dir = first;
        if let Some(alias) = then {
            // Where the file system tells case apart the alias is a directory of its own, which
            // only an install fills, as the second case shows.
            if !app.join(alias).exists() {
                continue;
            }
            fs::write(app.join("stack.toml"), project(alias)).unwrap();
            let v = f.json(&["compile"]);
            assert!(v["data"].get("warnings").is_none(), "{case}: {v}");
            dir = alias;
        }
        let one = fs::metadata(app.join(".config/mise")).unwrap().ino() == fs::metadata(app.join(dir)).unwrap().ino();
        assert_eq!(one, dir == ".config/mise" || app.join(".CONFIG").exists(), "{case}");
        // The links and their registry are where the skills dir names, and stack's file in that
        // physical directory names them along with the provider's files.
        let skills = app.join(dir);
        assert!(fs::symlink_metadata(skills.join("fnox")).unwrap().file_type().is_symlink(), "{case}");
        assert!(skills.join(".stack-skills.json").is_file(), "{case}");
        let text = fs::read_to_string(skills.join(".gitignore")).unwrap();
        let entries: &[&str] = if one { &["/conf.d/stack.toml", "/mise.lock", "/locks/", "/.stack-skills.json", "/fnox", "/mbx"] } else { &["/.stack-skills.json", "/fnox", "/mbx"] };
        for entry in entries {
            assert!(text.lines().any(|l| l == *entry), "{case}: {entry} missing: {text}");
        }
        assert_eq!(untracked_in(&app, ".config/"), Vec::<String>::new(), "{case}: {text}");
        assert_eq!(untracked_in(&app, ".Config/"), Vec::<String>::new(), "{case}: {text}");
        for command in ["compile", "install"] {
            let v = f.json(&[command]);
            assert_eq!(v["ok"], true, "{case}: {v}");
            assert!(!v.to_string().contains("invalid_path") && !v.to_string().contains("left"), "{case}: {command} warns: {v}");
            assert_eq!(fs::read_to_string(skills.join(".gitignore")).unwrap(), text, "{case}: a {command} publishes the same file");
        }
    }
}

#[test]
fn a_skills_dir_linked_to_the_provider_directory_keeps_the_file_there_as_it_is() {
    let project = |dir: &str| SYNC_PROJECT.replace("dir = \".claude/skills\"", &format!("dir = {dir:?}"));
    let f = Fixture::new(&project(".config/mise"));
    let app = f.path("app");
    git_in(&app, &["init", "-q"]);
    f.json(&["install"]);
    let ignore = app.join(".config/mise/.gitignore");
    let text = fs::read_to_string(&ignore).unwrap();
    assert!(text.lines().any(|l| l == "/fnox"), "{text}");
    // The same directory, now named through a link: refused, so the file there, with the skill
    // links' entries, is kept as the warning says rather than rewritten with the provider's alone.
    std::os::unix::fs::symlink(".config/mise", app.join("linked")).unwrap();
    fs::write(app.join("stack.toml"), project("linked")).unwrap();
    let v = f.json(&["compile"]);
    assert!(v.to_string().contains("symbolic link") && v.to_string().contains("left any ignore file there alone"), "{v}");
    assert_eq!(fs::read_to_string(&ignore).unwrap(), text);
    assert_eq!(untracked_in(&app, ".config/"), Vec::<String>::new());
}

fn an_unreadable_skills_registry_keeps_stacks_ignore_file_as_it_is(runtime: Runtime) {
    let f = Fixture::on(runtime, SYNC_PROJECT);
    let app = f.path("app");
    git_in(&app, &["init", "-q"]);
    f.json(&["install"]);
    let ignore = app.join(".claude/skills/.gitignore");
    let text = fs::read_to_string(&ignore).unwrap();
    let registry = app.join(".claude/skills/.stack-skills.json");
    let elsewhere = f.path("elsewhere.json");
    fs::copy(&registry, &elsewhere).unwrap();
    for (what, break_it) in [
        ("malformed", Box::new(|| fs::write(&registry, "{ not json").unwrap()) as Box<dyn Fn()>),
        ("link", Box::new(|| std::os::unix::fs::symlink(&elsewhere, &registry).unwrap())),
    ] {
        let _ = fs::remove_file(&registry);
        break_it();
        let out = f.command_at(&app, &["--json", "compile"]).output().unwrap();
        assert!(out.status.success(), "{what}: {}", String::from_utf8_lossy(&out.stderr));
        assert!(String::from_utf8_lossy(&out.stdout).contains("left as it is"), "{what}: a warning says why");
        assert_eq!(fs::read_to_string(&ignore).unwrap(), text, "{what}: stack's file is kept");
        assert_eq!(untracked_in(&app, ".claude/"), Vec::<String>::new(), "{what}");
    }
}

fn a_compile_stops_ignoring_a_generated_link_the_user_replaced(runtime: Runtime) {
    let f = Fixture::on(runtime, SYNC_PROJECT);
    let app = f.path("app");
    git_in(&app, &["init", "-q"]);
    f.json(&["install"]);
    let link = app.join(".claude/skills/fnox");
    assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
    assert_eq!(untracked_in(&app, ".claude/"), Vec::<String>::new());
    // A skill the user writes in its place: visible after a routine compile, no install needed.
    fs::remove_file(&link).unwrap();
    fs::create_dir(&link).unwrap();
    fs::write(link.join("SKILL.md"), "the user's\n").unwrap();
    let out = f.command_at(&app, &["compile"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(untracked_in(&app, ".claude/"), [".claude/skills/fnox/SKILL.md"]);
    // A link of the user's own, pointing elsewhere: theirs too.
    fs::remove_dir_all(&link).unwrap();
    let theirs = f.path("theirs");
    fs::create_dir_all(&theirs).unwrap();
    std::os::unix::fs::symlink(&theirs, &link).unwrap();
    let out = f.command_at(&app, &["compile"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(untracked_in(&app, ".claude/"), [".claude/skills/fnox"]);
    // Removed: nothing left to name.
    fs::remove_file(&link).unwrap();
    f.command_at(&app, &["compile"]).output().unwrap();
    let ignore = fs::read_to_string(app.join(".claude/skills/.gitignore")).unwrap();
    assert!(!ignore.contains("/fnox"), "{ignore}");
}

fn a_skills_dir_written_with_dot_or_doubled_separators_is_ignored_where_the_links_are(runtime: Runtime) {
    for dir in ["./.claude/skills", ".claude//skills/", "./.claude/./skills"] {
        let f = Fixture::on(runtime, &SYNC_PROJECT.replace("dir = \".claude/skills\"", &format!("dir = {dir:?}")));
        let app = f.path("app");
        git_in(&app, &["init", "-q"]);
        f.json(&["install"]);
        assert!(app.join(".claude/skills/fnox").exists() && app.join(".claude/skills/.gitignore").exists(), "{dir}");
        assert_eq!(untracked_in(&app, ".claude/"), Vec::<String>::new(), "{dir}");
    }
}

fn skills_are_never_linked_into_stack_or_git_under_another_spelling(runtime: Runtime) {
    for (alias, reserved) in [(".Stack", ".stack"), (".GIT", ".git")] {
        // Whether the reserved directory came first or not.
        for existing in [false, true] {
            let f = Fixture::on(runtime, &SYNC_PROJECT.replace("dir = \".claude/skills\"", &format!("dir = \"{alias}/skills\"")));
            let app = f.path("app");
            fs::create_dir(app.join("Probe")).unwrap();
            let ignores_case = app.join("probe").exists();
            fs::remove_dir(app.join("Probe")).unwrap();
            if existing {
                fs::create_dir(app.join(reserved)).unwrap();
            }
            let v = f.json(&["install"]);
            let skills = &step(&v, "skills")["detail"];
            let case = format!("{alias}, {reserved} existing: {existing}: {v}");
            if ignores_case {
                assert_eq!(skills["warnings"][0]["code"], "invalid_path", "{case}");
                assert_eq!(skills["linked"], json!([]), "{case}");
                assert!(!app.join(reserved).join("skills").exists(), "{case}");
                assert_eq!(app.join(reserved).exists(), existing, "the refused directory is not left behind: {case}");
            } else {
                // Where case matters, the alias is a directory of its own.
                assert_eq!(names(&skills["linked"]), ["fnox", "mbx", "mbx-advanced"], "{case}");
                assert_eq!(app.join(reserved).exists(), existing, "{case}");
            }
        }
    }
}

fn up_succeeds_with_a_warning_when_skills_cannot_be_linked(runtime: Runtime) {
    let project = "[tools]\nfnox = \"1.39\"\n\n[skills]\ndir = \"agents/skills\"\n";
    let f = Fixture::on(runtime, project);
    // A provider that fails is the default path's alone; natively the release is installed.
    if !runtime.is_native() {
        f.touch("skills-fail");
        let v = f.json(&["up"]);
        let skills = step(&v, "skills");
        assert_eq!(skills["status"], "warning", "{v}");
        assert_eq!(skills["detail"]["warnings"][0]["code"], "skills_unavailable");
        assert!(v["data"]["warnings"][0].as_str().unwrap().starts_with("skills: skills_unavailable: "), "{v}");
        assert!(!f.path("app/agents").exists(), "nothing to link, nothing created");
        fs::remove_file(f.path("skills-fail")).unwrap();
    }

    // A malformed ownership record: nothing linked, nothing removed, the record untouched.
    fs::create_dir_all(f.path("app/agents/skills")).unwrap();
    fs::write(f.path("app/agents/skills/.stack-skills.json"), "{ not json").unwrap();
    let v = f.json(&["up"]);
    assert_eq!(step(&v, "skills")["detail"]["warnings"][0]["code"], "skills_failed", "{v}");
    assert_eq!(fs::read_to_string(f.path("app/agents/skills/.stack-skills.json")).unwrap(), "{ not json");
    assert!(fs::symlink_metadata(f.path("app/agents/skills/fnox")).is_err());

    // A link in the directory's ancestry pointing out of the project is refused.
    fs::remove_dir_all(f.path("app/agents")).unwrap();
    let outside = f.path("outside");
    fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, f.path("app/agents")).unwrap();
    let v = f.json(&["up"]);
    assert_eq!(step(&v, "skills")["detail"]["warnings"][0]["code"], "invalid_path", "{v}");
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
}

fn skills_dir_is_project_only_and_must_stay_inside_the_project(runtime: Runtime) {
    let f = Fixture::on(runtime, "[tools]\njq = \"1.7.1\"\n");
    for bad in ["/tmp/skills", "../skills", "a/../../b", ".stack/skills"] {
        f.write_project(&f.path("app"), &format!("[tools]\njq = \"1.7.1\"\n[skills]\ndir = {bad:?}\n"));
        let v = f.json(&["compile"]);
        assert_eq!(v["error"]["code"], "invalid_path", "{bad}: {v}");
    }
    fs::create_dir(f.path("bundle")).unwrap();
    fs::write(f.path("bundle/bundle.toml"), "[bundle]\nname = \"b\"\n[skills]\ndir = \"x\"\n").unwrap();
    f.write_project(&f.path("app"), "[[use]]\nbundle = \"path:../bundle\"\n");
    let v = f.json(&["compile"]);
    assert_eq!(v["error"]["code"], "bundle_invalid", "{v}");
    assert!(v["error"]["message"].as_str().unwrap().contains("skills"), "{v}");
}

fn names(list: &Value) -> Vec<&str> {
    list.as_array().unwrap().iter().map(|l| l["name"].as_str().unwrap()).collect()
}

#[test]
fn repeated_installs_keep_stacks_links_until_discovery_settles_then_prune() {
    let project = "[tools]\nfnox = \"1.39\"\nmbx = \"1.22.0\"\n\n[skills]\ndir = \".claude/skills\"\n";
    let f = Fixture::new(project);
    let v = f.json(&["install"]);
    assert_eq!(names(&step(&v, "skills")["detail"]["linked"]), ["fnox", "mbx", "mbx-advanced"], "{v}");
    let dir = f.path("app/.claude/skills");
    let record = fs::read(dir.join(".stack-skills.json")).unwrap();
    let links = || -> BTreeMap<String, PathBuf> {
        fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).filter(|p| p.is_symlink()).map(|p| (p.file_name().unwrap().to_string_lossy().into_owned(), fs::read_link(&p).unwrap())).collect()
    };
    let linked = links();
    assert_eq!(linked.len(), 3);
    let unchanged = |v: &Value, why: &str| {
        let detail = &step(v, "skills")["detail"];
        assert_eq!(names(&detail["preserved"]), ["fnox", "mbx", "mbx-advanced"], "{why}: {v}");
        assert!(detail["pruned"].as_array().unwrap().is_empty() && detail["kept"].as_array().unwrap().is_empty(), "{why}: {v}");
        assert_eq!(links(), linked, "{why}: links changed");
        assert_eq!(fs::read(dir.join(".stack-skills.json")).unwrap(), record, "{why}: the ownership record changed");
    };

    // The provider fails, twice: install still succeeds and removes nothing.
    f.touch("skills-fail");
    for _ in 0..2 {
        let v = f.json(&["install"]);
        assert_eq!(step(&v, "skills")["status"], "warning", "{v}");
        assert_eq!(step(&v, "skills")["detail"]["warnings"][0]["code"], "skills_unavailable");
        unchanged(&v, "provider failure");
    }
    fs::remove_file(f.path("skills-fail")).unwrap();

    // The provider hangs past its deadline: the same.
    f.touch("skills-hang");
    let v = f.json(&["install"]);
    assert!(step(&v, "skills")["detail"]["warnings"][0]["message"].as_str().unwrap().contains("did not answer"), "{v}");
    unchanged(&v, "provider timeout");
    let pid = fs::read_to_string(f.path("skills-hang-pid")).unwrap();
    assert!(!Command::new("kill").args(["-0", pid.trim()]).stderr(Stdio::null()).status().unwrap().success(), "the hanging query outlived its deadline");
    fs::remove_file(f.path("skills-hang")).unwrap();

    // mbx leaves the stack while the pinned fnox is not installed: whether fnox still ships the
    // skills behind these links is unknown, so none is removed yet.
    fs::write(f.path("app/stack.toml"), "[tools]\nfnox = \"1.39\"\n\n[skills]\ndir = \".claude/skills\"\n").unwrap();
    f.ok(&["compile"]);
    let ls = fs::read_to_string(f.path("ls.json")).unwrap();
    let mut missing: Value = serde_json::from_str(&ls).unwrap();
    for release in missing["fnox"].as_array_mut().unwrap() {
        release["installed"] = json!(false);
    }
    fs::write(f.path("ls.json"), missing.to_string()).unwrap();
    let v = f.json(&["install"]);
    let detail = &step(&v, "skills")["detail"];
    assert!(detail["preserved"][0]["reason"].as_str().unwrap().contains("fnox@1.39.0"), "{v}");
    unchanged(&v, "pinned release not installed");

    // Discovery answers for every pin again: stack's links to mbx's skills go, fnox's stays.
    fs::write(f.path("ls.json"), ls).unwrap();
    let v = f.json(&["install"]);
    let detail = &step(&v, "skills")["detail"];
    assert_eq!(step(&v, "skills")["status"], "ok", "{v}");
    assert_eq!(names(&detail["pruned"]), ["mbx", "mbx-advanced"], "{v}");
    assert!(detail["preserved"].as_array().unwrap().is_empty(), "{v}");
    assert_eq!(detail["unchanged"], json!(["fnox"]));
    assert_eq!(links().keys().collect::<Vec<_>>(), ["fnox"]);
    let registry: Value = serde_json::from_slice(&fs::read(dir.join(".stack-skills.json")).unwrap()).unwrap();
    assert_eq!(registry["links"].as_object().unwrap().keys().collect::<Vec<_>>(), ["fnox"]);
}

both_runtimes! {
    inspect_lists_the_skills_of_exactly_the_locked_releases,
    an_unlocked_checkout_never_asks_about_whatever_release_is_active,
    mcp_lists_and_returns_skills_but_never_the_providers,
    the_cli_prints_the_same_skill_stack_skill_returns,
    install_links_available_skills_into_the_configured_directory,
    skill_links_and_their_registry_are_excluded_from_git_but_a_users_own_skills_are_not,
    a_link_made_in_one_checkout_never_hides_the_same_path_in_another,
    an_unreadable_skills_registry_keeps_stacks_ignore_file_as_it_is,
    a_compile_stops_ignoring_a_generated_link_the_user_replaced,
    a_skills_dir_written_with_dot_or_doubled_separators_is_ignored_where_the_links_are,
    skills_are_never_linked_into_stack_or_git_under_another_spelling,
    up_succeeds_with_a_warning_when_skills_cannot_be_linked,
    skills_dir_is_project_only_and_must_stay_inside_the_project,
}
