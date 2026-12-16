//! Match checkout files without ever resolving an input through a link. Walk only
//! directories that can still match, opening each child relative to its held parent.

use crate::error::{shown_archive_text, Result, StackError};
use crate::hash::{excluded, hash_file, hex};
use rustix::fs::{self as sys, AtFlags, FileType, Mode, OFlags};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::{CString, OsStr};
use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const OPEN: OFlags = OFlags::RDONLY.union(OFlags::NOFOLLOW).union(OFlags::CLOEXEC).union(OFlags::NONBLOCK);

fn generated(name: &[u8]) -> bool {
    name == b".DS_Store" || name.ends_with(b".pyc")
}

fn invalid(task: &str, pattern: &str, why: &str) -> StackError {
    StackError::new("init_invalid", format!("tasks.{task}.inputs: '{}' {why}", shown_archive_text(pattern)))
        .hint("use checkout-relative paths to regular files without '..' or symlinks, e.g. inputs = [\"migrations/**/*.sql\"]; each pattern must match")
}

fn parse(task: &str, pattern: &str) -> Result<Vec<CString>> {
    let bad = || invalid(task, pattern, "is not a checkout-relative file pattern");
    let pattern = pattern.strip_prefix("./").unwrap_or(pattern);
    if pattern.contains('\\') || pattern.as_bytes().get(1..3) == Some(b":/") {
        return Err(bad());
    }
    pattern.split('/').map(|part| {
        if part == "__pycache__" || generated(part.as_bytes()) {
            return Err(invalid(task, pattern, "names an ignored generated path (__pycache__, *.pyc or .DS_Store)"));
        }
        if matches!(part, "" | "." | "..") || excluded(OsStr::new(part)) {
            return Err(bad());
        }
        CString::new(part).map_err(|_| bad())
    }).collect()
}

pub(super) fn validate(task: &str, patterns: &[String]) -> Result<()> {
    for pattern in patterns {
        parse(task, pattern)?;
    }
    Ok(())
}

pub(super) type Files = BTreeMap<PathBuf, (bool, String)>;

/// Only the diagnostic reread after a failed build may have lost the
/// last match of a pattern. Still report which files disappeared.
pub(super) fn read(root: &Path, task: &str, patterns: &[String], require_matches: bool) -> Result<Files> {
    let dir = sys::open(root, OPEN | OFlags::DIRECTORY, Mode::empty()).map_err(|e| crate::error::io_error(root.display(), e.into()))?;
    let mut files = BTreeMap::new();
    for pattern in patterns {
        let parts = parse(task, pattern)?;
        let found = walk(&dir, Path::new(""), &parts, &[0], &mut files)
            .map_err(|e| invalid(task, pattern, &format!("could not be read: {e}")))?;
        if require_matches && !found {
            return Err(invalid(task, pattern, "matched no files"));
        }
    }
    Ok(files)
}

pub(super) fn digest(files: &Files) -> String {
    // One entry per path even with overlapping patterns. NUL terminates the raw
    // path and each content digest is fixed width, so names cannot shift boundaries.
    let mut hash = Sha256::new();
    for (path, (executable, digest)) in files {
        hash.update(path.as_os_str().as_bytes());
        hash.update([0, *executable as u8]);
        hash.update(digest);
    }
    hex(&hash.finalize())
}

pub(super) fn changes(before: &Files, after: &Files) -> Option<String> {
    const LIMIT: usize = 8;
    let mut shown = Vec::new();
    let mut total = 0;
    for path in before.keys().chain(after.keys().filter(|p| !before.contains_key(*p))) {
        let change = match (before.get(path), after.get(path)) {
            (None, Some(_)) => "added",
            (Some(_), None) => "removed",
            (Some(a), Some(b)) if a != b => "changed",
            _ => continue,
        };
        total += 1;
        if shown.len() < LIMIT {
            shown.push(format!("{change} {}", shown_archive_text(&path.to_string_lossy())));
        }
    }
    if total > LIMIT {
        shown.push(format!("{} more", total - LIMIT));
    }
    (total > 0).then(|| shown.join(", "))
}

fn walk(
    dir: &OwnedFd,
    prefix: &Path,
    parts: &[CString],
    positions: &[usize],
    files: &mut Files,
) -> io::Result<bool> {
    if prefix.components().count() > 256 {
        return Err(io::Error::other("input tree exceeds 256 directories in depth"));
    }
    let mut found = false;
    for entry in sys::Dir::read_from(dir)? {
        if crate::process::expired() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "reading task inputs"));
        }
        let entry = entry?;
        let name = entry.file_name();
        let component = OsStr::from_bytes(name.to_bytes());
        if matches!(name.to_bytes(), b"." | b"..") || excluded(component) || generated(name.to_bytes()) {
            continue;
        }
        // A whole ** component can consume this directory or skip directly
        // to the next component. Keep all matching positions without backtracking.
        let mut next = Vec::new();
        let mut leaf = false;
        for &start in positions {
            for (i, part) in parts.iter().enumerate().skip(start) {
                let recursive = part.as_bytes() == b"**";
                // SAFETY: both arguments are live NUL-terminated strings.
                if !recursive && unsafe { libc::fnmatch(part.as_ptr(), name.as_ptr(), 0) } != 0 {
                    break;
                }
                if i + 1 == parts.len() {
                    leaf = true;
                }
                if recursive {
                    next.push(i);
                } else {
                    if i + 1 < parts.len() {
                        next.push(i + 1);
                    }
                    break;
                }
            }
        }
        if !leaf && next.is_empty() {
            continue;
        }
        let path = prefix.join(component);
        let st = sys::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
        match FileType::from_raw_mode(st.st_mode) {
            FileType::Directory if !next.is_empty() && name.to_bytes() != b"__pycache__" => {
                next.sort_unstable();
                next.dedup();
                let sub = sys::openat(dir, name, OPEN | OFlags::DIRECTORY, Mode::empty())?;
                found |= walk(&sub, &path, parts, &next, files)?;
            }
            FileType::RegularFile if leaf => {
                found = true;
                if let std::collections::btree_map::Entry::Vacant(slot) = files.entry(path) {
                    let file = File::from(sys::openat(dir, name, OPEN, Mode::empty())?);
                    let meta = file.metadata()?;
                    if !meta.is_file() {
                        return Err(io::Error::other("input changed while opening it"));
                    }
                    slot.insert((meta.permissions().mode() & 0o111 != 0, hash_file(file)?.1));
                }
            }
            FileType::Directory | FileType::RegularFile => {}
            _ => return Err(io::Error::other(format!("{} is a symlink or special file", shown_archive_text(&path.to_string_lossy())))),
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn digest(root: &Path, task: &str, patterns: &[String]) -> Result<String> {
        super::read(root, task, patterns, true).map(|files| super::digest(&files))
    }

    #[test]
    fn explicit_generated_paths_are_rejected_even_when_another_pattern_matches() {
        for path in ["migrations/__pycache__/**", "migrations/001.pyc", "migrations/*.pyc", ".DS_Store"] {
            let error = validate("migrate", &["migrations/**".into(), path.into()]).unwrap_err();
            assert_eq!(error.code, "init_invalid");
            assert!(error.message.contains(path) && error.message.contains("ignored generated"), "{error}");
        }
    }

    #[test]
    fn matches_are_sorted_unique_and_sensitive_to_names_bytes_and_executability() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let read = |patterns: &[&str]| digest(root, "migrate", &patterns.iter().map(|p| p.to_string()).collect::<Vec<_>>()).unwrap();
        let sql = || read(&["migrations/**/*.sql"]);
        fs::create_dir_all(root.join("migrations/sub")).unwrap();
        let a = root.join("migrations/a.sql");
        let b = root.join("migrations/sub/b.sql");
        fs::write(&b, "v2").unwrap();
        fs::write(&a, "v1").unwrap();
        let original = sql();
        assert_eq!(original, read(&["migrations/**", "migrations/?.sql"]));
        assert_eq!(original, read(&["migrations/sub/b.sql", "./migrations/a.sql"]));
        fs::write(root.join("migrations/scratch"), "ignored").unwrap();
        assert_eq!(original, sql());
        fs::write(&a, "v3").unwrap();
        assert_ne!(original, sql());
        fs::write(&a, "v1").unwrap();
        fs::set_permissions(&a, fs::Permissions::from_mode(0o755)).unwrap();
        assert_ne!(original, sql());
        fs::set_permissions(&a, fs::Permissions::from_mode(0o644)).unwrap();
        let c = root.join("migrations/sub/c.sql");
        fs::rename(&b, &c).unwrap();
        assert_ne!(original, sql());
        fs::remove_file(&c).unwrap();
        assert_ne!(original, sql());
        fs::write(&b, "v2").unwrap();
        assert_eq!(original, sql());
        fs::write(&c, "v2").unwrap();
        assert_ne!(original, sql());
    }

    #[test]
    fn every_pattern_must_match_without_traversal_or_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("checkout");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("ok"), "").unwrap();
        fs::write(dir.path().join("outside"), "private").unwrap();
        symlink("../outside", root.join("file")).unwrap();
        symlink("..", root.join("dir")).unwrap();
        fs::create_dir_all(root.join(".stack")).unwrap();
        fs::write(root.join(".stack/ignored"), "").unwrap();
        for pattern in ["", "..", "x/../ok", "/absolute", "C:/absolute", ".git/HEAD", ".stack/**", "file", "dir/*", "dir/outside", "missing.*"] {
            let err = digest(&root, "migrate", &["ok".into(), pattern.into()]).unwrap_err();
            assert_eq!(err.code, "init_invalid", "{pattern}: {err:?}");
            assert!(err.message.contains("tasks.migrate.inputs") && err.hint.is_some(), "{err:?}");
            assert!(!err.message.contains("private"));
        }
        fs::remove_file(root.join("file")).unwrap();
        fs::remove_file(root.join("dir")).unwrap();
        assert_eq!(digest(&root, "t", &["**".into()]).unwrap(), digest(&root, "t", &["ok".into()]).unwrap());
    }
}
