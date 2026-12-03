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
    /// Directories the store must not be in: the project, its worktree and its Git directories.
    /// Linked worktrees are added from the repository's own inventory when the store is opened.
    pub forbidden: Vec<PathBuf>,
    /// The repository's common directory, inside Git.
    common_dir: Option<PathBuf>,
}

/// The project at `root` (canonicalized here) and where its store may not live. Reads Git's
/// files only; no `git` process runs, so nothing in the environment (`GIT_DIR`) can redirect it.
pub fn project(root: &Path) -> Result<Project> {
    let root = root.canonicalize().map_err(|e| StackError::new("dir_not_found", format!("{}: {e}", root.display())))?;
    let mut forbidden = vec![root.clone()];
    let dirs = crate::gitdir::locate(&root);
    let common_dir = dirs.as_ref().map(|d| d.common_dir.clone());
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
    Ok(Project { key, scope, forbidden, common_dir })
}

fn store_invalid(message: impl Into<String>, reason: &str) -> StackError {
    StackError::new("secret_store_invalid", message)
        .hint("the store must be a directory of mode exactly 0700 holding single-link files of mode exactly 0600, owned by you, without ACL entries, not links, outside every worktree and Git directory; stack never rewrites a store it refused: fix or remove it")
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

/// The linked worktrees Git records under `<common>/worktrees/*/gitdir`, read from disk. Any
/// failure to read the inventory is an error: it must never read as "no worktrees".
fn linked_worktrees(common: &Path) -> std::io::Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(common.join("worktrees")) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry?.path();
        let mut text = Vec::new();
        File::open(entry.join("gitdir"))?.take(4096).read_to_end(&mut text)?;
        let line = text.split(|&b| b == b'\n').next().unwrap_or_default();
        let dot_git = Path::new(std::ffi::OsStr::from_bytes(line));
        if dot_git.as_os_str().is_empty() {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "empty gitdir"));
        }
        let dot_git = if dot_git.is_absolute() { dot_git.to_path_buf() } else { entry.join(dot_git) };
        let worktree = dot_git.parent().map(Path::to_path_buf).ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "gitdir has no parent"))?;
        out.push(canonical_lenient(&worktree).unwrap_or(worktree));
    }
    Ok(out)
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
fn check_outside(state: &Path, project: &Project) -> Result<()> {
    let store = state.join(DIR);
    let refuse = |dir: &Path, why: &str| {
        store_invalid(format!("the secret store {} would be inside {} ({why}), where the workspace can read it", store.display(), dir.display()), "inside a worktree or Git directory")
            .hint("set STACK_STATE_DIR (or XDG_STATE_HOME) to a directory outside every Git worktree and Git directory")
    };
    let unreadable = |dir: &Path| store_invalid(format!("cannot tell whether {} is inside a Git worktree: {} cannot be read", store.display(), dir.display()), "placement cannot be checked");
    for dir in store.ancestors() {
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
        if store.starts_with(dir) {
            return Err(refuse(dir, "the project, a worktree or its Git directory"));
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

fn fstat(fd: &OwnedFd) -> std::io::Result<libc::stat> {
    // SAFETY: `st` is written by fstat before it is read; `fd` is open.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return Err(last_error());
    }
    Ok(st)
}

/// What `name` in the directory `dir` is now, without following a link.
fn stat_at(dir: &OwnedFd, name: &CStr) -> std::io::Result<libc::stat> {
    // SAFETY: as for `fstat`; `name` is NUL-terminated.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatat(dir.as_raw_fd(), name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Err(last_error());
    }
    Ok(st)
}

/// The open descriptor is the object `path` names now (same device and inode).
fn same_as_path(fd: &OwnedFd, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fstat(fd), std::fs::symlink_metadata(path)) {
        #[allow(clippy::unnecessary_cast)]
        (Ok(open), Ok(now)) => open.st_dev as u64 == now.dev() && open.st_ino as u64 == now.ino(),
        _ => false,
    }
}

/// The open descriptor is the file `name` in `dir` names now.
fn same_as_entry(fd: &OwnedFd, dir: &OwnedFd, name: &CStr) -> bool {
    match (fstat(fd), stat_at(dir, name)) {
        (Ok(open), Ok(now)) => open.st_dev == now.st_dev && open.st_ino == now.st_ino,
        _ => false,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Dir,
    File,
}

/// macOS extended ACLs, which `fstat`'s mode does not show.
#[cfg(target_os = "macos")]
mod acl {
    use std::os::raw::{c_int, c_uint, c_void};
    extern "C" {
        fn acl_get_fd_np(fd: c_int, kind: c_uint) -> *mut c_void;
        fn acl_get_entry(acl: *mut c_void, entry_id: c_int, entry: *mut *mut c_void) -> c_int;
        fn acl_free(obj: *mut c_void) -> c_int;
    }
    /// `ACL_TYPE_EXTENDED` and `ACL_FIRST_ENTRY` in `<sys/acl.h>`.
    const ACL_TYPE_EXTENDED: c_uint = 0x0000_0100;
    const ACL_FIRST_ENTRY: c_int = 0;

    /// Whether the descriptor's file carries any extended ACL entry. A failed query (other than
    /// "no ACL") is an error.
    pub fn has_entries(fd: c_int) -> std::io::Result<bool> {
        // SAFETY: `fd` is open; the returned ACL is freed below.
        let acl = unsafe { acl_get_fd_np(fd, ACL_TYPE_EXTENDED) };
        if acl.is_null() {
            let e = std::io::Error::last_os_error();
            return if e.raw_os_error() == Some(libc::ENOENT) { Ok(false) } else { Err(e) };
        }
        let mut entry: *mut c_void = std::ptr::null_mut();
        // SAFETY: `acl` is a valid ACL and `entry` a valid out pointer.
        let found = unsafe { acl_get_entry(acl, ACL_FIRST_ENTRY, &mut entry) } == 0;
        // SAFETY: `acl` came from acl_get_fd_np and is freed once.
        unsafe { acl_free(acl) };
        Ok(found)
    }
}

/// The descriptor's file is of `kind`, owned by the effective user, of mode exactly 0700 (a
/// directory) or 0600 (a file), with one link (a file), and on macOS without ACL entries.
///
/// On Linux a POSIX ACL entry for another user or group sets the mask, which `fstat` reports in
/// the group bits, so the mode check refuses it (`tests/secrets_store.rs` covers this).
#[allow(clippy::unnecessary_cast)]
fn verify(fd: &OwnedFd, kind: Kind, path: &Path) -> Result<()> {
    let st = fstat(fd).map_err(|e| store_invalid(format!("cannot inspect {}: {}", path.display(), e.kind()), "fstat failed"))?;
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
    let (exact, shown) = if kind == Kind::Dir { (0o700, "0700") } else { (0o600, "0600") };
    if mode != exact {
        return Err(store_invalid(format!("{} has mode {mode:04o}; it must be exactly {shown}", path.display()), "mode is not exactly 0700/0600")
            .hint(format!("run `chmod {shown} {}` if you trust its contents, or remove it; stack never rewrites a store it refused", path.display())));
    }
    if kind == Kind::File && st.st_nlink as u64 != 1 {
        return Err(store_invalid(format!("{} has {} hard links; it must have exactly one", path.display(), st.st_nlink), "more than one link"));
    }
    #[cfg(target_os = "macos")]
    match acl::has_entries(fd.as_raw_fd()) {
        Ok(false) => {}
        Ok(true) => {
            return Err(store_invalid(format!("{} carries an access control list, which can give others access its mode does not show", path.display()), "ACL entries")
                .hint(format!("remove the ACL (`chmod -N {}`) if you trust its contents, or remove it", path.display())))
        }
        Err(e) => return Err(store_invalid(format!("cannot read the access control list of {}: {}", path.display(), e.kind()), "ACL cannot be read")),
    }
    Ok(())
}

/// Map an open failure of a store path: a link, a non-directory or a permission failure is
/// `secret_store_invalid`; anything else `io`.
fn open_failed(path: &Path, e: std::io::Error) -> StackError {
    match e.raw_os_error() {
        Some(libc::ELOOP) | Some(libc::ENOTDIR) | Some(libc::EMLINK) => {
            store_invalid(format!("{} is a symbolic link or not the expected file type", path.display()), "symbolic link or wrong type")
        }
        Some(libc::EACCES) | Some(libc::EPERM) => store_invalid(format!("{} cannot be opened: permission denied", path.display()), "permission denied"),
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

/// How often a lock file that is replaced while being locked is opened again.
const LOCK_ATTEMPTS: usize = 10;

/// One project's store under one state directory.
pub struct Store {
    state: PathBuf,
    project: Project,
}

/// Open descriptors of a verified store directory and its held lock.
struct Opened {
    dir: OwnedFd,
    dir_path: PathBuf,
    lock: Option<OwnedFd>,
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

    /// Open the canonical state directory without following a link and confirm it is the
    /// directory `state` names (the one whose placement was checked).
    fn open_state(state: &Path) -> Result<OwnedFd> {
        let fd = open_at(None, &cstring(state.as_os_str().as_bytes()), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW, 0)
            .map_err(|e| open_failed(state, e))?;
        if !same_as_path(&fd, state) {
            return Err(store_invalid(format!("{} changed while it was being opened", state.display()), "state directory replaced"));
        }
        Ok(fd)
    }

    /// Open `secrets` in the state directory without following a link, confirm it is the
    /// directory the checked path names, and verify it. `None` when it does not exist.
    fn open_dir(state_fd: &OwnedFd, dir_path: &Path) -> Result<Option<OwnedFd>> {
        let dir = match open_at(Some(state_fd.as_raw_fd()), c"secrets", libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK, 0) {
            Ok(fd) => fd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(open_failed(dir_path, e)),
        };
        if !same_as_path(&dir, dir_path) {
            return Err(store_invalid(format!("{} changed while it was being opened", dir_path.display()), "store directory replaced"));
        }
        verify(&dir, Kind::Dir, dir_path)?;
        Ok(Some(dir))
    }

    /// Open, verify and lock the lock file, confirming after the lock is held that it is still
    /// the file at its name (one removed or replaced meanwhile locks nothing another command
    /// would see). `None` when it does not exist and `create` is false.
    fn take_lock(&self, dir: &OwnedFd, dir_path: &Path, exclusive: bool) -> Result<Option<OwnedFd>> {
        let name = cstring(self.file("lock").as_bytes());
        let lock_path = dir_path.join(self.file("lock"));
        let flags = if exclusive { libc::O_RDWR | libc::O_CREAT } else { libc::O_RDONLY };
        for _ in 0..LOCK_ATTEMPTS {
            let fd = match open_at(Some(dir.as_raw_fd()), &name, flags | libc::O_NOFOLLOW | libc::O_NONBLOCK, 0o600) {
                Ok(fd) => fd,
                Err(e) if !exclusive && e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                // Seen on macOS: an O_CREAT open racing other processes creating the same new
                // name fails with ENOENT once while the directory is intact; try again.
                Err(e) if exclusive && e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(open_failed(&lock_path, e)),
            };
            verify(&fd, Kind::File, &lock_path)?;
            lock(&fd, exclusive, &lock_path)?;
            if same_as_entry(&fd, dir, &name) {
                return Ok(Some(fd));
            }
        }
        Err(store_invalid(format!("{} keeps being replaced or removed while stack locks it", lock_path.display()), "lock file replaced"))
    }

    /// Open the store directory for reading: `None` when there is none. Never creates anything.
    fn open_for_read(&self) -> Result<Option<Opened>> {
        let state = match self.state.canonicalize() {
            Ok(state) => state,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(open_failed(&self.state, e)),
        };
        let dir_path = state.join(DIR);
        let state_fd = Self::open_state(&state)?;
        if !present(&dir_path).map_err(|e| open_failed(&dir_path, e))? {
            return Ok(None);
        }
        check_outside(&state, &self.project)?;
        let Some(dir) = Self::open_dir(&state_fd, &dir_path)? else { return Ok(None) };
        let lock = self.take_lock(&dir, &dir_path, false)?;
        Ok(Some(Opened { dir, dir_path, lock }))
    }

    /// Create (if needed) and open the store directory, holding its lock alone.
    fn open_for_write(&self) -> Result<Opened> {
        let unresolvable = || store_invalid(format!("cannot resolve the state directory {}", self.state.display()), "state directory cannot be resolved");
        check_outside(&canonical_lenient(&self.state).ok_or_else(unresolvable)?, &self.project)?;
        std::fs::create_dir_all(&self.state).map_err(|e| open_failed(&self.state, e))?;
        let state = self.state.canonicalize().map_err(|_| unresolvable())?;
        check_outside(&state, &self.project)?;
        let dir_path = state.join(DIR);
        let state_fd = Self::open_state(&state)?;
        // SAFETY: the name is NUL-terminated and `state_fd` is open.
        if unsafe { libc::mkdirat(state_fd.as_raw_fd(), c"secrets".as_ptr(), 0o700) } != 0 {
            let e = last_error();
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(open_failed(&dir_path, e));
            }
        }
        let dir = Self::open_dir(&state_fd, &dir_path)?.ok_or_else(|| store_invalid(format!("{} vanished while it was being opened", dir_path.display()), "store directory removed"))?;
        let lock = self.take_lock(&dir, &dir_path, true)?;
        Ok(Opened { dir, dir_path, lock })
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
    /// A change whose file would exceed what a reader accepts (1 MiB with its final newline) or
    /// hold more than 1000 keys is refused (`secret_import_invalid`) before anything is written.
    pub fn update<T>(&self, change: impl FnOnce(&mut BTreeMap<String, String>) -> Result<T>) -> Result<T> {
        let opened = self.open_for_write()?;
        let before = self.load(&opened)?.unwrap_or_default().0;
        let mut after = before.clone();
        let out = change(&mut after)?;
        if after != before {
            if after.len() > MAX_KEYS {
                return Err(dotenv::invalid(0, "the store would hold more than 1000 keys", None));
            }
            let mut body = serialize(&self.project.scope, &after);
            body.push(b'\n');
            if body.len() > MAX_INPUT {
                return Err(dotenv::invalid(0, "the store file would be larger than 1 MiB once written (values are JSON-escaped)", None));
            }
            self.replace(&opened, &body)?;
        }
        Ok(out)
    }

    /// Write `body` to the private staging file, sync it, and rename it over the store, relative
    /// to the verified directory, after confirming the lock is still the file at its name. The
    /// staging file is removed on any failure (a crash can leave it, mode 0600, until the next
    /// write removes it).
    fn replace(&self, opened: &Opened, body: &[u8]) -> Result<()> {
        let staging = cstring(self.file("staging").as_bytes());
        let target = cstring(self.file("json").as_bytes());
        let lock_name = cstring(self.file("lock").as_bytes());
        let staging_path = opened.dir_path.join(self.file("staging"));
        let dir = opened.dir.as_raw_fd();
        let io = |what: &str, e: std::io::Error| StackError::new("io", format!("cannot {what} {}: {}", staging_path.display(), e.kind()));
        // A staging file a crashed writer left behind (the lock is ours now).
        // SAFETY: the name is NUL-terminated and `dir` is open.
        unsafe { libc::unlinkat(dir, staging.as_ptr(), 0) };
        let fd = open_at(Some(dir), &staging, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW, 0o600).map_err(|e| open_failed(&staging_path, e))?;
        let written = (|| {
            verify(&fd, Kind::File, &staging_path)?;
            let mut file = File::from(fd);
            file.write_all(body).map_err(|e| io("write", e))?;
            file.sync_all().map_err(|e| io("sync", e))?;
            let held = opened.lock.as_ref().is_some_and(|l| same_as_entry(l, &opened.dir, &lock_name));
            if !held {
                return Err(store_invalid(format!("{} was replaced while stack held it; nothing was written", opened.dir_path.join(self.file("lock")).display()), "lock file replaced"));
            }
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
        // SAFETY: `dir` is open.
        if unsafe { libc::fsync(dir) } != 0 {
            return Err(StackError::new(
                "io",
                format!("the store {} was written, but syncing its directory failed ({}); the change may not survive a crash", opened.dir_path.join(self.file("json")).display(), last_error().kind()),
            )
            .hint("run the command again once the filesystem is healthy; repeating it is safe"));
        }
        Ok(())
    }
}

/// The store file's bytes for `secrets`, without the final newline.
fn serialize(scope: &Value, secrets: &BTreeMap<String, String>) -> Vec<u8> {
    serde_json::to_vec_pretty(&StoreFile { schema_version: SCHEMA_VERSION, scope, secrets }).expect("the store serializes")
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
    // A token that is not a variable name is never repeated: it may be a mistyped value.
    if !super::valid_name(key) {
        return Err(StackError::new("invalid_secret", "cannot remove <not a variable name>: secret names match [A-Z_][A-Z0-9_]*")
            .with_detail(json!({ "key": "<not a variable name>", "reason": "not an environment variable name ([A-Z_][A-Z0-9_]*)" })));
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
