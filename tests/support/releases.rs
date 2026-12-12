//! Real releases of the services' programs, for the tests that run them: under the directory
//! `STACK_TEST_RELEASES` names, one directory per release, `<tool>/<version>/` with its `bin`
//! inside (`scripts/ci/service-releases.sh` makes one from Stack's own store). Nothing is run to
//! find them.
#![allow(dead_code)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The directory `STACK_TEST_RELEASES` names in the variables `var` gives, when it is set and
/// nonempty.
pub fn root(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    var("STACK_TEST_RELEASES").filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// The directory `STACK_TEST_RELEASES` names in this process's environment.
pub fn root_here() -> Option<PathBuf> {
    root(|name| std::env::var_os(name))
}

/// Every release of `tool` under `root` (each a directory, not a link, named by its numeric
/// version) whose `bin` holds every one of `bins`, oldest first: its version's numeric parts, its
/// version and its directory.
pub fn releases(root: &Path, tool: &str, bins: &[&str]) -> Vec<(Vec<u64>, String, PathBuf)> {
    let mut found: Vec<(Vec<u64>, String, PathBuf)> = std::fs::read_dir(root.join(tool))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .filter(|(_, dir)| bins.iter().all(|b| dir.join("bin").join(b).is_file()))
        .filter_map(|(version, dir)| Some((version.split('.').map(|p| p.parse().ok()).collect::<Option<Vec<u64>>>()?, version, dir)))
        .collect();
    found.sort();
    found
}

/// The newest release of `tool` at `major`, as [`releases`] finds them: its version and directory.
pub fn newest(root: &Path, tool: &str, major: u64, bins: &[&str]) -> Option<(String, PathBuf)> {
    releases(root, tool, bins).into_iter().rfind(|(parts, _, _)| parts.first() == Some(&major)).map(|(_, v, d)| (v, d))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_are_looked_for_only_where_the_variable_says() {
        let from = |vars: &[(&str, &str)]| {
            let vars: Vec<(String, OsString)> = vars.iter().map(|(k, v)| (k.to_string(), OsString::from(v))).collect();
            root(|name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()))
        };
        assert_eq!(from(&[("STACK_TEST_RELEASES", "/r"), ("STACK_DATA_DIR", "/s")]), Some(PathBuf::from("/r")));
        assert_eq!(from(&[("STACK_TEST_RELEASES", ""), ("STACK_DATA_DIR", "/s")]), None);
        assert_eq!(from(&[("STACK_DATA_DIR", "/s"), ("HOME", "/h")]), None);
    }

    #[test]
    fn the_newest_complete_release_of_a_major_is_found() {
        let tmp = tempfile::tempdir().unwrap();
        let release = |rel: &str, names: &[&str]| {
            let dir = tmp.path().join(rel);
            std::fs::create_dir_all(dir.join("bin")).unwrap();
            for name in names {
                std::fs::write(dir.join("bin").join(name), "").unwrap();
            }
            dir
        };
        release("pg/17.2", &["postgres", "psql"]);
        let newest_17 = release("pg/17.10", &["postgres", "psql"]);
        release("pg/17.11", &["postgres"]);
        release("pg/18.1", &["postgres", "psql"]);
        release("pg/latest", &["postgres", "psql"]);
        assert_eq!(newest(tmp.path(), "pg", 17, &["postgres", "psql"]), Some(("17.10".into(), newest_17)));
        assert_eq!(newest(tmp.path(), "pg", 16, &["postgres"]), None);
        std::os::unix::fs::symlink(tmp.path().join("pg/18.1"), tmp.path().join("pg/18.9")).unwrap();
        assert_eq!(newest(tmp.path(), "pg", 18, &["postgres"]).map(|(v, _)| v), Some("18.1".into()), "a link is not a release");
    }
}
