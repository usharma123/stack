//! `stack doctor`: check the providers stack relies on before the first `up` fails on them.

use crate::error::{Result, StackError};
use crate::project::{self, Options};
use crate::runtime::Mode;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Serialize)]
pub struct Check {
    pub name: &'static str,
    pub ok: bool,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<&'static str>,
    /// The `storage` check's findings.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage: Option<Storage>,
}

/// Every check, or `doctor_failed` listing them all when any fails, on the runtime `runtime`
/// names; `data` is Stack's data directory (the native store's parent). Stack's own runtime
/// runs no provider: it checks no provider release, compiles natively, and checks fnox in the
/// store.
pub fn run_in(root: &Path, cache: &Path, state: &Path, data: &Path, runtime: Mode) -> Result<Vec<Check>> {
    let native = runtime == Mode::Native;
    // Services run under Stack's own supervisor, not `mise daemons`: nothing about mise's
    // daemon support is checked.
    let mut checks = Vec::new();
    if !native {
        checks.push(tool("mise", "mise", &["--version"], crate::setup::MISE_INSTALL_HINT));
    }
    checks.push(tool("git", "git", &["--version"], "install git; it fetches git+ bundles"));
    checks.push(tool("tar", "tar", &["--version"], "install tar; it extracts git bundles"));
    checks.push(writable(state));
    checks.push(storage(root, state));
    checks.push(stack_release(root, runtime));
    if root.join(crate::manifest::PROJECT_FILE).exists() {
        let compiled = project::compile_in(
            &Options {
                root: root.to_path_buf(),
                mode: project::inspect_mode(root),
                write: false,
                cache: cache.to_path_buf(),
                state: state.to_path_buf(),
                reassign_ports: false,
                resolver: None,
                locker: None,
            },
            runtime,
            data,
        );
        if let Ok(r) = &compiled {
            let fnox = if native {
                let host = r.host.clone().unwrap_or_else(crate::runtime::platform::Host::current);
                let ctx = crate::session::Ctx { root: root.to_path_buf(), cache: cache.to_path_buf(), state: state.to_path_buf(), runtime, data: data.to_path_buf() };
                let store = crate::session::native_store(&ctx);
                crate::secrets::doctor_native(root, cache, &r.stack, r.native_lock.as_ref(), &host, &store)
            } else {
                if let Some(check) = provider_release(root, &project::install_requirements(r)) {
                    checks.push(check);
                }
                let fnox = r.versions.iter().find(|v| v.kind == "tool" && v.name == crate::secrets::FNOX).and_then(|v| v.resolved.as_deref());
                crate::secrets::doctor(root, cache, &r.stack, fnox)
            };
            if let Some(f) = fnox {
                let hint = (!f.ok).then(|| f.hint.unwrap_or("run `fnox env --json --describe` in the project to see fnox's own message; stack never shows it"));
                checks.push(Check { name: "fnox", ok: f.ok, detail: f.detail, hint, storage: None });
            }
        }
        checks.push(match compiled {
            Ok(r) => Check {
                name: "project",
                ok: true,
                detail: format!(
                    "{} bundle(s), {} service(s){}",
                    r.bundles.len(),
                    r.stack.services.len(),
                    if r.lock_changed { "; stack.lock needs `stack compile`" } else { "" }
                ),
                hint: None,
                storage: None,
            },
            Err(e) => Check { name: "project", ok: false, detail: e.to_string(), hint: None, storage: None },
        });
    }
    let failed = checks.iter().filter(|c| !c.ok).count();
    if failed == 0 {
        return Ok(checks);
    }
    Err(StackError::new("doctor_failed", format!("{failed} check(s) failed"))
        .details(checks.iter().map(|c| serde_json::to_value(c).expect("check serializes")).collect()))
}

fn tool(name: &'static str, program: &str, args: &[&str], hint: &'static str) -> Check {
    let out = Command::new(program).args(args).stdin(Stdio::null()).output();
    match out {
        Ok(o) if o.status.success() => Check {
            name,
            ok: true,
            detail: String::from_utf8_lossy(&o.stdout).lines().next().unwrap_or_default().trim().to_string(),
            hint: None,
            storage: None,
        },
        Ok(o) => Check {
            name,
            ok: false,
            detail: format!("`{program} {}` exited with {}", args.join(" "), o.status),
            hint: Some(hint),
            storage: None,
        },
        Err(e) => Check { name, ok: false, detail: format!("cannot run {program}: {e}"), hint: Some(hint), storage: None },
    }
}

/// Whether mise is new enough for what this project's configuration asks (`mr_boxington`).
/// Nothing to check when the configuration needs nothing beyond any stack.
fn provider_release(root: &Path, requirements: &[crate::provider::mise::Requirement]) -> Option<Check> {
    use crate::provider::mise;
    let version = match mise::require(root, requirements) {
        Ok(version) => version?,
        Err(e) => return Some(Check { name: "mise_release", ok: false, detail: e.message, hint: Some("upgrade mise (`mise self-update`)"), storage: None }),
    };
    let needs: Vec<String> = requirements.iter().map(|r| format!("{} ({})", r.minimum, r.reason)).collect();
    Some(Check { name: "mise_release", ok: true, detail: format!("mise {version}; needs {}", needs.join(", ")), hint: None, storage: None })
}

/// This Stack's release and binary, and anything that disagrees with it: another `stack` first
/// on PATH (which agents, hooks and `stack mcp` registrations run), or a stack.lock another
/// release last wrote. A notice, not a failure: running a build by its path is legitimate.
fn stack_release(root: &Path, runtime: Mode) -> Check {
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
    let written_by = match runtime {
        Mode::Default => crate::lock::read(root).ok().flatten().and_then(|lock| lock.written_by),
        Mode::Native => written_by(root),
    };
    if let Some(other) = written_by.filter(|w| *w != crate::lock::writer()) {
        notes.push(format!("note: stack.lock was last written by {other}"));
    }
    let warned = notes.iter().any(|n| n.starts_with("warning:") || n.starts_with("note:"));
    Check {
        name: "stack",
        ok: true,
        detail: notes.join("; "),
        hint: warned.then_some("run the same Stack everywhere: put it first on PATH, or register MCP and hooks with its full path"),
        storage: None,
    }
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
/// `<pkg>/bin/stack.cjs` launching `<pkg>/binaries/<platform>/stack` in the same package.
fn same_install(on_path: &Path, me: Option<&Path>) -> bool {
    let Some(me) = me else { return false };
    if on_path == me {
        return true;
    }
    if on_path.file_name().and_then(|n| n.to_str()) != Some("stack.cjs") {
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

fn writable(state: &Path) -> Check {
    let probe = std::fs::create_dir_all(state).and_then(|_| tempfile::tempfile_in(state).map(drop));
    let ok = probe.is_ok();
    Check {
        name: "state_dir",
        ok,
        detail: match probe {
            Ok(()) => state.display().to_string(),
            Err(e) => format!("{}: {e}", state.display()),
        },
        hint: (!ok).then_some("set STACK_STATE_DIR to a writable directory"),
        storage: None,
    }
}

/// What the `storage` check found.
#[derive(Debug, PartialEq, Serialize)]
pub struct Storage {
    /// Whether `probed` clones files copy-on-write: `yes`, `no` or `unknown`.
    pub cow: &'static str,
    /// How it clones (`clonefile` or `reflink`), when it does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clone: Option<&'static str>,
    /// The directory probed: this project's snapshot store, or the nearest directory inside
    /// the state directory it will be made in. Text for display: a path that is not UTF-8 is
    /// shown with replacement characters (serializing the path itself would fail).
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

/// Whether snapshots can clone rather than copy: the project's snapshot store probed with a
/// clone of a tiny file (see [`crate::cow::probe`]), and each data directory `up`
/// recorded for this checkout compared by device with the snapshot store, since no clone
/// crosses volumes. Advisory: never a failure, and `unknown` for what cannot be read.
fn storage(root: &Path, state: &Path) -> Check {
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
    // The store may not exist yet: the nearest directory it will be made in, never one above
    // the state directory (nothing is written outside it).
    let store = crate::snapshot::store_dir(state, root);
    let Some(probed) = store.ancestors().take_while(|p| p.starts_with(state)).find(|p| p.is_dir()) else {
        return storage_check(&store, crate::cow::Support::Unknown(format!("{} does not exist", state.display())), None, &dirs);
    };
    // A link on the way (`snapshots` pointing elsewhere) would take the probe's scratch files
    // out of the state directory: the directory is probed only where it really is inside it.
    match (state.canonicalize(), probed.canonicalize()) {
        (Ok(inside), Ok(real)) if real.starts_with(&inside) => storage_check(probed, crate::cow::probe(&real), device(&real), &dirs),
        (Ok(_), Ok(real)) => {
            let why = format!("it is a link to {}, outside the state directory, and is not probed", real.display());
            storage_check(probed, crate::cow::Support::Unknown(why), None, &dirs)
        }
        (Err(e), _) | (_, Err(e)) => storage_check(probed, crate::cow::Support::Unknown(e.to_string()), None, &dirs),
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
        Support::Yes(how) => ("yes", Some(how), vec![format!("snapshot store {} clones copy-on-write ({how})", probed.display())]),
        Support::No(why) => ("no", None, vec![format!("warning: snapshot store {} cannot clone copy-on-write ({why}); snapshots there are full copies", probed.display())]),
        Support::Unknown(why) => ("unknown", None, vec![format!("copy-on-write at snapshot store {} unknown: {why}", probed.display())]),
    };
    let cross_volume: Vec<CrossVolume> = dirs
        .iter()
        .filter(|(_, _, dev)| store_dev.is_some() && dev.is_some() && *dev != store_dev)
        .map(|(service, dir, _)| CrossVolume { service: service.clone(), data_dir: dir.display().to_string() })
        .collect();
    for c in &cross_volume {
        notes.push(format!("warning: {}'s data at {} is on another volume than the snapshot store; its snapshots are full copies", c.service, c.data_dir));
    }
    let warned = cow == "no" || !cross_volume.is_empty();
    Check {
        name: "storage",
        ok: true,
        detail: notes.join("; "),
        hint: warned.then_some("keep STACK_STATE_DIR and service data on one volume that clones (APFS, Btrfs, or XFS with reflink=1) so snapshots clone instead of copying"),
        storage: Some(Storage { cow, clone, probed: probed.display().to_string(), cross_volume }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn npm_wrapper_matches_its_packaged_binary_only() {
        let pkg = Path::new("/opt/homebrew/lib/node_modules/@ushawarma/stack");
        let wrapper = pkg.join("bin/stack.cjs");
        let packaged = pkg.join("binaries/darwin-arm64/stack");
        let other = Path::new("/Users/dev/stack/target/release/stack");
        let other_pkg = Path::new("/tmp/other/binaries/darwin-arm64/stack");

        assert!(same_install(&packaged, Some(&packaged)));
        assert!(same_install(&wrapper, Some(&packaged)));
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
        // A store whose device cannot be read flags nothing.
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
        // The first directory under the state directory on the way to the store.
        let link = store.ancestors().find(|p| p.parent() == Some(state.as_path())).unwrap();
        std::os::unix::fs::symlink(&outside, link).unwrap();
        // A watcher would see the probe's scratch directory come and go; a read-only target
        // refuses it, and so tells a probe that was tried from one that was not.
        std::fs::set_permissions(&outside, std::os::unix::fs::PermissionsExt::from_mode(0o500)).unwrap();
        let c = storage(&root, &state);
        std::fs::set_permissions(&outside, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        let found = c.storage.as_ref().unwrap();
        assert!(c.ok && found.cow == "unknown" && found.probed == link.display().to_string(), "{c:?}");
        assert!(c.detail.contains("outside the state directory") && !c.detail.contains("cannot write"), "{}", c.detail);
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);

        // A state directory that is itself reached through a link is probed where it is.
        let alias = dir.path().join("alias");
        std::fs::remove_file(link).unwrap();
        std::os::unix::fs::symlink(&state, &alias).unwrap();
        let c = storage(&root, &alias);
        assert!(!c.detail.contains("outside the state directory"), "{}", c.detail);
        assert_eq!(std::fs::read_dir(&state).unwrap().count(), 0, "the probe cleaned up");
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
        // The real checks, on a state directory with such a name: made or refused, never a panic.
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join(std::ffi::OsStr::from_bytes(b"st\xffate"));
        for c in [writable(&state), storage(dir.path(), &state)] {
            serde_json::to_value(&c).unwrap_or_else(|e| panic!("{}: {e}", c.name));
        }
        match run_in(dir.path(), &dir.path().join("cache"), &state, &dir.path().join("data"), Mode::Default) {
            Ok(checks) => assert!(checks.iter().all(|c| serde_json::to_value(c).is_ok())),
            Err(e) => assert_eq!(e.code, "doctor_failed", "{e}"),
        }
    }
}
