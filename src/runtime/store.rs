//! The machine-wide tool store: `$STACK_DATA_DIR/store/`.
//!
//! ```text
//! store/
//! ├── locks/<tool>-<version>-<platform>-<key16>.lock   advisory flock, one per entry
//! ├── locks/staging.lock                               orders staging creation and sweeps
//! ├── staging/<pid>-<random>.lock                      held by the install using:
//! ├── staging/<pid>-<random>/                          downloads and the tree being built
//! └── <tool>/<version>/<platform>-<key16>/             an entry: read-only once in place
//!     └── .stack-complete.json                         its receipt
//! ```
//!
//! - **Keyed by everything it was built from.** `key16` is the start of a SHA-256 over the
//!   platform, the bin directories and the sorted artifact list (url, sha256, size, format,
//!   strip, include), so an entry built for one lock row is never found for a changed one.
//! - **Installed once, atomically.** An install takes the entry's lock, looks again, then
//!   downloads every artifact (size and digest checked before a byte is unpacked), unpacks them
//!   into its own staging directory on the store's filesystem, makes the tree read-only
//!   (`0o555` directories and executables, `0o444` other files), writes and flushes the receipt,
//!   and renames the tree into place. A reader sees no entry or a whole one; installers that
//!   waited on the lock find the entry and use it.
//! - **Nothing half-built survives.** A failed install removes its staging directory. One that
//!   was killed leaves it behind with its lock released; the next install sweeps it.
//! - **Checked on every lookup.** The receipt must name the expected key, and the tree's digest
//!   (every entry's relative path, kind, mode, size, inode, modification and change time, as in
//!   `pgtemplate::tree_digest`) must be the one recorded at install. Any write, chmod, link,
//!   rename, new or removed file since changes some entry's change time, which no one but root
//!   can set back, so a changed entry is refused with `artifact_mismatch` and nothing in it is
//!   handed out. On a filesystem with whole-second change times, a lookup waits until the
//!   entry's newest change is [`SETTLE`] old before trusting it, as `pgtemplate` does.
//!
//! The entry directory itself is left out of the digest (its times change when the receipt is
//! written and when it is renamed into place), and so is the receipt; anything added to,
//! removed from or changed in the directory is an entry of its own.

use crate::error::{io_error, Result, StackError};
use crate::runtime::archive::{self, Extractor, Format, Limits, Unpack};
use crate::runtime::fetch;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::ffi::OsStr;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The receipt in every entry, written last before the entry is renamed into place.
pub const RECEIPT: &str = ".stack-complete.json";
/// Bumped whenever an entry's layout, key or receipt changes meaning.
pub const FORMAT: &str = "stack-store-1";
/// See the module documentation.
pub const SETTLE: Duration = crate::pgtemplate::SETTLE;
/// Largest artifact the store downloads.
pub const MAX_ARTIFACT: u64 = 4 * 1024 * 1024 * 1024;
/// How long one artifact's download may take, redirects included.
pub const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const LOCKS: &str = "locks";
const STAGING: &str = "staging";
const STAGING_LOCK: &str = "staging.lock";
/// Largest receipt read.
const MAX_RECEIPT: u64 = 1024 * 1024;

/// One artifact of a lock row: what to download and how to unpack it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Artifact {
    pub url: String,
    /// Lowercase hex.
    pub sha256: String,
    pub size: u64,
    pub format: Format,
    #[serde(default)]
    pub strip: u32,
    #[serde(default)]
    pub include: Vec<String>,
}

/// What to install or look up: one tool release on one platform, from its lock row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub tool: String,
    pub version: String,
    pub platform: String,
    /// Directories (or executables) inside the entry that go on `PATH`, relative, in order.
    pub bin: Vec<String>,
    pub artifacts: Vec<Artifact>,
}

/// What an entry was built from, and the digest of what was built.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub format: String,
    /// The full key ([`key`]); the entry's name carries its first 16 characters.
    pub key: String,
    pub tool: String,
    pub version: String,
    pub platform: String,
    pub bin: Vec<String>,
    pub artifacts: Vec<Artifact>,
    pub tree_digest: String,
    /// Every change time in the tree is a whole second: see [`SETTLE`].
    pub coarse: bool,
    pub newest_ms: u64,
}

/// An installed entry that passed its checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub dir: PathBuf,
    /// `Request::bin`, each under `dir`.
    pub bin: Vec<PathBuf>,
    pub receipt: Receipt,
}

/// An entry found by [`Store::entries`], unchecked, for `stack gc`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub tool: String,
    pub version: String,
    /// `<platform>-<key16>`.
    pub name: String,
    pub dir: PathBuf,
    /// The receipt, when it can be read.
    pub receipt: Option<Receipt>,
}

/// A request checked and put in canonical order, with where its entry goes.
struct Plan<'a> {
    req: &'a Request,
    artifacts: Vec<Artifact>,
    key: String,
    dir: PathBuf,
    lock: PathBuf,
}

/// The key of `req`: a SHA-256 over the store format, the platform, the bin directories (in
/// order) and the artifacts (sorted).
pub fn key(req: &Request) -> String {
    let mut artifacts = req.artifacts.clone();
    artifacts.sort();
    let doc = json!({ "format": FORMAT, "platform": req.platform, "bin": req.bin, "artifacts": artifacts });
    crate::hash::sha256_hex(doc.to_string().as_bytes())
}

pub struct Store {
    root: PathBuf,
    download: ureq::config::Config,
    limits: Limits,
}

impl Store {
    /// The store under Stack's data directory (see [`crate::runtime::data_dir`]).
    pub fn open_default() -> Store {
        Store::open(crate::runtime::data_dir().join("store"))
    }

    /// The store at `root`, downloading over HTTPS only.
    pub fn open(root: PathBuf) -> Store {
        Store { root, download: fetch::config(DOWNLOAD_TIMEOUT).build(), limits: Limits::default() }
    }

    /// Downloads with `config` instead (a proxy, or plain HTTP in tests).
    pub fn with_download_config(mut self, config: ureq::config::Config) -> Store {
        self.download = config;
        self
    }

    /// Unpacks within `limits` instead of [`Limits::default`].
    pub fn with_limits(mut self, limits: Limits) -> Store {
        self.limits = limits;
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Where the entry for `req` is, installed or not.
    pub fn entry_dir(&self, req: &Request) -> Result<PathBuf> {
        Ok(self.plan(req)?.dir)
    }

    fn plan<'a>(&self, req: &'a Request) -> Result<Plan<'a>> {
        let invalid = |why: String| StackError::new("install_failed", format!("cannot install {} {}: {why}", req.tool, req.version));
        for (what, value) in [("tool name", &req.tool), ("version", &req.version), ("platform", &req.platform)] {
            if !component(value) {
                return Err(invalid(format!("{what} {value:?} is not a plain name (letters, digits, `.`, `_`, `+`, `-`)")));
            }
        }
        if req.tool == LOCKS || req.tool == STAGING {
            return Err(invalid(format!("{:?} is reserved in the store", req.tool)));
        }
        if req.artifacts.is_empty() {
            return Err(invalid("no artifacts".into()));
        }
        for a in &req.artifacts {
            if a.sha256.len() != 64 || !a.sha256.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                return Err(invalid(format!("{} has no lowercase SHA-256", a.url)));
            }
            if a.format == Format::Bin && (a.strip != 0 || !a.include.is_empty()) {
                return Err(invalid(format!("{} is a raw executable and takes no strip or include", a.url)));
            }
        }
        if let Some(b) = req.bin.iter().find(|b| !relative_path(b)) {
            return Err(invalid(format!("bin {b:?} is not a relative path inside the entry")));
        }
        let mut artifacts = req.artifacts.clone();
        artifacts.sort();
        let key = key(req);
        let name = format!("{}-{}", req.platform, &key[..16]);
        let dir = self.root.join(&req.tool).join(&req.version).join(&name);
        let lock = self.root.join(LOCKS).join(format!("{}-{}-{name}.lock", req.tool, req.version));
        Ok(Plan { req, artifacts, key, dir, lock })
    }

    /// The installed entry for `req`, checked; `None` when there is none. An entry that is
    /// there but changed since it was installed, or whose receipt names another key, is
    /// `artifact_mismatch`.
    pub fn lookup(&self, req: &Request) -> Result<Option<Entry>> {
        self.check(&self.plan(req)?)
    }

    fn check(&self, plan: &Plan) -> Result<Option<Entry>> {
        match fs::symlink_metadata(&plan.dir) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(corrupted(plan, "it is not a directory")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_error(plan.dir.display(), e)),
        }
        let receipt = read_receipt(&plan.dir.join(RECEIPT)).map_err(|why| corrupted(plan, &format!("its receipt {why}")))?;
        if receipt.format != FORMAT || receipt.key != plan.key {
            return Err(corrupted(plan, "its receipt is for another lock entry"));
        }
        if receipt.coarse {
            let newest = SystemTime::UNIX_EPOCH + Duration::from_millis(receipt.newest_ms);
            let age = SystemTime::now().duration_since(newest).unwrap_or_default();
            if age < SETTLE {
                std::thread::sleep(SETTLE - age);
            }
        }
        let digest = tree_digest(&plan.dir).map_err(|e| corrupted(plan, &format!("it cannot be read ({e})")))?;
        if digest.0 != receipt.tree_digest {
            return Err(corrupted(plan, "a file in it was changed, added, removed or had its mode changed"));
        }
        Ok(Some(entry(plan, receipt)))
    }

    /// The entry for `req`, installed first if there is none. Concurrent installs of the same
    /// entry, in this process or others, download and unpack it once and return the same one.
    pub fn install(&self, req: &Request) -> Result<Entry> {
        let plan = self.plan(req)?;
        if let Some(entry) = self.check(&plan)? {
            return Ok(entry);
        }
        for dir in [LOCKS, STAGING] {
            let dir = self.root.join(dir);
            fs::create_dir_all(&dir).map_err(|e| io_error(dir.display(), e))?;
        }
        let lock = lock_file(&plan.lock)?;
        lock.lock_exclusive().map_err(|e| io_error(plan.lock.display(), e))?;
        if let Some(entry) = self.check(&plan)? {
            return Ok(entry);
        }
        // Best effort: a sweep that fails leaves what it could not remove for the next one.
        let _ = self.sweep_staging();
        let staging = Staging::new(&self.root).map_err(|e| io_error(self.root.join(STAGING).display(), e))?;
        let receipt = self.build(&plan, &staging)?;
        drop(staging);
        drop(lock);
        Ok(entry(&plan, receipt))
    }

    /// Downloads, unpacks, seals and publishes the entry for `plan` through `staging`.
    fn build(&self, plan: &Plan, staging: &Staging) -> Result<Receipt> {
        let req = plan.req;
        let tree = staging.dir.join("tree");
        fs::create_dir(&tree).map_err(|e| io_error(tree.display(), e))?;
        let mut extractor = Extractor::new(&tree, self.limits);
        for a in &plan.artifacts {
            let expect = fetch::Expect { limit: MAX_ARTIFACT, size: Some(a.size), sha256: Some(&a.sha256) };
            let (file, _) = fetch::download(&a.url, self.download.clone(), &staging.dir, &expect).map_err(|e| download_error(req, a, e))?;
            let unpack = Unpack { format: a.format, strip: a.strip as usize, include: &a.include, name: Some(&req.tool) };
            extractor.add(std::io::BufReader::new(file), &unpack).map_err(|e| unpack_error(req, Some(a), e))?;
        }
        extractor.finish().map_err(|e| unpack_error(req, None, e))?;
        if fs::symlink_metadata(tree.join(RECEIPT)).is_ok() {
            return Err(StackError::new("install_failed", format!("cannot install {} {}: an artifact holds {RECEIPT}, which the store writes", req.tool, req.version)));
        }
        let root = tree.canonicalize().map_err(|e| io_error(tree.display(), e))?;
        for b in &req.bin {
            let inside = tree.join(b).canonicalize().is_ok_and(|p| p.starts_with(&root));
            if !inside {
                return Err(StackError::new("install_failed", format!("cannot install {} {}: bin {b:?} is not in what its artifacts unpack", req.tool, req.version)));
            }
        }
        seal(&tree, true).map_err(|e| io_error(tree.display(), e))?;
        let (tree_digest, coarse, newest) = tree_digest(&tree).map_err(|e| io_error(tree.display(), e))?;
        let receipt = Receipt {
            format: FORMAT.into(),
            key: plan.key.clone(),
            tool: req.tool.clone(),
            version: req.version.clone(),
            platform: req.platform.clone(),
            bin: req.bin.clone(),
            artifacts: plan.artifacts.clone(),
            tree_digest,
            coarse,
            newest_ms: newest.duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64),
        };
        write_receipt(&tree.join(RECEIPT), &receipt).map_err(|e| io_error(tree.join(RECEIPT).display(), e))?;
        sync_dir(&tree).map_err(|e| io_error(tree.display(), e))?;
        let parent = plan.dir.parent().expect("an entry has a parent");
        fs::create_dir_all(parent).map_err(|e| io_error(parent.display(), e))?;
        #[cfg(test)]
        tests::before_publish(&plan.dir);
        fs::rename(&tree, &plan.dir).map_err(|e| io_error(plan.dir.display(), e))?;
        // Read-only last: moving a directory to a new parent may need write access to it.
        let _ = fs::set_permissions(&plan.dir, fs::Permissions::from_mode(0o555));
        sync_dir(parent).map_err(|e| io_error(parent.display(), e))?;
        Ok(receipt)
    }

    /// Removes staging directories that no live install holds (left by one that was killed, or
    /// that failed to clean up). Returns how many were removed.
    pub fn sweep_staging(&self) -> Result<usize> {
        let staging = self.root.join(STAGING);
        if !staging.is_dir() {
            return Ok(0);
        }
        let locks = self.root.join(LOCKS);
        fs::create_dir_all(&locks).map_err(|e| io_error(locks.display(), e))?;
        // No install is between creating its lock file and creating its directory while this
        // is held, so every directory listed has its lock file, held while the install lives.
        let order = lock_file(&locks.join(STAGING_LOCK))?;
        order.lock_exclusive().map_err(|e| io_error(STAGING_LOCK, e))?;
        let entries = fs::read_dir(&staging).map_err(|e| io_error(staging.display(), e))?;
        let mut swept = std::collections::BTreeSet::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.as_bytes();
            let base_name = name.strip_suffix(b".lock").unwrap_or(name);
            let is_lock = base_name.len() != name.len();
            let base = staging.join(OsStr::from_bytes(base_name));
            let lock_path = staging.join(OsStr::from_bytes(&[base_name, b".lock"].concat()));
            if is_lock {
                let Ok(held) = fs::OpenOptions::new().read(true).write(true).open(&lock_path) else { continue };
                if held.try_lock_exclusive().is_err() {
                    continue;
                }
                remove_forcibly(&base).map_err(|e| io_error(base.display(), e))?;
                let _ = fs::remove_file(&lock_path);
                swept.insert(base);
            } else if fs::symlink_metadata(&lock_path).is_err() {
                // An install makes its lock before its directory and removes it after, so a
                // directory without one is no one's.
                remove_forcibly(&base).map_err(|e| io_error(base.display(), e))?;
                swept.insert(base);
            }
        }
        Ok(swept.len())
    }

    /// Every entry in the store, unchecked, for `stack gc`.
    pub fn entries(&self) -> Result<Vec<Listed>> {
        let mut out = Vec::new();
        for tool in subdirs(&self.root)? {
            if tool == LOCKS || tool == STAGING {
                continue;
            }
            for version in subdirs(&self.root.join(&tool))? {
                for name in subdirs(&self.root.join(&tool).join(&version))? {
                    let dir = self.root.join(&tool).join(&version).join(&name);
                    let receipt = read_receipt(&dir.join(RECEIPT)).ok();
                    out.push(Listed { tool: tool.clone(), version: version.clone(), name, dir, receipt });
                }
            }
        }
        out.sort_by(|a, b| a.dir.cmp(&b.dir));
        Ok(out)
    }

    /// Removes `entry` (from [`Store::entries`]) under its lock, in one step for readers: it is
    /// renamed into staging, then deleted.
    pub fn remove(&self, entry: &Listed) -> Result<()> {
        if !(component(&entry.tool) && component(&entry.version) && component(&entry.name)) || entry.dir != self.root.join(&entry.tool).join(&entry.version).join(&entry.name) {
            return Err(StackError::new("io", format!("{} is not a store entry", entry.dir.display())));
        }
        for dir in [LOCKS, STAGING] {
            let dir = self.root.join(dir);
            fs::create_dir_all(&dir).map_err(|e| io_error(dir.display(), e))?;
        }
        let lock_path = self.root.join(LOCKS).join(format!("{}-{}-{}.lock", entry.tool, entry.version, entry.name));
        let lock = lock_file(&lock_path)?;
        lock.lock_exclusive().map_err(|e| io_error(lock_path.display(), e))?;
        let staging = Staging::new(&self.root).map_err(|e| io_error(self.root.join(STAGING).display(), e))?;
        let _ = fs::set_permissions(&entry.dir, fs::Permissions::from_mode(0o755));
        match fs::rename(&entry.dir, staging.dir.join("removed")) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io_error(entry.dir.display(), e)),
        }
    }
}

/// A staging directory only one install uses: `staging/<name>/`, held through the lock on
/// `staging/<name>.lock`, both removed when it is dropped.
struct Staging {
    dir: PathBuf,
    lock_path: PathBuf,
    _lock: fs::File,
}

impl Staging {
    fn new(root: &Path) -> std::io::Result<Staging> {
        let order = fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(root.join(LOCKS).join(STAGING_LOCK))?;
        // Shared: installs make staging directories side by side; a sweep waits for them.
        FileExt::lock_shared(&order)?;
        let (lock, lock_path) = tempfile::Builder::new()
            .prefix(&format!("{}-", std::process::id()))
            .suffix(".lock")
            .tempfile_in(root.join(STAGING))?
            .keep()
            .map_err(|e| e.error)?;
        lock.lock_exclusive()?;
        let name = lock_path.file_name().unwrap_or_default().as_bytes();
        let dir = lock_path.with_file_name(OsStr::from_bytes(&name[..name.len() - ".lock".len()]));
        if let Err(e) = fs::create_dir(&dir) {
            let _ = fs::remove_file(&lock_path);
            return Err(e);
        }
        drop(order);
        Ok(Staging { dir, lock_path, _lock: lock })
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        // The directory first: a lock file with no directory is harmless, a directory with no
        // lock file is swept.
        let _ = remove_forcibly(&self.dir);
        let _ = fs::remove_file(&self.lock_path);
    }
}

fn entry(plan: &Plan, receipt: Receipt) -> Entry {
    let bin = plan.req.bin.iter().map(|b| plan.dir.join(b)).collect();
    Entry { dir: plan.dir.clone(), bin, receipt }
}

fn corrupted(plan: &Plan, why: &str) -> StackError {
    let req = plan.req;
    StackError::new("artifact_mismatch", format!("the store entry for {} {} at {} changed since it was installed: {why}; nothing from it was used", req.tool, req.version, plan.dir.display()))
        .hint("remove the entry (it is read-only: make it writable first) and install again; if it changes again, find what writes to it")
        .with_detail(json!({ "reason": "store_corrupted", "tool": req.tool, "version": req.version, "path": plan.dir }))
}

fn download_error(req: &Request, a: &Artifact, e: fetch::Error) -> StackError {
    match e {
        fetch::Error::TooLarge { .. } | fetch::Error::Size { .. } | fetch::Error::Digest { .. } => {
            StackError::new("artifact_mismatch", format!("{} for {} {} differs from stack.lock: {e}", a.url, req.tool, req.version))
                .with_detail(json!({ "url": a.url, "tool": req.tool, "version": req.version, "sha256": a.sha256, "size": a.size }))
        }
        fetch::Error::Download(why) => StackError::new("install_failed", format!("cannot download {} for {} {}: {why}", a.url, req.tool, req.version)),
        fetch::Error::Io(e) => io_error(format!("downloading {}", a.url), e),
    }
}

/// `a` is the artifact being unpacked, `None` for the checks of the whole tree.
fn unpack_error(req: &Request, a: Option<&Artifact>, e: archive::Error) -> StackError {
    let what = a.map_or_else(|| format!("{} {}", req.tool, req.version), |a| format!("{} for {} {}", a.url, req.tool, req.version));
    match e {
        archive::Error::Refused(why) => StackError::new("install_failed", format!("refused to unpack {what}: {why}")),
        archive::Error::Io(e) => io_error(format!("unpacking {what}"), e),
    }
}

/// A store path component: letters, digits, `.`, `_`, `+` and `-`, not starting with `.`.
fn component(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
}

/// A relative path without `..` (`.` is the entry itself).
fn relative_path(path: &str) -> bool {
    !path.is_empty() && Path::new(path).components().all(|c| matches!(c, std::path::Component::Normal(_) | std::path::Component::CurDir))
}

fn lock_file(path: &Path) -> Result<fs::File> {
    fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path).map_err(|e| io_error(path.display(), e))
}

fn read_receipt(path: &Path) -> std::result::Result<Receipt, String> {
    let file = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path).map_err(|e| format!("cannot be read ({e})"))?;
    if !file.metadata().map_err(|e| format!("cannot be read ({e})"))?.is_file() {
        return Err("is not a file".into());
    }
    let mut text = String::new();
    file.take(MAX_RECEIPT).read_to_string(&mut text).map_err(|e| format!("cannot be read ({e})"))?;
    serde_json::from_str(&text).map_err(|e| format!("is not valid ({e})"))
}

fn write_receipt(path: &Path, receipt: &Receipt) -> std::io::Result<()> {
    let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o444).open(path)?;
    file.write_all(serde_json::to_string_pretty(receipt).map_err(std::io::Error::other)?.as_bytes())?;
    file.write_all(b"\n")?;
    full_flush(&file)
}

/// Flushes `file` to stable storage: `F_FULLFSYNC` on macOS, which also flushes the drive's
/// cache for everything written before (the tree's files, flushed with `fsync`); `fsync`
/// elsewhere, which is that already.
fn full_flush(file: &fs::File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    #[cfg(target_os = "macos")]
    {
        // SAFETY: a valid open descriptor.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_FULLFSYNC) } == 0 {
            return Ok(());
        }
    }
    // SAFETY: a valid open descriptor.
    if unsafe { libc::fsync(file.as_raw_fd()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn sync_dir(dir: &Path) -> std::io::Result<()> {
    archive::flush(&fs::File::open(dir)?)
}

/// Makes every entry under `dir` read-only (`0o555` for directories and executables, `0o444`
/// for other files; links are left alone), and flushes every directory. `dir` itself is left
/// writable when `keep_root`, for the receipt.
fn seal(dir: &Path, keep_root: bool) -> std::io::Result<()> {
    let mut pending = vec![(dir.to_path_buf(), true)];
    while let Some((path, is_root)) = pending.pop() {
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            for entry in fs::read_dir(&path)? {
                pending.push((entry?.path(), false));
            }
            sync_dir(&path)?;
            if !(is_root && keep_root) {
                fs::set_permissions(&path, fs::Permissions::from_mode(0o555))?;
            }
        } else if meta.is_file() {
            let mode = if meta.mode() & 0o111 != 0 { 0o555 } else { 0o444 };
            fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
        }
    }
    Ok(())
}

/// A digest of every entry under `dir` (relative path, kind, mode, size, inode, modification
/// and change time), leaving out `dir` itself and its receipt; whether every change time is a
/// whole second; and the latest one. Nothing is followed. Modelled on
/// `pgtemplate::tree_digest`, without the device number (which a reboot or remount may change)
/// or the link count.
pub fn tree_digest(dir: &Path) -> std::io::Result<(String, bool, SystemTime)> {
    let mut lines: Vec<Vec<u8>> = Vec::new();
    let mut coarse = true;
    let mut newest = SystemTime::UNIX_EPOCH;
    let mut pending: Vec<PathBuf> = fs::read_dir(dir)?
        .map(|e| e.map(|e| PathBuf::from(e.file_name())))
        .filter(|e| !matches!(e, Ok(name) if name.as_os_str() == RECEIPT))
        .collect::<std::io::Result<_>>()?;
    while let Some(rel) = pending.pop() {
        let path = dir.join(&rel);
        let meta = fs::symlink_metadata(&path)?;
        coarse &= meta.ctime_nsec() == 0;
        if let Some(at) = changed_at(&meta) {
            newest = newest.max(at);
        }
        let name = rel.as_os_str().as_bytes();
        let mut line = format!("{}:", name.len()).into_bytes();
        line.extend_from_slice(name);
        line.extend_from_slice(describe(&meta).as_bytes());
        lines.push(line);
        if meta.is_dir() {
            for entry in fs::read_dir(&path)? {
                pending.push(rel.join(entry?.file_name()));
            }
        }
    }
    lines.sort();
    Ok((crate::hash::sha256_hex(&lines.join(&b"\n"[..])), coarse, newest))
}

/// One entry's kind, mode, size, inode and times, without following a link.
fn describe(meta: &fs::Metadata) -> String {
    let kind = if meta.file_type().is_symlink() {
        'l'
    } else if meta.is_dir() {
        'd'
    } else if meta.is_file() {
        'f'
    } else {
        'o'
    };
    format!(
        "\0{kind}:{:o}:{}:{}:{}.{}:{}.{}",
        meta.mode(),
        meta.ino(),
        meta.size(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec()
    )
}

fn changed_at(meta: &fs::Metadata) -> Option<SystemTime> {
    let secs = u64::try_from(meta.ctime()).ok()?;
    let nanos = u32::try_from(meta.ctime_nsec()).ok()?;
    SystemTime::UNIX_EPOCH.checked_add(Duration::new(secs, nanos))
}

/// Removes `path` and everything under it, read-only directories included, following no link.
/// Nothing there is fine.
fn remove_forcibly(path: &Path) -> std::io::Result<()> {
    fn writable(path: &Path) -> std::io::Result<()> {
        let meta = fs::symlink_metadata(path)?;
        if meta.is_dir() {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            for entry in fs::read_dir(path)? {
                writable(&entry?.path())?;
            }
        }
        Ok(())
    }
    match writable(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        _ => {}
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// The names of the directories in `dir` that are plain store components (none if it is
/// missing).
fn subdirs(dir: &Path) -> Result<Vec<String>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io_error(dir.display(), e)),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| io_error(dir.display(), e))?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else { continue };
        if component(&name) && entry.file_type().is_ok_and(|t| t.is_dir()) {
            out.push(name);
        }
    }
    out.sort();
    Ok(out)
}

#[cfg(test)]
mod tests;
