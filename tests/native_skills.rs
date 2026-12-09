#![cfg(unix)]
//! Agent skills on Stack's own runtime (`STACK_RUNTIME=native`): a tool whose lock target names
//! a `skills_dir` and carries a `skills` artifact is installed as one store entry, `inspect`
//! lists its skills from that entry, `stack skill` and MCP `stack_skill` read them, and
//! `install` and `up` link them into `[skills] dir`. Every command runs with failing provider
//! sentinels first on PATH, which log any run; no test may leave a log. Artifacts come
//! from a loopback HTTP fixture (`STACK_TEST_ARTIFACT_ORIGIN`) that counts what it serves; the
//! lock names `https://` URLs.

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use tempfile::TempDir;

/// The tripwire's stand-in for a provider: any run is logged and fails.
const SENTINEL: &str = "#!/bin/sh\nprintf '%s %s\\n' \"${0##*/}\" \"$*\" >> \"$NATIVE_SENTINEL_LOG\"\necho \"sentinel: ${0##*/} was run\" >&2\nexit 87\n";

/// The releases the fixture serves, and the skills each one's skills archive holds.
const RELEASES: [(&str, &[&str]); 2] = [("1.39.0", &["fnox", "fnox-extra"]), ("1.40.0", &["fnox"])];

/// The platform this machine's builds are locked under, and the names the generic artifact
/// template gives it.
fn host() -> (String, &'static str, &'static str) {
    let (os, go_os) = if cfg!(target_os = "macos") { ("macos", "darwin") } else { ("linux", "linux") };
    let (arch, go_arch) = if cfg!(target_arch = "aarch64") { ("arm64", "arm64") } else { ("x64", "amd64") };
    (format!("{os}-{arch}"), go_os, go_arch)
}

/// A `.tar.gz` of `(path, body)` files (`None`: a directory).
fn tar_gz(entries: &[(&str, Option<&str>)]) -> Vec<u8> {
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default()));
    for (path, body) in entries {
        let mut header = tar::Header::new_gnu();
        match body {
            None => {
                header.set_entry_type(tar::EntryType::Directory);
                header.set_mode(0o755);
                header.set_size(0);
                tar.append_data(&mut header, path, std::io::empty()).unwrap();
            }
            Some(body) => {
                header.set_mode(if path.starts_with("bin/") { 0o755 } else { 0o644 });
                header.set_size(body.len() as u64);
                tar.append_data(&mut header, path, body.as_bytes()).unwrap();
            }
        }
    }
    tar.into_inner().unwrap().finish().unwrap()
}

/// `bin/fnox`, which says it ran and at which release.
fn tool_archive(version: &str) -> Vec<u8> {
    tar_gz(&[("bin/", None), ("bin/fnox", Some(&format!("#!/bin/sh\necho \"fnox-ran {version} $*\"\n")))])
}

/// The text of skill `name` at `version`.
fn skill_text(name: &str, version: &str) -> String {
    format!("---\nname: {name}\n---\n# {name} at {version}\n")
}

/// The skills archive of `version`, packed as the skills mirror packs it: one top directory,
/// skills under `skills/`, provenance beside them (left out by `include`). Beside the skills,
/// a stray file and a directory with no `SKILL.md`, which are not skills.
fn skills_archive(version: &str, names: &[&str]) -> Vec<u8> {
    let top = format!("fnox-skills-{version}");
    let mut owned: Vec<(String, Option<String>)> = vec![
        (format!("{top}/"), None),
        (format!("{top}/BUILD-INFO.txt"), Some("built from fnox\n".into())),
        (format!("{top}/skills/"), None),
        (format!("{top}/skills/README.md"), Some("not a skill\n".into())),
        (format!("{top}/skills/notes/"), None),
        (format!("{top}/skills/notes/todo.txt"), Some("not a skill either\n".into())),
    ];
    for name in names {
        owned.push((format!("{top}/skills/{name}/"), None));
        owned.push((format!("{top}/skills/{name}/SKILL.md"), Some(skill_text(name, version))));
    }
    let entries: Vec<(&str, Option<&str>)> = owned.iter().map(|(p, b)| (p.as_str(), b.as_deref())).collect();
    tar_gz(&entries)
}

/// A loopback HTTP server for a few files, counting the requests it answers.
struct Server {
    port: u16,
    served: Arc<AtomicUsize>,
}

impl Server {
    fn start(files: BTreeMap<String, Vec<u8>>) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let served = Arc::new(AtomicUsize::new(0));
        let count = served.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                count.fetch_add(1, Ordering::SeqCst);
                let _ = answer(stream, &files);
            }
        });
        Server { port, served }
    }

    fn served(&self) -> usize {
        self.served.load(Ordering::SeqCst)
    }
}

fn answer(mut stream: TcpStream, files: &BTreeMap<String, Vec<u8>>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request = String::new();
    reader.read_line(&mut request)?;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" {
            break;
        }
    }
    let wanted = request.split_whitespace().nth(1).unwrap_or_default();
    if let Some(body) = files.get(wanted) {
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())?;
        stream.write_all(body)
    } else {
        stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
    }
}

/// The two archives of each release, by the path the server answers.
struct Archives {
    tool: BTreeMap<String, Vec<u8>>,
    skills: BTreeMap<String, Vec<u8>>,
}

impl Archives {
    fn new() -> Archives {
        let tool = RELEASES.iter().map(|(v, _)| (v.to_string(), tool_archive(v))).collect();
        let skills = RELEASES.iter().map(|(v, names)| (v.to_string(), skills_archive(v, names))).collect();
        Archives { tool, skills }
    }

    fn served(&self) -> BTreeMap<String, Vec<u8>> {
        let (_, go_os, go_arch) = host();
        let mut out = BTreeMap::new();
        for (v, body) in &self.tool {
            out.insert(format!("/fnox-{v}-{go_os}-{go_arch}.tar.gz"), body.clone());
        }
        for (v, body) in &self.skills {
            out.insert(format!("/skills/fnox-skills-{v}.tar.gz"), body.clone());
        }
        out
    }
}

struct Fixture {
    dir: TempDir,
    server: Server,
    archives: Archives,
}

impl Fixture {
    /// A checkout pinning `fnox` (a catalog tool) at `version` with a hand-written version 4
    /// lock whose target names `skills_dir = "skills"` and a `skills` artifact; `rest` is
    /// appended to stack.toml.
    fn new(version: &str, rest: &str) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().canonicalize().unwrap();
        for sub in ["bin", "app", "home", "state", "cache", "data"] {
            fs::create_dir_all(work.join(sub)).unwrap();
        }
        for name in ["mise", "pitchfork"] {
            let path = work.join("bin").join(name);
            fs::write(&path, SENTINEL).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let archives = Archives::new();
        let server = Server::start(archives.served());
        let fixture = Fixture { dir, server, archives };
        fixture.pin(version, rest);
        fixture
    }

    /// Pins `fnox` at `version` in stack.toml (with `rest`) and stack.lock.
    fn pin(&self, version: &str, rest: &str) {
        let (platform, _, _) = host();
        fs::write(self.app().join("stack.toml"), format!("[lock]\nplatforms = [\"{platform}\"]\n\n[tools]\nfnox = \"{version}\"\n\n{rest}")).unwrap();
        fs::write(self.app().join("stack.lock"), self.lock(version, None)).unwrap();
    }

    /// The version 4 lock pinning `fnox` at `version` (with `resolved` in its place when given).
    fn lock(&self, version: &str, resolved: Option<&str>) -> String {
        let (platform, go_os, go_arch) = host();
        let tool = &self.archives.tool[version];
        let skills = &self.archives.skills[version];
        let resolved = resolved.unwrap_or(version);
        format!(
            "# Generated by `stack compile`. Commit this file.\nversion = 4\n\n[[tool]]\nname = \"fnox\"\nkind = \"catalog\"\nrequested = \"{version}\"\nresolved = \"{resolved}\"\nplatforms = [\"{platform}\"]\n\n[[tool.target]]\nplatform = \"{platform}\"\nbin = [\"bin\"]\nskills_dir = \"skills\"\n\n  [[tool.target.artifact]]\n  role = \"main\"\n  url = \"https://fixture.invalid/fnox-{version}-{go_os}-{go_arch}.tar.gz\"\n  sha256 = \"{}\"\n  size = {}\n  format = \"tar.gz\"\n  strip = 0\n  checksum = \"upstream\"\n\n  [[tool.target.artifact]]\n  role = \"skills\"\n  url = \"https://fixture.invalid/skills/fnox-skills-{version}.tar.gz\"\n  sha256 = \"{}\"\n  size = {}\n  format = \"tar.gz\"\n  strip = 1\n  include = [\"skills\"]\n  checksum = \"upstream\"\n",
            sha256(tool),
            tool.len(),
            sha256(skills),
            skills.len(),
        )
    }

    fn work(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
    }

    fn app(&self) -> PathBuf {
        self.work().join("app")
    }

    fn command(&self, args: &[&str]) -> Command {
        let work = self.work();
        let mut command = Command::new(env!("CARGO_BIN_EXE_stack"));
        command
            .env_clear()
            .args(["-C", self.app().to_str().unwrap()])
            .args(args)
            .env("PATH", format!("{}:/usr/bin:/bin", work.join("bin").display()))
            .env("HOME", work.join("home"))
            .env("STACK_STATE_DIR", work.join("state"))
            .env("STACK_CACHE_DIR", work.join("cache"))
            .env("STACK_DATA_DIR", work.join("data"))
            .env("STACK_RUNTIME", "native")
            .env("STACK_TEST_ARTIFACT_ORIGIN", format!("http://127.0.0.1:{}", self.server.port))
            .env("NATIVE_SENTINEL_LOG", work.join("sentinel.log"));
        command
    }

    fn output(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> Value {
        let out = self.output(args);
        assert!(out.status.success(), "{args:?}: {} {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        json_of(&out)
    }

    /// The error of a `--json` command that failed.
    fn error(&self, args: &[&str]) -> Value {
        let out = self.output(args);
        assert!(!out.status.success(), "{args:?} succeeded: {}", String::from_utf8_lossy(&out.stdout));
        json_of(&out)["error"].clone()
    }

    /// One `stack mcp` session; each call's tool envelope, in order.
    fn mcp(&self, calls: &[(&str, Value)]) -> Vec<Value> {
        let mut input = json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{}}).to_string();
        input.push('\n');
        for (i, (name, args)) in calls.iter().enumerate() {
            let mut args = args.clone();
            args["dir"] = json!(self.app());
            input.push_str(&format!("{}\n", json!({"jsonrpc":"2.0","id":i + 1,"method":"tools/call","params":{"name":name,"arguments":args}})));
        }
        let mut child = self.command(&["mcp"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "MCP server failed: {}", String::from_utf8_lossy(&out.stderr));
        let responses: Vec<Value> = String::from_utf8_lossy(&out.stdout).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        (1..=calls.len()).map(|id| responses.iter().find(|r| r["id"] == id).unwrap()["result"]["structuredContent"].clone()).collect()
    }

    /// The store's `fnox` entries at `version`.
    fn entries(&self, version: &str) -> Vec<PathBuf> {
        let dir = self.work().join("data/store/fnox").join(version);
        let Ok(listed) = fs::read_dir(&dir) else { return Vec::new() };
        listed.flatten().map(|e| e.path()).filter(|p| !p.file_name().unwrap().to_string_lossy().starts_with('.')).collect()
    }

    /// The one `fnox` entry at `version`.
    fn entry(&self, version: &str) -> PathBuf {
        let entries = self.entries(version);
        assert_eq!(entries.len(), 1, "{entries:?}");
        entries[0].clone()
    }

    /// No provider ran.
    fn assert_untouched(&self) {
        let log = fs::read_to_string(self.work().join("sentinel.log")).unwrap_or_default();
        assert!(log.is_empty(), "a provider ran: {log}");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if self.app().join(".stack/session.json").exists() {
            let _ = self.command(&["down"]).output();
        }
        // Store entries are sealed read-only.
        walk(self.dir.path());
    }
}

fn walk(dir: &Path) {
    if !fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return;
    }
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o755));
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        walk(&entry.path());
    }
}

fn json_of(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {} {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// The `skills` rows of a compile or inspect envelope.
fn skills(envelope: &Value) -> Vec<Value> {
    envelope["data"]["skills"].as_array().unwrap_or_else(|| panic!("no skills: {envelope}")).clone()
}

/// The detail of step `name` of an `install` or `up` envelope.
fn step(envelope: &Value, name: &str) -> Value {
    let steps = envelope["data"]["steps"].as_array().unwrap_or_else(|| panic!("no steps: {envelope}"));
    let found = steps.iter().find(|s| s["step"] == name).unwrap_or_else(|| panic!("no {name} step: {envelope}"));
    assert_eq!(found["status"], "ok", "{envelope}");
    found["detail"].clone()
}

/// The names of the entries of a sync report list (`linked`, `pruned`: objects; `unchanged`:
/// names).
fn names(list: &Value) -> Vec<String> {
    list.as_array().unwrap().iter().map(|v| v["name"].as_str().or(v.as_str()).unwrap().to_string()).collect()
}

/// `git init` in `dir`, so the skills directory's `.gitignore` is kept.
fn git_init(dir: &Path) {
    let out = Command::new("git").arg("-C").arg(dir).args(["-c", "init.defaultBranch=main", "init", "-q"]).env("HOME", dir).output().unwrap();
    assert!(out.status.success(), "git init: {}", String::from_utf8_lossy(&out.stderr));
}

const SKILLS_DIR: &str = "[skills]\ndir = \".claude/skills\"\n";

#[test]
fn inspect_finds_the_entry_install_made_under_a_test_origin() {
    // Downloads go to the loopback origin, but the entry is keyed by the lock's URLs, so
    // listing skills (a lookup from the lock alone) finds what install made.
    let f = Fixture::new("1.39.0", "");
    let before = skills(&f.ok(&["--json", "inspect"]));
    assert_eq!(before.len(), 1, "{before:?}");
    assert_eq!(before[0]["status"], "not_installed", "{before:?}");
    f.ok(&["--json", "install"]);
    assert_eq!(f.server.served(), 2, "one download per artifact");
    let entry = f.entry("1.39.0");
    assert!(entry.join("skills/fnox/SKILL.md").is_file() && !entry.join("BUILD-INFO.txt").exists(), "{entry:?}");
    let after = skills(&f.ok(&["--json", "inspect"]));
    assert!(after.iter().all(|s| s["status"] != "not_installed" && s["status"] != "unavailable"), "{after:?}");
    f.assert_untouched();
}

#[test]
fn a_lock_whose_resolved_release_is_not_a_store_name_is_lock_invalid_on_both_routes() {
    let f = Fixture::new("1.39.0", "");
    fs::write(f.app().join("stack.lock"), f.lock("1.39.0", Some("{{ exec(command='id') }}"))).unwrap();
    let cli = f.error(&["--json", "inspect"]);
    let [mcp]: [Value; 1] = f.mcp(&[("stack_inspect", json!({}))]).try_into().unwrap();
    assert_eq!(cli, mcp["error"], "CLI and MCP disagree");
    assert_eq!(cli["code"], "lock_invalid", "{cli}");
    assert!(cli["message"].as_str().unwrap().contains("is not a plain release name"), "{cli}");
    let install = f.error(&["--json", "install"]);
    assert_eq!(install["code"], "lock_invalid", "{install}");
    assert_eq!(f.server.served(), 0);
    f.assert_untouched();
}

#[test]
fn install_links_the_skills_of_the_store_entry_and_skill_reads_them_on_both_routes() {
    let f = Fixture::new("1.39.0", SKILLS_DIR);
    git_init(&f.app());
    let installed = f.ok(&["--json", "install"]);
    let entry = f.entry("1.39.0").canonicalize().unwrap();
    let sync = step(&installed, "skills");
    assert_eq!(names(&sync["linked"]), ["fnox", "fnox-extra"], "{sync}");
    assert!(installed["data"]["warnings"].as_array().is_none_or(Vec::is_empty), "{installed}");
    let links = f.app().join(".claude/skills");
    for name in ["fnox", "fnox-extra"] {
        assert_eq!(fs::read_link(links.join(name)).unwrap(), entry.join("skills").join(name), "{name}");
        assert_eq!(fs::read_to_string(links.join(name).join("SKILL.md")).unwrap(), skill_text(name, "1.39.0"));
    }
    // A stray file and a directory without SKILL.md are not skills.
    assert!(fs::symlink_metadata(links.join("README.md")).is_err() && fs::symlink_metadata(links.join("notes")).is_err());
    let ignore = fs::read_to_string(links.join(".gitignore")).unwrap();
    assert!(ignore.contains("\n/fnox\n") && ignore.contains("\n/fnox-extra\n") && ignore.contains("\n/.stack-skills.json\n"), "{ignore}");

    // Inspect lists them from the entry, as available, on both routes.
    let cli = f.ok(&["--json", "inspect"]);
    let [mcp]: [Value; 1] = f.mcp(&[("stack_inspect", json!({}))]).try_into().unwrap();
    assert_eq!(cli["data"]["skills"], mcp["data"]["skills"], "CLI and MCP disagree");
    let rows = skills(&cli);
    let listed: Vec<(&str, &str)> = rows.iter().map(|s| (s["name"].as_str().unwrap(), s["status"].as_str().unwrap())).collect();
    assert_eq!(listed, [("fnox", "available"), ("fnox-extra", "available")], "{rows:?}");
    assert_eq!(rows[0]["directory"], json!(entry.join("skills/fnox")), "{rows:?}");
    assert_eq!(rows[0]["entrypoint"], json!(entry.join("skills/fnox/SKILL.md")), "{rows:?}");

    // `stack skill` and `stack_skill` return the same payload.
    let cli = f.ok(&["--json", "skill", "fnox", "--name", "fnox"]);
    let [mcp, several, missing]: [Value; 3] = f
        .mcp(&[
            ("stack_skill", json!({ "tool": "fnox", "name": "fnox" })),
            ("stack_skill", json!({ "tool": "fnox" })),
            ("stack_skill", json!({ "tool": "fnox", "name": "notes" })),
        ])
        .try_into()
        .unwrap();
    assert_eq!(cli["data"], mcp["data"], "CLI and MCP disagree");
    assert_eq!(cli["data"]["text"], skill_text("fnox", "1.39.0"), "{cli}");
    assert_eq!((cli["data"]["version"].as_str(), cli["data"]["entrypoint"].clone()), (Some("1.39.0"), json!(entry.join("skills/fnox/SKILL.md"))));
    // Two skills and no name: the caller must choose; a name that is not a skill is not found.
    assert_eq!(f.error(&["--json", "skill", "fnox"]), several["error"], "CLI and MCP disagree");
    assert_eq!(several["error"]["code"], "usage", "{several}");
    assert_eq!(f.error(&["--json", "skill", "fnox", "--name", "notes"]), missing["error"], "CLI and MCP disagree");
    assert_eq!(missing["error"]["code"], "skill_not_found", "{missing}");
    assert_eq!(f.server.served(), 2, "listing and reading download nothing");
    f.assert_untouched();
}

#[test]
fn a_repeated_install_changes_nothing_and_a_new_pin_relinks_and_prunes() {
    let f = Fixture::new("1.39.0", SKILLS_DIR);
    git_init(&f.app());
    f.ok(&["--json", "install"]);
    let links = f.app().join(".claude/skills");
    let record = fs::read(links.join(".stack-skills.json")).unwrap();
    let ignore = fs::read(links.join(".gitignore")).unwrap();

    // Again: every link is in place, and nothing is rewritten or downloaded.
    let [again]: [Value; 1] = f.mcp(&[("stack_install", json!({}))]).try_into().unwrap();
    let sync = step(&again, "skills");
    assert_eq!(names(&sync["unchanged"]), ["fnox", "fnox-extra"], "{sync}");
    assert!(sync["linked"].as_array().unwrap().is_empty() && sync["pruned"].as_array().unwrap().is_empty(), "{sync}");
    assert_eq!(fs::read(links.join(".stack-skills.json")).unwrap(), record);
    assert_eq!(fs::read(links.join(".gitignore")).unwrap(), ignore);
    assert_eq!(f.server.served(), 2);

    // A new pin whose release drops a skill: the kept one follows the new entry, the other goes.
    f.pin("1.40.0", SKILLS_DIR);
    let before = skills(&f.ok(&["--json", "inspect"]));
    assert_eq!(before[0]["status"], "not_installed", "{before:?}");
    let moved = f.ok(&["--json", "install"]);
    let sync = step(&moved, "skills");
    assert_eq!(names(&sync["linked"]), ["fnox"], "{sync}");
    assert_eq!(names(&sync["pruned"]), ["fnox-extra"], "{sync}");
    let entry = f.entry("1.40.0").canonicalize().unwrap();
    assert_eq!(fs::read_link(links.join("fnox")).unwrap(), entry.join("skills/fnox"));
    assert_eq!(fs::read_to_string(links.join("fnox/SKILL.md")).unwrap(), skill_text("fnox", "1.40.0"));
    assert!(fs::symlink_metadata(links.join("fnox-extra")).is_err());
    let record: Value = serde_json::from_slice(&fs::read(links.join(".stack-skills.json")).unwrap()).unwrap();
    assert_eq!(record["links"], json!({ "fnox": entry.join("skills/fnox") }), "{record}");
    let ignore = fs::read_to_string(links.join(".gitignore")).unwrap();
    assert!(ignore.contains("\n/fnox\n") && !ignore.contains("fnox-extra"), "{ignore}");
    assert_eq!(f.server.served(), 4);

    // Without [skills], nothing is synced and nothing is removed.
    f.pin("1.40.0", "");
    let plain = f.ok(&["--json", "install"]);
    assert!(plain["data"]["steps"].as_array().unwrap().iter().all(|s| s["step"] != "skills"), "{plain}");
    assert!(fs::read_link(links.join("fnox")).is_ok());
    f.assert_untouched();
}

#[test]
fn up_links_the_skills_of_the_store_entry() {
    let f = Fixture::new("1.39.0", SKILLS_DIR);
    let up = f.ok(&["--json", "up"]);
    let sync = step(&up, "skills");
    assert_eq!(names(&sync["linked"]), ["fnox", "fnox-extra"], "{sync}");
    let entry = f.entry("1.39.0").canonicalize().unwrap();
    assert_eq!(fs::read_link(f.app().join(".claude/skills/fnox")).unwrap(), entry.join("skills/fnox"));
    f.assert_untouched();
}
