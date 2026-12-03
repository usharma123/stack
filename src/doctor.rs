//! `stack doctor`: check the providers stack relies on before the first `up` fails on them.

use crate::error::{Result, StackError};
use crate::project::{self, Options};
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

/// Every check, or `doctor_failed` listing them all when any fails.
pub fn run(root: &Path, cache: &Path, state: &Path) -> Result<Vec<Check>> {
    // Services run under Stack's own supervisor, not `mise daemons`: nothing about mise's
    // daemon support is checked.
    let mut checks = vec![
        tool("mise", "mise", &["--version"], crate::setup::MISE_INSTALL_HINT),
        tool("git", "git", &["--version"], "install git; it fetches git+ bundles"),
        tool("tar", "tar", &["--version"], "install tar; it extracts git bundles"),
    ];
    checks.push(writable(state));
    checks.push(storage(root, state));
    checks.push(stack_release(root));
    if root.join(crate::manifest::PROJECT_FILE).exists() {
        let compiled = project::compile(&Options {
            root: root.to_path_buf(),
            mode: project::inspect_mode(root),
            write: false,
            cache: cache.to_path_buf(),
            state: state.to_path_buf(),
            reassign_ports: false,
            resolver: None,
            locker: None,
        });
        if let Ok(r) = &compiled {
            if let Some(check) = provider_release(root, &project::install_requirements(r)) {
                checks.push(check);
            }
            let fnox = r.versions.iter().find(|v| v.kind == "tool" && v.name == crate::secrets::FNOX).and_then(|v| v.resolved.as_deref());
            if let Some(f) = crate::secrets::doctor(root, cache, &r.stack, fnox) {
                let hint = (!f.ok).then_some("run `fnox env --json --describe` in the project to see fnox's own message; stack never shows it");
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
    if let Ok(Some(lock)) = crate::lock::read(root) {
        if let Some(other) = lock.written_by.filter(|w| *w != crate::lock::writer()) {
            notes.push(format!("note: stack.lock was last written by {other}"));
        }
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
    // out of the state directory: the directory is probed only where it really is inside it,
    // reached from `/` without following a link (see `probe_inside`).
    match (state.canonicalize(), probed.canonicalize()) {
        (Ok(inside), Ok(real)) if real.starts_with(&inside) => {
            let (support, dev) = probe_inside(&real);
            storage_check(probed, support, dev, &dirs)
        }
        (Ok(_), Ok(real)) => {
            let why = format!("it is a link to {}, outside the state directory, and is not probed", real.display());
            storage_check(probed, crate::cow::Support::Unknown(why), None, &dirs)
        }
        (Err(e), _) | (_, Err(e)) => storage_check(probed, crate::cow::Support::Unknown(e.to_string()), None, &dirs),
    }
}

/// Probe `real`, a resolved directory inside the state directory, by descriptor: each
/// component from `/` down is opened in turn, for search alone and with no link followed (none
/// is on a resolved path unless one was put there since), and the probe runs in the directory
/// so reached ([`crate::cow::probe_at`]), so its scratch files stay inside the state directory
/// even if a path on the way was replaced by a link after it was resolved. With the probed
/// directory's device, read from the same descriptor.
fn probe_inside(real: &Path) -> (crate::cow::Support, Option<u64>) {
    use crate::cow::Support;
    use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    // Search permission alone, as a path lookup needs: O_PATH (Linux), O_SEARCH (macOS).
    #[cfg(target_os = "linux")]
    const SEARCH: libc::c_int = libc::O_PATH;
    #[cfg(target_os = "macos")]
    const SEARCH: libc::c_int = libc::O_SEARCH;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    const SEARCH: libc::c_int = libc::O_RDONLY;
    let mut dir: Option<OwnedFd> = None;
    for part in real.components() {
        let name = std::ffi::CString::new(part.as_os_str().as_bytes()).unwrap_or_default();
        let at = dir.as_ref().map_or(libc::AT_FDCWD, |d| d.as_raw_fd());
        // SAFETY: a valid directory descriptor (or AT_FDCWD with `/`) and a NUL-terminated name.
        let fd = unsafe { libc::openat(at, name.as_ptr(), SEARCH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
        if fd < 0 {
            let e = std::io::Error::last_os_error();
            // A link refused by O_NOFOLLOW is ELOOP on Linux, ENOTDIR on macOS (O_DIRECTORY
            // is checked first): told apart from a file by what it is.
            let link = matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) && {
                // SAFETY: a zeroed stat is a valid buffer for fstatat to fill.
                let mut st: libc::stat = unsafe { std::mem::zeroed() };
                // SAFETY: a valid directory descriptor, a NUL-terminated name and a buffer.
                unsafe { libc::fstatat(at, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) == 0 && st.st_mode & libc::S_IFMT == libc::S_IFLNK }
            };
            let why = if link { format!("{} on the way is now a link, and it is not probed", part.as_os_str().to_string_lossy()) } else { format!("{}: {e}", real.display()) };
            return (Support::Unknown(why), None);
        }
        // SAFETY: a descriptor just opened, owned by nothing else.
        dir = Some(unsafe { OwnedFd::from_raw_fd(fd) });
    }
    let Some(dir) = dir.map(std::fs::File::from) else {
        return (Support::Unknown(format!("{} is not a resolved path", real.display())), None);
    };
    let dev = dir.metadata().ok().map(|m| m.dev());
    (crate::cow::probe_at(dir.as_fd(), real), dev)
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

    #[test]
    fn a_store_replaced_by_a_link_after_it_was_resolved_is_not_probed_through_it() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (state, outside) = (base.join("state"), base.join("outside"));
        let store = state.join("snapshots/project");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let (support, dev) = probe_inside(&store);
        assert!(dev.is_some());
        if cfg!(target_os = "macos") {
            assert_eq!(support, crate::cow::Support::Yes("clonefile"), "APFS clones");
        }
        assert_eq!(std::fs::read_dir(&store).unwrap().count(), 0, "the probe cleaned up");
        // `snapshots` swapped for a link out of the state directory once the path was resolved.
        std::fs::create_dir_all(outside.join("project")).unwrap();
        std::fs::rename(state.join("snapshots"), base.join("old")).unwrap();
        std::os::unix::fs::symlink(&outside, state.join("snapshots")).unwrap();
        let (support, dev) = probe_inside(&store);
        assert!(matches!(&support, crate::cow::Support::Unknown(why) if why.contains("snapshots on the way is now a link")), "{support:?}");
        assert_eq!(dev, None);
        assert_eq!(std::fs::read_dir(outside.join("project")).unwrap().count(), 0, "nothing made outside");
        assert_eq!(std::fs::read_dir(&state).unwrap().count(), 1, "nothing made inside but the link");

        // The state directory itself swapped for a link once the path was resolved: the walk
        // from `/` meets it.
        std::fs::rename(&state, base.join("old-state")).unwrap();
        std::fs::create_dir_all(outside.join("snapshots/project")).unwrap();
        std::os::unix::fs::symlink(&outside, &state).unwrap();
        let (support, _) = probe_inside(&store);
        assert!(matches!(&support, crate::cow::Support::Unknown(why) if why.contains("state on the way is now a link")), "{support:?}");
        assert_eq!(std::fs::read_dir(outside.join("snapshots/project")).unwrap().count(), 0, "nothing made outside");
    }

    /// Directories open for search alone: one on the way that cannot be listed (`--x`), and a
    /// store that can be written and searched but not listed, are probed as by path.
    #[test]
    fn a_store_reached_through_directories_that_cannot_be_listed_is_probed() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid has no preconditions. Root reads through any mode.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("run as root: modes do not bind, skipped");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().canonicalize().unwrap().join("state");
        let store = state.join("snapshots/project");
        std::fs::create_dir_all(&store).unwrap();
        let mode = |p: &Path, m: u32| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
        mode(&store, 0o311);
        mode(&state.join("snapshots"), 0o111);
        let (support, dev) = probe_inside(&store);
        mode(&state.join("snapshots"), 0o700);
        mode(&store, 0o700);
        assert!(dev.is_some(), "{support:?}");
        if cfg!(target_os = "macos") {
            assert_eq!(support, crate::cow::Support::Yes("clonefile"), "APFS clones");
        } else {
            assert!(!matches!(&support, crate::cow::Support::Unknown(why) if why.contains("cannot write")), "{support:?}");
        }
        assert_eq!(std::fs::read_dir(&store).unwrap().count(), 0, "the probe cleaned up");
    }

    #[test]
    fn a_store_linked_to_another_place_inside_the_state_directory_is_probed_there() {
        let dir = tempfile::tempdir().unwrap();
        let (root, state) = (dir.path().join("project"), dir.path().join("state"));
        std::fs::create_dir_all(&root).unwrap();
        let store = crate::snapshot::store_dir(&state, &root);
        let link = store.ancestors().find(|p| p.parent() == Some(state.as_path())).unwrap();
        let elsewhere = state.join("elsewhere");
        std::fs::create_dir_all(elsewhere.join(store.strip_prefix(link).unwrap())).unwrap();
        std::os::unix::fs::symlink(&elsewhere, link).unwrap();
        let c = storage(&root, &state);
        let found = c.storage.as_ref().unwrap();
        assert!(c.ok && !c.detail.contains("outside the state directory") && !c.detail.contains("now a link"), "{c:?}");
        if cfg!(target_os = "macos") {
            assert_eq!(found.cow, "yes", "{c:?}");
        }
        let real = elsewhere.join(store.strip_prefix(link).unwrap());
        assert_eq!(std::fs::read_dir(real).unwrap().count(), 0, "the probe cleaned up");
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
        match run(dir.path(), &dir.path().join("cache"), &state) {
            Ok(checks) => assert!(checks.iter().all(|c| serde_json::to_value(c).is_ok())),
            Err(e) => assert_eq!(e.code, "doctor_failed", "{e}"),
        }
    }
}
