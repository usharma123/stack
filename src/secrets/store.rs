//! The built-in secret store: one file per project under the state directory, shared by every
//! worktree of a repository, outside all of them.
//!
//! The project's key mirrors the snapshot store's: inside Git, the repository's common
//! directory and the project's subdirectory within the worktree; outside Git, the checkout's
//! path. Linked worktrees of one repository therefore share a store; separate clones and
//! separate subprojects of a monorepo do not.
//!
//! Layout: `<state>/secrets/` (mode 0700), `<key>.json` (0600), `<key>.lock` (0600) and, only
//! while a write is in progress, `<key>.<lock-inode>.staging` (0600). Every file is opened with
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
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use super::placement::{canonical_lenient, check_outside, project, Project};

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

pub(super) fn store_invalid(message: impl Into<String>, reason: &str) -> StackError {
    StackError::new("secret_store_invalid", message)
        .hint("the store must be a directory of mode exactly 0700 holding single-link files of mode exactly 0600, owned by you, with no extended ACLs on macOS, outside every worktree and Git directory. Stack never rewrites a store it refused")
        .with_detail(json!({ "reason": reason }))
}

/// Names here consist solely of the hex project key, inode digits and fixed suffixes.
fn cstring(name: &str) -> CString {
    CString::new(name).expect("internal file name")
}

fn open_at(dir: &File, name: &CStr, flags: libc::c_int) -> std::io::Result<File> {
    let flags = flags | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY;
    // SAFETY: name is NUL-terminated and dir is open. Mode is passed as a promoted integer.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags, 0o600 as libc::c_uint) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: fd was just opened and is owned by nothing else.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn same_as_path(fd: &File, path: &Path) -> bool {
    match (fd.metadata(), std::fs::symlink_metadata(path)) {
        (Ok(open), Ok(now)) => open.dev() == now.dev() && open.ino() == now.ino(),
        _ => false,
    }
}

/// Compare with the name in the pinned directory even if its path has been replaced.
#[allow(clippy::unnecessary_cast)]
fn same_as_entry(fd: &File, dir: &File, name: &CStr) -> bool {
    let Ok(open) = fd.metadata() else { return false };
    // SAFETY: fstatat writes the stat for the NUL-terminated name in this open directory.
    unsafe {
        let mut now: libc::stat = std::mem::zeroed();
        libc::fstatat(dir.as_raw_fd(), name.as_ptr(), &mut now, libc::AT_SYMLINK_NOFOLLOW) == 0
            && open.dev() == now.st_dev as u64 && open.ino() == now.st_ino as u64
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
        let found = if unsafe { acl_get_entry(acl, ACL_FIRST_ENTRY, &mut entry) } == 0 {
            Ok(true)
        } else {
            let e = std::io::Error::last_os_error();
            // A valid but empty ACL has no first entry.
            if e.raw_os_error() == Some(libc::EINVAL) { Ok(false) } else { Err(e) }
        };
        // SAFETY: `acl` came from acl_get_fd_np and is freed once.
        unsafe { acl_free(acl) };
        found
    }
}

/// The descriptor's file is of `kind`, owned by the effective user, of mode exactly 0700 (a
/// directory) or 0600 (a file), with one link (a file), and on macOS without ACL entries.
///
/// On Linux the POSIX ACL mask is reflected in the group bits. The mode check refuses
/// any effective access for named users and groups (`tests/secrets_store.rs` covers this).
fn verify(fd: &File, kind: Kind, path: &Path) -> Result<()> {
    let st = fd.metadata().map_err(|e| store_invalid(format!("cannot inspect {}: {}", path.display(), e.kind()), "fstat failed"))?;
    if (kind == Kind::Dir && !st.is_dir()) || (kind == Kind::File && !st.is_file()) {
        let what = if kind == Kind::Dir { "a directory" } else { "a regular file" };
        return Err(store_invalid(format!("{} is not {what}", path.display()), "wrong file type"));
    }
    // SAFETY: geteuid only reads the process's credentials.
    let euid = unsafe { libc::geteuid() };
    if st.uid() != euid {
        return Err(store_invalid(format!("{} is owned by uid {}, not by you (uid {euid})", path.display(), st.uid()), "wrong owner"));
    }
    let mode = st.mode() & 0o7777;
    let (exact, shown) = if kind == Kind::Dir { (0o700, "0700") } else { (0o600, "0600") };
    if mode != exact {
        return Err(store_invalid(format!("{} has mode {mode:04o}; it must be exactly {shown}", path.display()), "mode is not exactly 0700/0600")
            .hint(format!("run `chmod {shown} {}` if you trust its contents, or remove it; stack never rewrites a store it refused", path.display())));
    }
    if kind == Kind::File && st.nlink() != 1 {
        return Err(store_invalid(format!("{} has {} hard links; it must have exactly one", path.display(), st.nlink()), "more than one link"));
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

/// How often a lock file that is replaced while being locked is opened again.
const LOCK_ATTEMPTS: usize = 10;

/// One project's store under one state directory.
pub struct Store {
    state: PathBuf,
    project: Project,
}

/// Open descriptors of a verified store directory and its held lock.
struct Opened {
    state: File,
    dir: File,
    dir_path: PathBuf,
    lock: Option<File>,
}

impl Opened {
    /// Both descriptors are pinned before placement is checked. Recheck their identities
    /// after validation, after any lock wait and immediately before publishing a replacement.
    fn check_identity(&self) -> Result<()> {
        if !same_as_path(&self.state, self.dir_path.parent().expect("under state")) ||
            !same_as_entry(&self.dir, &self.state, c"secrets") ||
            !same_as_path(&self.dir, &self.dir_path) {
            return Err(store_invalid("the state or secrets directory changed during the operation", "directory replaced"));
        }
        Ok(())
    }

    /// Writers holding different locks, even after external lock replacement, cannot
    /// interfere with one another's staging files. A successor on the same lock can clean
    /// up an interrupted write. Inodes cannot be reused while their files are held open.
    fn staging(&self, key: &str) -> Result<String> {
        let lock = self.lock.as_ref().expect("writer holds the lock");
        let meta = lock.metadata().map_err(|e| open_failed(&self.dir_path, e))?;
        Ok(format!("{key}.{}.staging", meta.ino()))
    }
}

impl Store {
    pub fn new(state: &Path, root: &Path) -> Result<Self> {
        Ok(Self { state: state.to_path_buf(), project: project(root)? })
    }

    fn file(&self, suffix: &str) -> String {
        format!("{}.{suffix}", self.project.key)
    }

    /// Where the store file is (or would be), for messages.
    pub fn path(&self) -> PathBuf {
        canonical_lenient(&self.state).unwrap_or_else(|| self.state.clone()).join(DIR).join(self.file("json"))
    }

    /// Hold the directories first, then validate the placement of those same directories.
    /// The initial check on writes also avoids creating a missing directory in a worktree.
    fn open(&self, write: bool) -> Result<Option<Opened>> {
        if write {
            let path = canonical_lenient(&self.state)
                .ok_or_else(|| store_invalid("cannot resolve the state directory", "unresolved state directory"))?;
            check_outside(&path, &self.project)?;
            std::fs::create_dir_all(&self.state).map_err(|e| open_failed(&self.state, e))?;
        }
        let path = match self.state.canonicalize() {
            Ok(path) => path,
            Err(e) if !write && e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(open_failed(&self.state, e)),
        };
        let state = File::options().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(&path)
            .map_err(|e| open_failed(&path, e))?;
        let dir_path = path.join(DIR);
        if write {
            // SAFETY: the name is NUL-terminated and state is an open directory.
            if unsafe { libc::mkdirat(state.as_raw_fd(), c"secrets".as_ptr(), 0o700) } != 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err(open_failed(&dir_path, e));
                }
            }
        }
        let dir = match open_at(&state, c"secrets", libc::O_RDONLY | libc::O_DIRECTORY) {
            Ok(dir) => dir,
            Err(e) if !write && e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(open_failed(&dir_path, e)),
        };
        let mut opened = Opened { state, dir, dir_path, lock: None };
        verify(&opened.dir, Kind::Dir, &opened.dir_path)?;
        opened.check_identity()?;
        check_outside(&path, &self.project)?;
        opened.check_identity()?;
        opened.lock = self.take_lock(&opened.dir, &opened.dir_path, write)?;
        opened.check_identity()?;
        verify(&opened.dir, Kind::Dir, &opened.dir_path)?;
        Ok(Some(opened))
    }

    /// Open, verify and lock the lock file, confirming after the lock is held that it is still
    /// the file at its name (one removed or replaced meanwhile locks nothing another command
    /// would see). `None` when it does not exist and `create` is false.
    fn take_lock(&self, dir: &File, dir_path: &Path, exclusive: bool) -> Result<Option<File>> {
        let name = cstring(&self.file("lock"));
        let lock_path = dir_path.join(self.file("lock"));
        let flags = if exclusive { libc::O_RDWR | libc::O_CREAT } else { libc::O_RDONLY };
        for _ in 0..LOCK_ATTEMPTS {
            let fd = match open_at(dir, &name, flags) {
                Ok(fd) => fd,
                Err(e) if !exclusive && e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                // Seen on macOS: an O_CREAT open racing other processes creating the same new
                // name fails with ENOENT once while the directory is intact; try again.
                Err(e) if exclusive && e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(open_failed(&lock_path, e)),
            };
            verify(&fd, Kind::File, &lock_path)?;
            use crate::state::LockMode;
            let mode = if exclusive { LockMode::Exclusive } else { LockMode::Shared };
            mode.acquire(&fd, &lock_path)?;
            if same_as_entry(&fd, dir, &name) {
                verify(&fd, Kind::File, &lock_path)?;
                return Ok(Some(fd));
            }
        }
        Err(store_invalid(format!("{} keeps being replaced or removed while stack locks it", lock_path.display()), "lock file replaced"))
    }

    /// The store file's contents, validated; `None` when there is no file.
    fn load(&self, opened: &Opened) -> Result<Option<Secrets>> {
        let path = opened.dir_path.join(self.file("json"));
        let fd = match open_at(&opened.dir, &cstring(&self.file("json")), libc::O_RDONLY) {
            Ok(fd) => fd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(open_failed(&path, e)),
        };
        verify(&fd, Kind::File, &path)?;
        let mut bytes = Vec::new();
        fd.take(MAX_INPUT as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| StackError::new("io", format!("cannot read {}: {}", path.display(), e.kind())))?;
        if bytes.len() > MAX_INPUT {
            return Err(store_invalid(format!("{} is larger than 1 MiB", path.display()), "too large"));
        }
        parse(&bytes, &self.project.scope, &path).map(Some)
    }

    /// The stored secrets; `None` when the project has no store.
    pub fn read(&self) -> Result<Option<Secrets>> {
        match self.open(false)? {
            Some(opened) => self.load(&opened),
            None => Ok(None),
        }
    }

    /// Read, change and (when `change` altered anything) replace the store, all under its lock.
    /// A change whose file would exceed what a reader accepts (1 MiB with its final newline) or
    /// hold more than 1000 keys is refused (`secret_import_invalid`) before anything is written.
    fn update<T>(&self, change: impl FnOnce(&mut BTreeMap<String, String>) -> Result<T>) -> Result<T> {
        let opened = self.open(true)?.expect("writer creates the store directory");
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
        // Also sync a no-op retry. A prior rename may have succeeded while its sync failed.
        sync_directories(&opened)?;
        Ok(out)
    }

    /// Write `body` to the private staging file, sync it, and rename it over the store, relative
    /// to the verified directory, after confirming the lock is still the file at its name. The
    /// staging file is removed on any failure (a crash can leave it, mode 0600, until the next
    /// write removes it).
    fn replace(&self, opened: &Opened, body: &[u8]) -> Result<()> {
        opened.check_identity()?;
        let name = opened.staging(&self.project.key)?;
        let staging = cstring(&name);
        let target = cstring(&self.file("json"));
        let lock_name = cstring(&self.file("lock"));
        let staging_path = opened.dir_path.join(name);
        let dir = opened.dir.as_raw_fd();
        let io = |what: &str, e: std::io::Error| StackError::new("io", format!("cannot {what} {}: {}", staging_path.display(), e.kind()));
        let unlink = || {
            // SAFETY: the name is NUL-terminated and dir is open.
            unsafe { libc::unlinkat(dir, staging.as_ptr(), 0) };
        };
        // Only a previous writer on this very lock could have left this staging name.
        unlink();
        let mut file = open_at(&opened.dir, &staging, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)
            .map_err(|e| open_failed(&staging_path, e))?;
        let written = (|| {
            verify(&file, Kind::File, &staging_path)?;
            opened.check_identity()?;
            file.write_all(body).map_err(|e| io("write", e))?;
            file.sync_all().map_err(|e| io("sync", e))?;
            opened.check_identity()?;
            if !opened.lock.as_ref().is_some_and(|l| same_as_entry(l, &opened.dir, &lock_name)) {
                return Err(store_invalid("the lock file changed during the write", "lock file replaced"));
            }
            if !same_as_entry(&file, &opened.dir, &staging) {
                return Err(store_invalid("the staging file changed during the write", "staging file replaced"));
            }
            // SAFETY: both names are NUL-terminated and dir is open.
            if unsafe { libc::renameat(dir, staging.as_ptr(), dir, target.as_ptr()) } != 0 {
                return Err(io("rename", std::io::Error::last_os_error()));
            }
            Ok(())
        })();
        if written.is_err() && same_as_entry(&file, &opened.dir, &staging) {
            unlink();
        }
        written
    }
}

#[cfg(test)]
thread_local! {
    static FAIL_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn sync_directories(opened: &Opened) -> Result<()> {
    // Sync the directory entry for the store as well as the one for the private directory.
    for dir in [&opened.dir, &opened.state] {
        let sync = || {
            #[cfg(test)]
            if FAIL_SYNC.get() {
                return Err(std::io::Error::other("directory sync failed"));
            }
            dir.sync_all()
        };
        sync().map_err(|e| StackError::new("io", format!(
            "the current secret store is visible, but syncing its directory failed ({}). Changes may not survive a crash", e.kind()
        )).hint("retry the same command when the filesystem is healthy. If removal already took effect the retry reports secret_missing after syncing"))?;
    }
    Ok(())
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

/// A malformed store must never be silently "repaired" by the next writer. In particular
/// serde_json::Value and BTreeMap normally keep the last occurrence of a duplicate key.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    schema_version: u64,
    #[serde(deserialize_with = "unique_strings")]
    scope: BTreeMap<String, String>,
    #[serde(deserialize_with = "unique_strings")]
    secrets: BTreeMap<String, String>,
}

fn unique_strings<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<BTreeMap<String, String>, D::Error> {
    use serde::de::{Error, MapAccess, Visitor};

    struct Unique;
    impl<'de> Visitor<'de> for Unique {
        type Value = BTreeMap<String, String>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a map of distinct names to strings")
        }
        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> std::result::Result<Self::Value, M::Error> {
            let mut out = BTreeMap::new();
            while let Some((k, v)) = map.next_entry()? {
                if out.len() >= MAX_KEYS || out.insert(k, v).is_some() {
                    return Err(M::Error::custom("too many or duplicate keys"));
                }
            }
            Ok(out)
        }
    }
    d.deserialize_map(Unique)
}

/// Every refusal is Stack's own text. Never quote a parser error, key or value from disk.
fn parse(bytes: &[u8], scope: &Value, path: &Path) -> Result<Secrets> {
    let refuse = |what: &str| store_invalid(format!("{} {what}. It was left unchanged", path.display()), what);
    let stored: Stored = serde_json::from_slice(bytes).map_err(|_| refuse("is malformed or has duplicate or excess keys"))?;
    if stored.schema_version != SCHEMA_VERSION {
        return Err(refuse("has an unknown schema_version"));
    }
    if json!(stored.scope) != *scope {
        return Err(refuse("belongs to another project (its scope does not match this one)"));
    }
    for (key, value) in &stored.secrets {
        if dotenv::name_problem(key).is_some() || dotenv::value_problem(value).is_some() {
            return Err(refuse("holds an invalid key or value"));
        }
    }
    Ok(Secrets(stored.secrets))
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
    if store.read()?.is_none() {
        return Err(missing());
    }
    if !store.update(|map| Ok(map.remove(key).is_some()))? {
        return Err(missing());
    }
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
        let original = std::fs::read_to_string(&path).unwrap();
        for body in [
            original.replace("\"API_KEY\":", "\"API_KEY\": \"fake-sentinel\", \"API_KEY\":"),
            original.replace("\"kind\":", "\"kind\": \"fake-sentinel\", \"kind\":"),
            original.replace("\"schema_version\":", "\"schema_version\": 2, \"schema_version\":"),
            original.replace("\"secrets\":", "\"extra\": \"fake-sentinel\", \"secrets\":"),
            original.replace("fake-stripe-key-0001", "fake-sentinel\\u0000"),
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

    #[test]
    fn retries_sync_even_when_the_rename_already_applied() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, root) = (tmp.path().join("state"), tmp.path().join("app"));
        std::fs::create_dir(&root).unwrap();
        let write = || set(&state, &root, "TOKEN", "fake-sync-value".into());
        FAIL_SYNC.set(true);
        for _ in 0..2 {
            let err = write().unwrap_err();
            assert_eq!(err.code, "io");
            assert!(!err.to_string().contains("fake-sync"));
            assert_eq!(list(&state, &root).unwrap().keys, ["TOKEN"]);
        }
        FAIL_SYNC.set(false);
        assert_eq!(write().unwrap().change, Change::Unchanged);
        FAIL_SYNC.set(true);
        for _ in 0..2 {
            assert_eq!(rm(&state, &root, "TOKEN").unwrap_err().code, "io");
            assert!(list(&state, &root).unwrap().keys.is_empty());
        }
        FAIL_SYNC.set(false);
        assert_eq!(rm(&state, &root, "TOKEN").unwrap_err().code, "secret_missing");
    }

    #[test]
    fn replacing_the_state_directory_cannot_redirect_a_validated_write() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, root) = (tmp.path().join("state"), tmp.path().join("app"));
        std::fs::create_dir(&root).unwrap();
        let store = Store::new(&state, &root).unwrap();
        let old = store.open(true).unwrap().unwrap();
        std::fs::rename(&state, tmp.path().join("moved")).unwrap();
        std::fs::create_dir(&state).unwrap();
        // Move even the validated child back under a different state directory.
        std::fs::rename(tmp.path().join("moved/secrets"), state.join(DIR)).unwrap();
        let err = store.replace(&old, b"fake-replaced-value").unwrap_err();
        assert_eq!(err.code, "secret_store_invalid");
        assert!(!store.path().exists());
        assert_eq!(std::fs::read_dir(state.join(DIR)).unwrap().count(), 1);
    }

    #[test]
    fn lock_replacement_is_detected_and_staging_is_owned_by_the_held_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, root) = (tmp.path().join("state"), tmp.path().join("app"));
        std::fs::create_dir(&root).unwrap();
        let store = Store::new(&state, &root).unwrap();
        set(&state, &root, "TOKEN", "fake-original".into()).unwrap();
        let before = std::fs::read(store.path()).unwrap();
        let old = store.open(true).unwrap().unwrap();
        std::fs::remove_file(store.path().with_extension("lock")).unwrap();
        let new = store.open(true).unwrap().unwrap();
        let staged = new.dir_path.join(new.staging(&store.project.key).unwrap());
        std::fs::write(&staged, "fake-other-writer").unwrap();
        let err = store.replace(&old, b"fake-replacement").unwrap_err();
        assert_eq!(err.code, "secret_store_invalid");
        assert_eq!(std::fs::read(&staged).unwrap(), b"fake-other-writer");
        assert_eq!(std::fs::read(store.path()).unwrap(), before);
        drop(new);
        // An interrupted write on the current lock is discarded by its successor.
        set(&state, &root, "TOKEN", "fake-next".into()).unwrap();
        assert!(!staged.exists());
        assert_eq!(store.read().unwrap().unwrap().get("TOKEN"), Some("fake-next"));
    }
}
