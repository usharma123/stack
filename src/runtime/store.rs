//! The machine-wide tool store: `$STACK_DATA_DIR/store/`.
//!
//! ```text
//! store/
//! ├── locks/<tool>-<version>-<platform>-<key16>.lock   advisory flock, one per entry
//! ├── locks/staging.lock                               orders scratch creation and sweeps
//! ├── tmp/                                             downloads, unnamed (gone once closed)
//! └── <tool>/<version>/
//!     ├── .stage-<pid>-<random>.lock                   held by the install building:
//!     ├── .stage-<pid>-<random>/                       the entry being built and sealed
//!     ├── .trash-<pid>-<random>.lock                   held by the removal deleting:
//!     ├── .trash-<pid>-<random>/                       an entry being removed
//!     └── <platform>-<key16>/                          an entry: sealed before it appears
//!         ├── .stack-receipt.json                      what it was built from; the manifest's digest
//!         └── .stack-manifest                          every path in it: type, mode, size, SHA-256, link
//! ```
//!
//! - **Keyed by everything that shapes it.** `key16` is the start of a SHA-256 over the store
//!   format and the request's identity ([`Identity`]): tool, version, platform, the bin paths in
//!   order, and the artifacts in canonical order with every field that changes what is unpacked
//!   (url, sha256, size, format, role, strip, include, output name). An entry built for one lock
//!   row is never found for another.
//! - **Installed once, sealed before it appears.** An install takes the entry's lock, looks
//!   again, then builds in a hidden sibling of the entry (`.stage-…`, in the same directory):
//!   downloads every artifact (size and digest checked before a byte is unpacked), unpacks them,
//!   makes everything read-only (`0o555` directories and executables, `0o444` other files),
//!   writes the manifest and the receipt (`0o444`, set explicitly whatever the umask), seals the
//!   top directory, flushes, and renames the stage to the entry's name. The rename stays within
//!   one directory, so nothing is chmod-ed once the entry is visible: moving a directory to
//!   another parent needs write access to it (its `..` changes), renaming it in place does not.
//!   A reader sees no entry or a whole, sealed one; installs that waited on the lock find it.
//! - **Looked up cheaply, verified on request.** [`Store::lookup`] checks the receipt and the
//!   top directory and walks nothing; [`Store::verify`] compares the whole tree with the
//!   manifest. What each promises is on each.
//! - **Nothing half-built survives.** A failed install removes its stage. One that was killed
//!   leaves it behind with its lock released; the next install into the same directory sweeps
//!   it (only names in the generated `.stage-`/`.trash-` form, and only when their lock file is
//!   missing or unheld).
//! - **Removed in one step for readers.** [`Store::remove`] renames the entry to a hidden trash
//!   name in the same directory before touching anything in it, then deletes it without
//!   following links.
//!
//! `stack gc` is not written yet. [`Store::remove`] takes the entry's lock, which keeps
//! installs out, but nothing stops a process that already holds a path inside the entry from
//! using it: the caller must hold exclusion over every user of the entry, which the GC change
//! defines (its lease protocol), before calling it.

use crate::error::{io_error, Result, StackError};
use crate::runtime::archive::{self, Extractor, Format, Limits, Unpack};
use crate::runtime::fetch;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The receipt in every entry.
pub(crate) const RECEIPT: &str = ".stack-receipt.json";
/// The content manifest in every entry, named by digest in its receipt.
pub(crate) const MANIFEST: &str = ".stack-manifest";
/// Bumped whenever an entry's layout, key, receipt or manifest changes meaning.
pub(crate) const FORMAT: &str = "stack-store-1";
/// Largest artifact the store downloads.
pub(crate) const MAX_ARTIFACT: u64 = 4 * 1024 * 1024 * 1024;
/// How long one artifact's download may take, redirects included.
pub(crate) const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Largest receipt written or read. A receipt holds the identity (a few artifacts, their URLs
/// and include lists) and the manifest's digest: a few KiB. An install whose receipt would be
/// larger fails rather than writing one every lookup would refuse.
pub(crate) const MAX_RECEIPT: u64 = 1024 * 1024;
/// Largest manifest written or read. A line is an escaped path, a type and a mode, and for a file
/// its size and SHA-256: about 90 bytes plus the path. A Rust toolchain (about 30,000 entries)
/// comes to about 5 MiB; this is room for the extractor's default entry limit (500,000) at over
/// 500 bytes a line. An install whose manifest would be larger fails rather than writing one
/// `verify` would refuse.
pub(crate) const MAX_MANIFEST: u64 = 256 * 1024 * 1024;
const LOCKS: &str = "locks";
const TMP: &str = "tmp";
const STAGING_LOCK: &str = "staging.lock";
/// Tool names the store's own directories use, or once used, compared ignoring case (a
/// case-insensitive filesystem would put `Locks` in `locks`). Hidden names (`.stage-…`,
/// `.trash-…`) are refused for every component by [`component`].
const RESERVED: &[&str] = &[LOCKS, TMP, "staging"];
/// The prefix of an install's stage, a hidden sibling of its entry.
const STAGE: &str = ".stage-";
/// The prefix of an entry being removed.
const TRASH: &str = ".trash-";
/// Random characters in a stage or trash name.
const RANDOM_LEN: usize = 8;

/// One artifact of a lock row: what to download and how to unpack it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Artifact {
    pub url: String,
    /// Lowercase hex.
    pub sha256: String,
    pub size: u64,
    pub format: Format,
    /// What the artifact is to the tool: `main`, or a component (`rust-std`, `cargo`).
    pub role: String,
    #[serde(default)]
    pub strip: u32,
    #[serde(default)]
    pub include: Vec<String>,
    /// The file name a raw executable ([`Format::Bin`]) is written as, at the entry's top.
    /// Archives take none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// What to install or look up: one tool release on one platform, from its lock row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Request {
    pub tool: String,
    pub version: String,
    pub platform: String,
    /// Directories (or executables) inside the entry that go on `PATH`, relative, in order.
    pub bin: Vec<String>,
    pub artifacts: Vec<Artifact>,
}

/// A request, normalized: everything an entry's content depends on, artifacts in canonical
/// order. The key is its digest, and every receipt records it in full.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Identity {
    pub tool: String,
    pub version: String,
    pub platform: String,
    pub bin: Vec<String>,
    pub artifacts: Vec<Artifact>,
}

impl Identity {
    pub(crate) fn of(req: &Request) -> Identity {
        let mut artifacts = req.artifacts.clone();
        artifacts.sort();
        Identity { tool: req.tool.clone(), version: req.version.clone(), platform: req.platform.clone(), bin: req.bin.clone(), artifacts }
    }
}

/// The manifest a receipt vouches for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ManifestRef {
    /// Lowercase hex, of the manifest file's bytes.
    pub sha256: String,
    pub size: u64,
    /// Lines in it: one per path in the entry, its receipt and manifest aside.
    pub entries: u64,
}

/// What an entry was built from, and the manifest of what was built.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Receipt {
    pub format: String,
    /// The full key ([`key`]); the entry's name carries its first 16 characters.
    pub key: String,
    pub identity: Identity,
    pub manifest: ManifestRef,
}

/// An installed entry that passed [`Store::lookup`] (and [`Store::verify`], when asked for).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub dir: PathBuf,
    /// `Request::bin`, each under `dir`.
    pub bin: Vec<PathBuf>,
    pub receipt: Receipt,
}

/// An entry found by [`Store::entries`], unchecked, for `stack gc`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Listed {
    pub tool: String,
    pub version: String,
    /// `<platform>-<key16>`.
    pub name: String,
    pub dir: PathBuf,
    /// The receipt, when it can be read.
    pub receipt: Option<Receipt>,
}

/// How much an install trusts an entry that is already there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Check {
    /// [`Store::lookup`]: the receipt and the sealed top directory.
    Lookup,
    /// [`Store::verify`]: every path against the manifest as well.
    Verify,
}

/// A request checked, with its identity and where its entry goes.
struct Plan<'a> {
    req: &'a Request,
    identity: Identity,
    key: String,
    /// `<tool>/<version>/`, where the entry and its stage go.
    parent: PathBuf,
    dir: PathBuf,
    lock: PathBuf,
}

/// The key of `req`: a SHA-256 over the store format and the request's [`Identity`].
pub(crate) fn key(req: &Request) -> String {
    key_of(&Identity::of(req))
}

fn key_of(identity: &Identity) -> String {
    crate::hash::sha256_hex(json!({ "format": FORMAT, "identity": identity }).to_string().as_bytes())
}

pub(crate) struct Store {
    root: PathBuf,
    download: ureq::config::Config,
    limits: Limits,
    #[cfg(test)]
    hook: Option<tests::Hook>,
}

impl Store {
    /// The store at `root` (Stack's is `runtime::data_dir()/store`), downloading over HTTPS only.
    pub(crate) fn open(root: PathBuf) -> Store {
        Store {
            root,
            download: fetch::config(DOWNLOAD_TIMEOUT).build(),
            limits: Limits::default(),
            #[cfg(test)]
            hook: None,
        }
    }

    /// Downloads with `config` instead (a proxy, or plain HTTP in tests).
    pub(crate) fn with_download_config(mut self, config: ureq::config::Config) -> Store {
        self.download = config;
        self
    }

    /// Unpacks within `limits` instead of [`Limits::default`].
    pub(crate) fn with_limits(mut self, limits: Limits) -> Store {
        self.limits = limits;
        self
    }

    /// Where the entry for `req` is, installed or not.
    pub(crate) fn entry_dir(&self, req: &Request) -> Result<PathBuf> {
        Ok(self.plan(req)?.dir)
    }

    fn plan<'a>(&self, req: &'a Request) -> Result<Plan<'a>> {
        let invalid = |why: String| StackError::new("install_failed", format!("cannot install {} {}: {why}", req.tool, req.version));
        for (what, value) in [("tool name", &req.tool), ("version", &req.version), ("platform", &req.platform)] {
            if !component(value) {
                return Err(invalid(format!("{what} {value:?} is not a plain name (letters, digits, `.`, `_`, `+`, `-`, not starting with `.`)")));
            }
        }
        if RESERVED.iter().any(|r| req.tool.eq_ignore_ascii_case(r)) {
            return Err(invalid(format!("{:?} is reserved in the store", req.tool)));
        }
        if req.artifacts.is_empty() {
            return Err(invalid("no artifacts".into()));
        }
        for a in &req.artifacts {
            if a.sha256.len() != 64 || !a.sha256.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                return Err(invalid(format!("{} has no lowercase SHA-256", a.url)));
            }
            if !component(&a.role) {
                return Err(invalid(format!("{} has no plain role name", a.url)));
            }
            if let Some(i) = a.include.iter().find(|i| !relative_path(i)) {
                return Err(invalid(format!("{} includes {i:?}, which is not a relative path", a.url)));
            }
            match a.format {
                Format::Bin => {
                    if a.strip != 0 || !a.include.is_empty() {
                        return Err(invalid(format!("{} is a raw executable and takes no strip or include", a.url)));
                    }
                    if !a.name.as_deref().is_some_and(component) {
                        return Err(invalid(format!("{} is a raw executable and needs a plain file name to be written as", a.url)));
                    }
                }
                Format::TarGz => {
                    if a.name.is_some() {
                        return Err(invalid(format!("{} is an archive and takes no output name", a.url)));
                    }
                }
            }
        }
        if let Some(b) = req.bin.iter().find(|b| !relative_path(b)) {
            return Err(invalid(format!("bin {b:?} is not a relative path inside the entry")));
        }
        let identity = Identity::of(req);
        let key = key_of(&identity);
        let name = format!("{}-{}", req.platform, &key[..16]);
        let parent = self.root.join(&req.tool).join(&req.version);
        let dir = parent.join(&name);
        let lock = self.root.join(LOCKS).join(format!("{}-{}-{name}.lock", req.tool, req.version));
        Ok(Plan { req, identity, key, parent, dir, lock })
    }

    /// The installed entry for `req`, if there is one; `None` when there is none. Cheap: it reads
    /// the receipt and the top directory's metadata and walks nothing. The receipt must be a
    /// regular file (opened without following a link or blocking), read-only, within
    /// [`MAX_RECEIPT`], and name exactly this request's key and identity; the entry must be a
    /// real directory sealed `0o555`. Anything else is `artifact_mismatch` (`store_corrupted`).
    ///
    /// The promise: an entry returned was verified in full when it was published (every
    /// artifact's size and digest, then the tree unpacked from them, sealed, with its manifest)
    /// and is still sealed read-only. Lookup does not detect a later change by the user who owns
    /// the store (who can make it writable again); [`Store::verify`] does.
    pub(crate) fn lookup(&self, req: &Request) -> Result<Option<Entry>> {
        self.look(&self.plan(req)?)
    }

    /// [`Store::lookup`], then a full comparison of the entry with its manifest: every path's
    /// type and mode, every file's size and SHA-256 and every link's target, with nothing extra
    /// and nothing missing. Any difference is `artifact_mismatch` (`store_corrupted`), naming
    /// the first path that differs. Reads every file in the entry.
    pub(crate) fn verify(&self, req: &Request) -> Result<Option<Entry>> {
        self.check(&self.plan(req)?, Check::Verify)
    }

    fn check(&self, plan: &Plan, check: Check) -> Result<Option<Entry>> {
        let Some(entry) = self.look(plan)? else { return Ok(None) };
        if check == Check::Verify {
            verify_tree(plan, &entry.receipt)?;
        }
        Ok(Some(entry))
    }

    fn look(&self, plan: &Plan) -> Result<Option<Entry>> {
        match fs::symlink_metadata(&plan.dir) {
            Ok(meta) if !meta.is_dir() => return Err(corrupted(plan, "it is not a directory")),
            Ok(meta) if meta.mode() & 0o7777 != 0o555 => {
                return Err(corrupted(plan, &format!("it is not sealed read-only (mode {:o})", meta.mode() & 0o7777)))
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_error(plan.dir.display(), e)),
        }
        let receipt = read_receipt(&plan.dir.join(RECEIPT)).map_err(|why| corrupted(plan, &format!("its receipt {why}")))?;
        if receipt.format != FORMAT || receipt.key != plan.key || receipt.identity != plan.identity {
            return Err(corrupted(plan, "its receipt is for another lock entry"));
        }
        Ok(Some(entry(plan, receipt)))
    }

    /// The entry for `req`, installed first if there is none. An entry already there is trusted
    /// as far as `check` says. Concurrent installs of the same entry, in this process or others,
    /// download and unpack it once and return the same one.
    pub(crate) fn install(&self, req: &Request, check: Check) -> Result<Entry> {
        let plan = self.plan(req)?;
        if let Some(entry) = self.check(&plan, check)? {
            return Ok(entry);
        }
        #[cfg(test)]
        self.at(tests::Point::ColdMiss);
        for dir in [self.root.join(LOCKS), self.root.join(TMP), plan.parent.clone()] {
            fs::create_dir_all(&dir).map_err(|e| io_error(dir.display(), e))?;
        }
        let lock = lock_file(&plan.lock)?;
        lock.lock_exclusive().map_err(|e| io_error(plan.lock.display(), e))?;
        #[cfg(test)]
        self.at(tests::Point::Locked);
        if let Some(entry) = self.check(&plan, check)? {
            return Ok(entry);
        }
        // Best effort: a sweep that fails leaves what it could not remove for the next one.
        let _ = self.sweep(&plan.parent);
        let stage = Scratch::new(&self.root, &plan.parent, STAGE, true).map_err(|e| io_error(plan.parent.display(), e))?;
        let receipt = self.build(&plan, &stage.dir)?;
        drop(stage);
        drop(lock);
        Ok(entry(&plan, receipt))
    }

    /// Downloads and unpacks the artifacts of `plan` into `stage`, seals it, writes its manifest
    /// and receipt, and renames it to the entry's name.
    fn build(&self, plan: &Plan, stage: &Path) -> Result<Receipt> {
        let req = plan.req;
        let failed = |why: String| StackError::new("install_failed", format!("cannot install {} {}: {why}", req.tool, req.version));
        let tmp = self.root.join(TMP);
        let mut extractor = Extractor::new(stage, self.limits);
        for a in &plan.identity.artifacts {
            let expect = fetch::Expect { limit: MAX_ARTIFACT, size: Some(a.size), sha256: Some(&a.sha256) };
            let (file, _) = fetch::download(&a.url, self.download.clone(), &tmp, &expect).map_err(|e| download_error(req, a, e))?;
            let unpack = Unpack { format: a.format, strip: a.strip as usize, include: &a.include, name: a.name.as_deref() };
            extractor.add(std::io::BufReader::new(file), &unpack).map_err(|e| unpack_error(req, Some(a), e))?;
        }
        extractor.finish().map_err(|e| unpack_error(req, None, e))?;
        for name in [RECEIPT, MANIFEST] {
            if fs::symlink_metadata(stage.join(name)).is_ok() {
                return Err(failed(format!("an artifact holds {name}, which the store writes")));
            }
        }
        for b in &req.bin {
            if archive::resolve(stage, Path::new(b)).is_err() {
                return Err(failed(format!("bin {b:?} is not in what its artifacts unpack")));
            }
        }
        seal(stage).map_err(|e| io_error(stage.display(), e))?;
        let (manifest, entries) = manifest(stage).map_err(|e| io_error(stage.display(), e))?;
        if manifest.len() as u64 > MAX_MANIFEST {
            return Err(failed(format!("its manifest would be {} bytes, more than the {MAX_MANIFEST} a store entry may have", manifest.len())));
        }
        let receipt = Receipt {
            format: FORMAT.into(),
            key: plan.key.clone(),
            identity: plan.identity.clone(),
            manifest: ManifestRef { sha256: crate::hash::sha256_hex(&manifest), size: manifest.len() as u64, entries },
        };
        let mut text = serde_json::to_vec_pretty(&receipt).map_err(|e| failed(format!("cannot write its receipt: {e}")))?;
        text.push(b'\n');
        if text.len() as u64 > MAX_RECEIPT {
            return Err(failed(format!("its receipt would be {} bytes, more than the {MAX_RECEIPT} a store entry may have", text.len())));
        }
        write_sealed(&stage.join(MANIFEST), &manifest, false).map_err(|e| io_error(stage.join(MANIFEST).display(), e))?;
        // Flushed to stable storage, and with it everything written before.
        write_sealed(&stage.join(RECEIPT), &text, true).map_err(|e| io_error(stage.join(RECEIPT).display(), e))?;
        fs::set_permissions(stage, fs::Permissions::from_mode(0o555)).map_err(|e| io_error(stage.display(), e))?;
        sync_dir(stage).map_err(|e| io_error(stage.display(), e))?;
        #[cfg(test)]
        self.at(tests::Point::Sealed);
        // Within one directory: needs no write access to the sealed stage itself.
        fs::rename(stage, &plan.dir).map_err(|e| io_error(plan.dir.display(), e))?;
        sync_dir(&plan.parent).map_err(|e| io_error(plan.parent.display(), e))?;
        #[cfg(test)]
        self.at(tests::Point::Published);
        Ok(receipt)
    }

    #[cfg(test)]
    fn at(&self, point: tests::Point) {
        if let Some(hook) = &self.hook {
            hook(point);
        }
    }

    /// Removes the stages and trash in `parent` that no live install or removal holds (left by
    /// one that was killed, or that failed to clean up): only names in the generated form, and
    /// only when their lock file is missing or can be locked. Returns how many were removed.
    fn sweep(&self, parent: &Path) -> Result<usize> {
        let listed = match fs::read_dir(parent) {
            Ok(listed) => listed,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(io_error(parent.display(), e)),
        };
        let locks = self.root.join(LOCKS);
        fs::create_dir_all(&locks).map_err(|e| io_error(locks.display(), e))?;
        // No install or removal is between creating its lock file and creating (or renaming
        // into) its directory while this is held, so every directory listed has its lock file,
        // held while its owner lives.
        let order = lock_file(&locks.join(STAGING_LOCK))?;
        order.lock_exclusive().map_err(|e| io_error(STAGING_LOCK, e))?;
        let mut swept = std::collections::BTreeSet::new();
        for found in listed.flatten() {
            let name = found.file_name();
            let name = name.as_bytes();
            let base = name.strip_suffix(b".lock").unwrap_or(name);
            if !scratch_name(base) || swept.contains(base) {
                continue;
            }
            let dir = parent.join(OsStr::from_bytes(base));
            let lock_path = parent.join(OsStr::from_bytes(&[base, b".lock"].concat()));
            // Kept open, and locked, while its directory is removed.
            let _held = match fs::OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&lock_path) {
                Ok(file) if file.try_lock_exclusive().is_ok() => Some(file),
                Ok(_) => continue,
                // An owner makes its lock file before its directory and removes it after, so a
                // directory without one is no one's.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                // Anything else (a lock file that is not a file, one that cannot be opened):
                // left alone.
                Err(_) => continue,
            };
            remove_forcibly(&dir).map_err(|e| io_error(dir.display(), e))?;
            match fs::remove_file(&lock_path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(io_error(lock_path.display(), e)),
            }
            swept.insert(base.to_vec());
        }
        Ok(swept.len())
    }

    /// [`Store::sweep`] in every `<tool>/<version>/` of the store.
    pub(crate) fn sweep_staging(&self) -> Result<usize> {
        let mut swept = 0;
        for tool in self.tools()? {
            for version in subdirs(&self.root.join(&tool))? {
                swept += self.sweep(&self.root.join(&tool).join(&version))?;
            }
        }
        Ok(swept)
    }

    /// The tool directories: plain components that are not the store's own.
    fn tools(&self) -> Result<Vec<String>> {
        Ok(subdirs(&self.root)?.into_iter().filter(|t| !RESERVED.iter().any(|r| t.eq_ignore_ascii_case(r))).collect())
    }

    /// Every entry in the store, unchecked, for `stack gc`.
    pub(crate) fn entries(&self) -> Result<Vec<Listed>> {
        let mut out = Vec::new();
        for tool in self.tools()? {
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

    /// Removes `entry` (from [`Store::entries`]) under its lock: renamed to a hidden trash name
    /// in the same directory first, so readers see the whole entry or none and nothing at its
    /// path is chmod-ed or followed, then deleted without following any link. The caller must
    /// hold exclusion over every user of the entry (see the module documentation).
    pub(crate) fn remove(&self, entry: &Listed) -> Result<()> {
        let parent = self.root.join(&entry.tool).join(&entry.version);
        let valid = component(&entry.tool) && component(&entry.version) && component(&entry.name) && !RESERVED.iter().any(|r| entry.tool.eq_ignore_ascii_case(r));
        if !valid || entry.dir != parent.join(&entry.name) {
            return Err(StackError::new("io", format!("{} is not a store entry", entry.dir.display())));
        }
        let locks = self.root.join(LOCKS);
        fs::create_dir_all(&locks).map_err(|e| io_error(locks.display(), e))?;
        let lock_path = locks.join(format!("{}-{}-{}.lock", entry.tool, entry.version, entry.name));
        let lock = lock_file(&lock_path)?;
        lock.lock_exclusive().map_err(|e| io_error(lock_path.display(), e))?;
        let trash = match Scratch::new(&self.root, &parent, TRASH, false) {
            Ok(trash) => trash,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(io_error(parent.display(), e)),
        };
        match fs::rename(&entry.dir, &trash.dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(io_error(entry.dir.display(), e)),
        }
        remove_forcibly(&trash.dir).map_err(|e| io_error(trash.dir.display(), e))?;
        drop(trash);
        drop(lock);
        Ok(())
    }
}

/// A hidden directory name only one install or removal uses, in the directory of the entry it
/// is for: `<kind><pid>-<random>`, held through the lock on the same name with `.lock`, both
/// removed when it is dropped.
struct Scratch {
    dir: PathBuf,
    lock_path: PathBuf,
    _lock: fs::File,
}

impl Scratch {
    /// Makes the lock file, locked, then (`make_dir`) the directory; a removal renames the entry
    /// to the directory's name instead.
    fn new(root: &Path, parent: &Path, kind: &str, make_dir: bool) -> std::io::Result<Scratch> {
        let order = fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(root.join(LOCKS).join(STAGING_LOCK))?;
        // Shared: installs make scratch names side by side; a sweep waits for them.
        FileExt::lock_shared(&order)?;
        let (lock, lock_path) = tempfile::Builder::new()
            .prefix(&format!("{kind}{}-", std::process::id()))
            .suffix(".lock")
            .rand_bytes(RANDOM_LEN)
            .tempfile_in(parent)?
            .keep()
            .map_err(|e| e.error)?;
        lock.lock_exclusive()?;
        let name = lock_path.file_name().unwrap_or_default().as_bytes();
        let dir = lock_path.with_file_name(OsStr::from_bytes(&name[..name.len() - ".lock".len()]));
        if make_dir {
            if let Err(e) = fs::create_dir(&dir) {
                let _ = fs::remove_file(&lock_path);
                return Err(e);
            }
        }
        drop(order);
        Ok(Scratch { dir, lock_path, _lock: lock })
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // The directory first: a lock file with no directory is harmless, a directory with no
        // lock file is swept.
        let _ = remove_forcibly(&self.dir);
        let _ = fs::remove_file(&self.lock_path);
    }
}

/// Whether `name` is a stage or trash name as [`Scratch::new`] makes them:
/// `.stage-<pid>-<random>` or `.trash-<pid>-<random>`.
fn scratch_name(name: &[u8]) -> bool {
    let Some(rest) = name.strip_prefix(STAGE.as_bytes()).or_else(|| name.strip_prefix(TRASH.as_bytes())) else { return false };
    let Some(dash) = rest.iter().position(|b| *b == b'-') else { return false };
    let (pid, random) = (&rest[..dash], &rest[dash + 1..]);
    (1..=10).contains(&pid.len()) && pid.iter().all(u8::is_ascii_digit) && random.len() == RANDOM_LEN && random.iter().all(u8::is_ascii_alphanumeric)
}

fn entry(plan: &Plan, receipt: Receipt) -> Entry {
    let bin = plan.req.bin.iter().map(|b| plan.dir.join(b)).collect();
    Entry { dir: plan.dir.clone(), bin, receipt }
}

fn corrupted(plan: &Plan, why: &str) -> StackError {
    let req = plan.req;
    StackError::new("artifact_mismatch", format!("the store entry for {} {} at {} is not what was installed: {why}; nothing from it was used", req.tool, req.version, plan.dir.display()))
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

/// Opens `path` for reading if it is a regular file: without following a link, and without
/// blocking (a FIFO would wait for a writer), then checked through the descriptor. Returns it
/// with its metadata.
fn open_regular(path: &Path) -> std::result::Result<(fs::File, fs::Metadata), String> {
    let file = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).map_err(|e| {
        if e.raw_os_error() == Some(libc::ELOOP) {
            "is a symbolic link".to_string()
        } else {
            format!("cannot be read ({e})")
        }
    })?;
    let meta = file.metadata().map_err(|e| format!("cannot be read ({e})"))?;
    if !meta.is_file() {
        return Err("is not a regular file".into());
    }
    Ok((file, meta))
}

/// Reads all of `file`, refusing more than `limit` bytes.
fn read_bounded(file: fs::File, limit: u64) -> std::result::Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes).map_err(|e| format!("cannot be read ({e})"))?;
    if bytes.len() as u64 > limit {
        return Err(format!("is more than the {limit} bytes it may be"));
    }
    Ok(bytes)
}

fn read_receipt(path: &Path) -> std::result::Result<Receipt, String> {
    let (file, meta) = open_regular(path)?;
    if meta.mode() & 0o7777 != 0o444 {
        return Err(format!("is not read-only (mode {:o})", meta.mode() & 0o7777));
    }
    if meta.len() > MAX_RECEIPT {
        return Err(format!("is {} bytes, more than the {MAX_RECEIPT} it may be", meta.len()));
    }
    let bytes = read_bounded(file, MAX_RECEIPT)?;
    serde_json::from_slice(&bytes).map_err(|e| format!("is not valid ({e})"))
}

/// The manifest of `plan`'s entry, checked against `receipt`, compared with the entry's tree.
fn verify_tree(plan: &Plan, receipt: &Receipt) -> Result<()> {
    let wanted = &receipt.manifest;
    if wanted.size > MAX_MANIFEST {
        return Err(corrupted(plan, &format!("its receipt names a manifest of {} bytes, more than the {MAX_MANIFEST} it may be", wanted.size)));
    }
    let (file, meta) = open_regular(&plan.dir.join(MANIFEST)).map_err(|why| corrupted(plan, &format!("its manifest {why}")))?;
    if meta.len() != wanted.size {
        return Err(corrupted(plan, &format!("its manifest is {} bytes, its receipt says {}", meta.len(), wanted.size)));
    }
    let stored = read_bounded(file, wanted.size).map_err(|why| corrupted(plan, &format!("its manifest {why}")))?;
    if crate::hash::sha256_hex(&stored) != wanted.sha256 {
        return Err(corrupted(plan, "its manifest is not the one its receipt names"));
    }
    let (actual, _) = manifest(&plan.dir).map_err(|e| corrupted(plan, &format!("it cannot be read ({e})")))?;
    if actual != stored {
        return Err(corrupted(plan, &first_difference(&stored, &actual)));
    }
    Ok(())
}

/// The first path at which two manifests differ, said as a change to the tree.
fn first_difference(stored: &[u8], actual: &[u8]) -> String {
    let index = |text: &[u8]| -> BTreeMap<Vec<u8>, Vec<u8>> {
        text.split(|b| *b == b'\n')
            .filter(|l| !l.is_empty())
            .map(|l| (l.split(|b| *b == b' ').next().unwrap_or_default().to_vec(), l.to_vec()))
            .collect()
    };
    let (stored, actual) = (index(stored), index(actual));
    let paths: std::collections::BTreeSet<&Vec<u8>> = stored.keys().chain(actual.keys()).collect();
    for path in paths {
        let shown = String::from_utf8_lossy(path);
        match (stored.get(path), actual.get(path)) {
            (Some(_), None) => return format!("{shown} is missing"),
            (None, Some(_)) => return format!("{shown} was added"),
            (Some(a), Some(b)) if a != b => return format!("{shown} was changed"),
            _ => {}
        }
    }
    "its manifest is in another form".into()
}

/// The manifest of the tree at `dir`: one line per path under it (its receipt and manifest
/// aside), sorted, each `<path> d <mode>`, `<path> f <mode> <size> <sha256>`, `<path> l
/// <target>` or `<path> o <mode>` (anything else), paths and targets escaped ([`escaped`]) and
/// modes in octal. Nothing is followed and nothing blocks: a file is opened as
/// [`open_regular`] opens one. Returns the text and its line count.
fn manifest(dir: &Path) -> std::io::Result<(Vec<u8>, u64)> {
    let mut lines: Vec<Vec<u8>> = Vec::new();
    let mut pending: Vec<PathBuf> = Vec::new();
    for found in fs::read_dir(dir)? {
        let name = found?.file_name();
        if name != RECEIPT && name != MANIFEST {
            pending.push(PathBuf::from(name));
        }
    }
    while let Some(rel) = pending.pop() {
        let path = dir.join(&rel);
        let meta = fs::symlink_metadata(&path)?;
        let mode = meta.mode() & 0o7777;
        let mut line = escaped(rel.as_os_str().as_bytes());
        if meta.file_type().is_symlink() {
            line.extend_from_slice(b" l ");
            line.extend_from_slice(&escaped(fs::read_link(&path)?.as_os_str().as_bytes()));
        } else if meta.is_dir() {
            line.extend_from_slice(format!(" d {mode:o}").as_bytes());
            for found in fs::read_dir(&path)? {
                pending.push(rel.join(found?.file_name()));
            }
        } else if meta.is_file() {
            let (file, _) = open_regular(&path).map_err(std::io::Error::other)?;
            let (size, sha256) = hash_file(file)?;
            line.extend_from_slice(format!(" f {mode:o} {size} {sha256}").as_bytes());
        } else {
            line.extend_from_slice(format!(" o {mode:o}").as_bytes());
        }
        lines.push(line);
    }
    lines.sort();
    let count = lines.len() as u64;
    let mut text = Vec::new();
    for line in lines {
        text.extend_from_slice(&line);
        text.push(b'\n');
    }
    Ok((text, count))
}

fn hash_file(mut file: fs::File) -> std::io::Result<(u64, String)> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut size = 0u64;
    loop {
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        size += n as u64;
        hasher.update(&buf[..n]);
    }
    Ok((size, crate::hash::hex(&hasher.finalize())))
}

/// `bytes` with every byte that is not printable ASCII, a space or a backslash written as
/// `\xNN`, so a manifest line splits on spaces and newlines whatever names the archive chose.
fn escaped(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for &b in bytes {
        if b.is_ascii_graphic() && b != b'\\' {
            out.push(b);
        } else {
            out.extend_from_slice(format!("\\x{b:02x}").as_bytes());
        }
    }
    out
}

/// Writes a new read-only file at `path` (`0o444`, set explicitly: the mode `open` takes is cut
/// by the umask) and flushes it, to stable storage when `full`.
fn write_sealed(path: &Path, bytes: &[u8], full: bool) -> std::io::Result<()> {
    let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o444).custom_flags(libc::O_NOFOLLOW).open(path)?;
    file.write_all(bytes)?;
    file.set_permissions(fs::Permissions::from_mode(0o444))?;
    if full {
        full_flush(&file)
    } else {
        archive::flush(&file)
    }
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

/// Makes everything under `dir` read-only (`0o555` for directories and executables, `0o444`
/// for other files; links are left alone) and flushes every directory below it. `dir` itself is
/// left as it is, for the manifest and receipt.
fn seal(dir: &Path) -> std::io::Result<()> {
    let mut pending: Vec<PathBuf> = Vec::new();
    for found in fs::read_dir(dir)? {
        pending.push(found?.path());
    }
    while let Some(path) = pending.pop() {
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            for found in fs::read_dir(&path)? {
                pending.push(found?.path());
            }
            sync_dir(&path)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o555))?;
        } else if meta.is_file() {
            let mode = if meta.mode() & 0o111 != 0 { 0o555 } else { 0o444 };
            fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
        }
    }
    Ok(())
}

/// Removes `path` and everything under it, read-only directories included, following no link
/// (a link at `path` is removed itself). Nothing there is fine.
fn remove_forcibly(path: &Path) -> std::io::Result<()> {
    fn writable(path: &Path) -> std::io::Result<()> {
        let meta = fs::symlink_metadata(path)?;
        if meta.is_dir() {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            for found in fs::read_dir(path)? {
                writable(&found?.path())?;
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
    let listed = match fs::read_dir(dir) {
        Ok(listed) => listed,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io_error(dir.display(), e)),
    };
    let mut out = Vec::new();
    for found in listed {
        let found = found.map_err(|e| io_error(dir.display(), e))?;
        let Some(name) = found.file_name().to_str().map(str::to_string) else { continue };
        if component(&name) && found.file_type().is_ok_and(|t| t.is_dir()) {
            out.push(name);
        }
    }
    out.sort();
    Ok(out)
}

#[cfg(test)]
mod tests;
