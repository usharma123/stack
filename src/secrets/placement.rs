//! Repository identity and placement for the private store. Never invoke Git or trust
//! environment overrides. A broken Git marker or inventory is different from an absent one.

use super::store::{store_invalid, DIR};
use crate::error::{Result, StackError};
use serde_json::{json, Value};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

/// What identifies a project's store, as recorded in the file (no value is secret).
#[derive(Debug, Clone)]
pub(super) struct Project {
    /// First 32 hex characters of the SHA-256 of the key inputs.
    pub key: String,
    /// The non-secret key inputs, as the file records them.
    pub scope: Value,
    /// Directories the store must not be in: the project, its worktree and its Git directories.
    /// Linked worktrees are added from the repository's own inventory when the store is opened.
    forbidden: Vec<PathBuf>,
    /// The repository's common directory, inside Git.
    common_dir: Option<PathBuf>,
}

/// The project at `root` (canonicalized here) and where its store may not live. Reads Git's
/// files only; no `git` process runs, so nothing in the environment (`GIT_DIR`) can redirect it.
pub(super) fn project(root: &Path) -> Result<Project> {
    let root = root.canonicalize().map_err(|e| StackError::new("dir_not_found", format!("{}: {e}", root.display())))?;
    let mut forbidden = vec![root.clone()];
    let dirs = git_dirs(&root).map_err(|_| store_invalid(
        "cannot determine the project's Git common directory from its metadata",
        "invalid Git directory",
    ))?;
    let common_dir = dirs.as_ref().map(|d| d.common_dir.clone());
    let (input, scope) = match dirs {
        Some(dirs) => {
            let sub = root.strip_prefix(&dirs.toplevel).expect("searched ancestors of root");
            let mut input = b"git\0".to_vec();
            input.extend_from_slice(dirs.common_dir.as_os_str().as_bytes());
            input.push(0);
            input.extend_from_slice(sub.as_os_str().as_bytes());
            forbidden.push(dirs.toplevel.clone());
            forbidden.push(dirs.common_dir.clone());
            forbidden.push(dirs.git_dir.clone());
            let scope = json!({ "kind": "git", "git_common_dir": dirs.common_dir.to_string_lossy(), "subdir": sub.to_string_lossy() });
            (input, scope)
        }
        None => {
            let mut input = b"checkout\0".to_vec();
            input.extend_from_slice(root.as_os_str().as_bytes());
            (input, json!({ "kind": "checkout", "checkout": root.to_string_lossy() }))
        }
    };
    let key = crate::hash::sha256_hex(&input)[..32].to_string();
    Ok(Project { key, scope, forbidden, common_dir })
}

/// `path` made absolute and canonical as far as it exists, the rest appended. `None` when a
/// missing part would climb (`..`), which cannot be judged before it exists.
pub(super) fn canonical_lenient(path: &Path) -> Option<PathBuf> {
    let path = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir().ok()?.join(path) };
    let mut existing = path.as_path();
    let mut rest: Vec<&std::ffi::OsStr> = Vec::new();
    loop {
        match existing.canonicalize() {
            Ok(mut out) => {
                for part in rest.iter().rev() {
                    out.push(part);
                }
                return Some(out);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        match existing.components().next_back() {
            Some(Component::Normal(name)) => rest.push(name),
            Some(Component::CurDir) => {}
            _ => return None,
        }
        existing = existing.parent()?;
    }
}

/// Whether `path` names anything (a link counts); an error other than "not found" is `Err`.
fn present(path: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ENOTDIR) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether `dir` is itself a Git directory (bare repository or `.git`): `HEAD`, `objects`, `refs`.
fn git_directory(dir: &Path) -> std::io::Result<bool> {
    for entry in ["HEAD", "objects", "refs"] {
        if !present(&dir.join(entry))? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Git writes one pathname per file, potentially containing newlines and non-UTF-8 bytes.
/// Never block on a FIFO or accept a truncated prefix. The backlink has Git's rtrim rules:
/// it ends in /.git. Forward pointers lose only their final CR/LF, preserving spaces in paths.
fn pointer(path: &Path, prefix: &[u8], backlink: bool) -> io::Result<PathBuf> {
    let file = fs::OpenOptions::new().read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY).open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::new();
    file.take(4097).read_to_end(&mut bytes)?;
    if bytes.len() > 4096 || bytes.contains(&0) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut value = bytes.strip_prefix(prefix).ok_or(io::ErrorKind::InvalidData)?;
    while value.last().is_some_and(|b| if backlink { b.is_ascii_whitespace() } else { matches!(b, b'\r' | b'\n') }) {
        value = &value[..value.len() - 1];
    }
    if value.is_empty() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(path.parent().ok_or(io::ErrorKind::InvalidData)?.join(OsStr::from_bytes(value)))
}

/// Unlike the best-effort display lookup, the store must distinguish missing metadata
/// from an unreadable or malformed marker. Falling back could select a different store.
fn git_dirs(root: &Path) -> io::Result<Option<crate::gitdir::GitDirs>> {
    for top in root.ancestors() {
        let dot = top.join(".git");
        let git_dir = match fs::symlink_metadata(&dot) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
            Ok(m) if m.is_dir() => dot.canonicalize()?,
            Ok(m) if m.is_file() => pointer(&dot, b"gitdir: ", false)?.canonicalize()?,
            Ok(_) => return Err(io::ErrorKind::InvalidData.into()),
        };
        if !git_dir.join("HEAD").is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let common = git_dir.join("commondir");
        let common_dir = if present(&common)? {
            pointer(&common, b"", false)?.canonicalize()?
        } else {
            git_dir.clone()
        };
        if !common_dir.is_dir() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        return Ok(Some(crate::gitdir::GitDirs { toplevel: top.into(), git_dir, common_dir }));
    }
    Ok(None)
}

fn linked_worktrees(common: &Path) -> io::Result<Vec<PathBuf>> {
    let inventory = common.join("worktrees");
    if !present(&inventory)? {
        return Ok(Vec::new());
    }
    if !fs::symlink_metadata(&inventory)?.is_dir() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    fs::read_dir(inventory)?.map(|entry| {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let dot = pointer(&entry.path().join("gitdir"), b"", true)?;
        if dot.file_name() != Some(OsStr::new(".git")) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let tree = dot.parent().ok_or(io::ErrorKind::InvalidData)?;
        canonical_lenient(tree).ok_or_else(|| io::ErrorKind::InvalidData.into())
    }).collect()
}

/// Refuse a store whose state directory (canonical) is inside a workspace or Git data:
///
/// - the store directory or any ancestor holds a `.git` entry, or is itself a Git directory:
///   this covers every worktree, sibling, enclosing repository, submodule and bare repository,
///   whichever repository it belongs to, from the filesystem alone;
/// - it is, or is inside, the project, its worktree, its Git directories, or a linked worktree
///   the repository's inventory lists (one whose `.git` file was removed is still listed).
///
/// Only files are read; an error while reading is a refusal, never a pass.
pub(super) fn check_outside(state: &Path, project: &Project) -> Result<()> {
    let store = state.join(DIR);
    let refuse = |dir: &Path, why: &str| {
        store_invalid(format!("the secret store {} would be inside {} ({why}), where the workspace can read it", store.display(), dir.display()), "inside a worktree or Git directory")
            .hint("set STACK_STATE_DIR (or XDG_STATE_HOME) to a directory outside every Git worktree and Git directory")
    };
    let unreadable = |dir: &Path| store_invalid(format!("cannot tell whether {} is inside a Git worktree: {} cannot be read", store.display(), dir.display()), "placement cannot be checked");
    // Canonical spelling alone is insufficient on case-insensitive filesystems.
    let mut ancestors = std::collections::BTreeSet::new();
    for dir in store.ancestors() {
        match fs::symlink_metadata(dir) {
            Ok(meta) => { ancestors.insert((meta.dev(), meta.ino())); }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(unreadable(dir)),
        }
        match present(&dir.join(".git")) {
            Ok(true) => return Err(refuse(dir, "it holds .git")),
            Ok(false) => {}
            Err(_) => return Err(unreadable(dir)),
        }
        match git_directory(dir) {
            Ok(true) => return Err(refuse(dir, "a Git directory")),
            Ok(false) => {}
            Err(_) => return Err(unreadable(dir)),
        }
    }
    let mut forbidden = project.forbidden.clone();
    if let Some(common) = &project.common_dir {
        forbidden.extend(linked_worktrees(common).map_err(|_| unreadable(&common.join("worktrees")))?);
    }
    for dir in &forbidden {
        let alias = match fs::metadata(dir) {
            Ok(meta) => ancestors.contains(&(meta.dev(), meta.ino())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => false, // A listed worktree may be gone.
            Err(_) => return Err(unreadable(dir)),
        };
        if alias || store.starts_with(dir) {
            return Err(refuse(dir, "the project, a worktree or its Git directory"));
        }
    }
    Ok(())
}
