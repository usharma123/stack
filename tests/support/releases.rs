//! Real releases of the services' programs, for the tests that run them, found without running
//! anything: under `STACK_TEST_RELEASES` when it is set and nonempty (`<tool>/<version>/bin`, one
//! directory per release), else in Stack's store (`<data>/store/<tool>/<version>/<entry>/bin`,
//! the data directory found as Stack finds it).
#![allow(dead_code)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Stack's data directory from the variables `var` gives: a nonempty `STACK_DATA_DIR`, else a
/// nonempty `XDG_DATA_HOME`'s `stack`, else `~/.local/share/stack`.
pub fn data_dir(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let set = |name: &str| var(name).filter(|v| !v.is_empty());
    set("STACK_DATA_DIR")
        .map(PathBuf::from)
        .or_else(|| set("XDG_DATA_HOME").map(|d| PathBuf::from(d).join("stack")))
        .or_else(|| set("HOME").map(|h| PathBuf::from(h).join(".local/share/stack")))
}

/// Where the releases are looked for, from the variables `var` gives, as the module documentation
/// says: the directory and whether it is a store.
pub fn root(var: impl Fn(&str) -> Option<OsString>) -> Option<(PathBuf, bool)> {
    match var("STACK_TEST_RELEASES").filter(|v| !v.is_empty()) {
        Some(dir) => Some((PathBuf::from(dir), false)),
        None => data_dir(var).map(|d| (d.join("store"), true)),
    }
}

/// Where the releases are looked for in this process's environment.
pub fn root_here() -> Option<(PathBuf, bool)> {
    root(|name| std::env::var_os(name))
}

/// Every release of `tool` under `root` (a store when `store`) whose `bin` holds every one of
/// `bins`, oldest first: its version's numeric parts, its version and its directory (the parent of
/// its `bin`). Links are not followed to releases: each release is a directory of its own.
pub fn releases(root: &Path, store: bool, tool: &str, bins: &[&str]) -> Vec<(Vec<u64>, String, PathBuf)> {
    let dirs = |dir: &Path| -> Vec<(String, PathBuf)> {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
            .collect()
    };
    let mut found = Vec::new();
    for (version, path) in dirs(&root.join(tool)) {
        let Some(parts) = version.split('.').map(|p| p.parse().ok()).collect::<Option<Vec<u64>>>() else { continue };
        let candidates = if store { dirs(&path).into_iter().map(|(_, p)| p).collect() } else { vec![path] };
        for dir in candidates {
            if bins.iter().all(|b| dir.join("bin").join(b).is_file()) {
                found.push((parts.clone(), version.clone(), dir));
            }
        }
    }
    found.sort();
    found
}

/// The newest release of `tool` at `major`, as [`releases`] finds them: its version and directory.
pub fn newest(root: &Path, store: bool, tool: &str, major: u64, bins: &[&str]) -> Option<(String, PathBuf)> {
    releases(root, store, tool, bins).into_iter().filter(|(parts, _, _)| parts.first() == Some(&major)).next_back().map(|(_, v, d)| (v, d))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn from(vars: &[(&str, &str)]) -> Option<(PathBuf, bool)> {
        let vars: Vec<(String, OsString)> = vars.iter().map(|(k, v)| (k.to_string(), OsString::from(v))).collect();
        root(|name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()))
    }

    #[test]
    fn releases_are_looked_for_in_the_named_directory_else_in_stacks_store() {
        assert_eq!(from(&[("STACK_TEST_RELEASES", "/r"), ("STACK_DATA_DIR", "/s")]), Some((PathBuf::from("/r"), false)));
        assert_eq!(from(&[("STACK_TEST_RELEASES", ""), ("STACK_DATA_DIR", "/s"), ("XDG_DATA_HOME", "/x")]), Some((PathBuf::from("/s/store"), true)));
        assert_eq!(from(&[("STACK_DATA_DIR", ""), ("XDG_DATA_HOME", "/x"), ("HOME", "/h")]), Some((PathBuf::from("/x/stack/store"), true)));
        assert_eq!(from(&[("XDG_DATA_HOME", ""), ("HOME", "/h")]), Some((PathBuf::from("/h/.local/share/stack/store"), true)));
        assert_eq!(from(&[("HOME", "")]), None);
    }

    #[test]
    fn the_newest_complete_release_of_a_major_is_found_in_either_layout() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = |dir: PathBuf, names: &[&str]| {
            std::fs::create_dir_all(dir.join("bin")).unwrap();
            for name in names {
                std::fs::write(dir.join("bin").join(name), "").unwrap();
            }
            dir
        };
        let flat = tmp.path().join("flat");
        bin(flat.join("pg/17.2"), &["postgres", "psql"]);
        let newest_17 = bin(flat.join("pg/17.10"), &["postgres", "psql"]);
        bin(flat.join("pg/17.11"), &["postgres"]);
        bin(flat.join("pg/18.1"), &["postgres", "psql"]);
        bin(flat.join("pg/latest"), &["postgres", "psql"]);
        assert_eq!(newest(&flat, false, "pg", 17, &["postgres", "psql"]), Some(("17.10".into(), newest_17)));
        assert_eq!(newest(&flat, false, "pg", 16, &["postgres"]), None);

        let store = tmp.path().join("store");
        let entry = bin(store.join("pg/17.3/macos-arm64-0123456789abcdef"), &["postgres", "psql"]);
        assert_eq!(newest(&store, true, "pg", 17, &["postgres", "psql"]), Some(("17.3".into(), entry)));
        assert_eq!(newest(&store, false, "pg", 17, &["postgres", "psql"]), None, "a store entry is one level below its version");
    }
}
