//! `stack setup`: bare, an informational no-op (Stack installs tools into its own store when a
//! command needs them); `--gc-agent` writes the GC agent (see [`crate::gc_agent`]).

use crate::error::Result;
use serde::Serialize;
use std::path::{Path, PathBuf};

/// What bare `stack setup` reports: nothing to download or put on `PATH`.
#[derive(Debug, Serialize)]
pub struct NativeReport {
    pub runtime: &'static str,
    pub installed: bool,
    pub detail: &'static str,
}

/// Bare `stack setup` (without `--gc-agent`), `force` or not: nothing is downloaded and nothing
/// is written. `--force` is accepted for scripts written for Stack 0.1.x (TEMPORARY: removed in
/// 0.3.0).
pub fn run(_force: bool) -> Result<NativeReport> {
    Ok(NativeReport {
        runtime: "native",
        installed: false,
        detail: "Stack installs tools into its own store when a command needs them; there is nothing to set up",
    })
}

/// The first file named `name` in `paths` this process may run, searched as from `dir`: what a
/// command named `name` run in `dir` runs. A relative entry, including the empty one that means
/// the working directory, is found under `dir`. A directory named `name` is skipped even with
/// its search bits set, and so is a file whose execute bits are all for someone else, as the OS
/// skips both.
pub fn find_executable(paths: &std::ffi::OsStr, dir: &Path, name: &str) -> Option<PathBuf> {
    std::env::split_paths(paths)
        .map(|d| dir.join(d).join(name))
        .find(|p| p.is_file() && may_execute(p))
}

/// Whether `execve` would let this process run `path`: the kernel's own check, for this
/// process's user and groups and any ACL, not the mode bits alone.
#[cfg(unix)]
fn may_execute(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return false };
    // SAFETY: the path is NUL-terminated and only read; the id calls cannot fail.
    unsafe {
        // `access` checks the real ids, `execve` the effective ones. They are the same unless
        // stack runs set-id, and plain `access` works where a container's seccomp profile
        // refuses the `faccessat2` that `AT_EACCESS` needs on Linux.
        if libc::getuid() == libc::geteuid() && libc::getgid() == libc::getegid() {
            libc::access(path.as_ptr(), libc::X_OK) == 0
        } else {
            libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::X_OK, libc::AT_EACCESS) == 0
        }
    }
}

#[cfg(not(unix))]
fn may_execute(path: &Path) -> bool {
    crate::hash::is_executable(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_is_an_informational_no_op_even_when_forced() {
        for force in [false, true] {
            let r = run(force).unwrap();
            assert_eq!((r.runtime, r.installed), ("native", false));
            assert_eq!(serde_json::to_value(&r).unwrap()["runtime"], "native");
        }
    }

    fn find_tool(paths: &std::ffi::OsStr, dir: &Path) -> Option<PathBuf> {
        find_executable(paths, dir, "tool")
    }

    #[cfg(unix)]
    #[test]
    fn finds_the_first_executable_file_as_the_os_does() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let dir = |name: &str| {
            let path = root.path().join(name);
            std::fs::create_dir_all(&path).unwrap();
            path
        };
        let executable = |path: PathBuf, mode: u32| {
            std::fs::write(&path, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            path
        };
        let searchable = std::fs::Permissions::from_mode(0o755);
        std::fs::create_dir(dir("folder").join("tool")).unwrap();
        std::fs::set_permissions(root.path().join("folder/tool"), searchable).unwrap();
        executable(dir("plain").join("tool"), 0o644);
        // Executable by others but not by its owner, this process: the OS passes it by.
        let theirs = executable(dir("theirs").join("tool"), 0o645);
        std::os::unix::fs::symlink(root.path().join("folder/tool"), dir("to-folder").join("tool")).unwrap();
        let real = executable(dir("real").join("tool"), 0o755);
        std::os::unix::fs::symlink(&real, dir("link").join("tool")).unwrap();
        let path = |entries: &[&str]| std::env::join_paths(entries.iter().map(|e| root.path().join(e))).unwrap();

        let skipped = path(&["folder", "plain", "to-folder", "real"]);
        assert_eq!(find_tool(&skipped, Path::new("")), Some(real.clone()));
        let linked = path(&["folder", "link", "real"]);
        assert_eq!(find_tool(&linked, Path::new("")), Some(root.path().join("link/tool")));
        assert_eq!(find_tool(&path(&["folder", "plain"]), Path::new("")), None);
        // Root may run any file with an execute bit, so for root the OS runs `theirs`.
        // SAFETY: geteuid cannot fail.
        let runs_theirs = unsafe { libc::geteuid() } == 0;
        let first = if runs_theirs { theirs } else { real.clone() };
        assert_eq!(find_tool(&path(&["theirs", "real"]), Path::new("")), Some(first.clone()));
        // Relative entries, the empty one included, are found under `dir`.
        let relative = std::env::join_paths(["folder", "", "theirs", "real"]).unwrap();
        assert_eq!(find_tool(&relative, root.path()), Some(first));
    }
}
