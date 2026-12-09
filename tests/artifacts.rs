//! `stack compile`'s artifact lock policy: dropped pins and platforms, `[lock] artifacts =
//! "required"`, and older locks. The tests run in process from a version 4 lock the test writes,
//! so no request reaches the network.

use stack::error::StackError;
use stack::project::{Options, Report};
use stack::source::Mode;
use std::fs;
use std::path::PathBuf;
use tempfile::TempDir;
use toml::{Table, Value};

#[path = "support/native.rs"]
mod native;

struct Sandbox {
    tmp: TempDir,
}

impl Sandbox {
    fn new(stack_toml: &str) -> Self {
        let sb = Self { tmp: TempDir::new().unwrap() };
        fs::create_dir_all(sb.root()).unwrap();
        sb.write(stack_toml);
        sb
    }

    fn root(&self) -> PathBuf {
        self.tmp.path().join("app")
    }

    fn write(&self, stack_toml: &str) {
        fs::write(self.root().join("stack.toml"), stack_toml).unwrap();
    }

    fn compile(&self, mode: Mode) -> Result<Report, StackError> {
        self.run(mode, true)
    }

    fn run(&self, mode: Mode, write: bool) -> Result<Report, StackError> {
        let opts = Options {
            root: self.root(),
            mode,
            write,
            cache: self.tmp.path().join("cache"),
            state: self.tmp.path().join("state"),
            reassign_ports: false,
        };
        stack::project::compile_in(&opts, &self.tmp.path().join("data"))
    }

    /// stack.lock, byte for byte (absent as None).
    fn files(&self) -> Vec<Option<Vec<u8>>> {
        vec![fs::read(self.root().join("stack.lock")).ok()]
    }
}

#[test]
fn locked_operations_refuse_a_version_2_lock_as_outdated_under_any_policy_and_leave_it() {
    let sb = Sandbox::new("[tools]\njq = \"1.7\"\n");
    let v2 = "version = 2\n[[tool]]\nname = \"jq\"\nrequested = \"1.7\"\nresolved = \"1.7.1\"\nresolved_on = \"macos-aarch64\"\n";
    fs::write(sb.root().join("stack.lock"), v2).unwrap();
    // Stack installs from a version 4 lock alone: locked operations refuse an older one under
    // any policy, and leave it as it is. (Migrating it resolves the release again over the
    // network: runtime::compile::tests cover migration.)
    for toml in ["[tools]\njq = \"1.7\"\n", "[tools]\njq = \"1.7\"\n[lock]\nplatforms = [\"current\"]\nartifacts = \"required\"\n"] {
        sb.write(toml);
        let e = sb.compile(Mode::Frozen).unwrap_err();
        assert_eq!(e.code, "lock_outdated", "{toml}: {e:?}");
        assert!(e.message.contains("version 2"), "{e:?}");
    }
    assert_eq!(fs::read_to_string(sb.root().join("stack.lock")).unwrap(), v2);
}

#[test]
fn compile_reports_inspect_artifacts_without_a_lock_as_unresolved() {
    let sb = Sandbox::new("[tools]\njq = \"1.7.1\"\n");
    let report = sb.run(stack::project::inspect_mode(&sb.root()), false).unwrap();
    assert!(report.versions[0].artifacts.is_none(), "nothing is resolved by inspect without a lock");
    assert!(!sb.root().join("stack.lock").exists());
}

#[test]
fn only_the_project_sets_the_artifact_policy() {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("bundle.toml"), "[bundle]\nname = \"b\"\n[lock]\nartifacts = \"best-effort\"\n").unwrap();
    let e = stack::manifest::read_bundle(dir.path(), "path:b").unwrap_err();
    assert_eq!(e.code, "bundle_invalid");
    assert!(e.message.contains("lock"), "{e:?}");
    let sb = Sandbox::new("[tools]\njq = \"1.7.1\"\n[lock]\nplatforms = [\"macos-aarch64\"]\n");
    let e = sb.compile(Mode::UseLock).unwrap_err();
    assert_eq!(e.code, "manifest_invalid");
    assert_eq!(sb.files(), vec![None]);
}

// ---- Stack's own runtime ----------------------------------------------------------------------

/// A version 4 lock pinning `tools` over `platforms` (see `native::Sandbox::lock_covering`).
fn lock_covering(tools: &[native::Tool], platforms: &[&str], misses: &[(&str, &str)]) -> String {
    native::Sandbox::serving(tools.to_vec()).lock_covering(platforms, misses)
}

fn jq() -> native::Tool {
    native::Tool::catalog("jq", "1.7.1", native::Payload::raw("jq", "#!/bin/sh\n"))
}

fn fnox() -> native::Tool {
    native::Tool::catalog("fnox", "1.39.0", native::Payload::tar_gz("fnox", "#!/bin/sh\n"))
}

/// Preset service `service` running Stack's own build of `tool` (`postgres`, `valkey`) at
/// `version`, as requested, locked at the `usharma123/stack-binaries` asset the catalog checks.
fn stack_binary(service: &str, tool: &str, request: &str, version: &str) -> native::Tool {
    let platform = native::platform();
    let (tag, asset) = match tool {
        "postgres" => (format!("postgres-{version}"), format!("postgresql-{version}-{platform}.tar.gz")),
        _ => (format!("valkey-{version}"), format!("valkey-{version}-{platform}.tar.gz")),
    };
    let url = format!("https://github.com/usharma123/stack-binaries/releases/download/{tag}/{asset}");
    native::Tool::service(service, tool, version, native::Payload::tar_gz(tool, "#!/bin/sh\n")).requested(request).published(&url, 1)
}

/// This machine's platform and a default platform that is not it.
fn host_and_other() -> (String, String) {
    let host = native::platform();
    let other = native::default_platforms().iter().find(|p| **p != host).unwrap().to_string();
    (host, other)
}

impl Sandbox {
    fn write_lock(&self, text: &str) {
        fs::write(self.root().join("stack.lock"), text).unwrap();
    }

    /// The version 4 lock's rows of `key` (`tool` or `service`).
    fn rows(&self, key: &str) -> Vec<Table> {
        let lock: Table = fs::read_to_string(self.root().join("stack.lock")).unwrap().parse().unwrap();
        lock.get(key).and_then(Value::as_array).into_iter().flatten().map(|r| r.as_table().unwrap().clone()).collect()
    }
}

fn platforms_of(row: &Table) -> (Vec<&str>, Vec<&str>) {
    let listed = row["platforms"].as_array().unwrap().iter().map(|p| p.as_str().unwrap()).collect();
    let built = row.get("target").and_then(Value::as_array).into_iter().flatten().map(|t| t["platform"].as_str().unwrap()).collect();
    (listed, built)
}

#[test]
fn native_removed_pins_and_unlisted_platforms_are_dropped_from_the_lock_alone() {
    let (host, other) = host_and_other();
    let sb = Sandbox::new(&format!("[tools]\njq = \"1.7.1\"\nfnox = \"1.39.0\"\n[lock]\nplatforms = [\"{host}\", \"{other}\"]\n"));
    sb.write_lock(&lock_covering(&[jq(), fnox()], &[&host, &other], &[]));
    sb.compile(Mode::Frozen).unwrap();
    sb.write(&format!("[tools]\njq = \"1.7.1\"\n[lock]\nplatforms = [\"{host}\"]\n"));
    // Dropping a pin or a platform needs the lock alone.
    let report = sb.compile(Mode::UseLock).unwrap();
    assert!(report.lock_changed);
    let tools = sb.rows("tool");
    assert_eq!(tools.iter().map(|t| t["name"].as_str().unwrap()).collect::<Vec<_>>(), ["jq"]);
    assert_eq!(platforms_of(&tools[0]), (vec![host.as_str()], vec![host.as_str()]));
    sb.compile(Mode::Frozen).unwrap();
}

#[test]
fn native_required_coverage_fails_before_anything_is_written() {
    let (_, other) = host_and_other();
    let sb = Sandbox::new(&format!("[tools]\njq = \"1.7.1\"\n[services.cache]\npreset = \"redis\"\nversion = \"8\"\n[lock]\nplatforms = [\"{other}\"]\nartifacts = \"required\"\n"));
    sb.write_lock(&lock_covering(&[jq(), stack_binary("cache", "valkey", "8", "8.1.12")], &[&other], &[("jq", &other)]));
    let before = sb.files();
    let e = sb.compile(Mode::UseLock).unwrap_err();
    assert_eq!(e.code, "artifact_unlocked", "{e:?}");
    assert_eq!(e.details, [serde_json::json!({ "name": "jq", "version": "1.7.1", "platform": other, "state": "missing" })], "{e:?}");
    assert_eq!(sb.files(), before);
    // What has no build is not fixed by compiling again.
    let hint = e.hint.as_deref().unwrap();
    assert!(hint.contains("list fewer platforms") && !hint.contains("`stack compile`"), "{hint}");
    // A tool the native runtime cannot pin at all is refused before any policy applies.
    sb.write(&format!("[tools]\n\"npm:prettier\" = \"3.6.2\"\n[lock]\nplatforms = [\"{other}\"]\nartifacts = \"required\"\n"));
    assert_eq!(sb.compile(Mode::UseLock).unwrap_err().code, "tool_unsupported");
    assert_eq!(sb.files(), before);
}

#[test]
fn native_required_artifacts_under_the_default_platforms_cover_a_stack_with_a_service() {
    let stack = |platforms: &str| format!("[tools]\njq = \"1.7.1\"\nfnox = \"1.39.0\"\n[services.db]\npreset = \"postgres\"\nversion = \"17\"\n[lock]\n{platforms}artifacts = \"required\"\n");
    let tools = [jq(), fnox(), stack_binary("db", "postgres", "17", "17.12")];
    let sb = Sandbox::new(&stack(""));
    sb.write_lock(&lock_covering(&tools, native::default_platforms(), &[]));
    sb.compile(Mode::UseLock).unwrap();
    let mut defaults = native::default_platforms().to_vec();
    defaults.sort();
    for row in sb.rows("tool").iter().chain(&sb.rows("service")) {
        assert_eq!(platforms_of(row), (defaults.clone(), defaults.clone()), "every default platform built: {row:?}");
    }
    // Locked operations refuse a machine the default does not list (an Intel Mac).
    if native::default_platforms().contains(&native::platform().as_str()) {
        sb.compile(Mode::Frozen).unwrap();
    } else {
        let e = sb.compile(Mode::Frozen).unwrap_err();
        assert_eq!((e.code, e.details[0]["state"].as_str()), ("artifact_unlocked", Some("unlisted")));
    }
    // A tools-only project may still list Intel macOS itself.
    let intel = "platforms = [\"macos-arm64\", \"macos-x64\"]\n";
    sb.write(&format!("[tools]\njq = \"1.7.1\"\n[lock]\n{intel}artifacts = \"required\"\n"));
    sb.write_lock(&lock_covering(&[jq()], &["macos-arm64", "macos-x64"], &[]));
    sb.compile(Mode::UseLock).unwrap();
    // A stack that lists it fails on the tool without that build, and writes nothing.
    sb.write(&stack(intel));
    sb.write_lock(&lock_covering(&tools, &["macos-arm64", "macos-x64"], &[("fnox", "macos-x64")]));
    let before = sb.files();
    let e = sb.compile(Mode::UseLock).unwrap_err();
    assert_eq!(e.code, "artifact_unlocked");
    assert_eq!(e.details.iter().map(|d| (d["name"].as_str().unwrap(), d["platform"].as_str().unwrap())).collect::<Vec<_>>(), [("fnox", "macos-x64")]);
    assert_eq!(sb.files(), before);
}
