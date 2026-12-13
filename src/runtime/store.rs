//! The machine-wide tool store: `$STACK_DATA_DIR/store/`.
//!
//! ```text
//! store/
//! ├── locks/staging.lock                               orders scratch creation and sweeps
//! ├── tmp/                                             downloads, unnamed (gone once closed)
//! └── <tool>/<version>/
//!     ├── .lock-<platform>-<key16>                     advisory flock, one per entry (kept)
//!     ├── .lease-<platform>-<key16>                    shared by commands using the entry, its
//!     │                                                mtime when one last did (kept)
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
//!   row is never found for another. [`Format`] and [`Role`] are the lock's own types, declared
//!   in the order of their names, so the canonical order here is the order the lock writes.
//! - **Unpacked in that order, without overlap.** A request's artifacts are downloaded and
//!   unpacked in canonical order into one tree. They may share directories (Rust's `rustc`,
//!   `cargo` and `rust-std`); a file, link or hard link two of them both write fails the
//!   install, and a hard link may point only into its own archive (see `archive`). Every `bin`
//!   path must lead to a directory: it goes on `PATH`.
//! - **Installed once, sealed before anyone uses it.** An install takes the entry's lock, looks
//!   again, then builds in a hidden sibling of the entry (`.stage-…`, in the same directory):
//!   downloads every artifact (size and digest checked before a byte is unpacked), unpacks them,
//!   makes everything below the top directory read-only (`0o555` directories and executables,
//!   `0o444` other files), writes the manifest and the receipt (`0o444`, set explicitly whatever
//!   the umask) and flushes; then, still holding the lock, renames the stage to the entry's name
//!   and seals the top directory (`0o555`). The top directory is renamed while writable because
//!   macOS before 26 asks for write access to any directory renamed, even within its parent
//!   (XNU's `vn_authorize_renamex_with_paths` checks `KAUTH_VNODE_ADD_SUBDIRECTORY` on it until
//!   `xnu-12377`, which checks it only when the parent changes). A reader that finds the entry
//!   unsealed takes its lock shared without waiting: while an install holds it the entry is not
//!   there yet ([`Store::lookup`] returns nothing); once it is free the reader looks again, and an
//!   entry still unsealed (its install killed before the seal, or its owner made it writable) is
//!   refused. A reader sees no entry or a whole, sealed one; installs that waited on the lock
//!   find it.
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
//! - **Leased while used, collected once idle.** A command running from an entry holds its lease
//!   ([`Store::lease`]): the lease file beside it, locked shared, touched at most once every
//!   [`TOUCH_EVERY`]. [`Store::collect`] removes only an entry that no checkout's lock
//!   references, that no one has used for [`UNUSED`], and whose lease and lock it can both take
//!   exclusively without waiting, looking again at its age under both. A process that runs no
//!   lock row itself (the supervisor of a service) leases an entry it was told about by name and
//!   key ([`Store::lease_entry`]), with the same checks; its lease files are opened close-on-exec,
//!   so the services it starts do not inherit them.
//!
//! **Threat model.** The store defends against untrusted archive contents and download bytes,
//! crashes and kills at any point, concurrent cooperating Stack processes, and damage or oddities
//! already in the store tree when Stack looks: those are refused, never followed and never hung
//! on (a link where a store directory or receipt should be, a FIFO in an entry, a receipt for
//! another request). It does not defend against a process running as the same user that changes
//! the store while Stack is working in it: that user can rewrite anything the store holds, so
//! Stack checks paths (no `openat` chains held from the root) rather than racing them. Every
//! store directory from the root down to an entry (the root, `locks`, `tmp`, `<tool>`,
//! `<tool>/<version>`) must be a real directory before Stack uses or creates anything under it,
//! and every lock file a regular file, opened without following a link or blocking.
//!
//! An entry's lock lives beside it, in the version directory both an install and a removal have
//! just checked, named after the entry's directory: on a case-insensitive filesystem an install
//! asked for `demo` that lands under an existing `Demo/` and a removal that lists `Demo` open
//! the same file, and a removal needs no receipt to find it. Lock files are never deleted
//! (deleting one another process waits on would split the lock); a removal leaves its entry's.
//!
//! An entry's lease file sits beside its lock, named the same way, and is never deleted either.
//! It is a separate file so that installs and readers probing the lock never wait on commands
//! that are only using the entry. [`Store::remove`] takes the entry's lock, which keeps installs
//! out, but not its lease: it is for an entry the caller knows no one uses. [`Store::collect`]
//! takes both.

use crate::error::{io_error, Result, StackError};
use crate::runtime::archive::{self, Extractor, Format, Limits, Unpack};
use crate::runtime::catalog::{Os, Platform};
use crate::runtime::fetch;
use crate::state::LockMode;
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
use std::time::{Duration, SystemTime};

/// The receipt in every entry.
pub(crate) const RECEIPT: &str = ".stack-receipt.json";
/// The content manifest in every entry, named by digest in its receipt.
pub(crate) const MANIFEST: &str = ".stack-manifest";
/// Bumped whenever an entry's layout, key, receipt or manifest changes meaning.
pub(crate) const FORMAT: &str = "stack-store-1";
/// Largest artifact the store downloads.
pub(crate) const MAX_ARTIFACT: u64 = 4 * 1024 * 1024 * 1024;
/// How long one artifact's download may take, redirects included; the command's own deadline
/// cuts it shorter (see `fetch::stream_via`).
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
/// The prefix of an entry's lock file, beside it: `.lock-<platform>-<key16>`, at most
/// 6 + 128 + 17 = 151 bytes, within every filesystem's `NAME_MAX` (255).
const ENTRY_LOCK: &str = ".lock-";
/// The prefix of an entry's lease file, beside it: `.lease-<platform>-<key16>`, at most
/// 7 + 128 + 17 = 152 bytes.
const ENTRY_LEASE: &str = ".lease-";
/// The prefix of the temporary name a collection makes a missing lease file under before renaming
/// it into place (see [`Store::open_lease_for_collection`]). One a killed collection leaves is an
/// empty file, never read; nothing removes it.
const LEASING: &str = ".leasing-";
/// How long an entry no one has used (published, or its lease taken) stays before
/// [`Store::collect`] may remove it: 14 days, as long as `stack gc` keeps an unused Postgres
/// template (`pgtemplate::UNUSED`).
pub(crate) const UNUSED: Duration = Duration::from_secs(14 * 24 * 3600);
/// A lease touches its file only when it was last touched longer ago than this, so a command run
/// again and again writes no metadata: far below [`UNUSED`], so a touch skipped is never the one
/// that would have kept an entry.
pub(crate) const TOUCH_EVERY: Duration = Duration::from_secs(3600);
/// How old an entry's lease file must be for [`Store::collect`]: [`UNUSED`] and the
/// [`TOUCH_EVERY`] a lease may have skipped touching it. A command leasing the entry within the
/// hour after the last touch leaves the file as it was, so the file's time can be up to that
/// much older than the last use.
pub(crate) const LEASE_UNUSED: Duration = UNUSED.saturating_add(TOUCH_EVERY);
/// Random characters in a stage or trash name.
const RANDOM_LEN: usize = 8;
/// A link's own mode once sealed. Linux fixes every link at `0o777`; macOS gives a link the
/// creator's umask and lets its owner change it, so sealing sets it, and the manifest records
/// and verify checks it, on both.
#[cfg(target_os = "macos")]
const LINK_MODE: u32 = 0o755;
// Nothing sets it here (see `seal_link`); it is what the tests expect a sealed link to have.
#[cfg(not(target_os = "macos"))]
#[cfg_attr(not(test), allow(dead_code))]
const LINK_MODE: u32 = 0o777;

/// What an artifact is to its tool: one type for the store and the lock.
///
/// Declared in the order of the names it is written as ([`Role::as_str`]), so the derived `Ord`
/// sorts roles as their names sort, as [`Format`]'s does: [`Identity::of`] and the lock's
/// artifact order agree by construction. An unknown role is refused when a lock or a receipt
/// is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Role {
    /// One of several parts merged into one tree (Rust's `rustc`, `cargo`, `rust-std`).
    Component,
    /// The tool itself.
    Main,
    /// The tool's skills, from its source tree.
    Skills,
}

impl Role {
    /// The name the store and the lock write it as.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Role::Component => "component",
            Role::Main => "main",
            Role::Skills => "skills",
        }
    }
}

/// One artifact of a lock row: what to download and how to unpack it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Artifact {
    pub url: String,
    /// Lowercase hex.
    pub sha256: String,
    pub size: u64,
    pub format: Format,
    pub role: Role,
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
    /// Directories inside the entry that go on `PATH`, relative, in order (`.` is the entry).
    pub bin: Vec<String>,
    /// The directory inside the entry that holds the tool's agent skills, relative (never `.`).
    pub skills_dir: Option<String>,
    pub artifacts: Vec<Artifact>,
}

/// The store request for `pin` (a tool, or a service's tool) built for `target`, one of its
/// lock targets: the one way a request is made from `stack.lock`, so installing, leasing,
/// collecting and listing skills all name the same entry.
pub(crate) fn request_for(pin: &crate::runtime::lock::Pin, target: &crate::runtime::lock::Target) -> Request {
    Request {
        tool: pin.tool.clone().unwrap_or_else(|| pin.name.clone()),
        version: pin.resolved.clone(),
        platform: target.platform.clone(),
        bin: target.bin.clone(),
        skills_dir: target.skills_dir.clone(),
        artifacts: target.artifacts.iter().map(|a| a.store()).collect(),
    }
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
    /// Absent when the request names none, so the identity, key and receipt of an entry without
    /// skills are what they were before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills_dir: Option<String>,
    pub artifacts: Vec<Artifact>,
}

impl Identity {
    pub(crate) fn of(req: &Request) -> Identity {
        let mut artifacts = req.artifacts.clone();
        artifacts.sort();
        Identity {
            tool: req.tool.clone(),
            version: req.version.clone(),
            platform: req.platform.clone(),
            bin: req.bin.clone(),
            skills_dir: req.skills_dir.clone(),
            artifacts,
        }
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
    lease: PathBuf,
}

/// Where an entry is in the store, by name: `<tool>/<version>/<platform>-<key16>`. What a
/// checkout's lock references, for [`Store::collect`] ([`Store::name`]).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct EntryName {
    pub tool: String,
    pub version: String,
    /// `<platform>-<key16>`.
    pub name: String,
}

impl EntryName {
    /// Compared ignoring ASCII case: on a case-insensitive filesystem the entry a lock names as
    /// `Demo` is the one listed under `demo/`. Store names are ASCII, and two entries differing
    /// only in case have different keys, so this never matches two entries as one.
    fn folded(&self) -> (String, String, String) {
        (self.tool.to_ascii_lowercase(), self.version.to_ascii_lowercase(), self.name.to_ascii_lowercase())
    }
}

/// A command's lease on an entry, from [`Store::lease`]: its lease file, held shared until this
/// is dropped (or the process exits). While it is held, [`Store::collect`] does not remove the
/// entry.
#[derive(Debug)]
pub(crate) struct Lease {
    _file: fs::File,
}

/// An entry named by where it is and its full key, for a process told about it rather than given
/// its lock row: a supervised service's spec carries one for every entry the service runs from,
/// and the supervisor leases each ([`Store::lease_entry`]) for as long as the service runs. Made
/// from an entry found by a lookup ([`Store::lease_target`]).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub(crate) struct LeaseTarget {
    /// The store's root, absolute.
    pub store: PathBuf,
    pub tool: String,
    pub version: String,
    /// `<platform>-<key16>`.
    pub name: String,
    /// The full key, as the entry's receipt records it.
    pub key: String,
}

/// What [`Store::collect`] is given and asked to do.
#[derive(Debug, Clone)]
pub(crate) struct Collect<'a> {
    /// Every entry a known checkout's lock references, on any platform.
    pub referenced: &'a std::collections::BTreeSet<EntryName>,
    /// Why some known checkout's references are not in `referenced`: its checkout is
    /// unavailable (an unmounted volume) or its lock unreadable. Any reason here keeps every
    /// entry: one that checkout pins might be removed.
    pub unavailable: Vec<String>,
    /// Only report what would be removed: take no lock, sweep and remove nothing.
    pub dry_run: bool,
}

/// What [`Store::collect`] did.
#[derive(Debug, Default)]
pub(crate) struct Collection {
    /// Dead stages and trash swept (none in a dry run).
    pub swept: usize,
    /// The version directories whose sweep failed, and why; the pass went on without them.
    pub sweep_failed: Vec<String>,
    /// The entries removed; in a dry run, those that would be if no one held them.
    pub removed: Vec<Listed>,
    /// Every other entry, with why it was kept.
    pub kept: Vec<(Listed, Keep)>,
    /// Why no entry was removed in this pass at all ([`Collect::unavailable`], joined).
    pub held_back: Option<String>,
}

/// Why [`Store::collect`] kept an entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Keep {
    /// The pass removed nothing: see [`Collection::held_back`].
    HeldBack,
    /// A known checkout's lock references it.
    Referenced,
    /// It was used within [`UNUSED`] (published, changed, or its lease touched), on the first look
    /// or the one under its locks.
    Recent,
    /// A command holds its lease.
    Leased,
    /// An install or a removal holds its lock.
    Locked,
    /// When it was last used cannot be told (a time unreadable or in the future).
    Undated(String),
    /// Removing it failed; what is left is swept or removed by a later pass.
    Failed(String),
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
    /// Where every download goes instead of its URL's own origin ([`Store::with_download_origin`]).
    download_origin: Option<url::Url>,
    limits: Limits,
    /// [`MAX_MANIFEST`], lowered by tests.
    manifest_limit: u64,
    #[cfg(test)]
    hook: Option<tests::Hook>,
    /// Added to the clock leases and collections read, so tests need not wait days.
    #[cfg(test)]
    skew: Duration,
    /// Read by collections in place of an entry directory's modification and change times,
    /// which no test can set back, so a test can age an entry with every other time real.
    #[cfg(test)]
    entry_times: Option<SystemTime>,
}

impl Store {
    /// The store at `root` (Stack's is `runtime::data_dir()/store`), downloading over HTTPS only.
    pub(crate) fn open(root: PathBuf) -> Store {
        Store {
            // Without trailing separators or `.` components: `store/` or `store/.` would make
            // the system resolve a link at `store` before `symlink_metadata` saw it.
            root: root.components().collect(),
            download: fetch::config(DOWNLOAD_TIMEOUT).build(),
            download_origin: None,
            limits: Limits::default(),
            manifest_limit: MAX_MANIFEST,
            #[cfg(test)]
            hook: None,
            #[cfg(test)]
            skew: Duration::ZERO,
            #[cfg(test)]
            entry_times: None,
        }
    }

    /// Downloads with `config` instead (a proxy, or plain HTTP in tests).
    #[cfg(test)]
    pub(crate) fn with_download_config(mut self, config: ureq::config::Config) -> Store {
        self.download = config;
        self
    }

    /// Downloads every artifact from `origin` (an `http://` loopback origin: debug builds' test
    /// fixture) in place of the scheme, host and port of its URL, over plain HTTP, with no proxy
    /// and following no redirect. Only the download changes: requests, identities, keys and
    /// receipts keep the URL the lock names, so every command finds the same entry.
    pub(crate) fn with_download_origin(mut self, origin: url::Url) -> Store {
        self.download = fetch::config(DOWNLOAD_TIMEOUT).https_only(false).proxy(None).max_redirects(0).build();
        self.download_origin = Some(origin);
        self
    }

    /// Where `url` is downloaded from: itself, or the same path at [`Store::with_download_origin`].
    fn download_url(&self, url: &str) -> String {
        let Some(origin) = &self.download_origin else { return url.to_string() };
        let Ok(mut moved) = url::Url::parse(url) else { return url.to_string() };
        let _ = moved.set_scheme(origin.scheme());
        let _ = moved.set_host(origin.host_str());
        let _ = moved.set_port(origin.port());
        moved.to_string()
    }

    /// Unpacks within `limits` instead of [`Limits::default`].
    #[cfg(test)]
    pub(crate) fn with_limits(mut self, limits: Limits) -> Store {
        self.limits = limits;
        self
    }

    /// Where the entry for `req` is, installed or not.
    #[cfg(test)]
    pub(crate) fn entry_dir(&self, req: &Request) -> Result<PathBuf> {
        Ok(self.plan(req)?.dir)
    }

    fn plan<'a>(&self, req: &'a Request) -> Result<Plan<'a>> {
        let invalid = |why: String| StackError::new("store_refused", format!("cannot install {} {}: {why}", req.tool, req.version));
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
                Format::TarGz | Format::Zip => {
                    if a.name.is_some() {
                        return Err(invalid(format!("{} is an archive and takes no output name", a.url)));
                    }
                }
            }
        }
        if let Some(b) = req.bin.iter().find(|b| !relative_path(b)) {
            return Err(invalid(format!("bin {b:?} is not a relative path inside the entry")));
        }
        if let Some(sd) = req.skills_dir.as_deref().filter(|sd| !relative_path(sd) || !Path::new(sd).components().any(|c| matches!(c, std::path::Component::Normal(_)))) {
            return Err(invalid(format!("skills_dir {sd:?} is not a relative path to a directory inside the entry")));
        }
        let identity = Identity::of(req);
        let key = key_of(&identity);
        let name = format!("{}-{}", req.platform, &key[..16]);
        let parent = self.root.join(&req.tool).join(&req.version);
        let dir = parent.join(&name);
        let lock = parent.join(entry_lock(&name));
        let lease = parent.join(entry_lease(&name));
        Ok(Plan { req, identity, key, parent, dir, lock, lease })
    }

    /// The name of the entry for `req`, installed or not, as [`Collect::referenced`] takes it.
    pub(crate) fn name(&self, req: &Request) -> Result<EntryName> {
        let plan = self.plan(req)?;
        let name = plan.dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
        Ok(EntryName { tool: req.tool.clone(), version: req.version.clone(), name })
    }

    /// The installed entry for `req` as [`Store::lookup`] (or, with [`Check::Verify`],
    /// [`Store::verify`]) finds it, with a lease on it that keeps [`Store::collect`] from removing
    /// it until the lease is dropped; `None` when there is none, and then nothing is held.
    ///
    /// The lease file (beside the entry, made if missing, opened as the entry's lock is) is
    /// locked shared, waiting for a collection that holds it, and touched when it was last
    /// touched more than [`TOUCH_EVERY`] ago; only then is the entry looked up, so a collection
    /// cannot remove it between the lookup and its use. Nothing is made when there is no entry.
    pub(crate) fn lease(&self, req: &Request, check: Check) -> Result<Option<(Entry, Lease)>> {
        let plan = self.plan(req)?;
        if !self.real_dirs(&[&req.tool, &req.version])? || entry_metadata(&plan)?.is_none() {
            return Ok(None);
        }
        let file = locked_file(&plan.lease, LockMode::Shared)?;
        touch(&file, || self.now()).map_err(|e| io_error(plan.lease.display(), e))?;
        #[cfg(test)]
        self.at(tests::Point::Leased);
        Ok(self.check(&plan, check, false)?.map(|entry| (entry, Lease { _file: file })))
    }

    /// Where `entry` (found in this store) is, for [`Store::lease_entry`]. The store's root is
    /// recorded absolute (resolved against the working directory, links kept), so a process
    /// running elsewhere (a supervisor runs in `/`) reads it as the same store.
    pub(crate) fn lease_target(&self, entry: &Entry) -> LeaseTarget {
        let identity = &entry.receipt.identity;
        LeaseTarget {
            store: std::path::absolute(&self.root).map_or_else(|_| self.root.clone(), |p| p.components().collect()),
            tool: identity.tool.clone(),
            version: identity.version.clone(),
            name: entry.dir.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            key: entry.receipt.key.clone(),
        }
    }

    /// [`Store::lease`] with [`Check::Lookup`] for the entry `target` names, without its lock
    /// row: the lease alone, or `None` when the entry is not there (and then nothing is held or
    /// made). `target` comes from a file another process wrote (a service's spec), so it is
    /// checked as a request is: its names must be plain store components naming an entry of
    /// this store, and its key the one the entry's name starts with. The entry's receipt, read
    /// first, gives the request; it must be for `target`'s key, tool and version, and the entry
    /// that request is planned to (artifacts in canonical order) must be `target`'s, by full key
    /// and name, before any lease file is opened. The lease then looks the entry up again under the lease
    /// as [`Store::lease`] does: every store directory real, the entry sealed, its receipt for
    /// that request. Anything else is `artifact_mismatch` (`store_corrupted`) or `store_refused`.
    pub(crate) fn lease_entry(&self, target: &LeaseTarget) -> Result<Option<Lease>> {
        let LeaseTarget { store, tool, version, name, key } = target;
        let refused = |why: &str| StackError::new("store_refused", format!("cannot lease the store entry {tool}/{version}/{name}: {why}"));
        if !store.is_absolute() {
            return Err(refused(&format!("its store {} is not an absolute path", store.display())));
        }
        if store.components().collect::<PathBuf>() != self.root {
            return Err(refused(&format!("it is in the store at {}, not this one at {}", store.display(), self.root.display())));
        }
        if !component(tool) || !component(version) || RESERVED.iter().any(|r| tool.eq_ignore_ascii_case(r)) {
            return Err(refused("its tool or version is not a plain store name"));
        }
        let hex = key.len() == 64 && key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        if !entry_name(name) || !hex || !name.ends_with(&format!("-{}", &key[..16])) {
            return Err(refused("its name is not an entry's name for its key"));
        }
        if !self.real_dirs(&[tool, version])? {
            return Ok(None);
        }
        let dir = self.root.join(tool).join(version).join(name);
        let corrupted = |why: &str| corrupted_at(tool, version, &dir, why);
        let missing = || matches!(fs::symlink_metadata(&dir), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
        match fs::symlink_metadata(&dir) {
            Ok(meta) if !meta.is_dir() => return Err(corrupted("it is not a directory")),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_error(dir.display(), e)),
        }
        let receipt = match read_receipt(&dir.join(RECEIPT)) {
            Ok(receipt) => receipt,
            Err(_) if missing() => return Ok(None),
            Err(why) => return Err(corrupted(&format!("its receipt {why}"))),
        };
        let foreign = || corrupted("its receipt is for another entry");
        if receipt.key != *key {
            return Err(foreign());
        }
        let req = self.receipt_request(&dir, receipt).ok_or_else(foreign)?;
        Ok(self.lease(&req, Check::Lookup)?.map(|(_, lease)| lease))
    }

    /// Reconstruct a request only if it leads back to the same directory and full key.
    fn receipt_request(&self, dir: &Path, receipt: Receipt) -> Option<Request> {
        if receipt.format != FORMAT || !receipt.identity.artifacts.is_sorted() {
            return None;
        }
        let Identity { tool, version, platform, bin, skills_dir, artifacts } = receipt.identity;
        let req = Request { tool, version, platform, bin, skills_dir, artifacts };
        let plan = self.plan(&req).ok()?;
        (plan.dir == dir && plan.key == receipt.key).then_some(req)
    }

    #[cfg(not(test))]
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }

    #[cfg(test)]
    fn now(&self) -> SystemTime {
        SystemTime::now() + self.skew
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
        self.look(&self.plan(req)?, false)
    }

    /// [`Store::lookup`], then a full comparison of the entry with its manifest: every path's
    /// type and mode (a link's own mode as sealed, [`LINK_MODE`]), every file's size and SHA-256
    /// and every link's target, with nothing extra and nothing missing; the manifest itself must
    /// be the read-only file the receipt names, holding as many paths as the receipt counts. Any
    /// difference is `artifact_mismatch` (`store_corrupted`), naming the first path that differs.
    /// Reads every file in the entry (each hard-linked file once).
    pub(crate) fn verify(&self, req: &Request) -> Result<Option<Entry>> {
        self.check(&self.plan(req)?, Check::Verify, false)
    }

    /// `held`: the caller holds the entry's lock (see [`Store::look`]).
    fn check(&self, plan: &Plan, check: Check, held: bool) -> Result<Option<Entry>> {
        let Some(entry) = self.look(plan, held)? else { return Ok(None) };
        if check == Check::Verify {
            #[cfg(test)]
            self.at(tests::Point::Verifying);
            if let Err(e) = verify_tree(plan, &entry.receipt, self.manifest_limit) {
                return if gone(plan) { Ok(None) } else { Err(e) };
            }
        }
        Ok(Some(entry))
    }

    /// The entry of `plan` if it is there and sealed. One found unsealed while another process
    /// holds its lock (`held`: not the caller) is an install between its rename and its seal:
    /// not there yet. One unsealed while no install is in that step is refused.
    fn look(&self, plan: &Plan, held: bool) -> Result<Option<Entry>> {
        if !self.real_dirs(&[&plan.req.tool, &plan.req.version])? {
            return Ok(None);
        }
        let Some(mut meta) = entry_metadata(plan)? else { return Ok(None) };
        // Kept until the entry has been looked at again.
        let mut _shared = None;
        if meta.mode() & 0o7777 != 0o555 && !held {
            match probe_lock(&plan.lock)? {
                Probe::Held => return Ok(None),
                Probe::Free(lock) => _shared = lock,
            }
            let Some(again) = entry_metadata(plan)? else { return Ok(None) };
            meta = again;
        }
        if meta.mode() & 0o7777 != 0o555 {
            return Err(corrupted(plan, &format!("it is not sealed read-only (mode {:o})", meta.mode() & 0o7777)));
        }
        #[cfg(test)]
        self.at(tests::Point::Looked);
        let receipt = match read_receipt(&plan.dir.join(RECEIPT)) {
            Ok(receipt) => receipt,
            // Renamed away since it was found (a collection removing it): not there, not broken.
            Err(_) if gone(plan) => return Ok(None),
            Err(why) => return Err(corrupted(plan, &format!("its receipt {why}"))),
        };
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
        if let Some(entry) = self.check(&plan, check, false)? {
            return Ok(entry);
        }
        #[cfg(test)]
        self.at(tests::Point::ColdMiss);
        self.ensure_dirs(&[LOCKS])?;
        self.ensure_dirs(&[TMP])?;
        self.ensure_dirs(&[&plan.req.tool, &plan.req.version])?;
        let lock = locked_file(&plan.lock, LockMode::Exclusive)?;
        #[cfg(test)]
        self.at(tests::Point::Locked);
        if let Some(entry) = self.check(&plan, check, true)? {
            return Ok(entry);
        }
        // Best effort: a sweep that fails leaves what it could not remove for the next one.
        if let Err(e) = self.sweep(&plan.parent) {
            if e.code == "lock_busy" {
                return Err(e);
            }
        }
        let order = locked_file(&self.root.join(LOCKS).join(STAGING_LOCK), LockMode::Shared)?;
        let stage = Scratch::new(order, &plan.parent, STAGE, true).map_err(|e| io_error(plan.parent.display(), e))?;
        let receipt = self.build(&plan, &stage.dir)?;
        drop(stage);
        drop(lock);
        Ok(entry(&plan, receipt))
    }

    /// Downloads and unpacks the artifacts of `plan` into `stage`, seals it, writes its manifest
    /// and receipt, and renames it to the entry's name.
    fn build(&self, plan: &Plan, stage: &Path) -> Result<Receipt> {
        let req = plan.req;
        // What the artifacts unpack to breaks a store rule: the same lock entry fails the same
        // way every time.
        let refused = |why: String| StackError::new("store_refused", format!("cannot install {} {}: {why}", req.tool, req.version));
        let tmp = self.root.join(TMP);
        let mut extractor = Extractor::new(stage, self.limits);
        for a in &plan.identity.artifacts {
            let expect = fetch::Expect { limit: MAX_ARTIFACT, size: Some(a.size), sha256: Some(&a.sha256) };
            let (file, _) = fetch::download(&self.download_url(&a.url), self.download.clone(), &tmp, &expect).map_err(|e| download_error(req, a, e))?;
            let unpack = Unpack { format: a.format, strip: a.strip as usize, include: &a.include, name: a.name.as_deref() };
            extractor.add(std::io::BufReader::new(file), &unpack).map_err(|e| unpack_error(req, Some(a), e))?;
        }
        // Apple's rust-objcopy loads libLLVM next to the target libraries. The
        // compiler ships it at the top level. Keep one copy inside the sealed entry.
        if req.tool == "rust" && req.artifacts.iter().all(|a| a.role == Role::Component) {
            if let Ok(platform @ Platform { os: Os::Macos, .. }) = Platform::parse(&req.platform) {
                let name = format!("lib/rustlib/{}/lib/libLLVM.dylib", platform.triple());
                extractor.link_if_missing(Path::new(&name), Path::new("../../../libLLVM.dylib")).map_err(|e| unpack_error(req, None, e))?;
            }
        }
        extractor.finish().map_err(|e| unpack_error(req, None, e))?;
        for name in [RECEIPT, MANIFEST] {
            if fs::symlink_metadata(stage.join(name)).is_ok() {
                return Err(refused(format!("an artifact holds {name}, which the store writes")));
            }
        }
        for b in &req.bin {
            let Ok(found) = archive::resolve(stage, Path::new(b)) else {
                return Err(refused(format!("bin {b:?} is not in what its artifacts unpack")));
            };
            // `resolve` checked every step: what it reached is no link.
            if !fs::symlink_metadata(stage.join(&found)).is_ok_and(|m| m.is_dir()) {
                let parent = Path::new(b).parent().filter(|p| !p.as_os_str().is_empty()).map_or_else(|| ".".to_string(), |p| p.display().to_string());
                return Err(refused(format!("bin {b:?} is a file, and a PATH entry must be a directory"))
                    .hint(format!("name the directory that holds it in bin, such as {parent:?}")));
            }
        }
        if let Some(sd) = &req.skills_dir {
            // `resolve` checked every step: what it reached is no link. An empty path is the
            // stage itself (`skills -> .`): the entry's root is never its skills directory.
            let found = archive::resolve(stage, Path::new(sd))
                .ok()
                .filter(|found| !found.as_os_str().is_empty() && fs::symlink_metadata(stage.join(found)).is_ok_and(|m| m.is_dir()));
            if found.is_none() {
                return Err(refused(format!("skills_dir {sd:?} is not a directory in what its artifacts unpack")));
            }
        }
        seal(stage).map_err(|e| io_error(stage.display(), e))?;
        let limit = self.manifest_limit;
        let manifest = match manifest(stage, limit) {
            Ok(manifest) => manifest,
            Err(ManifestError::TooLarge) => return Err(refused(format!("its manifest would be more than the {limit} bytes a store entry may have"))),
            Err(ManifestError::Io(e)) => return Err(io_error(stage.display(), e)),
        };
        let sha256 = write_manifest(&stage.join(MANIFEST), &manifest).map_err(|e| io_error(stage.join(MANIFEST).display(), e))?;
        let receipt = Receipt {
            format: FORMAT.into(),
            key: plan.key.clone(),
            identity: plan.identity.clone(),
            manifest: ManifestRef { sha256, size: manifest.bytes, entries: manifest.lines.len() as u64 },
        };
        let mut text = serde_json::to_vec_pretty(&receipt).map_err(|e| StackError::new("store_failed", format!("cannot install {} {}: cannot write its receipt: {e}", req.tool, req.version)))?;
        text.push(b'\n');
        if text.len() as u64 > MAX_RECEIPT {
            return Err(refused(format!("its receipt would be {} bytes, more than the {MAX_RECEIPT} a store entry may have", text.len())));
        }
        // Flushed to stable storage, and with it everything written before.
        write_sealed(&stage.join(RECEIPT), &text).map_err(|e| io_error(stage.join(RECEIPT).display(), e))?;
        sync_dir(stage).map_err(|e| io_error(stage.display(), e))?;
        #[cfg(test)]
        self.at(tests::Point::Sealed);
        // Within one directory, its top still writable (see the module documentation), then
        // sealed under the lock: readers take an unsealed entry whose lock is held for one not
        // there yet.
        fs::rename(stage, &plan.dir).map_err(|e| io_error(plan.dir.display(), e))?;
        sync_dir(&plan.parent).map_err(|e| io_error(plan.parent.display(), e))?;
        #[cfg(test)]
        self.at(tests::Point::Renamed);
        fs::set_permissions(&plan.dir, fs::Permissions::from_mode(0o555)).map_err(|e| io_error(plan.dir.display(), e))?;
        sync_dir(&plan.dir).map_err(|e| io_error(plan.dir.display(), e))?;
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
        self.ensure_dirs(&[LOCKS])?;
        let locks = self.root.join(LOCKS);
        // No install or removal is between creating its lock file and creating (or renaming
        // into) its directory while this is held, so every directory listed has its lock file,
        // held while its owner lives.
        let _order = locked_file(&locks.join(STAGING_LOCK), LockMode::Exclusive)?;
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
                Ok(file) if file.metadata().is_ok_and(|m| m.is_file()) && file.try_lock_exclusive().is_ok() => Some(file),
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
    #[cfg(test)]
    pub(crate) fn sweep_staging(&self) -> Result<usize> {
        let mut swept = 0;
        for tool in self.tools()? {
            for version in subdirs(&self.root.join(&tool), component)? {
                swept += self.sweep(&self.root.join(&tool).join(&version))?;
            }
        }
        Ok(swept)
    }

    /// The tool directories: plain components that are not the store's own. Nothing if there is
    /// no store; refused if its root is not a real directory.
    fn tools(&self) -> Result<Vec<String>> {
        if !self.real_dirs(&[])? {
            return Ok(Vec::new());
        }
        Ok(subdirs(&self.root, component)?.into_iter().filter(|t| !RESERVED.iter().any(|r| t.eq_ignore_ascii_case(r))).collect())
    }

    /// Refuses unless the store root and each of `parts` below it, as far as they exist, are real
    /// directories: a link or a file there is refused, never followed (see the threat model in
    /// the module documentation). Returns whether all of them exist.
    fn real_dirs(&self, parts: &[&str]) -> Result<bool> {
        let mut path = self.root.clone();
        for part in std::iter::once("").chain(parts.iter().copied()) {
            if !part.is_empty() {
                path.push(part);
            }
            match fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => return Err(not_a_store_directory(&path)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(io_error(path.display(), e)),
            }
        }
        Ok(true)
    }

    /// [`Store::real_dirs`], creating what is missing, then checked again.
    fn ensure_dirs(&self, parts: &[&str]) -> Result<()> {
        if !self.real_dirs(parts)? {
            let path = parts.iter().fold(self.root.clone(), |path, part| path.join(part));
            fs::create_dir_all(&path).map_err(|e| io_error(path.display(), e))?;
            if !self.real_dirs(parts)? {
                return Err(io_error(path.display(), std::io::Error::from(std::io::ErrorKind::NotFound)));
            }
        }
        Ok(())
    }

    /// Every entry in the store, unchecked, for `stack gc`.
    pub(crate) fn entries(&self) -> Result<Vec<Listed>> {
        let mut out = Vec::new();
        for tool in self.tools()? {
            for version in subdirs(&self.root.join(&tool), component)? {
                for name in subdirs(&self.root.join(&tool).join(&version), entry_name)? {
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
    /// path is chmod-ed or followed, then deleted without following any link. Once renamed it is
    /// removed: trash that cannot be deleted is left for a later sweep, not an error. The caller
    /// must hold exclusion over every user of the entry (see the module documentation).
    #[cfg(test)]
    pub(crate) fn remove(&self, entry: &Listed) -> Result<()> {
        let parent = self.listed_parent(entry)?;
        if !self.real_dirs(&[&entry.tool, &entry.version])? {
            return Ok(());
        }
        let _lock = locked_file(&parent.join(entry_lock(&entry.name)), LockMode::Exclusive)?;
        self.remove_locked(entry, &parent)
    }

    /// The version directory of `entry`, refused unless `entry` names a store entry as
    /// [`Store::entries`] lists them.
    fn listed_parent(&self, entry: &Listed) -> Result<PathBuf> {
        let parent = self.root.join(&entry.tool).join(&entry.version);
        let valid = component(&entry.tool) && component(&entry.version) && entry_name(&entry.name) && !RESERVED.iter().any(|r| entry.tool.eq_ignore_ascii_case(r));
        if !valid || entry.dir != parent.join(&entry.name) {
            return Err(StackError::new("io", format!("{} is not a store entry", entry.dir.display())));
        }
        Ok(parent)
    }

    /// [`Store::remove`] once the caller holds the entry's lock (in `parent`, its version
    /// directory, checked to be a real directory) exclusively.
    fn remove_locked(&self, entry: &Listed, parent: &Path) -> Result<()> {
        self.ensure_dirs(&[LOCKS])?;
        let order = locked_file(&self.root.join(LOCKS).join(STAGING_LOCK), LockMode::Shared)?;
        let trash = match Scratch::new(order, parent, TRASH, false) {
            Ok(trash) => trash,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(io_error(parent.display(), e)),
        };
        // A sealed top directory is made writable for the rename (macOS before 26 asks for write
        // access to a directory renamed, see the module documentation) through a handle that
        // follows no link, and sealed again if the rename fails. While the lock is held, readers
        // take the unsealed entry for one not there; a removal killed before its rename leaves it
        // unsealed, which every look refuses and another removal takes.
        let top = match fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_NONBLOCK).open(&entry.dir) {
            Ok(top) => {
                let mode = top.metadata().map_err(|e| io_error(entry.dir.display(), e))?.mode() & 0o7777;
                if mode & 0o200 == 0 {
                    top.set_permissions(fs::Permissions::from_mode(mode | 0o200)).map_err(|e| io_error(entry.dir.display(), e))?;
                }
                Some((top, mode))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            // A link or a file at its path: renamed itself, and nothing it points to is changed.
            // A directory its owner cannot read (0300, say) is renamed as it is: only the
            // rename's own refusal is an error.
            Err(e) if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR | libc::EACCES)) => None,
            Err(e) => return Err(io_error(entry.dir.display(), e)),
        };
        #[cfg(test)]
        self.at(tests::Point::Removing);
        if let Err(e) = fs::rename(&entry.dir, &trash.dir) {
            if let Some((top, mode)) = &top {
                let _ = top.set_permissions(fs::Permissions::from_mode(*mode));
            }
            return match e.kind() {
                std::io::ErrorKind::NotFound => Ok(()),
                _ => Err(io_error(entry.dir.display(), e)),
            };
        }
        #[cfg(test)]
        self.at(tests::Point::Trashed);
        // Removed for everyone once renamed. Deleting the trash is best effort: what is left (the
        // trash, without a lock file once `trash` is dropped, or with one no one holds) is swept
        // by a later install or collection.
        let _ = remove_forcibly(&trash.dir);
        drop(trash);
        Ok(())
    }

    /// One pass of collection: sweeps dead stages and trash in every version directory (one that
    /// fails is named in [`Collection::sweep_failed`] and the pass goes on), then removes every
    /// entry for which all of these hold, in this order:
    ///
    /// 1. no name in [`Collect::referenced`] is its own (compared ignoring ASCII case, so an
    ///    entry without a readable receipt is matched as well);
    /// 2. it is idle: its directory's modification and change times are at least [`UNUSED`] old
    ///    and its lease file's modification time at least [`LEASE_UNUSED`] (one unreadable or in
    ///    the future keeps it; a lease file this pass made reads as never used), or its top
    ///    directory is not sealed, which every look refuses, so no command
    ///    runs from it without holding its lease (an install or a removal killed half-way leaves
    ///    one: refused until a collection removes it);
    /// 3. its lease file and then its lock are both locked exclusively without waiting: no
    ///    command holds its lease, no install or removal its lock;
    /// 4. under both, it is still idle by (2): a command that leased it, touched its lease file
    ///    and let go between the first look and the locks keeps it.
    ///
    /// It is then removed as [`Store::remove`] removes one, both locks held until it is gone, and
    /// reported removed once renamed to trash.
    /// With any [`Collect::unavailable`] reason, no entry is removed or proposed and
    /// [`Collection::held_back`] says why. A dry run takes no lock, makes no lease file and
    /// sweeps nothing: what it lists passed (1) and (2), and a real pass would still skip those
    /// in use. One entry failing to be removed is reported and does not stop the others.
    pub(crate) fn collect(&self, gc: &Collect) -> Result<Collection> {
        let mut out = Collection::default();
        if !gc.dry_run {
            for tool in self.tools()? {
                for version in subdirs(&self.root.join(&tool), component)? {
                    let parent = self.root.join(&tool).join(&version);
                    match self.sweep(&parent) {
                        Ok(n) => out.swept += n,
                        Err(e) => out.sweep_failed.push(format!("{}: {}", parent.display(), e.message)),
                    }
                }
            }
        }
        let listed = self.entries()?;
        if !gc.unavailable.is_empty() {
            out.held_back = Some(gc.unavailable.join("; "));
            out.kept = listed.into_iter().map(|l| (l, Keep::HeldBack)).collect();
            return Ok(out);
        }
        let referenced: std::collections::BTreeSet<_> = gc.referenced.iter().map(EntryName::folded).collect();
        for entry in listed {
            let name = EntryName { tool: entry.tool.clone(), version: entry.version.clone(), name: entry.name.clone() };
            let verdict = if referenced.contains(&name.folded()) {
                Some(Keep::Referenced)
            } else if gc.dry_run {
                self.idle(&entry).err()
            } else {
                self.collect_one(&entry).unwrap_or_else(|e| Some(Keep::Failed(e.message)))
            };
            match verdict {
                Some(keep) => out.kept.push((entry, keep)),
                None => out.removed.push(entry),
            }
        }
        Ok(out)
    }

    /// Steps (2) to (4) of [`Store::collect`] and the removal for one entry: `None` once it is
    /// removed, or why it was kept.
    fn collect_one(&self, entry: &Listed) -> Result<Option<Keep>> {
        if let Err(keep) = self.idle(entry) {
            return Ok(Some(keep));
        }
        let parent = self.listed_parent(entry)?;
        if !self.real_dirs(&[&entry.tool, &entry.version])? {
            return Ok(Some(Keep::Undated("it is no longer there".into())));
        }
        #[cfg(test)]
        self.at(tests::Point::Scanned);
        let lease_path = parent.join(entry_lease(&entry.name));
        let lease = self.open_lease_for_collection(&lease_path)?;
        #[cfg(test)]
        self.at(tests::Point::Opened);
        if !try_exclusive(&lease, &lease_path)? {
            return Ok(Some(Keep::Leased));
        }
        let lock_path = parent.join(entry_lock(&entry.name));
        let lock = open_lock(&lock_path)?;
        if !try_exclusive(&lock, &lock_path)? {
            return Ok(Some(Keep::Locked));
        }
        if let Err(keep) = self.idle(entry) {
            return Ok(Some(keep));
        }
        self.remove_locked(entry, &parent)?;
        drop(lock);
        drop(lease);
        Ok(None)
    }

    /// Step (2) of [`Store::collect`]: `Ok` when `entry` is idle now (the clock read again for
    /// each look, so a touch made since the pass began is not in the future), or why it is kept.
    fn idle(&self, entry: &Listed) -> std::result::Result<(), Keep> {
        let undated = |what: &str, e: std::io::Error| Keep::Undated(format!("{what} cannot be read ({e})"));
        let meta = match fs::symlink_metadata(&entry.dir) {
            Ok(meta) => meta,
            Err(e) => return Err(undated("its directory", e)),
        };
        if !meta.is_dir() {
            return Err(Keep::Undated("it is no longer a directory".into()));
        }
        if meta.mode() & 0o7777 != 0o555 {
            return Ok(());
        }
        let mut times = vec![meta.modified().map_err(|e| undated("its modification time", e))?];
        times.push(changed_at(&meta).ok_or_else(|| Keep::Undated("its change time is before 1970".into()))?);
        #[cfg(test)]
        if let Some(at) = self.entry_times {
            times = vec![at];
        }
        let lease_path = entry.dir.with_file_name(entry_lease(&entry.name));
        let leased = match fs::symlink_metadata(&lease_path) {
            Ok(lease) => Some(lease.modified().map_err(|e| undated("its lease file's modification time", e))?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(undated("its lease file", e)),
        };
        let now = self.now();
        let old_enough = |at: SystemTime, unused: Duration| match now.duration_since(at) {
            Err(_) => Err(Keep::Undated("it was used at a time still to come".into())),
            Ok(age) if age < unused => Err(Keep::Recent),
            Ok(_) => Ok(()),
        };
        for at in times {
            old_enough(at, UNUSED)?;
        }
        if let Some(at) = leased {
            old_enough(at, LEASE_UNUSED)?;
        }
        Ok(())
    }

    /// Opens the lease file at `path` for [`Store::collect`], as [`open_lock`] would. One the
    /// collection makes itself appears already dated [`SystemTime::UNIX_EPOCH`]: it is made under
    /// a hidden temporary name beside it (`.leasing-<pid>-<random>`), dated, then renamed to
    /// `path` without replacing a file another process made meanwhile. Its birth is no use of the
    /// entry, so the look under the locks must not read it as one; and a command leasing the
    /// entry from the moment the file is there finds it stale and touches it, which that look
    /// does see. (Dated after it appeared, a command could lease the entry and let go in
    /// between, find the file fresh, skip its touch, and have its use erased by the dating.)
    fn open_lease_for_collection(&self, path: &Path) -> Result<fs::File> {
        match fs::symlink_metadata(path) {
            Ok(_) => return open_lock(path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_error(path.display(), e)),
        }
        let parent = path.parent().unwrap_or(Path::new("."));
        let failed = |e: std::io::Error| io_error(path.display(), e);
        let (file, temp) = tempfile::Builder::new()
            .prefix(&format!("{LEASING}{}-", std::process::id()))
            .rand_bytes(RANDOM_LEN)
            .tempfile_in(parent)
            .and_then(|t| t.keep().map_err(|e| e.error))
            .map_err(failed)?;
        let made = (|| {
            file.set_permissions(fs::Permissions::from_mode(0o644))?;
            file.set_modified(SystemTime::UNIX_EPOCH)?;
            drop(file);
            rename_no_replace(&temp, path)
        })();
        match made {
            Ok(()) => {}
            // Made by another process (a command leasing the entry) since it was looked for.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let _ = fs::remove_file(&temp);
            }
            Err(e) => {
                let _ = fs::remove_file(&temp);
                return Err(failed(e));
            }
        }
        #[cfg(test)]
        self.at(tests::Point::LeaseMade);
        open_lock(path)
    }
}

/// Renames `from` to `to` unless something is at `to` (`AlreadyExists` then), in one step:
/// `renamex_np(RENAME_EXCL)` on macOS, `renameat2(RENAME_NOREPLACE)` on Linux. A Linux
/// filesystem without that flag gets a hard link and the removal of `from`, which also never
/// replaces `to`; for that instant the file has two names, and a command opening it then is
/// refused once (see [`open_lock`]) rather than ever losing a use.
fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    let c = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput));
    let (cfrom, cto) = (c(from)?, c(to)?);
    #[cfg(target_os = "macos")]
    // SAFETY: two valid NUL-terminated paths.
    let done = unsafe { libc::renamex_np(cfrom.as_ptr(), cto.as_ptr(), libc::RENAME_EXCL) } == 0;
    #[cfg(target_os = "linux")]
    // SAFETY: two valid NUL-terminated paths, relative to the working directory.
    let done = unsafe { libc::syscall(libc::SYS_renameat2, libc::AT_FDCWD, cfrom.as_ptr(), libc::AT_FDCWD, cto.as_ptr(), libc::RENAME_NOREPLACE) } == 0;
    if done {
        return Ok(());
    }
    let e = std::io::Error::last_os_error();
    if !matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS | libc::ENOTSUP)) {
        return Err(e);
    }
    fs::hard_link(from, to)?;
    fs::remove_file(from)
}

/// Touches the lease file `file` if it was last touched more than [`TOUCH_EVERY`] before
/// `now()` (or at a time that cannot be read); one touched later, or in the future, is left. The
/// time written is read from `now` again just before the write, so a writer delayed after its
/// check writes the time it writes, not an older one.
fn touch(file: &fs::File, now: impl Fn() -> SystemTime) -> std::io::Result<()> {
    let stale = match file.metadata()?.modified() {
        Ok(at) => now().duration_since(at).is_ok_and(|age| age > TOUCH_EVERY),
        Err(_) => true,
    };
    if stale {
        file.set_modified(now())?;
    }
    Ok(())
}

/// Locks `file` (the lock at `path`) exclusively if no one holds it; `false` if someone does.
fn try_exclusive(file: &fs::File, path: &Path) -> Result<bool> {
    match FileExt::try_lock_exclusive(file) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.raw_os_error() == Some(libc::EWOULDBLOCK) => Ok(false),
        Err(e) => Err(io_error(path.display(), e)),
    }
}

/// When `meta`'s inode last changed (`ctime`), which no one can set back; `None` before 1970.
fn changed_at(meta: &fs::Metadata) -> Option<SystemTime> {
    let secs = u64::try_from(meta.ctime()).ok()?;
    let nanos = u32::try_from(meta.ctime_nsec()).ok()?;
    SystemTime::UNIX_EPOCH.checked_add(Duration::new(secs, nanos))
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
    /// to the directory's name instead. `order` is `locks/staging.lock`, locked by [`locked_file`]
    /// and held shared until the names exist.
    fn new(order: fs::File, parent: &Path, kind: &str, make_dir: bool) -> std::io::Result<Scratch> {
        let scratch = tempfile::Builder::new()
            .prefix(&format!("{kind}{}-", std::process::id()))
            .suffix(".lock")
            .rand_bytes(RANDOM_LEN)
            .tempfile_in(parent)?;
        // This file is new and the shared ordering lock keeps sweepers out.
        scratch.as_file().try_lock_exclusive()?;
        let (lock, lock_path) = scratch.keep().map_err(|e| e.error)?;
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
    corrupted_at(&plan.req.tool, &plan.req.version, &plan.dir, why)
}

fn corrupted_at(tool: &str, version: &str, dir: &Path, why: &str) -> StackError {
    StackError::new("artifact_mismatch", format!("the store entry for {tool} {version} at {} is not what was installed: {why}; nothing from it was used", dir.display()))
        .hint("remove the entry (it is read-only: make it writable first) and install again; if it changes again, find what writes to it")
        .with_detail(json!({ "reason": "store_corrupted", "tool": tool, "version": version, "path": dir.to_string_lossy() }))
}

fn download_error(req: &Request, a: &Artifact, e: fetch::Error) -> StackError {
    match e {
        fetch::Error::TooLarge { .. } | fetch::Error::Size { .. } | fetch::Error::Digest { .. } => {
            StackError::new("artifact_mismatch", format!("{} for {} {} differs from stack.lock: {e}", a.url, req.tool, req.version))
                .with_detail(json!({ "url": a.url, "tool": req.tool, "version": req.version, "sha256": a.sha256, "size": a.size }))
        }
        fetch::Error::Download(why) => StackError::new("store_failed", format!("cannot download {} for {} {}: {why}", a.url, req.tool, req.version)),
        fetch::Error::Status(code) => StackError::new("store_failed", format!("cannot download {} for {} {}: {e}", a.url, req.tool, req.version))
            .with_detail(json!({ "url": a.url, "status": code, "tool": req.tool, "version": req.version })),
        fetch::Error::Io(e) => io_error(format!("downloading {}", a.url), e),
    }
}

/// `a` is the artifact being unpacked, `None` for the checks of the whole tree.
fn unpack_error(req: &Request, a: Option<&Artifact>, e: archive::Error) -> StackError {
    let what = a.map_or_else(|| format!("{} {}", req.tool, req.version), |a| format!("{} for {} {}", a.url, req.tool, req.version));
    match e {
        archive::Error::Refused(why) => StackError::new("store_refused", format!("refused to unpack {what}: {why}")),
        archive::Error::Io(e) => io_error(format!("unpacking {what}"), e),
    }
}

/// A store path component: letters, digits, `.`, `_`, `+` and `-`, not starting with `.`.
pub(crate) fn component(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
}

/// An entry's directory name as [`Store::plan`] makes it: `<platform>-<key16>`, the platform a
/// [`component`] and the key 16 lowercase hex digits.
fn entry_name(name: &str) -> bool {
    name.rsplit_once('-').is_some_and(|(platform, key)| component(platform) && key.len() == 16 && key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// The name of the lock file of the entry named `name`, beside it in its version directory.
fn entry_lock(name: &str) -> String {
    format!("{ENTRY_LOCK}{name}")
}

/// The name of the lease file of the entry named `name`, beside it in its version directory.
fn entry_lease(name: &str) -> String {
    format!("{ENTRY_LEASE}{name}")
}

fn not_a_store_directory(path: &Path) -> StackError {
    StackError::new("artifact_mismatch", format!("{} in the store is not a directory (a link or a file is there); Stack follows nothing in its store", path.display()))
        .hint("move it aside and run the command again; Stack makes the store's directories itself")
        .with_detail(json!({ "reason": "store_corrupted", "path": path.to_string_lossy() }))
}

/// A relative path without `..` (`.` is the entry itself).
fn relative_path(path: &str) -> bool {
    !path.is_empty() && Path::new(path).components().all(|c| matches!(c, std::path::Component::Normal(_) | std::path::Component::CurDir))
}

/// Opens (creating if missing) the lock file at `path`: refused if something other than a
/// regular file is there (a link, dangling or not, a directory, a FIFO), opened without following
/// a link or blocking, and checked again through the descriptor before anyone locks it: a regular
/// file with one name, since two lock paths sharing a file would make Stack wait on itself.
fn open_lock(path: &Path) -> Result<fs::File> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_file() => return Err(not_a_store_file(path)),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_error(path.display(), e)),
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| if e.raw_os_error() == Some(libc::ELOOP) { not_a_store_file(path) } else { io_error(path.display(), e) })?;
    let meta = file.metadata().map_err(|e| io_error(path.display(), e))?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(not_a_store_file(path));
    }
    Ok(file)
}

fn locked_file(path: &Path, mode: LockMode) -> Result<fs::File> {
    let file = open_lock(path)?;
    mode.acquire(&file, path)?;
    Ok(file)
}

/// The metadata of the entry's directory, if there is one; refused if something else is there.
fn entry_metadata(plan: &Plan) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(&plan.dir) {
        Ok(meta) if !meta.is_dir() => Err(corrupted(plan, "it is not a directory")),
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_error(plan.dir.display(), e)),
    }
}

/// Whether nothing is at the entry's path any more: a look that found it and then failed to
/// read it raced its removal, and the entry is absent rather than corrupted.
fn gone(plan: &Plan) -> bool {
    matches!(fs::symlink_metadata(&plan.dir), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

/// What a reader that found an entry unsealed learns from its lock.
enum Probe {
    /// An install holds it: the entry is between its rename and its seal.
    Held,
    /// No one does; the lock, taken shared, keeps installs out while the reader looks again
    /// (none if there is no lock file, which every install makes before it builds).
    Free(Option<fs::File>),
}

/// Takes the lock at `path` shared without waiting or creating it, as [`open_lock`] would open
/// it otherwise: refused if it is not a regular file with one name.
fn probe_lock(path: &Path) -> Result<Probe> {
    let file = match fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Probe::Free(None)),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Err(not_a_store_file(path)),
        Err(e) => return Err(io_error(path.display(), e)),
    };
    let meta = file.metadata().map_err(|e| io_error(path.display(), e))?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(not_a_store_file(path));
    }
    match FileExt::try_lock_shared(&file) {
        Ok(()) => Ok(Probe::Free(Some(file))),
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.raw_os_error() == Some(libc::EWOULDBLOCK) => Ok(Probe::Held),
        Err(e) => Err(io_error(path.display(), e)),
    }
}

fn not_a_store_file(path: &Path) -> StackError {
    StackError::new("artifact_mismatch", format!("{} in the store is not a regular file with one name (a link, a directory, a special file or another name of a file is there); Stack follows nothing in its store", path.display()))
        .hint("move it aside and run the command again; Stack makes the store's lock files itself")
        .with_detail(json!({ "reason": "store_corrupted", "path": path.to_string_lossy() }))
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

/// Identify a sealed release from its install path, without opening a lock or
/// writing into a store. A preset knows its executable path but has no lock row.
pub(crate) fn sealed_entry(dir: &Path, tool: &str) -> Option<fs::Metadata> {
    let meta = fs::symlink_metadata(dir).ok()?;
    if !meta.is_dir() || meta.mode() & 0o7777 != 0o555 {
        return None;
    }
    let receipt = read_receipt(&dir.join(RECEIPT)).ok()?;
    // Store layout: <store>/<tool>/<version>/<platform>-<key prefix>.
    let store = Store::open(dir.ancestors().nth(3)?.to_owned());
    let request = store.receipt_request(dir, receipt)?;
    (request.tool == tool).then_some(meta)
}

/// The manifest of `plan`'s entry, checked against `receipt`, compared with the entry's tree,
/// with manifests held to `limit` bytes.
fn verify_tree(plan: &Plan, receipt: &Receipt, limit: u64) -> Result<()> {
    let wanted = &receipt.manifest;
    if wanted.size > limit {
        return Err(corrupted(plan, &format!("its receipt names a manifest of {} bytes, more than the {limit} it may be", wanted.size)));
    }
    let (file, meta) = open_regular(&plan.dir.join(MANIFEST)).map_err(|why| corrupted(plan, &format!("its manifest {why}")))?;
    if meta.mode() & 0o7777 != 0o444 {
        return Err(corrupted(plan, &format!("its manifest is not read-only (mode {:o})", meta.mode() & 0o7777)));
    }
    if meta.len() != wanted.size {
        return Err(corrupted(plan, &format!("its manifest is {} bytes, its receipt says {}", meta.len(), wanted.size)));
    }
    let stored = read_bounded(file, wanted.size).map_err(|why| corrupted(plan, &format!("its manifest {why}")))?;
    if crate::hash::sha256_hex(&stored) != wanted.sha256 {
        return Err(corrupted(plan, "its manifest is not the one its receipt names"));
    }
    let actual = match manifest(&plan.dir, limit) {
        Ok(actual) => actual,
        Err(ManifestError::TooLarge) => return Err(corrupted(plan, &format!("its tree's manifest would be more than the {limit} bytes it may be, so something was added"))),
        Err(ManifestError::Io(e)) => return Err(corrupted(plan, &format!("it cannot be read ({e})"))),
    };
    if !actual.is(&stored) {
        return Err(corrupted(plan, &first_difference(&stored, &actual.lines)));
    }
    if actual.lines.len() as u64 != wanted.entries {
        return Err(corrupted(plan, &format!("its receipt counts {} paths, its manifest and tree have {}", wanted.entries, actual.lines.len())));
    }
    Ok(())
}

/// The first path at which a stored manifest and the tree's differ, said as a change to the tree.
fn first_difference(stored: &[u8], actual: &[Vec<u8>]) -> String {
    let key = |line: &[u8]| line.split(|b| *b == b' ').next().unwrap_or_default().to_vec();
    let stored: BTreeMap<Vec<u8>, &[u8]> = stored.split(|b| *b == b'\n').filter(|l| !l.is_empty()).map(|l| (key(l), l)).collect();
    let actual: BTreeMap<Vec<u8>, &[u8]> = actual.iter().map(|l| (key(l), l.as_slice())).collect();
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

/// A tree's manifest: its lines, sorted, without their newlines, and the bytes they make with
/// them.
struct Manifest {
    lines: Vec<Vec<u8>>,
    bytes: u64,
}

impl Manifest {
    /// Whether `text` is exactly these lines, each ended by a newline.
    fn is(&self, text: &[u8]) -> bool {
        if text.len() as u64 != self.bytes {
            return false;
        }
        let mut rest = text;
        for line in &self.lines {
            let Some(after) = rest.strip_prefix(line.as_slice()).and_then(|r| r.strip_prefix(b"\n")) else { return false };
            rest = after;
        }
        rest.is_empty()
    }
}

#[derive(Debug)]
enum ManifestError {
    /// The manifest would pass its byte limit; the walk stopped there.
    TooLarge,
    Io(std::io::Error),
}

impl From<std::io::Error> for ManifestError {
    fn from(e: std::io::Error) -> Self {
        ManifestError::Io(e)
    }
}

/// The fewest bytes a manifest line takes beyond its path: ` o 0` and the newline.
const MIN_LINE: u64 = 5;

/// The manifest of the tree at `dir`: one line per path under it (its receipt and manifest
/// aside), sorted, each `<path> d <mode>`, `<path> f <mode> <size> <sha256>`, `<path> l <mode>
/// <target>` or `<path> o <mode>` (anything else), paths and targets escaped ([`escaped`]) and
/// modes in octal. Held to `limit` bytes while it is collected, so a tree too large for one is
/// refused without building it. Nothing is followed and nothing blocks: a file is opened as
/// [`open_regular`] opens one. A file with several names (hard links) is read once; each name
/// still has its line.
fn manifest(dir: &Path, limit: u64) -> std::result::Result<Manifest, ManifestError> {
    let mut lines: Vec<Vec<u8>> = Vec::new();
    let mut bytes = 0u64;
    let mut hashed: std::collections::HashMap<(u64, u64), (u64, String)> = std::collections::HashMap::new();
    let mut pending: Vec<PathBuf> = Vec::new();
    // Every path queued is charged its line's least cost (`<path> o 0` and the newline) before it
    // is pushed, so a directory too wide for the limit is refused while it is being listed, not
    // after: `pending` never holds more than the limit allows.
    let least = |rel: &Path| rel.as_os_str().len() as u64 + MIN_LINE;
    let queue = |rel: PathBuf, pending: &mut Vec<PathBuf>, bytes: &mut u64| {
        *bytes += least(&rel);
        if *bytes > limit {
            return Err(ManifestError::TooLarge);
        }
        #[cfg(test)]
        tests::QUEUED.with(|n| n.set(n.get() + 1));
        pending.push(rel);
        Ok(())
    };
    for found in fs::read_dir(dir)? {
        let name = found?.file_name();
        if name != RECEIPT && name != MANIFEST {
            queue(PathBuf::from(name), &mut pending, &mut bytes)?;
        }
    }
    while let Some(rel) = pending.pop() {
        let path = dir.join(&rel);
        let meta = fs::symlink_metadata(&path)?;
        let mode = meta.mode() & 0o7777;
        let mut line = escaped(rel.as_os_str().as_bytes());
        if meta.file_type().is_symlink() {
            line.extend_from_slice(format!(" l {mode:o} ").as_bytes());
            line.extend_from_slice(&escaped(fs::read_link(&path)?.as_os_str().as_bytes()));
        } else if meta.is_dir() {
            line.extend_from_slice(format!(" d {mode:o}").as_bytes());
            for found in fs::read_dir(&path)? {
                queue(rel.join(found?.file_name()), &mut pending, &mut bytes)?;
            }
        } else if meta.is_file() {
            let id = (meta.dev(), meta.ino());
            let (size, sha256) = match hashed.get(&id) {
                Some(known) => known.clone(),
                None => {
                    let (file, _) = open_regular(&path).map_err(std::io::Error::other)?;
                    let digest = hash_file(file)?;
                    if meta.nlink() > 1 {
                        hashed.insert(id, digest.clone());
                    }
                    digest
                }
            };
            line.extend_from_slice(format!(" f {mode:o} {size} {sha256}").as_bytes());
        } else {
            line.extend_from_slice(format!(" o {mode:o}").as_bytes());
        }
        // The rest of its line: it was charged `least` when queued.
        bytes += line.len() as u64 + 1 - least(&rel);
        if bytes > limit {
            return Err(ManifestError::TooLarge);
        }
        lines.push(line);
    }
    lines.sort();
    Ok(Manifest { lines, bytes })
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

/// A new read-only file at `path`: `0o444`, set explicitly, since the mode `open` takes is cut
/// by the umask.
fn create_sealed(path: &Path) -> std::io::Result<fs::File> {
    let file = fs::OpenOptions::new().write(true).create_new(true).mode(0o444).custom_flags(libc::O_NOFOLLOW).open(path)?;
    file.set_permissions(fs::Permissions::from_mode(0o444))?;
    Ok(file)
}

/// Writes `manifest` to a new sealed file at `path` line by line, hashing as it goes, and
/// flushes it. Returns its SHA-256.
fn write_manifest(path: &Path, manifest: &Manifest) -> std::io::Result<String> {
    let file = create_sealed(path)?;
    let mut hasher = Sha256::new();
    let mut out = std::io::BufWriter::new(&file);
    for line in &manifest.lines {
        for part in [line.as_slice(), b"\n"] {
            hasher.update(part);
            out.write_all(part)?;
        }
    }
    out.flush()?;
    drop(out);
    archive::flush(&file)?;
    Ok(crate::hash::hex(&hasher.finalize()))
}

/// Writes `bytes` to a new sealed file at `path` and flushes it to stable storage.
fn write_sealed(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = create_sealed(path)?;
    file.write_all(bytes)?;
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

/// Makes everything under `dir` read-only (`0o555` for directories and executables, `0o444`
/// for other files, [`LINK_MODE`] for links) and flushes every directory below it. `dir` itself
/// is left as it is, for the manifest and receipt.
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
        } else if meta.file_type().is_symlink() {
            seal_link(&path)?;
        }
    }
    Ok(())
}

/// Sets the link at `path` itself (not its target) to [`LINK_MODE`].
#[cfg(target_os = "macos")]
fn seal_link(path: &Path) -> std::io::Result<()> {
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(std::io::Error::other)?;
    // SAFETY: a valid NUL-terminated path; AT_SYMLINK_NOFOLLOW changes the link, not its target.
    if unsafe { libc::fchmodat(libc::AT_FDCWD, c_path.as_ptr(), LINK_MODE as libc::mode_t, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Links are always [`LINK_MODE`] here: nothing to set.
#[cfg(not(target_os = "macos"))]
fn seal_link(_path: &Path) -> std::io::Result<()> {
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

/// The names of the real directories (not links) in `dir` that `valid` accepts (none if it is
/// missing).
fn subdirs(dir: &Path, valid: fn(&str) -> bool) -> Result<Vec<String>> {
    let listed = match fs::read_dir(dir) {
        Ok(listed) => listed,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io_error(dir.display(), e)),
    };
    let mut out = Vec::new();
    for found in listed {
        let found = found.map_err(|e| io_error(dir.display(), e))?;
        let Some(name) = found.file_name().to_str().map(str::to_string) else { continue };
        if valid(&name) && found.file_type().is_ok_and(|t| t.is_dir()) {
            out.push(name);
        }
    }
    out.sort();
    Ok(out)
}

#[cfg(test)]
mod tests;
