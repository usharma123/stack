//! The built-in secret store: one file per project under the state directory, shared by every
//! worktree of a repository, outside all of them.
//!
//! The project's key mirrors the snapshot store's: inside Git, the repository's common
//! directory and the project's subdirectory within the worktree; outside Git, the checkout's
//! path. Linked worktrees of one repository therefore share a store; separate clones and
//! separate subprojects of a monorepo do not.
//!
//! Layout: `<state>/secrets/` (mode 0700), `<key>.json` (0600), `<key>.lock` (0600) and, only
//! while a write is in progress, `<key>.staging` (0600). Every file is opened with
//! `O_NOFOLLOW | O_CLOEXEC` relative to the verified directory's descriptor, and its owner,
//! type and mode are checked with `fstat` on that descriptor before any value is read or
//! written. A write goes to the staging file, is synced, and renamed over the store relative to
//! the same descriptor.
//!
//! Values are plaintext at rest, protected only by file mode: this keeps them out of the
//! workspace a coding agent reads, not away from a process running as the same user.

use super::dotenv::{self, MAX_INPUT, MAX_KEYS};
use crate::error::{Result, StackError};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

/// The store's format version. Anything else is refused, never rewritten.
pub const SCHEMA_VERSION: u64 = 1;
/// The directory under the state directory.
pub const DIR: &str = "secrets";

/// Stored values. Neither `Debug` with values nor `Serialize`: only names leave this type.
#[derive(Default, Clone, PartialEq, Eq)]
pub struct Secrets(BTreeMap<String, String>);

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Secrets").field("keys", &self.0.keys().collect::<Vec<_>>()).finish()
    }
}

impl FromIterator<(String, String)> for Secrets {
    fn from_iter<I: IntoIterator<Item = (String, String)>>(pairs: I) -> Self {
        Self(pairs.into_iter().collect())
    }
}

impl Secrets {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    pub fn contains(&self, key: &str) -> bool {
        self.0.contains_key(key)
    }

    /// Names, sorted.
    pub fn keys(&self) -> Vec<String> {
        self.0.keys().cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// What identifies a project's store, as recorded in the file (no value is secret).
#[derive(Debug, Clone)]
pub struct Project {
    /// First 32 hex characters of the SHA-256 of the key inputs.
    pub key: String,
    /// The non-secret key inputs, as the file records them.
    pub scope: Value,
    /// Directories the state directory must not be in: the project, its worktree and the Git
    /// directories (every worktree of the repository is added when the store is opened).
    pub forbidden: Vec<PathBuf>,
    /// The canonical project root, inside Git.
    git_root: Option<PathBuf>,
}

/// The project at `root` (canonicalized here) and where its store may not live.
pub fn project(root: &Path) -> Result<Project> {
    let root = root.canonicalize().map_err(|e| StackError::new("dir_not_found", format!("{}: {e}", root.display())))?;
    let mut forbidden = vec![root.clone()];
    let dirs = crate::gitdir::locate(&root);
    let git_root = dirs.is_some().then(|| root.clone());
    let (input, scope) = match dirs {
        Some(dirs) => {
            let sub = root.strip_prefix(&dirs.toplevel).unwrap_or(Path::new(""));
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
    Ok(Project { key, scope, forbidden, git_root })
}

fn store_invalid(message: impl Into<String>, reason: &str) -> StackError {
    StackError::new("secret_store_invalid", message)
        .hint("the store must be a directory of mode 0700 holding files of mode 0600, owned by you, not links, outside every worktree and .git; stack never rewrites a store it refused: fix or remove it")
        .with_detail(json!({ "reason": reason }))
}

/// `path` made absolute and canonical as far as it exists, the rest appended. `None` when a
/// missing part would climb (`..`), which cannot be judged before it exists.
fn canonical_lenient(path: &Path) -> Option<PathBuf> {
    let path = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir().ok()?.join(path) };
    let mut existing = path.as_path();
    let mut rest: Vec<&std::ffi::OsStr> = Vec::new();
    loop {
        if let Ok(found) = existing.canonicalize() {
            let mut out = found;
            for part in rest.iter().rev() {
                out.push(part);
            }
            return Some(out);
        }
        match existing.components().next_back() {
            Some(Component::Normal(name)) => rest.push(name),
            Some(Component::CurDir) => {}
            _ => return None,
        }
        existing = existing.parent()?;
    }
}

/// Refuse a state directory (canonical) that is, or is inside, a directory of the project or
/// any worktree of its repository.
fn check_outside(state: &Path, project: &Project) -> Result<()> {
    let store = state.join(DIR);
    let worktrees = project.git_root.as_deref().map(crate::gitdir::worktrees).unwrap_or_default();
    let worktrees = worktrees.into_iter().map(|w| w.path.canonicalize().unwrap_or(w.path));
    for dir in project.forbidden.iter().cloned().chain(worktrees) {
        if state.starts_with(&dir) || store.starts_with(&dir) {
            return Err(store_invalid(
                format!("the secret store would be inside {} ({}), where the workspace can read it", dir.display(), state.join(DIR).display()),
                "inside the project, a worktree or the Git directory",
            )
            .hint("set STACK_STATE_DIR (or XDG_STATE_HOME) to a directory outside every worktree and .git"));
        }
    }
    Ok(())
}

fn cstring(bytes: &[u8]) -> CString {
    // Paths and names from the OS or from valid key names never hold NUL.
    CString::new(bytes).unwrap_or_default()
}

fn last_error() -> std::io::Error {
    std::io::Error::last_os_error()
}

/// `openat(dir, name, flags, mode)`, with `dir` `None` for an absolute `name`.
fn open_at(dir: Option<RawFd>, name: &CStr, flags: libc::c_int, mode: libc::c_uint) -> std::io::Result<OwnedFd> {
    // SAFETY: `name` is NUL-terminated; the returned descriptor is owned below.
    let fd = unsafe {
        match dir {
            Some(dir) => libc::openat(dir, name.as_ptr(), flags | libc::O_CLOEXEC, mode),
            None => libc::open(name.as_ptr(), flags | libc::O_CLOEXEC, mode),
        }
    };
    if fd < 0 {
        return Err(last_error());
    }
    // SAFETY: `fd` was just opened and is owned by nothing else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Dir,
    File,
}

/// The descriptor's file is of `kind`, owned by the effective user, with no group or other bits.
#[allow(clippy::unnecessary_cast)]
fn verify(fd: &OwnedFd, kind: Kind, path: &Path) -> Result<()> {
    // SAFETY: `st` is written by fstat before it is read.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is open and `st` is a valid buffer.
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return Err(store_invalid(format!("cannot inspect {}: {}", path.display(), last_error().kind()), "fstat failed"));
    }
    let format = (st.st_mode as u32) & (libc::S_IFMT as u32);
    let want = match kind {
        Kind::Dir => libc::S_IFDIR as u32,
        Kind::File => libc::S_IFREG as u32,
    };
    if format != want {
        let what = if kind == Kind::Dir { "a directory" } else { "a regular file" };
        return Err(store_invalid(format!("{} is not {what}", path.display()), "wrong file type"));
    }
    // SAFETY: geteuid only reads the process's credentials.
    let euid = unsafe { libc::geteuid() };
    if st.st_uid != euid {
        return Err(store_invalid(format!("{} is owned by uid {}, not by you (uid {euid})", path.display(), st.st_uid), "wrong owner"));
    }
    let mode = (st.st_mode as u32) & 0o7777;
    if mode & 0o077 != 0 {
        let want = if kind == Kind::Dir { "0700" } else { "0600" };
        return Err(store_invalid(format!("{} has mode {mode:04o}; it must give no access to group or others ({want})", path.display()), "group or other permission bits")
            .hint(format!("run `chmod {want} {}` if you trust its contents, or remove it; stack never rewrites a store it refused", path.display())));
    }
    Ok(())
}

/// Map an open failure of a store path to `secret_store_invalid` (a link, a non-directory) or
/// `io`.
fn open_failed(path: &Path, e: std::io::Error) -> StackError {
    match e.raw_os_error() {
        Some(libc::ELOOP) | Some(libc::ENOTDIR) | Some(libc::EMLINK) => {
            store_invalid(format!("{} is a symbolic link or not the expected file type", path.display()), "symbolic link or wrong type")
        }
        _ => StackError::new("io", format!("{}: {}", path.display(), e.kind())),
    }
}

/// An `flock` on `fd`, waiting as long as the caller's deadline allows.
fn lock(fd: &OwnedFd, exclusive: bool, path: &Path) -> Result<()> {
    let op = if exclusive { libc::LOCK_EX } else { libc::LOCK_SH };
    let mut wait = std::time::Duration::from_millis(1);
    loop {
        let interruptible = crate::process::interruptible();
        let flags = if interruptible { op | libc::LOCK_NB } else { op };
        // SAFETY: `fd` is open.
        if unsafe { libc::flock(fd.as_raw_fd(), flags) } == 0 {
            return Ok(());
        }
        let e = last_error();
        match e.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EWOULDBLOCK) if interruptible => {
                if crate::process::expired() {
                    return Err(StackError::new("lock_busy", format!("{} is still locked by another stack command", path.display())));
                }
                std::thread::sleep(crate::process::bounded(wait));
                wait = (wait * 2).min(std::time::Duration::from_millis(50));
            }
            _ => return Err(StackError::new("io", format!("cannot lock {}: {}", path.display(), e.kind()))),
        }
    }
}

/// One project's store under one state directory.
pub struct Store {
    state: PathBuf,
    project: Project,
}

/// Open descriptors of a verified store directory and its held lock.
struct Opened {
    dir: OwnedFd,
    dir_path: PathBuf,
    _lock: Option<OwnedFd>,
}

impl Store {
    pub fn new(state: &Path, root: &Path) -> Result<Self> {
        Ok(Self { state: state.to_path_buf(), project: project(root)? })
    }

    pub fn project(&self) -> &Project {
        &self.project
    }

    fn file(&self, suffix: &str) -> String {
        format!("{}.{suffix}", self.project.key)
    }

    /// Where the store file is (or would be), for messages.
    pub fn path(&self) -> PathBuf {
        canonical_lenient(&self.state).unwrap_or_else(|| self.state.clone()).join(DIR).join(self.file("json"))
    }

    /// Open the store directory for reading: `None` when there is none. Never creates anything.
    fn open_for_read(&self) -> Result<Option<Opened>> {
        let state = match self.state.canonicalize() {
            Ok(state) => state,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(StackError::new("io", format!("{}: {}", self.state.display(), e.kind()))),
        };
        let dir_path = state.join(DIR);
        let state_fd = open_at(None, &cstring(state.as_os_str().as_bytes()), libc::O_RDONLY | libc::O_DIRECTORY, 0)
            .map_err(|e| StackError::new("io", format!("{}: {}", state.display(), e.kind())))?;
        let dir = match open_at(Some(state_fd.as_raw_fd()), c"secrets", libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK, 0) {
            Ok(fd) => fd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(open_failed(&dir_path, e)),
        };
        check_outside(&state, &self.project)?;
        verify(&dir, Kind::Dir, &dir_path)?;
        let lock_path = dir_path.join(self.file("lock"));
        let held = match open_at(Some(dir.as_raw_fd()), &cstring(self.file("lock").as_bytes()), libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK, 0) {
            Ok(fd) => {
                verify(&fd, Kind::File, &lock_path)?;
                lock(&fd, false, &lock_path)?;
                Some(fd)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(open_failed(&lock_path, e)),
        };
        Ok(Some(Opened { dir, dir_path, _lock: held }))
    }

    /// Create (if needed) and open the store directory, holding its lock alone.
    fn open_for_write(&self) -> Result<Opened> {
        let unresolvable = || store_invalid(format!("cannot resolve the state directory {}", self.state.display()), "state directory cannot be resolved");
        check_outside(&canonical_lenient(&self.state).ok_or_else(unresolvable)?, &self.project)?;
        std::fs::create_dir_all(&self.state).map_err(|e| StackError::new("io", format!("{}: {}", self.state.display(), e.kind())))?;
        let state = self.state.canonicalize().map_err(|_| unresolvable())?;
        check_outside(&state, &self.project)?;
        let dir_path = state.join(DIR);
        let state_fd = open_at(None, &cstring(state.as_os_str().as_bytes()), libc::O_RDONLY | libc::O_DIRECTORY, 0)
            .map_err(|e| StackError::new("io", format!("{}: {}", state.display(), e.kind())))?;
        // SAFETY: the name is NUL-terminated and `state_fd` is open.
        if unsafe { libc::mkdirat(state_fd.as_raw_fd(), c"secrets".as_ptr(), 0o700) } != 0 {
            let e = last_error();
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(StackError::new("io", format!("cannot create {}: {}", dir_path.display(), e.kind())));
            }
        }
        let dir = open_at(Some(state_fd.as_raw_fd()), c"secrets", libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK, 0)
            .map_err(|e| open_failed(&dir_path, e))?;
        verify(&dir, Kind::Dir, &dir_path)?;
        let lock_path = dir_path.join(self.file("lock"));
        let fd = open_at(Some(dir.as_raw_fd()), &cstring(self.file("lock").as_bytes()), libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_NONBLOCK, 0o600)
            .map_err(|e| open_failed(&lock_path, e))?;
        verify(&fd, Kind::File, &lock_path)?;
        lock(&fd, true, &lock_path)?;
        Ok(Opened { dir, dir_path, _lock: Some(fd) })
    }

    /// The store file's contents, validated; `None` when there is no file.
    fn load(&self, opened: &Opened) -> Result<Option<Secrets>> {
        let path = opened.dir_path.join(self.file("json"));
        let fd = match open_at(Some(opened.dir.as_raw_fd()), &cstring(self.file("json").as_bytes()), libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK, 0) {
            Ok(fd) => fd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(open_failed(&path, e)),
        };
        verify(&fd, Kind::File, &path)?;
        let mut bytes = Vec::new();
        File::from(fd)
            .take(MAX_INPUT as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| StackError::new("io", format!("cannot read {}: {}", path.display(), e.kind())))?;
        if bytes.len() > MAX_INPUT {
            return Err(store_invalid(format!("{} is larger than 1 MiB", path.display()), "too large"));
        }
        parse(&bytes, &self.project.scope, &path).map(Some)
    }

    /// The stored secrets; `None` when the project has no store.
    pub fn read(&self) -> Result<Option<Secrets>> {
        match self.open_for_read()? {
            Some(opened) => self.load(&opened),
            None => Ok(None),
        }
    }

    /// Read, change and (when `change` altered anything) replace the store, all under its lock.
    pub fn update<T>(&self, change: impl FnOnce(&mut BTreeMap<String, String>) -> Result<T>) -> Result<T> {
        let opened = self.open_for_write()?;
        let before = self.load(&opened)?.unwrap_or_default().0;
        let mut after = before.clone();
        let out = change(&mut after)?;
        if after != before {
            if after.len() > MAX_KEYS {
                return Err(dotenv::invalid(0, "the store would hold more than 1000 keys", None));
            }
            self.replace(&opened, &after)?;
        }
        Ok(out)
    }

    /// Write `secrets` to the staging file, sync it, and rename it over the store, relative to
    /// the verified directory. The staging file is removed on any failure.
    fn replace(&self, opened: &Opened, secrets: &BTreeMap<String, String>) -> Result<()> {
        let staging = cstring(self.file("staging").as_bytes());
        let target = cstring(self.file("json").as_bytes());
        let staging_path = opened.dir_path.join(self.file("staging"));
        let dir = opened.dir.as_raw_fd();
        let io = |what: &str, e: std::io::Error| StackError::new("io", format!("cannot {what} {}: {}", staging_path.display(), e.kind()));
        // A staging file a crashed writer left behind (the lock is ours now).
        // SAFETY: the name is NUL-terminated and `dir` is open.
        unsafe { libc::unlinkat(dir, staging.as_ptr(), 0) };
        let body = serde_json::to_vec_pretty(&StoreFile { schema_version: SCHEMA_VERSION, scope: &self.project.scope, secrets }).expect("the store serializes");
        let fd = open_at(Some(dir), &staging, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW, 0o600).map_err(|e| open_failed(&staging_path, e))?;
        let written = (|| {
            verify(&fd, Kind::File, &staging_path)?;
            let mut file = File::from(fd);
            file.write_all(&body).and_then(|()| file.write_all(b"\n")).map_err(|e| io("write", e))?;
            file.sync_all().map_err(|e| io("sync", e))?;
            // SAFETY: both names are NUL-terminated and `dir` is open.
            if unsafe { libc::renameat(dir, staging.as_ptr(), dir, target.as_ptr()) } != 0 {
                return Err(io("rename", last_error()));
            }
            Ok(())
        })();
        if written.is_err() {
            // SAFETY: as above.
            unsafe { libc::unlinkat(dir, staging.as_ptr(), 0) };
            return written;
        }
        // SAFETY: `dir` is open; a failed directory sync leaves the rename in place.
        unsafe { libc::fsync(dir) };
        Ok(())
    }
}

#[derive(Serialize)]
struct StoreFile<'a> {
    schema_version: u64,
    scope: &'a Value,
    secrets: &'a BTreeMap<String, String>,
}

/// Validate a store file. Every refusal is stack's own text: nothing of the file is quoted.
fn parse(bytes: &[u8], scope: &Value, path: &Path) -> Result<Secrets> {
    let refuse = |what: &str| store_invalid(format!("{} {what}; it was not changed", path.display()), what);
    let Ok(Value::Object(object)) = serde_json::from_slice::<Value>(bytes) else {
        return Err(refuse("is not a JSON object"));
    };
    if object.get("schema_version") != Some(&json!(SCHEMA_VERSION)) {
        return Err(refuse("has an unknown or missing schema_version"));
    }
    if object.get("scope") != Some(scope) {
        return Err(refuse("belongs to another project (its scope does not match this one)"));
    }
    let Some(entries) = object.get("secrets").and_then(Value::as_object) else {
        return Err(refuse("has no secrets object"));
    };
    if entries.len() > MAX_KEYS {
        return Err(refuse("holds more than 1000 keys"));
    }
    let mut out = BTreeMap::new();
    for (key, value) in entries {
        if dotenv::name_problem(key).is_some() {
            return Err(refuse("holds an invalid key name"));
        }
        match value.as_str() {
            Some(v) if dotenv::value_problem(v).is_none() => {
                out.insert(key.clone(), v.to_string());
            }
            _ => return Err(refuse(&format!("holds an invalid value for {key}"))),
        }
    }
    Ok(Secrets(out))
}

/// How a key changed.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Change {
    Added,
    Updated,
    Unchanged,
}

fn upsert(map: &mut BTreeMap<String, String>, key: &str, value: String) -> Change {
    match map.insert(key.to_string(), value.clone()) {
        None => Change::Added,
        Some(old) if old == value => Change::Unchanged,
        Some(_) => Change::Updated,
    }
}

#[derive(Debug, Serialize)]
pub struct ImportReport {
    /// The file's keys, sorted.
    pub keys: Vec<String>,
    pub added: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub store: PathBuf,
}

/// Parse a dotenv file and upsert every key, or change nothing.
pub fn import(state: &Path, root: &Path, bytes: &[u8]) -> Result<ImportReport> {
    let parsed = dotenv::parse(bytes)?;
    let store = Store::new(state, root)?;
    let mut keys: Vec<String> = parsed.iter().map(|(k, _)| k.clone()).collect();
    keys.sort();
    let (mut added, mut updated, mut unchanged) = (0, 0, 0);
    store.update(|map| {
        for (key, value) in parsed {
            match upsert(map, &key, value) {
                Change::Added => added += 1,
                Change::Updated => updated += 1,
                Change::Unchanged => unchanged += 1,
            }
        }
        Ok(())
    })?;
    Ok(ImportReport { keys, added, updated, unchanged, store: store.path() })
}

#[derive(Debug, Serialize)]
pub struct SetReport {
    pub key: String,
    pub change: Change,
    pub store: PathBuf,
}

/// `invalid_secret` unless `key` may be stored; an invalid token is never repeated.
pub fn check_name(key: &str) -> Result<()> {
    match dotenv::name_problem(key) {
        None => Ok(()),
        Some(why) => {
            let shown = if super::valid_name(key) { key } else { "<not a variable name>" };
            Err(StackError::new("invalid_secret", format!("cannot store {shown}: {why}")).with_detail(json!({ "key": shown, "reason": why })))
        }
    }
}

/// Store one value, checked by the same rules as an imported one.
pub fn set(state: &Path, root: &Path, key: &str, value: String) -> Result<SetReport> {
    check_name(key)?;
    if let Some(why) = dotenv::value_problem(&value) {
        return Err(StackError::new("secret_import_invalid", format!("cannot store {key}: {why}; nothing was changed"))
            .hint("pipe the value on stdin: one value, at most 64 KiB of UTF-8 without NUL bytes")
            .with_detail(json!({ "key": key, "reason": why })));
    }
    let store = Store::new(state, root)?;
    let change = store.update(|map| Ok(upsert(map, key, value)))?;
    Ok(SetReport { key: key.to_string(), change, store: store.path() })
}

#[derive(Debug, Serialize)]
pub struct ListReport {
    pub keys: Vec<String>,
    pub store: PathBuf,
}

/// Stored names, sorted. Never creates the store.
pub fn list(state: &Path, root: &Path) -> Result<ListReport> {
    let store = Store::new(state, root)?;
    let keys = store.read()?.map(|s| s.keys()).unwrap_or_default();
    Ok(ListReport { keys, store: store.path() })
}

#[derive(Debug, Serialize)]
pub struct RmReport {
    pub key: String,
    pub removed: bool,
}

/// Remove one key; `secret_missing` when the store does not hold it.
pub fn rm(state: &Path, root: &Path, key: &str) -> Result<RmReport> {
    if !super::valid_name(key) {
        return Err(super::malformed(&[key.to_string()]).unwrap_err());
    }
    let missing = || {
        StackError::new("secret_missing", format!("the secret store does not hold {key}"))
            .hint("`stack secrets list` shows the stored names")
            .with_detail(json!({ "key": key, "reason": "not in the store" }))
    };
    let store = Store::new(state, root)?;
    // Without a store there is nothing to remove, and nothing is created to say so.
    if store.read()?.is_none_or(|s| !s.contains(key)) {
        return Err(missing());
    }
    store.update(|map| map.remove(key).map(drop).ok_or_else(missing))?;
    Ok(RmReport { key: key.to_string(), removed: true })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_fresh_store_is_private_and_round_trips() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, root) = (tmp.path().join("state"), tmp.path().join("app"));
        std::fs::create_dir_all(&root).unwrap();
        assert!(list(&state, &root).unwrap().keys.is_empty());
        assert!(!state.exists(), "a read created the state directory");
        set(&state, &root, "API_KEY", "fake-stripe-key-0001".into()).unwrap();
        let dir = state.join(DIR);
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        let files: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(files.len(), 2, "{files:?}");
        for f in &files {
            assert_eq!(std::fs::metadata(dir.join(f)).unwrap().permissions().mode() & 0o777, 0o600, "{f}");
        }
        let s = Store::new(&state, &root).unwrap().read().unwrap().unwrap();
        assert_eq!(s.get("API_KEY"), Some("fake-stripe-key-0001"));
        assert_eq!(format!("{s:?}"), r#"Secrets { keys: ["API_KEY"] }"#);
        assert_eq!(set(&state, &root, "API_KEY", "fake-stripe-key-0001".into()).unwrap().change, Change::Unchanged);
    }

    #[test]
    fn corrupt_or_foreign_files_are_refused_without_quoting_them() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, root) = (tmp.path().join("state"), tmp.path().join("app"));
        std::fs::create_dir_all(&root).unwrap();
        set(&state, &root, "API_KEY", "fake-stripe-key-0001".into()).unwrap();
        let path = Store::new(&state, &root).unwrap().path();
        for body in [
            "{ fake-sentinel-never-leak-9999".to_string(),
            r#"{"schema_version":2,"secrets":{"A":"fake-sentinel-never-leak-9999"}}"#.to_string(),
            r#"{"schema_version":1,"scope":{"kind":"checkout","checkout":"/elsewhere"},"secrets":{}}"#.to_string(),
        ] {
            std::fs::write(&path, &body).unwrap();
            let e = list(&state, &root).unwrap_err();
            assert_eq!(e.code, "secret_store_invalid");
            let e2 = set(&state, &root, "OTHER", "fake-other-0002".into()).unwrap_err();
            assert_eq!(e2.code, "secret_store_invalid");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), body, "a refused store was rewritten");
            let text = serde_json::to_string(&e).unwrap() + &e.to_string();
            assert!(!text.contains("fake-sentinel"), "{text}");
        }
    }
}
