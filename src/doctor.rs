//! `stack doctor`: check what Stack relies on before the first `up` fails on it.

use crate::cow::ProbeDir;
use crate::error::{Result, StackError};
use crate::project::{Ctx, Report};
use crate::runtime::{compile::host_key, store};
use serde::Serialize;
use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

mod security;
pub use security::{Capability, CapabilityDetails, Enforcement, Security, State};

#[derive(Debug, Serialize)]
pub struct Check {
    pub name: &'static str,
    pub ok: bool,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<Cow<'static, str>>,
    /// The `storage` check's findings.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage: Option<Storage>,
    /// Host observations only. An ok check means the report was produced.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub security: Option<Security>,
}

impl Check {
    fn new(name: &'static str, ok: bool, detail: impl Into<String>, hint: Option<&'static str>) -> Self {
        Self { name, ok, detail: detail.into(), hint: hint.map(Cow::from), storage: None, security: None }
    }
}

/// Return all checks, also on failure.
pub fn run(ctx: &Ctx) -> Result<Vec<Check>> {
    let Ctx { root, state, .. } = ctx;
    let mut checks = vec![
        tool("git", "git", &["--version"], "install git; it fetches git+ bundles"),
        tool("tar", "tar", &["--version"], "install tar; it extracts git bundles"),
    ];
    let (write_check, opened) = writable(state);
    checks.extend([write_check, storage(root, state, &opened), security::probe().check(), stack_release(root)]);
    if root.join(crate::manifest::PROJECT_FILE).exists() {
        let compiled = ctx.preview();
        if let Ok(r) = &compiled {
            for detail in crate::init::conflicts(root, r) {
                checks.push(Check::new("compatibility", false, detail, Some("make stack.toml and the file the detail names agree, then run `stack compile`")));
            }
            let store = store::Store::open(r.store.clone());
            let secrets = crate::secrets::doctor(ctx, r, &store);
            checks.extend(store_checks(r, &store, matches!(secrets, Some(("fnox", _)))));
            if let Some((name, f)) = secrets {
                let hint = f.hint.or_else(|| (!f.ok && name == "fnox").then_some("run `fnox env --json --describe` in the project to see fnox's own message; stack never shows it"));
                checks.push(Check::new(name, f.ok, f.detail, hint));
            }
        }
        checks.push(match compiled {
            Ok(r) => {
                let stale = if r.lock_changed { "; stack.lock needs `stack compile`" } else { "" };
                Check::new("project", true, format!("{} bundle(s), {} service(s){stale}", r.bundles.len(), r.stack.services.len()), None)
            }
            Err(e) => Check { hint: e.effective_hint().map(|hint| hint.to_string().into()), ..Check::new("project", false, format!("{}: {}", e.code, e.message), None) },
        });
    }
    let failed = checks.iter().filter(|c| !c.ok).count();
    if failed == 0 {
        return Ok(checks);
    }
    Err(StackError::new("doctor_failed", format!("{failed} check(s) failed"))
        .details(checks.iter().map(|c| serde_json::to_value(c).expect("check serializes")).collect()))
}

/// Verify every distinct entry. Only skip the fnox tool when it already got a
/// full check for secret resolution. A service named fnox is still checked here.
fn store_checks(report: &Report, store: &store::Store, checked_fnox: bool) -> Vec<Check> {
    let Some(lock) = &report.native_lock else { return Vec::new() };
    let check = |ok, detail: String, hint| Check::new("store", ok, detail, hint);
    let tools = lock.tools.iter().filter(|p| !checked_fnox || p.name != crate::secrets::FNOX);
    let mut seen = HashSet::new();
    let mut checks = Vec::new();
    for pin in tools.chain(&lock.services).filter(|p| !p.is_local()) {
        let platform = host_key(pin, &report.host);
        let tool = pin.tool.as_deref().unwrap_or(&pin.name);
        let version = &pin.resolved;
        let Some(target) = pin.target(&platform) else {
            checks.push(check(
                false,
                format!("{tool} {version} has no build for this machine ({platform})"),
                Some("pin a release that builds for this machine and run `stack compile`"),
            ));
            continue;
        };
        let request = store::request_for(pin, target);
        if !seen.insert(store::key(&request)) {
            continue;
        }
        checks.push(match store.verify(&request) {
            Ok(Some(_)) => check(true, format!("{tool} {version} matches its store manifest"), None),
            Ok(None) => check(true, format!("{tool} {version} is pinned but not installed. Run `stack install` to install it"), None),
            Err(e) => {
                let hint = if e.code == "artifact_mismatch" {
                    Some("inspect the path, move the damaged entry aside and run `stack install`")
                } else {
                    e.info().map(|info| info.hint)
                };
                check(false, e.message, hint)
            }
        });
    }
    checks
}

fn tool(name: &'static str, program: &str, args: &[&str], hint: &'static str) -> Check {
    let out = Command::new(program).args(args).stdin(Stdio::null()).output();
    match out {
        Ok(o) if o.status.success() => Check::new(name, true, String::from_utf8_lossy(&o.stdout).lines().next().unwrap_or_default().trim(), None),
        Ok(o) => Check::new(name, false, format!("`{program} {}` exited with {}", args.join(" "), o.status), Some(hint)),
        Err(e) => Check::new(name, false, format!("cannot run {program}: {e}"), Some(hint)),
    }
}

/// This Stack's release and binary, and anything that disagrees with it: another `stack` first
/// on PATH (which agents, hooks and `stack mcp` registrations run), or a stack.lock another
/// release last wrote. A notice, not a failure: running a build by its path is legitimate.
fn stack_release(root: &Path) -> Check {
    let me = std::env::current_exe().ok().and_then(|p| p.canonicalize().ok());
    let mut notes = vec![format!("{} at {}", crate::lock::writer(), me.as_ref().map_or("?".into(), |p| p.display().to_string()))];
    let on_path = std::env::var("PATH").ok().and_then(|path| crate::session::which_in(Some(&path), "stack")).and_then(|p| p.canonicalize().ok());
    match on_path {
        Some(found) if !same_install(&found, me.as_deref()) => {
            let mut command = Command::new(&found);
            command.arg("--version");
            let version = crate::process::capture(&mut command, std::time::Duration::from_secs(5), 4096)
                .ok()
                .map(|o| o.stdout.trim().to_string())
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| "an unknown release".into());
            notes.push(format!("warning: `stack` on PATH is {} ({version}), not this one", found.display()));
        }
        Some(_) => {}
        None => notes.push("warning: no `stack` on PATH; hooks and MCP clients that run `stack` will not find this one".into()),
    }
    if let Some(other) = written_by(root).filter(|w| *w != crate::lock::writer()) {
        notes.push(format!("note: stack.lock was last written by {other}"));
    }
    let warned = notes.iter().any(|n| n.starts_with("warning:") || n.starts_with("note:"));
    let hint = "run the same Stack everywhere: put it first on PATH, or register MCP and hooks with its full path";
    Check::new("stack", true, notes.join("; "), warned.then_some(hint))
}

/// The release that last wrote stack.lock, whatever the lock's version (Stack's own runtime
/// reads version 4 and earlier ones alike): `written_by` as a string, if the file is TOML text
/// that has one.
fn written_by(root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(root.join(crate::lock::LOCK_FILE)).ok()?;
    let table: toml::Table = toml::from_str(&text).ok()?;
    table.get("written_by")?.as_str().map(str::to_string)
}

/// Whether `on_path` launches `me`: either the exact same path, or the npm package wrapper
/// `<pkg>/bin/stack` launching `<pkg>/binaries/<platform>/stack` in the same package.
fn same_install(on_path: &Path, me: Option<&Path>) -> bool {
    let Some(me) = me else { return false };
    if on_path == me {
        return true;
    }
    if !matches!(on_path.file_name().and_then(|n| n.to_str()), Some("stack" | "stack.cjs")) {
        return false;
    }
    let Some(bin_dir) = on_path.parent() else { return false };
    if bin_dir.file_name().and_then(|n| n.to_str()) != Some("bin") {
        return false;
    }
    let Some(pkg_root) = bin_dir.parent() else { return false };
    let Ok(rel) = me.strip_prefix(pkg_root) else { return false };
    let parts: Vec<_> = rel.components().map(|c| c.as_os_str().to_str()).collect();
    matches!(
        parts.as_slice(),
        [
            Some("binaries"),
            Some("darwin-x64" | "darwin-arm64" | "linux-x64" | "linux-arm64"),
            Some("stack")
        ]
    )
}

/// Keep the state directory open for the storage check, even when it is read-only.
fn writable(state: &Path) -> (Check, std::io::Result<ProbeDir>) {
    let opened = std::fs::create_dir_all(state).and_then(|()| ProbeDir::open(state));
    let probe = match &opened {
        Ok(dir) => dir.writable().map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    let check = match probe {
        Ok(()) => Check::new("state_dir", true, state.display().to_string(), None),
        Err(e) => Check::new("state_dir", false, format!("{}: {e}", state.display()), Some("set STACK_STATE_DIR to a writable directory")),
    };
    (check, opened)
}

/// What the `storage` check found.
#[derive(Debug, PartialEq, Serialize)]
pub struct Storage {
    /// Whether `probed` clones files copy-on-write: `yes`, `no` or `unknown`.
    pub cow: &'static str,
    /// How it clones (`clonefile` or `reflink`), when it does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clone: Option<&'static str>,
    /// The directory probed: this project's snapshot store, or the nearest directory inside the
    /// state directory it will be made in. Text for display: a path that is not UTF-8 is shown with
    /// replacement characters.
    pub probed: String,
    /// This checkout's data directories on another volume than the snapshot store.
    pub cross_volume: Vec<CrossVolume>,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct CrossVolume {
    pub service: String,
    /// For display, as `probed` is.
    pub data_dir: String,
}

/// Check clone support at the snapshot store and compare its device with each
/// recorded data directory. This check is advisory, including on a probe error.
fn storage(root: &Path, state: &Path, opened: &std::io::Result<ProbeDir>) -> Check {
    let canonical = root.canonicalize().ok();
    let dirs: Vec<(String, PathBuf, Option<u64>)> = crate::datadirs::entries(state)
        .unwrap_or_default()
        .into_iter()
        .filter(|e| e.project == root || Some(&e.project) == canonical.as_ref())
        .map(|e| {
            let dir = e.location.unwrap_or(e.dir);
            let dev = device(&dir);
            (e.service, dir, dev)
        })
        .collect();
    let store = crate::snapshot::store_dir(state, root);
    let probed = store.ancestors()
        .take_while(|p| p.starts_with(state))
        .find(|p| !p.symlink_metadata().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound))
        .unwrap_or(&store);
    let result = match opened {
        Ok(dir) => dir.probe_inside(probed).map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    match result {
        Ok((support, dev)) => storage_check(probed, support, Some(dev), &dirs),
        Err(why) => storage_check(probed, crate::cow::Support::Unknown(why), None, &dirs),
    }
}

fn device(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| m.dev())
}

/// `probed` is the snapshot store, or the directory it will be made in.
fn storage_check(probed: &Path, support: crate::cow::Support, store_dev: Option<u64>, dirs: &[(String, PathBuf, Option<u64>)]) -> Check {
    use crate::cow::Support;
    let (cow, clone, mut notes) = match support {
        Support::Yes(how) => ("yes", Some(how), vec![format!("snapshot store {} supports copy-on-write cloning ({how})", probed.display())]),
        Support::No(why) => ("no", None, vec![format!("warning: snapshot store {} cannot clone copy-on-write ({why}); snapshots there use file copies", probed.display())]),
        Support::Unknown(why) => ("unknown", None, vec![format!("copy-on-write at snapshot store {} unknown: {why}", probed.display())]),
    };
    let cross_volume: Vec<CrossVolume> = dirs
        .iter()
        .filter(|(_, _, dev)| store_dev.is_some() && dev.is_some() && *dev != store_dev)
        .map(|(service, dir, _)| CrossVolume { service: service.clone(), data_dir: dir.display().to_string() })
        .collect();
    for c in &cross_volume {
        notes.push(format!("warning: {}'s data at {} is on another volume than the snapshot store; its snapshots use file copies", c.service, c.data_dir));
    }
    let warned = cow == "no" || !cross_volume.is_empty();
    let hint = "keep STACK_STATE_DIR and service data on one volume that clones (APFS, Btrfs, or XFS with reflink=1) so snapshots clone instead of copying";
    let storage = Some(Storage { cow, clone, probed: probed.display().to_string(), cross_volume });
    Check { storage, ..Check::new("storage", true, notes.join("; "), warned.then_some(hint)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn storage(root: &Path, state: &Path) -> Check {
        super::storage(root, state, &ProbeDir::open(state))
    }

    #[test]
    fn the_lock_writer_is_read_whatever_the_lock_version() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(written_by(dir.path()), None, "no lock");
        let lock = dir.path().join(crate::lock::LOCK_FILE);
        for version in [3, 4, 99] {
            std::fs::write(&lock, format!("version = {version}\nwritten_by = \"stack 0.0.9\"\n")).unwrap();
            assert_eq!(written_by(dir.path()).as_deref(), Some("stack 0.0.9"), "version {version}");
        }
        std::fs::write(&lock, "version = 4\n").unwrap();
        assert_eq!(written_by(dir.path()), None, "no writer");
        std::fs::write(&lock, "version = 4\nwritten_by = 9\nthis is not toml").unwrap();
        assert_eq!(written_by(dir.path()), None, "not TOML");
    }

    #[test]
    fn every_failing_check_has_a_hint() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("app");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("compose.yaml"), "services:\n  db:\n    image: postgres:16\n").unwrap();
        let ctx = Ctx { root: root.clone(), cache: dir.path().join("c"), state: dir.path().join("s"), data: dir.path().join("d") };
        for (manifest, name) in [("[services.db]\npreset = 'postgres'\nversion = '17'\n", "compatibility"), ("[tols]\n", "project")] {
            std::fs::write(root.join("stack.toml"), manifest).unwrap();
            let details = run(&ctx).unwrap_err().details;
            let failing: Vec<_> = details.iter().filter(|d| d["ok"] == false).collect();
            assert!(failing.len() == 1 && failing[0]["name"] == name && failing[0]["hint"].is_string(), "{details:?}");
        }
    }

    #[test]
    fn npm_wrapper_matches_its_packaged_binary_only() {
        let pkg = Path::new("/opt/homebrew/lib/node_modules/@ushawarma/stack");
        let wrapper = pkg.join("bin/stack");
        let packaged = pkg.join("binaries/darwin-arm64/stack");
        let other = Path::new("/Users/dev/stack/target/release/stack");
        let other_pkg = Path::new("/tmp/other/binaries/darwin-arm64/stack");

        assert!(same_install(&packaged, Some(&packaged)));
        assert!(same_install(&wrapper, Some(&packaged)));
        assert!(same_install(&pkg.join("bin/stack.cjs"), Some(&packaged)));
        assert!(!same_install(&wrapper, Some(other)));
        assert!(!same_install(&wrapper, Some(other_pkg)));
        assert!(!same_install(&wrapper, None));
    }

    #[test]
    fn storage_is_advisory_and_names_each_outcome() {
        use crate::cow::Support;
        let state = Path::new("/state");
        let yes = storage_check(state, Support::Yes("reflink"), Some(1), &[]);
        assert!(yes.ok && yes.hint.is_none(), "{yes:?}");
        assert_eq!(yes.storage, Some(Storage { cow: "yes", clone: Some("reflink"), probed: "/state".into(), cross_volume: vec![] }));

        let no = storage_check(state, Support::No("refused".into()), Some(1), &[]);
        assert!(no.ok && no.hint.is_some() && no.detail.starts_with("warning:"), "{no:?}");
        assert_eq!(no.storage.as_ref().unwrap().cow, "no");

        let unknown = storage_check(state, Support::Unknown("read-only".into()), None, &[]);
        assert!(unknown.ok && unknown.hint.is_none(), "{unknown:?}");
        assert_eq!(unknown.storage.as_ref().unwrap().cow, "unknown");
        assert_eq!(serde_json::to_value(&unknown).unwrap()["storage"], serde_json::json!({ "cow": "unknown", "probed": "/state", "cross_volume": [] }));
    }

    #[test]
    fn data_on_another_volume_than_the_store_is_flagged() {
        use crate::cow::Support;
        let dirs = vec![
            ("db".to_string(), PathBuf::from("/same/db"), Some(1)),
            ("cache".to_string(), PathBuf::from("/other/cache"), Some(2)),
            ("gone".to_string(), PathBuf::from("/gone"), None),
        ];
        let c = storage_check(Path::new("/state"), Support::Yes("clonefile"), Some(1), &dirs);
        assert!(c.ok && c.hint.is_some(), "{c:?}");
        assert_eq!(c.storage.unwrap().cross_volume, vec![CrossVolume { service: "cache".into(), data_dir: "/other/cache".into() }]);
        assert!(c.detail.contains("cache's data at /other/cache is on another volume"), "{}", c.detail);
        let unread = storage_check(Path::new("/state"), Support::Yes("clonefile"), None, &dirs);
        assert!(unread.storage.unwrap().cross_volume.is_empty());
    }

    #[test]
    fn the_storage_check_tolerates_a_missing_state_directory() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        let c = storage(dir.path(), &missing);
        assert!(c.ok, "{c:?}");
        assert_eq!(c.storage.unwrap().cow, "unknown");
        assert!(!missing.exists(), "nothing is created");
    }

    #[test]
    fn the_storage_check_probes_the_store_or_the_nearest_directory_it_will_be_made_in() {
        let dir = tempfile::tempdir().unwrap();
        let (root, state) = (dir.path().join("project"), dir.path().join("state"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        let probed = || storage(&root, &state).storage.unwrap().probed;
        assert_eq!(probed(), state.display().to_string(), "no store yet: the state directory");
        let store = crate::snapshot::store_dir(&state, &root);
        std::fs::create_dir_all(&store).unwrap();
        assert_eq!(probed(), store.display().to_string());
        assert_eq!(std::fs::read_dir(&store).unwrap().count(), 0, "the probe cleaned up");
    }

    #[test]
    fn a_store_linked_out_of_the_state_directory_is_not_probed() {
        let dir = tempfile::tempdir().unwrap();
        let (root, state, outside) = (dir.path().join("project"), dir.path().join("state"), dir.path().join("outside"));
        for d in [&root, &state, &outside] {
            std::fs::create_dir_all(d).unwrap();
        }
        let store = crate::snapshot::store_dir(&state, &root);
        let link = store.ancestors().find(|p| p.parent() == Some(state.as_path())).unwrap();
        std::os::unix::fs::symlink(&outside, link).unwrap();
        std::fs::set_permissions(&outside, std::os::unix::fs::PermissionsExt::from_mode(0o500)).unwrap();
        let c = storage(&root, &state);
        std::fs::set_permissions(&outside, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        let found = c.storage.as_ref().unwrap();
        assert!(c.ok && found.cow == "unknown" && found.probed == link.display().to_string(), "{c:?}");
        assert!(c.detail.contains("outside the state directory") && !c.detail.contains("cannot write"), "{}", c.detail);
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);

        let alias = dir.path().join("alias");
        std::fs::remove_file(link).unwrap();
        std::os::unix::fs::symlink(&state, &alias).unwrap();
        let c = storage(&root, &alias);
        assert!(!c.detail.contains("outside the state directory"), "{}", c.detail);
        assert_eq!(std::fs::read_dir(&state).unwrap().count(), 0, "the probe cleaned up");
    }

    #[test]
    fn replacing_the_state_path_between_checks_cannot_redirect_storage() {
        use std::fs;
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let (check, opened) = writable(&state);
        assert!(check.ok, "{check:?}");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(outside.join("snapshots")).unwrap();
        fs::rename(&state, tmp.path().join("held")).unwrap();
        std::os::unix::fs::symlink(&outside, &state).unwrap();
        let c = super::storage(tmp.path(), &state, &opened);
        assert!(c.ok && c.detail.contains("outside the state directory"), "{c:?}");
        assert_eq!(c.storage.unwrap().cow, "unknown");
        assert_eq!(fs::read_dir(outside.join("snapshots")).unwrap().count(), 0);
    }

    #[test]
    fn the_write_check_matches_actual_access_and_storage_stays_advisory() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        fs::create_dir(&state).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o500)).unwrap();
        let (write, opened) = writable(&state);
        let c = super::storage(tmp.path(), &state, &opened);
        assert_eq!(fs::read_dir(&state).unwrap().count(), 0);
        let can_write = fs::File::create_new(state.join("fixture")).is_ok();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(opened.is_ok(), "{write:?}");
        assert_eq!(write.ok, can_write, "{write:?}");
        assert!(c.ok, "{c:?}");
        if !can_write {
            assert!(c.hint.is_none(), "{c:?}");
            assert_eq!(c.storage.unwrap().cow, "unknown");
        }
    }

    #[test]
    fn a_store_alias_inside_state_and_search_only_ancestors_work() {
        use std::fs;
        use std::os::unix::fs::{symlink, PermissionsExt};
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let store = crate::snapshot::store_dir(&state, tmp.path());
        let other = state.join("other");
        let real = other.join(store.file_name().unwrap());
        fs::create_dir_all(&real).unwrap();
        symlink(&other, store.parent().unwrap()).unwrap();
        let expected = storage(tmp.path(), &state);
        fs::set_permissions(&real, fs::Permissions::from_mode(0o311)).unwrap();
        fs::set_permissions(&other, fs::Permissions::from_mode(0o111)).unwrap();
        let c = storage(tmp.path(), &state);
        fs::set_permissions(&other, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(c.detail, expected.detail);
        let found = c.storage.unwrap();
        assert_eq!(found.probed, store.display().to_string());
        #[cfg(target_os = "macos")]
        assert_eq!(found.clone, Some("clonefile"));
    }

    #[test]
    fn an_invalid_store_is_not_probed_as_its_parent() {
        use std::fs;
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let store = crate::snapshot::store_dir(&state, tmp.path());
        fs::create_dir_all(store.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink("missing", &store).unwrap();
        let check = || {
            let c = storage(tmp.path(), &state);
            assert!(c.ok, "{c:?}");
            let found = c.storage.unwrap();
            assert_eq!(found.cow, "unknown");
            assert_eq!(found.probed, store.display().to_string());
        };
        check();
        fs::remove_file(&store).unwrap();
        fs::write(&store, b"keep").unwrap();
        check();
        assert_eq!(fs::read(&store).unwrap(), b"keep");
    }

    /// A path that is not UTF-8 is a valid directory name on Linux and an error (`EILSEQ`) on
    /// APFS: either way every check serializes, as `doctor_failed` needs them to.
    #[test]
    fn paths_that_are_not_utf8_serialize() {
        use crate::cow::Support;
        use std::os::unix::ffi::OsStrExt;
        let odd = |name: &[u8]| Path::new("/tmp").join(std::ffi::OsStr::from_bytes(name));
        let dirs = vec![("db".to_string(), odd(b"data\xff"), Some(2))];
        for support in [Support::Yes("reflink"), Support::No("refused".into()), Support::Unknown("unread".into())] {
            let c = storage_check(&odd(b"st\xffate"), support, Some(1), &dirs);
            let json = serde_json::to_value(&c).unwrap();
            assert_eq!(json["storage"]["probed"], "/tmp/st\u{fffd}ate", "{json}");
            assert_eq!(json["storage"]["cross_volume"][0]["data_dir"], "/tmp/data\u{fffd}", "{json}");
        }
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join(std::ffi::OsStr::from_bytes(b"st\xffate"));
        for c in [writable(&state).0, storage(dir.path(), &state)] {
            serde_json::to_value(&c).unwrap_or_else(|e| panic!("{}: {e}", c.name));
        }
        let ctx = Ctx { root: dir.path().to_owned(), cache: dir.path().join("cache"), state, data: dir.path().join("data") };
        match run(&ctx) {
            Ok(checks) => assert!(checks.iter().all(|c| serde_json::to_value(c).is_ok())),
            Err(e) => assert_eq!(e.code, "doctor_failed", "{e}"),
        }
    }
}
