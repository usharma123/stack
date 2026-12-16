//! Snapshots of service data directories, shared by every checkout of a project.
//!
//! The Postgres and Redis presets keep each checkout's data in a directory of its own, which
//! the supervisor reports, before the first start included. Neither server
//! stores that path inside the directory: Postgres gets it from `-D` and Redis from `--dir` on
//! the command line, and Stack's instance check compares what the server reports against what
//! the supervisor reports for this checkout. A copy placed at another checkout's path therefore
//! verifies as that checkout's instance. Identity tokens of probed services live in Stack's
//! machine state, keyed by checkout, never in a data directory; only Postgres and Redis can be
//! snapshotted.
//!
//! The data directory is the one `up` recorded for this checkout (see [`crate::datadirs`]): the
//! supervisor must name the recorded directory, the directory must still be the one recorded
//! (reached by its recorded location with no link followed, the same device and inode) and
//! carry this checkout's marker. A restore replaces it with another directory, so the record is
//! bound to the new one at once.
//!
//! A data directory is copied only while its service is confirmed stopped (see
//! [`session::with_stopped`]); copies use copy-on-write where the filesystem offers it, and a
//! restore replaces the directory with one rename (an exchange where the platform has one),
//! never by copying into it.

use crate::error::{io_error, shown_archive_display, shown_archive_text, Result, StackError};
use crate::hash::sha256_hex;
use crate::datadirs::{self, Found};
use crate::init_tasks::{self, DirIdentity, InitState, Marker};
use crate::project::Report;
use crate::supervisor::DaemonStatus;
use crate::project::Ctx;
use crate::session::{self, UpOptions};
use crate::state::{now, write_json, FileLock, LockMode};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

mod manifest;
mod packed;
pub(crate) mod prepared;

/// Presets whose data directory Stack can copy, and whose instance check is the directory.
const SUPPORTED: &[&str] = &["postgres", "redis"];

/// Files a stopped server leaves that describe one run of one process, not the data.
const RUN_FILES: &[&str] = &["postmaster.pid", "postmaster.opts"];

const META: &str = "meta.json";

// ---- project identity ---------------------------------------------------------------------

/// Which checkouts share snapshots.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectId {
    pub id: String,
    /// `git`: checkouts of one repository (worktrees included) at the same subdirectory.
    /// `checkout`: this directory only (not in a Git repository).
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_common_dir: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subdir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkout: Option<PathBuf>,
}

/// The Git common directory (shared by a repository and all its worktrees) and the project's
/// path inside its worktree; the checkout itself outside Git.
pub fn project_id(root: &Path) -> ProjectId {
    // For a linked worktree root we already know both canonical paths.
    // repository checks HEAD, the object/reference stores and Git's backlink.
    if let Some(dirs) = crate::gitdir::repository(root).filter(|d| d.git_dir != d.common_dir && d.toplevel == root) {
        return project_id_of(root, Some(&dirs));
    }
    let git = || -> Option<(PathBuf, String)> {
        let mut command = crate::git::command();
        command
            .arg("-C")
            .arg(root)
            .args(["rev-parse", "--path-format=absolute", "--git-common-dir", "--show-toplevel"]);
        let out = crate::process::capture(&mut command, std::time::Duration::from_secs(10), 64 * 1024).ok()?;
        if out.exit_code != Some(0) || out.timed_out || out.stdout_truncated {
            return None;
        }
        let mut lines = out.stdout.lines();
        let common = fs::canonicalize(lines.next()?).ok()?;
        let top = fs::canonicalize(lines.next()?).ok()?;
        if lines.next().is_some() || !common.is_dir() {
            return None;
        }
        let sub = root.strip_prefix(&top).ok()?.to_string_lossy().into_owned();
        Some((common, sub))
    };
    match git() {
        Some((common, sub)) => ProjectId::git(common, sub),
        // A failed or timed-out Git command must not split a repository's
        // snapshots between its shared store and a checkout-only one.
        None => project_id_of(root, crate::gitdir::repository(root).as_ref()),
    }
}

/// [`project_id`] read from the checkout's Git files instead of asking `git` (see
/// [`crate::gitdir`]): the same identity for every repository Git itself lays out, at the cost
/// of a few file reads, so `ps` can name the project of every checkout it lists.
pub fn project_id_offline(root: &Path) -> ProjectId {
    project_id_of(root, crate::gitdir::locate(root).as_ref())
}

/// [`project_id_offline`] from Git directories already located for `root`.
pub fn project_id_of(root: &Path, dirs: Option<&crate::gitdir::GitDirs>) -> ProjectId {
    let git = dirs.and_then(|d| Some((d.common_dir.clone(), root.strip_prefix(&d.toplevel).ok()?.to_string_lossy().into_owned())));
    match git {
        Some((common, sub)) => ProjectId::git(common, sub),
        None => ProjectId::checkout(root),
    }
}

impl ProjectId {
    fn git(common: PathBuf, sub: String) -> Self {
        ProjectId {
            id: sha256_hex(format!("git\0{}\0{sub}", common.display()).as_bytes())[..16].to_string(),
            kind: "git",
            git_common_dir: Some(common),
            subdir: Some(sub),
            checkout: None,
        }
    }

    fn checkout(root: &Path) -> Self {
        ProjectId {
            id: sha256_hex(format!("checkout\0{}", root.display()).as_bytes())[..16].to_string(),
            kind: "checkout",
            git_common_dir: None,
            subdir: None,
            checkout: Some(root.to_path_buf()),
        }
    }
}

fn store(state: &Path, project: &ProjectId) -> PathBuf {
    state.join("snapshots").join(&project.id)
}

/// Where the snapshots of the project at `root` are kept (made on the first save).
pub fn store_dir(state: &Path, root: &Path) -> PathBuf {
    store(state, &project_id(root))
}

fn store_lock(state: &Path, project: &ProjectId, mode: LockMode) -> Result<FileLock> {
    FileLock::with_mode(&state.join("snapshots").join(format!("{}.lock", project.id)), mode)
}

/// Restores into different checkouts can read the same generation together.
/// Only a writer can leave staging behind. Drop the read lock before waiting
/// for exclusive access, then let recovery rescan the store under that lock.
/// The caller looks up and verifies the generation only after this returns.
fn seed_lock(state: &Path, project: &ProjectId) -> Result<FileLock> {
    let reader = store_lock(state, project, LockMode::Shared)?;
    let base = store(state, project);
    if staging(&base)?.is_empty() {
        return Ok(reader);
    }
    drop(reader);
    let writer = store_lock(state, project, LockMode::Exclusive)?;
    recover_store(&base)?;
    Ok(writer)
}

// ---- the store's generations ----------------------------------------------------------------
//
// A snapshot is the directory `<store>/<name>` holding `meta.json` (written last, so its presence
// means the data beside it is complete), `manifest.json` (new saves) and `data/`. Every write
// happens under the store lock in a staging directory of the store, then is published by renames:
//
// - `.tmp-<name>-<pid>-<ns>`: a snapshot being built by `save`;
// - `.old-<name>-<pid>-<ns>`: a published generation set aside by `save --force` where the
//   filesystem has no exchange, until the new one is in place;
// - `.rm-<name>-<pid>-<ns>`: a snapshot `rm` took out of the listing, being deleted.
//
// `save --force` exchanges the new generation with the published one in one step
// (`renameatx_np(RENAME_SWAP)`, `renameat2(RENAME_EXCHANGE)`), so the name always holds a
// complete snapshot. Without an exchange it renames the published one aside first: a crash
// between the two renames leaves the name empty and the old generation in `.old-*`. Readers
// that take no lock (such as `list`) then read that old generation
// in place, and the next operation under the exclusive lock moves it back ([`recover_store`]) before it
// removes any staging directory. A save that is not interrupted moves the published one aside,
// publishes the new one and removes the old one between any two reads of a reader that takes
// no lock, so a reader that found neither looks again (see [`lookup`]) and keeps what it read
// rather than reading a directory twice. A generation counts only when its `meta.json` parses and
// names it: one at the name that does not is no generation, and never hides, or has removed,
// a valid one set aside. A read or rename that fails stops the operation with what was set
// aside left in place.

/// A staging directory of the store, by its name.
#[derive(Debug, PartialEq, Eq)]
struct Staging {
    kind: &'static str,
    name: String,
    pid: u32,
    nanos: u128,
}

impl Staging {
    fn parse(entry: &str) -> Option<Staging> {
        let (kind, rest) = [("tmp", ".tmp-"), ("old", ".old-"), ("rm", ".rm-")].into_iter().find_map(|(k, p)| entry.strip_prefix(p).map(|r| (k, r)))?;
        let mut parts = rest.rsplitn(3, '-');
        let nanos = parts.next()?.parse().ok()?;
        let pid = parts.next()?.parse().ok()?;
        let name = parts.next()?;
        valid_name(name).ok()?;
        Some(Staging { kind, name: name.to_string(), pid, nanos })
    }

    /// Whether another process that is still alive owns it. Every writer holds the store lock
    /// while it stages, so under the lock a staging directory is stale; one whose owner still
    /// runs is left alone all the same (a pid reused since only keeps it longer).
    fn live_elsewhere(&self) -> bool {
        self.pid != std::process::id() && crate::state::pid_alive(self.pid)
    }
}

fn open_generation(dir: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC).open(dir)
}

/// `meta.json` of the snapshot directory `dir`, with that directory held open: `Some` when it
/// parses and names `name`, `None` when there is none or it is not a generation of `name`
/// (metadata that does not parse, or describes another snapshot, or a link where the directory
/// or its metadata should be). An error when it cannot be read: a generation is never judged
/// invalid, or valid, on a read that failed.
///
/// The metadata is read through the directory held, never by its path again, so it is that
/// directory's even when a save replaces what is at `dir` meanwhile; and while it is held, no
/// other directory can be given its device and inode (see [`Generation`]).
fn meta_at(dir: &Path, name: &str) -> Result<Option<(Meta, fs::File)>> {
    use std::io::{ErrorKind, Read};
    use std::os::fd::{AsRawFd, FromRawFd};
    let quiet = |e: &std::io::Error| {
        matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::IsADirectory | ErrorKind::InvalidData) || e.raw_os_error() == Some(libc::ELOOP)
    };
    let held = match open_generation(dir) {
        Ok(held) => held,
        Err(e) if quiet(&e) => return Ok(None),
        Err(e) => return Err(io_error(dir.display(), e)),
    };
    let path = dir.join(META);
    let text = (|| {
        let file = std::ffi::CString::new(META).expect("META has no NUL");
        // SAFETY: openat on a descriptor held here, with a NUL-terminated name; the descriptor
        // returned is owned here.
        let fd = unsafe { libc::openat(held.as_raw_fd(), file.as_ptr(), libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: a descriptor openat just returned, owned by nothing else.
        let mut file = unsafe { fs::File::from_raw_fd(fd) };
        let mut text = String::new();
        file.read_to_string(&mut text).map(|_| text)
    })();
    match text {
        Ok(text) => Ok(serde_json::from_str::<Meta>(&text).ok().filter(|m| m.name == name).map(|m| (m, held))),
        Err(e) if quiet(&e) => Ok(None),
        Err(e) => Err(io_error(path.display(), e)),
    }
}

/// The store's staging directories, by name.
fn staging(base: &Path) -> Result<Vec<(PathBuf, Staging)>> {
    let entries = match fs::read_dir(base) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io_error(base.display(), e)),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| io_error(base.display(), e))?;
        if let Some(s) = entry.file_name().to_str().and_then(Staging::parse) {
            out.push((entry.path(), s));
        }
    }
    Ok(out)
}

/// The newest complete generation of `name` set aside by an interrupted `save --force`.
fn set_aside(base: &Path, name: &str) -> Result<Option<PathBuf>> {
    Ok(set_aside_read(base, name)?.0.map(|(path, ..)| path))
}

/// A generation's directory, with the metadata read there and the directory held open.
type Located = (PathBuf, Meta, fs::File);

/// [`set_aside`] with the metadata it read, and the staging directories of `name` it saw
/// (valid or not), in name order.
fn set_aside_read(base: &Path, name: &str) -> Result<(Option<Located>, Vec<PathBuf>)> {
    let mut old: Vec<(u64, u128, Located)> = Vec::new();
    let mut seen = Vec::new();
    for (path, s) in staging(base)? {
        if s.kind == "old" && s.name == name {
            seen.push(path.clone());
            if let Some((meta, held)) = meta_at(&path, name)? {
                old.push((meta.created_at, s.nanos, (path, meta, held)));
            }
        }
    }
    old.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
    seen.sort();
    Ok((old.pop().map(|(_, _, located)| located), seen))
}

/// How many times a reader without the lock looks for a generation while what it sees keeps
/// changing (see [`lookup`]).
const LOOKUPS: usize = 100;

/// Where `name`'s snapshot is: the published directory when its metadata is valid, else,
/// while a `save --force` without an exchange has it renamed aside (or crashed with it so),
/// the newest valid generation set aside. Read only (see [`lookup`]).
fn generation(state: &Path, project: &ProjectId, name: &str) -> Result<Option<PathBuf>> {
    Ok(lookup(&store(state, project), name)?.map(|(path, ..)| path))
}

/// [`generation`] with the metadata it read there, which is what callers use: the directory is
/// never read a second time, since a save may remove it in between. Without the lock, a save
/// that moves the published generation aside after the name is read, then publishes the new
/// one and removes the old one before the generation set aside is read, leaves this reader
/// with neither; the new generation is in place by then, so the name is read again. Only
/// another save in the same few reads can hide it again, so this goes round while the
/// generations set aside it saw change, at most [`LOOKUPS`] times, and finds none only when two
/// rounds in a row saw the same: no generation at the name and none valid set aside.
fn lookup(base: &Path, name: &str) -> Result<Option<Located>> {
    let published = base.join(name);
    let mut before: Option<Vec<PathBuf>> = None;
    for _ in 0..LOOKUPS {
        if let Some((meta, held)) = meta_at(&published, name)? {
            return Ok(Some((published, meta, held)));
        }
        let (aside, seen) = set_aside_read(base, name)?;
        if aside.is_some() {
            return Ok(aside);
        }
        #[cfg(test)]
        BETWEEN_READS.with(|hook| {
            if let Some(f) = hook.borrow_mut().as_mut() {
                f();
            }
        });
        if before.as_ref() == Some(&seen) {
            break;
        }
        before = Some(seen);
    }
    Ok(meta_at(&published, name)?.map(|(meta, held)| (published, meta, held)))
}

#[cfg(test)]
thread_local! {
    /// Tests run this in [`lookup`] after a round found nothing, as a save would act there.
    static BETWEEN_READS: std::cell::RefCell<Option<Box<dyn FnMut()>>> = const { std::cell::RefCell::new(None) };
}

/// Rename within the store; tests fail a named step, as an I/O error would.
fn store_rename(from: &Path, to: &Path, step: &'static str) -> std::io::Result<()> {
    #[cfg(test)]
    if FAIL_RENAMES.with(std::cell::Cell::get).contains(&step) {
        return Err(std::io::Error::other(format!("{step} failed (test)")));
    }
    let _ = step;
    fs::rename(from, to)
}

/// Under the store lock: put back every generation an interrupted `save --force` left set
/// aside with no valid one published in its place, then remove staging directories nobody owns
/// any more. Returns what it did, for the report. Whatever cannot be read or moved is an error,
/// with the generation set aside left where it is for the next operation; one set aside is
/// never removed while the name holds no valid generation.
fn recover_store(base: &Path) -> Result<Vec<Value>> {
    let mut done = Vec::new();
    let names: std::collections::BTreeSet<String> = staging(base)?.into_iter().filter(|(_, s)| s.kind == "old").map(|(_, s)| s.name).collect();
    for name in names {
        let published = base.join(&name);
        if meta_at(&published, &name)?.is_some() {
            continue;
        }
        let Some(old) = set_aside(base, &name)? else { continue };
        let failed = |e: StackError| {
            StackError::new("snapshot_failed", format!("snapshot '{name}' cannot be put back: {}; its last complete generation is kept at {}", e.message, old.display()))
                .hint("retry; the next snapshot command puts it back")
        };
        // What is at the name is no valid generation (a crash before its meta.json, or metadata
        // that does not parse or names another snapshot): staging too.
        match fs::symlink_metadata(&published) {
            Ok(_) => {
                let stray = unique(base, &format!(".rm-{name}"));
                store_rename(&published, &stray, "recover_stray").map_err(|e| failed(io_error(published.display(), e)))?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(failed(io_error(published.display(), e))),
        }
        store_rename(&old, &published, "recover_old").map_err(|e| failed(io_error(old.display(), e)))?;
        done.push(json!({ "snapshot": name, "recovered": "the generation an interrupted `save --force` set aside" }));
    }
    for (path, s) in staging(base)? {
        if s.live_elsewhere() {
            continue;
        }
        if s.kind == "old" && meta_at(&base.join(&s.name), &s.name)?.is_none() && meta_at(&path, &s.name)?.is_some() {
            continue;
        }
        remove_tree(&path);
    }
    Ok(done)
}

/// Under the store lock: publish the complete snapshot `tmp` at `published`, replacing what
/// is there. One exchange where the filesystem has one; otherwise the old generation is
/// renamed aside first, and put back if the new one cannot take its place (where even that
/// fails, it stays set aside, read in place and put back by the next operation).
fn publish(base: &Path, name: &str, tmp: &Path, published: &Path) -> Result<&'static str> {
    if fs::symlink_metadata(published).is_err() {
        store_rename(tmp, published, "publish").map_err(|e| io_error(published.display(), e))?;
        return Ok("rename");
    }
    if exchange(tmp, published).map_err(|e| io_error(published.display(), e))? {
        // `tmp` now holds the old generation.
        remove_tree(tmp);
        return Ok("exchange");
    }
    let old = unique(base, &format!(".old-{name}"));
    store_rename(published, &old, "aside").map_err(|e| io_error(published.display(), e))?;
    if let Err(e) = store_rename(tmp, published, "publish") {
        let e = io_error(published.display(), e);
        return Err(match store_rename(&old, published, "put_back") {
            Ok(()) => e,
            Err(back) => StackError::new("snapshot_failed", format!("{}; the generation it replaces is kept at {} ({back}), and the next snapshot command puts it back", e.message, old.display())),
        });
    }
    remove_tree(&old);
    Ok("rename")
}

#[cfg(test)]
thread_local! {
    /// Tests fail these steps of the store's renames (see [`store_rename`]).
    static FAIL_RENAMES: std::cell::Cell<&'static [&'static str]> = const { std::cell::Cell::new(&[]) };
}

pub fn valid_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if ok {
        Ok(())
    } else {
        Err(StackError::new("usage", format!("invalid snapshot name {name:?}"))
            .hint("use 1-64 letters, digits, '.', '_' or '-', starting with a letter or digit"))
    }
}

// ---- metadata -----------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapService {
    pub preset: String,
    /// The exact release stack.lock pinned when it was saved.
    pub version: String,
    pub major: String,
    pub files: u64,
    pub bytes: u64,
    /// Init state of the data when saved.
    pub init: InitState,
    /// Digest of the init list and tasks this data satisfies, when init had completed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub init_digest: Option<String>,
    /// Where init stopped, when a task had failed: what `up` resumes from after a restore.
    /// A field of its own, so a Stack that does not know it restores such data as `pending`
    /// (init runs from the start), never as `done`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub init_resume: Option<Resume>,
    /// The data's version marker when saved ([`crate::supervisor::read_version_marker`]):
    /// `redis:valkey-8` for Valkey's data, which tells it from Redis's of the same major. None
    /// in snapshots saved before Stack recorded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marker: Option<String>,
}

/// The progress of an init that failed, as its marker recorded it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Resume {
    /// Digest of the init list it ran.
    pub digest: String,
    /// The leading tasks it completed, each with its definition's digest.
    pub completed: Vec<init_tasks::CompletedTask>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_task: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Meta {
    pub name: String,
    pub format: u32,
    pub project: String,
    pub created_at: u64,
    /// The checkout it was saved from.
    pub source: PathBuf,
    pub services: IndexMap<String, SnapService>,
    /// SHA-256 of the exact manifest.json bytes. Absent in older snapshots.
    #[serde(default, deserialize_with = "manifest::deserialize_digest", skip_serializing_if = "Option::is_none")]
    pub manifest_digest: Option<String>,
    /// Only automatic builds set this. A user may freely choose a similar name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepared_key: Option<String>,
}

impl Meta {
    fn check_format(&self) -> Result<()> {
        if self.format != 1 && !(self.format == packed::FORMAT && self.manifest_digest.is_some()) {
            return Err(StackError::new("snapshot_invalid", format!("snapshot '{}' has unsupported format {}", self.name, self.format))
                .hint("use a version of Stack that supports this snapshot format"));
        }
        Ok(())
    }
}

/// One generation of a snapshot, as read: where it is, its metadata (read through the directory
/// held), and which directory it is (device, inode), which a rename keeps and a new `save`
/// changes.
///
/// The directory stays open for as long as this is kept, so its inode cannot be freed and given
/// to another directory: a `save --force` that replaces it and removes it, followed by another
/// save, could otherwise publish a new generation on the very inode, saved in the same second with
/// the same services, and pass for it. A restore keeps the generation it chose from before it
/// stops the services until it has compared it with the one read under the store lock.
struct Generation {
    dir: PathBuf,
    meta: Meta,
    identity: [u64; 2],
    held: std::os::fd::OwnedFd,
}

impl Generation {
    fn new((dir, meta, held): Located) -> Result<Generation> {
        use std::os::unix::fs::MetadataExt;
        meta.check_format()?;
        let st = held.metadata().map_err(|e| io_error(dir.display(), e))?;
        Ok(Generation { identity: [st.dev(), st.ino()], dir, meta, held: held.into() })
    }

    /// Verify even the services that already have data. An image is kept open
    /// under the store lock for the whole transaction that will consume it.
    fn verify(&self) -> Result<Option<packed::Image>> {
        if self.meta.format == packed::FORMAT {
            return packed::Image::open(self).map(Some);
        }
        manifest::verify(self)?;
        Ok(None)
    }

    /// The same generation: the very directory, which no other can be while `self` holds it
    /// open (and so saved at the same time, of the same services). Put back from where an
    /// interrupted `save --force` set it aside counts, a new save does not.
    fn same(&self, other: &Generation) -> bool {
        self.identity == other.identity && self.meta.format == other.meta.format && self.meta.created_at == other.meta.created_at
            && self.meta.manifest_digest == other.meta.manifest_digest && self.meta.services.keys().eq(other.meta.services.keys())
    }
}

/// `name`'s snapshot (see [`generation`]), whose metadata must name it.
fn read_generation(state: &Path, project: &ProjectId, name: &str) -> Result<Generation> {
    if let Some(found) = lookup(&store(state, project), name)? {
        return Generation::new(found);
    }
    // No generation: why, from what is at the name.
    let dir = store(state, project).join(name);
    let path = dir.join(META);
    let invalid = |why: String| StackError::new("snapshot_invalid", format!("{}: {why}", path.display())).hint(format!("remove it with `stack snapshot rm {name}`"));
    match fs::read_to_string(&path) {
        Ok(text) => {
            let meta: Meta = serde_json::from_str(&text).map_err(|e| invalid(shown_archive_display(&e)))?;
            if meta.name != name {
                return Err(invalid(format!("it describes snapshot '{}'", shown_archive_text(&meta.name))));
            }
            // Published since the lookup: read again, through the directory held.
            match meta_at(&dir, name)? {
                Some((meta, held)) => Generation::new((dir, meta, held)),
                None => Err(invalid("it is reached through a link, or changed while it was read".into())),
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(not_found(state, project, name)),
        Err(e) => Err(io_error(path.display(), e)),
    }
}

/// Reject a damaged snapshot before stopping services or installing anything.
/// Drop the store lock here: an operation must never wait for a checkout lock
/// with the store locked. Check again under the copy's lock.
fn preflight(state: &Path, project: &ProjectId, name: &str) -> Result<Generation> {
    let _store = store_lock(state, project, LockMode::Shared)?;
    let generation = read_generation(state, project, name)?;
    generation.verify()?;
    Ok(generation)
}

fn not_found(state: &Path, project: &ProjectId, name: &str) -> StackError {
    let known = names(state, project);
    StackError::new("snapshot_not_found", format!("no snapshot named '{name}' for this project")).hint(if known.is_empty() {
        "save one with `stack snapshot save <name>` in a checkout whose database is ready".to_string()
    } else {
        format!("snapshots: {} (`stack snapshot list`)", known.join(", "))
    })
}

/// Every snapshot's name: published ones, and those an interrupted `save --force` left set
/// aside with nothing published in their place.
///
/// Read without the lock, so the published names are listed again after the generations set
/// aside: a save may move one aside after the first listing and remove it before the second
/// (see [`lookup`]). Rounds repeat while the names found change, at most [`LOOKUPS`] times.
fn names(state: &Path, project: &ProjectId) -> Vec<String> {
    let base = store(state, project);
    let published = || -> Vec<String> {
        fs::read_dir(&base)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().join(META).is_file())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| valid_name(n).is_ok())
            .collect()
    };
    let mut before: Option<Vec<String>> = None;
    for _ in 0..LOOKUPS {
        let mut out = published();
        for (path, s) in staging(&base).unwrap_or_default() {
            if s.kind == "old" && meta_at(&path, &s.name).ok().flatten().is_some() {
                out.push(s.name);
            }
        }
        out.extend(published());
        out.sort();
        out.dedup();
        if before.as_ref() == Some(&out) {
            break;
        }
        before = Some(out);
    }
    before.unwrap_or_default()
}

fn major(version: &str) -> String {
    version.split(['.', '-', '+']).next().unwrap_or(version).to_string()
}

/// The exact release stack.lock pins for a preset service.
fn locked_version(report: &Report, service: &str) -> Option<String> {
    report.versions.iter().find(|v| v.kind == "service" && v.name == service).and_then(|v| v.resolved.clone())
}

/// The tool stack.lock runs a preset service with (`valkey` for the redis preset on the native
/// runtime).
fn locked_tool<'a>(report: &'a Report, service: &str) -> Option<&'a str> {
    report.versions.iter().find(|v| v.kind == "service" && v.name == service).and_then(|v| v.tool.as_deref())
}

fn preset<'a>(report: &'a Report, service: &str) -> Option<&'a str> {
    report.stack.services.get(service).and_then(|e| e.value.preset.as_deref())
}

/// Every snapshotted service exists here with the same preset and major version (and, for the
/// redis preset, the same server: Valkey or Redis).
fn compatible(meta: &Meta, report: &Report) -> Result<()> {
    for (service, snap) in &meta.services {
        let here = preset(report, service);
        if here != Some(snap.preset.as_str()) {
            return Err(StackError::new(
                "snapshot_incompatible",
                format!("snapshot '{}' holds {} data for service '{service}', but this checkout's '{service}' is {}", meta.name, snap.preset, here.map_or("not defined".to_string(), |p| format!("a {p} service"))),
            )
            .hint("restore it into a checkout whose stack.toml defines the same service, or save a new snapshot")
            .with_detail(json!({ "service": service, "snapshot": snap.preset, "checkout": here })));
        }
        let version = locked_version(report, service).unwrap_or_default();
        if major(&version) != snap.major {
            return Err(StackError::new(
                "snapshot_incompatible",
                format!("snapshot '{}' holds {} {} data for '{service}', but stack.lock pins {version}; a different major version cannot read it", meta.name, snap.preset, snap.version),
            )
            .hint("pin the snapshot's major version, or save a new snapshot from a checkout on this version")
            .with_detail(json!({ "service": service, "snapshot": snap.version, "locked": version })));
        }
        same_redis_server(&meta.name, service, snap, locked_tool(report, service), &version)?;
    }
    Ok(())
}

/// The version marker of `service`'s data copied to `copy`, for its snapshot: read from the
/// copy, so it describes what was saved. One that cannot be read, or two that disagree, fail the
/// save: recorded as none, the snapshot would pass for Redis's data from before markers.
fn saved_marker(service: &str, copy: &Path) -> Result<Option<String>> {
    crate::supervisor::read_version_marker(copy).map_err(|why| {
        StackError::new("snapshot_failed", format!("cannot tell which server wrote the data of '{service}': {why}"))
            .hint("fix the data directory's version marker (`stack up` refuses it too), then save again")
    })
}

/// Refuses `snap` (snapshot `name`'s data of `service`) when one of Valkey and Redis wrote it and
/// the other runs `service` here (`tool` and `version` from stack.lock): their data carries the
/// same preset and may carry the same major, and only the marker tells them apart. A snapshot
/// saved before markers were recorded is Redis's.
fn same_redis_server(name: &str, service: &str, snap: &SnapService, tool: Option<&str>, version: &str) -> Result<()> {
    if snap.preset != "redis" {
        return Ok(());
    }
    let valkey_here = tool == Some("valkey");
    // Valkey's marker exactly as startup writes it, `redis:valkey-<major>`, with the snapshot's
    // major; any other `redis:valkey-` marker is no marker Stack writes.
    let valkey_snap = match snap.marker.as_deref() {
        Some(m) if m.starts_with("redis:valkey-") => {
            let major = &m["redis:valkey-".len()..];
            if major.is_empty() || !major.bytes().all(|b| b.is_ascii_digit()) || major != snap.major {
                return Err(StackError::new(
                    "snapshot_incompatible",
                    format!("snapshot '{name}' holds redis data for '{service}' whose version marker {m} is not one Stack writes for Valkey {}", snap.version),
                )
                .hint("save a new snapshot from a checkout whose data Stack initialised")
                .with_detail(json!({ "service": service, "snapshot": snap.version, "marker": m })));
            }
            true
        }
        _ => false,
    };
    if valkey_here == valkey_snap {
        return Ok(());
    }
    let (message, hint) = if valkey_here {
        (
            format!("snapshot '{name}' holds redis data for '{service}' written by Redis {}, but this checkout's redis preset runs Valkey {version}, which cannot read data files written by Redis 7.4 and later", snap.version),
            "save a new snapshot from a checkout that runs Valkey, or restore this one where Redis runs it",
        )
    } else {
        (
            format!("snapshot '{name}' holds redis data for '{service}' written by Valkey {}, but this checkout's '{service}' runs Redis {version}", snap.version),
            "restore it into a checkout whose redis preset runs Valkey, or save a new snapshot from this one",
        )
    };
    Err(StackError::new("snapshot_incompatible", message)
        .hint(hint)
        .with_detail(json!({ "service": service, "snapshot": snap.version, "marker": snap.marker, "locked": version, "tool": tool })))
}

/// A service's data directory, as the supervisor names it for this checkout and `up` recorded
/// it (see [`crate::datadirs`]).
struct DataDir {
    /// As the supervisor names it, and the record with it.
    dir: PathBuf,
    /// Where it resolves, with every link resolved: where data is copied from and to.
    location: PathBuf,
    /// The recorded directory is there (`false`: nothing is there yet).
    exists: bool,
    /// This checkout's token, which the record and the marker beside the directory name.
    token: String,
    /// The recorded directory, held open as checked; `None` when nothing is there yet.
    held: Option<datadirs::Held>,
}

/// The data directory of this checkout's `service`: the one the supervisor names, recorded by
/// `up` for this very checkout, and, when it exists, still that directory with this checkout's
/// marker beside it. Anything else is refused, never copied from or replaced.
/// [`data_dir`] for a restore to replace: refused on the native runtime while it is in the old
/// provider's state directory (see [`session::writable_natively`]), before anything is held.
fn restore_target(ctx: &Ctx, statuses: &[DaemonStatus], service: &str) -> Result<DataDir> {
    if let Some(dir) = statuses.iter().find(|d| d.name == service).and_then(|d| d.data_dir.as_deref()) {
        session::writable_natively(ctx, "snapshot_failed", service, Path::new(dir), "nothing was restored")?;
    }
    data_dir(ctx, statuses, service)
}

fn data_dir(ctx: &Ctx, statuses: &[DaemonStatus], service: &str) -> Result<DataDir> {
    let failed = |message: String| StackError::new("snapshot_failed", message);
    let rerun = "run `stack up` once so Stack records this checkout's data directory, then retry";
    let dir = statuses.iter().find(|d| d.name == service).and_then(|d| d.data_dir.as_deref()).map(PathBuf::from).ok_or_else(|| {
        failed(format!("the supervisor reports no data directory for '{service}'")).hint("run `stack up` once so the service is configured, then retry")
    })?;
    let token = crate::checkout::token(&ctx.root).ok_or_else(|| failed(format!("cannot tell which directory {} is", ctx.root.display())))?;
    let entry = datadirs::entries(&ctx.state)?
        .into_iter()
        .find(|e| e.project == ctx.root && e.service == service && e.dir == dir && e.checkout == token)
        .ok_or_else(|| failed(format!("Stack has no record of {} as {service}'s data directory for this checkout", dir.display())).hint(rerun))?;
    let marked = |bytes: Option<Vec<u8>>| bytes.as_deref().and_then(session::marker_owner).as_deref() == Some(token.as_str());
    let absent = matches!(fs::symlink_metadata(&dir), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
    match datadirs::hold(&entry) {
        Found::Held(held) => {
            if !marked(held.beside(session::MARKER_SUFFIX)) {
                return Err(failed(format!("{} does not carry this checkout's marker", dir.display())).hint(rerun));
            }
            let location = entry.location.clone().expect("a held record has a location");
            Ok(DataDir { dir, location, exists: true, token, held: Some(held) })
        }
        // Nothing there yet: it may be created, at the place the record says.
        Found::Gone | Found::Unbound(_) if absent => {
            let location = datadirs::locate(&dir).0.filter(|l| entry.location.as_ref().is_none_or(|r| r == l)).ok_or_else(|| {
                failed(format!("{} no longer resolves where Stack recorded it", dir.display())).hint(rerun)
            })?;
            if !marked(fs::read(session::data_marker(&dir)).ok()) {
                return Err(failed(format!("{} does not carry this checkout's marker", dir.display())).hint(rerun));
            }
            Ok(DataDir { dir, location, exists: false, token, held: None })
        }
        Found::Gone | Found::Unbound(_) => Err(failed(format!("{} is not the data directory Stack recorded for '{service}'", dir.display())).hint(rerun)),
        Found::Other(why) => Err(StackError::new("snapshot_unsupported", format!("{service}'s data directory: {why}")).hint("Stack copies only the data directory it recorded, reached with no link followed")),
    }
}

// ---- copying ------------------------------------------------------------------------------

#[derive(Debug, Default, Clone, Copy)]
struct Tally {
    files: u64,
    bytes: u64,
}

/// Every entry under `dir` must be a directory or a regular file: a symbolic link (such as a
/// Postgres tablespace in `pg_tblspc`) would point outside it, and is refused.
fn check_tree(dir: &Path) -> Result<()> {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in fs::read_dir(&d).map_err(|e| io_error(d.display(), e))? {
            let entry = entry.map_err(|e| io_error(d.display(), e))?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).map_err(|e| io_error(path.display(), e))?;
            if meta.is_dir() {
                stack.push(path);
            } else if !meta.is_file() {
                return Err(StackError::new(
                    "snapshot_unsupported",
                    format!("{} is not a regular file or directory (a symbolic link, socket or device); Stack copies only self-contained data directories", path.display()),
                )
                .hint("tablespaces and links outside the data directory cannot be snapshotted"));
            }
        }
    }
    Ok(())
}

/// How [`copy_tree`] copied a directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Copied {
    /// `clonefile` (macOS: the whole tree at once, or every file of it), `reflink` (Linux,
    /// every file shared with `FICLONE`) or `copy` (a plain copy of at least one file, or an empty tree).
    how: &'static str,
    /// The logical size of the files written again rather than shared: none for a clone.
    bytes: u64,
}

/// Copy `src` to `dst` (which must not exist), dropping `RUN_FILES` at its top. Modes are
/// kept (Postgres refuses a data directory others can read). Copy-on-write where available:
/// one `clonefile` of the tree on macOS (APFS), and where that is refused, or on Linux, file
/// by file ([`crate::cow::clone_file`]: `fclonefileat`, or `FICLONE` on Btrfs and XFS). A tree
/// whose every file was cloned is `clonefile` or `reflink` by platform, however it was walked;
/// one with any file written again is a `copy` of that file's bytes.
fn copy_tree(src: &Path, dst: &Path) -> Result<Copied> {
    check_tree(src)?;
    #[cfg(target_os = "macos")]
    if crate::cow::clonefile(src, dst).is_ok() {
        for name in RUN_FILES {
            let _ = fs::remove_file(dst.join(name));
        }
        // A clone is of what was there; check it again, as a plain copy would.
        check_tree(dst)?;
        return Ok(Copied { how: "clonefile", bytes: 0 });
    }
    let mut tally = CopyTally::default();
    copy_dir(src, dst, true, &mut tally)?;
    // An empty tree shares nothing: only a tree whose every file was cloned is one.
    Ok(match tally {
        CopyTally { shared: 1.., copied: 0, .. } => Copied { how: crate::cow::FILE_CLONE, bytes: 0 },
        CopyTally { bytes, .. } => Copied { how: "copy", bytes },
    })
}

#[cfg(test)]
thread_local! {
    /// Tests answer which mount each directory is on in place of the kernel.
    static BOUNDARY: std::cell::RefCell<Option<std::rc::Rc<dyn datadirs::imp_boundary::Boundary>>> = const { std::cell::RefCell::new(None) };
}

/// A tree a snapshot copies, and the mount it must be on.
#[derive(Clone, Copy)]
enum Tree<'a> {
    /// A data directory at this location, held open: on its own mount.
    Held(&'a Path, &'a datadirs::Held),
    /// A service's data in the snapshot generation at this directory (`data/<service>`): on
    /// the generation directory's mount, `data` and `data/<service>` included.
    Stored(&'a Path, &'a str),
}

impl Tree<'_> {
    /// Where it is copied from.
    fn path(&self) -> PathBuf {
        match self {
            Tree::Held(location, _) => location.to_path_buf(),
            Tree::Stored(generation, service) => generation.join("data").join(service),
        }
    }

    /// The first entry on another mount than the tree's own (see [`datadirs::Held::nested_mount`]),
    /// below [`Tree::root`].
    fn nested_mount(&self) -> std::io::Result<Option<datadirs::Nested>> {
        #[cfg(test)]
        if let Some(boundary) = BOUNDARY.with(|b| b.borrow().clone()) {
            return match self {
                Tree::Held(_, held) => held.nested_mount_within(&*boundary),
                Tree::Stored(generation, service) => datadirs::nested_mount_below_within(generation, &Path::new("data").join(service), &*boundary),
            };
        }
        match self {
            Tree::Held(_, held) => held.nested_mount(),
            Tree::Stored(generation, service) => datadirs::nested_mount_below(generation, &Path::new("data").join(service)),
        }
    }

    /// What [`Tree::nested_mount`]'s entries are below.
    fn root(&self) -> &Path {
        match self {
            Tree::Held(location, _) => location,
            Tree::Stored(generation, _) => generation,
        }
    }
}

/// How `held`'s mount differs from its parent's when it is a mount point itself.
fn mount_point(held: &datadirs::Held) -> std::io::Result<Option<String>> {
    #[cfg(test)]
    if let Some(boundary) = BOUNDARY.with(|b| b.borrow().clone()) {
        return held.mount_point_within(&*boundary);
    }
    held.mount_point()
}

/// Nothing in `tree` is on another mount than its own: `snapshot_unsupported` naming the first
/// entry that is, an I/O error when that cannot be told.
fn one_mount(tree: Tree) -> Result<()> {
    match tree.nested_mount() {
        Ok(None) => Ok(()),
        Ok(Some(n)) => Err(mounted_in(tree.root(), &n)),
        Err(e) => Err(io_error(format!("checking {} for mounts inside it", tree.path().display()), e)),
    }
}

/// The refusal of a tree for the mount `n` in it.
fn mounted_in(root: &Path, n: &datadirs::Nested) -> StackError {
    let path = root.join(shown_archive_display(&n.at.display()));
    StackError::new("snapshot_unsupported", format!("{} is a mount point ({}); Stack copies only data directories on one filesystem", path.display(), n.differs))
        .hint("unmount what is mounted inside the data directory, or use the service's own dump and restore tools")
}

/// [`copy_tree`] of a tree on one filesystem: [`one_mount`] before the copy, and again after
/// it, so a mount that appeared meanwhile fails the copy (and the copy is removed). A copy that
/// fails is checked too: a mount found then is the refusal, else the copy's own error stands.
/// A held data directory must also still be at its location once copied.
fn copy_one_mount(tree: Tree, dst: &Path) -> Result<Copied> {
    one_mount(tree)?;
    let copied = match copy_tree(&tree.path(), dst) {
        Ok(copied) => copied,
        Err(e) => {
            remove_tree(dst);
            return Err(match tree.nested_mount() {
                Ok(Some(n)) => mounted_in(tree.root(), &n),
                _ => e,
            });
        }
    };
    // The copy is made by path: a directory put at the location in place of the held one is
    // caught here. Not caught: one put there and moved back away while copying; anchoring the
    // copy itself on the held directory is the follow-up (#72).
    if let Tree::Held(location, held) = tree {
        if !held.still_at(location) {
            remove_tree(dst);
            return Err(StackError::new("snapshot_failed", format!("{} was replaced while it was copied; nothing was saved from it", location.display()))
                .hint("make sure nothing else changes the data directory, then retry"));
        }
    }
    one_mount(tree).inspect_err(|_| remove_tree(dst))?;
    Ok(copied)
}

/// The data directory `held` at `location` copied to `dst` (which must not exist) as a save
/// copies it: how it was copied. For the real-kernel tests.
#[doc(hidden)]
pub fn copy_data_dir(location: &Path, held: &datadirs::Held, dst: &Path) -> Result<&'static str> {
    copy_one_mount(Tree::Held(location, held), dst).map(|c| c.how)
}

/// `service`'s data in the snapshot generation at `generation` is on the generation's mount,
/// as a restore checks it. For the real-kernel tests.
#[doc(hidden)]
pub fn stored_on_one_mount(generation: &Path, service: &str) -> Result<()> {
    one_mount(Tree::Stored(generation, service))
}

/// `service`'s data directory, `held` at `location`, may be replaced by a restore: it is no
/// mount point itself, and holds none. `snapshot_unsupported` otherwise, an I/O error when that
/// cannot be told. Public for the real-kernel tests.
#[doc(hidden)]
pub fn replaceable(service: &str, location: &Path, held: &datadirs::Held) -> Result<()> {
    let refused = |message: String| StackError::new("snapshot_unsupported", message).hint("unmount it before restoring");
    match mount_point(held) {
        Ok(None) => {}
        Ok(Some(differs)) => return Err(refused(format!("{service}'s data directory {} is a mount point ({differs}); Stack never replaces a mount", location.display()))),
        Err(e) => return Err(io_error(format!("which mount {} is on cannot be told", location.display()), e)),
    }
    match Tree::Held(location, held).nested_mount() {
        Ok(None) => Ok(()),
        Ok(Some(n)) => Err(refused(format!(
            "{} inside {service}'s data directory is a mount point ({}); Stack never replaces a data directory that holds a mount",
            location.join(&n.at).display(),
            n.differs
        ))),
        Err(e) => Err(io_error(format!("checking {} for mounts inside it", location.display()), e)),
    }
}

/// Each service's data directory exists and holds no mount (see [`one_mount`]).
fn sources_on_one_mount(services: &[String], dirs: &[DataDir]) -> Result<()> {
    for (service, data) in services.iter().zip(dirs) {
        let Some(held) = data.held.as_ref() else {
            return Err(StackError::new("snapshot_failed", format!("'{service}' has no data yet ({} does not exist)", data.dir.display())).hint("run `stack up` first"));
        };
        one_mount(Tree::Held(&data.location, held))?;
    }
    Ok(())
}

/// Every planned data directory may be replaced (see [`replaceable`]).
/// One that was absent must still be: a mount put at its name is refused as one, anything else
/// put there as `swap_in` refuses it.
fn all_replaceable(plan: &[(String, SnapService, DataDir)]) -> Result<()> {
    plan.iter().try_for_each(|(service, _, data)| match data.held.as_ref() {
        Some(held) => replaceable(service, &data.location, held),
        None if fs::symlink_metadata(&data.location).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) => Ok(()),
        None => match named_mount_point(&data.location) {
            Ok(Some(differs)) => Err(StackError::new(
                "snapshot_unsupported",
                format!("{service}'s data directory {} is a mount point ({differs}) put there since it was checked; Stack never replaces a mount", data.location.display()),
            )
            .hint("unmount it before restoring")),
            _ => Err(StackError::new("snapshot_failed", format!("something was put at {} since it was checked; nothing was replaced", data.location.display()))),
        },
    })
}

/// How what is at `path` is mounted differently from its parent (see [`datadirs::named_mount_point`]).
fn named_mount_point(path: &Path) -> std::io::Result<Option<String>> {
    #[cfg(test)]
    if let Some(boundary) = BOUNDARY.with(|b| b.borrow().clone()) {
        return datadirs::named_mount_point_within(path, &*boundary);
    }
    datadirs::named_mount_point(path)
}

/// A restore that changed nothing (see [`unchanged`]), keeping a refusal's own code: what the
/// snapshot or a data directory holds cannot be copied or replaced.
fn refused_unchanged(cause: StackError, services: Vec<Value>) -> StackError {
    let code = cause.code;
    let mut e = unchanged(cause, services);
    if matches!(code, "snapshot_unsupported" | "snapshot_invalid") {
        e.code = code;
    }
    e
}

/// What [`copy_dir`] did with each file: cloned it (`shared`), or wrote it again (`copied`
/// files, of `bytes` in logical size).
#[derive(Debug, Default)]
struct CopyTally {
    shared: u64,
    copied: u64,
    bytes: u64,
}

/// Count the logical lengths of the files that took the copy path, including holes.
fn copy_warning(service: &str, copied: Copied) -> Option<String> {
    (copied.how == "copy").then(|| {
        format!(
            "{service}: copied files of {} bytes (their logical size), not cloned copy-on-write; run `stack doctor` to see whether Stack's state directory and the data directories can clone",
            copied.bytes
        )
    })
}

fn copy_dir(src: &Path, dst: &Path, top: bool, tally: &mut CopyTally) -> Result<()> {
    let meta = fs::symlink_metadata(src).map_err(|e| io_error(src.display(), e))?;
    fs::create_dir(dst).map_err(|e| io_error(dst.display(), e))?;
    for entry in fs::read_dir(src).map_err(|e| io_error(src.display(), e))? {
        let entry = entry.map_err(|e| io_error(src.display(), e))?;
        let name = entry.file_name();
        if top && RUN_FILES.iter().any(|f| name == *f) {
            continue;
        }
        let (from, to) = (entry.path(), dst.join(&name));
        let m = fs::symlink_metadata(&from).map_err(|e| io_error(from.display(), e))?;
        if m.is_dir() {
            copy_dir(&from, &to, false, tally)?;
        } else if m.is_file() {
            match crate::cow::clone_file(&from, &to).map_err(|e| io_error(from.display(), e))? {
                crate::cow::Cloned::Shared => tally.shared += 1,
                crate::cow::Cloned::Copied(bytes) => {
                    tally.copied += 1;
                    tally.bytes += bytes;
                }
            }
        } else {
            return Err(StackError::new("snapshot_unsupported", format!("{} is not a regular file or directory", from.display())));
        }
    }
    fs::set_permissions(dst, meta.permissions()).map_err(|e| io_error(dst.display(), e))?;
    Ok(())
}

/// A fresh name in `parent`: `<prefix>-<pid>-<nanoseconds since the epoch>`. The pid says which
/// process owns it (see [`Staging`]), the time orders generations.
fn unique(parent: &Path, prefix: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    parent.join(format!("{prefix}-{}-{nanos}", std::process::id()))
}

/// A mount that refused the metadata walk must also stop cleanup, including
/// when a later operation retries a stale staging directory. Resolve only the
/// parent (the configured state directory can itself be reached through links).
fn remove_tree(path: &Path) {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else { return };
    let Ok(parent) = fs::canonicalize(parent) else { return };
    let path = parent.join(name);
    if let Some(identity) = dir_at(&path) {
        discard(&path, identity);
    } else if path.is_symlink() {
        let _ = fs::remove_file(path);
    }
}

/// Exchange two existing paths in one step (see [`datadirs::exchange`]).
fn exchange(a: &Path, b: &Path) -> std::io::Result<bool> {
    datadirs::exchange(a, b)
}

// ---- restoring ----------------------------------------------------------------------------
//
// A restore of several services is one change: every service's data is replaced, or none is.
//
// 1. Every service's snapshot data is copied beside its data directory
//    (`.<dir>.stack-restore-…`) before anything is replaced. A failure removes the copies.
// 2. A journal (`<state>/init/<checkout>.restore.json`) records each swap: the data
//    directory, its copy, where its old data goes, and which directories they are (device,
//    inode), and the init markers to write once every copy is in place.
// 3. Each data directory, held open and checked as `up` recorded it (see [`datadirs::hold`]),
//    on its parent's mount, is swapped with its copy through the held parent: one exchange
//    where the filesystem has it, else two renames (`.<dir>.stack-old-…`). The old data is
//    kept until step 4.
// 4. The journal is marked `committed` (the restore has happened). Once the checkout is shown
//    to be the one that restored (its token), each copy to be at its place as the directory
//    the restore made, and each record to still name this checkout's directory there, the init
//    markers are written in one write, each record is bound to its copy by the identity
//    journaled, the old data is removed as `gc --reclaim-data` removes data, and the journal
//    goes. Anything else keeps the journal and the old data (`restore_incomplete`).
//
// A failure in step 3 swaps every service back, judged by which directory is where, never by
// what the steps meant to do: services not reached are `unchanged`, those swapped are
// `rolled_back`. One that cannot be put back keeps its old data where it is, the journal stays,
// nothing is recorded as restored, and the error (`restore_incomplete`) says where each
// service's data is. An interrupted restore (a crash) is finished the same way by the next
// snapshot operation or `up` of the checkout, before anything else touches the data: rolled
// back before step 4, completed after it, and only with every service the journal names
// confirmed stopped. `restart` refuses while a journal is there (see [`refuse_pending`]).

/// One service's part of a restore, as the journal records it.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Swap {
    service: String,
    /// As the supervisor names it, and the record with it.
    dir: PathBuf,
    /// Where it resolves: what is swapped.
    target: PathBuf,
    /// The complete copy of the snapshot's data, beside `target`. Exchanged, the old data.
    fresh: PathBuf,
    /// Where the old data is renamed to where the filesystem has no exchange.
    aside: PathBuf,
    /// The data directory before the restore (device, inode); `None`: nothing was there.
    old: Option<[u64; 2]>,
    /// The copy (device, inode).
    new: [u64; 2],
}

#[derive(Debug, Serialize, Deserialize)]
struct Journal {
    snapshot: String,
    /// `swapping` until every copy is in place, then `committed`.
    phase: String,
    token: String,
    swaps: Vec<Swap>,
    /// The init marker of each service once committed (`None` removes it).
    markers: IndexMap<String, Option<Marker>>,
}

fn journal_path(state: &Path, root: &Path) -> PathBuf {
    state.join("init").join(format!("{}.restore.json", crate::state::project_key(root)))
}

/// The directory at `path` (device, inode), not following a link; `None` when nothing, or no
/// directory, is there.
fn dir_at(path: &Path) -> Option<[u64; 2]> {
    use std::os::unix::fs::MetadataExt;
    fs::symlink_metadata(path).ok().filter(|m| m.is_dir()).map(|m| [m.dev(), m.ino()])
}

/// Remove the directory at `path` if it is `identity`: a copy this restore made, never
/// anything else (checked on the directory held open, reached with no link followed). Never
/// across a mount inside it.
fn discard(path: &Path, identity: [u64; 2]) {
    let _ = datadirs::remove_tree(path, identity);
}

fn rename(from: &Path, to: &Path) -> std::result::Result<(), String> {
    fs::rename(from, to).map_err(|e| format!("renaming {} to {}: {e}", from.display(), to.display()))
}

/// Put `swap`'s old data back at its place, whatever step its swap reached, and remove the
/// copy. `unchanged` when it was never swapped, `rolled_back` when it was swapped back; why
/// not when neither can be shown, with everything left where it is.
fn undo(swap: &Swap) -> std::result::Result<&'static str, String> {
    let (target, fresh, aside) = (dir_at(&swap.target), dir_at(&swap.fresh), dir_at(&swap.aside));
    let lost = || {
        format!(
            "{} is neither its old data nor the restored copy; the old data was {}",
            swap.target.display(),
            match (fresh, aside) {
                (f, _) if f.is_some() && f == swap.old => format!("left at {}", swap.fresh.display()),
                (_, a) if a.is_some() && a == swap.old => format!("left at {}", swap.aside.display()),
                _ => "not found".to_string(),
            }
        )
    };
    let Some(old) = swap.old else {
        // Nothing was there: the copy was renamed in, or not (whatever is there now, if the
        // copy never moved, is not the restore's).
        return match target {
            _ if fresh == Some(swap.new) => {
                discard(&swap.fresh, swap.new);
                Ok("unchanged")
            }
            None => Ok("unchanged"),
            Some(t) if t == swap.new && fresh.is_none() => {
                rename(&swap.target, &swap.fresh)?;
                discard(&swap.fresh, swap.new);
                Ok("rolled_back")
            }
            Some(_) => Err(format!("{} is not the restored copy; it is left as it is", swap.target.display())),
        };
    };
    if target == Some(old) {
        discard(&swap.fresh, swap.new);
        return Ok("unchanged");
    }
    if target.is_none() && aside == Some(old) {
        // Renamed aside, the copy not in place yet.
        rename(&swap.aside, &swap.target)?;
    } else if fresh == Some(swap.new) && aside != Some(old) {
        // The copy never moved, so neither did anything else this restore touches: whatever
        // is at the place now (another directory put there since the check) is left alone.
        discard(&swap.fresh, swap.new);
        return Ok("unchanged");
    } else if target == Some(swap.new) && fresh == Some(old) {
        // Exchanged: exchange back (two renames through `aside` without an exchange now).
        if !exchange(&swap.fresh, &swap.target).map_err(|e| format!("exchanging {} back: {e}", swap.target.display()))? {
            rename(&swap.target, &swap.aside)?;
            if let Err(e) = rename(&swap.fresh, &swap.target) {
                let _ = fs::rename(&swap.aside, &swap.target);
                return Err(e);
            }
            discard(&swap.aside, swap.new);
        }
    } else if target == Some(swap.new) && aside == Some(old) && fresh.is_none() {
        // Renamed aside, then the copy renamed in.
        rename(&swap.target, &swap.fresh)?;
        if let Err(e) = rename(&swap.aside, &swap.target) {
            let _ = fs::rename(&swap.fresh, &swap.target);
            return Err(e);
        }
    } else {
        return Err(lost());
    }
    if dir_at(&swap.target) != Some(old) {
        return Err(lost());
    }
    discard(&swap.fresh, swap.new);
    Ok("rolled_back")
}

fn check_copy(swap: &Swap) -> Result<()> {
    if dir_at(&swap.fresh) != Some(swap.new) {
        return Err(StackError::new("snapshot_failed", format!("the copy at {} is missing or was replaced", swap.fresh.display())));
    }
    Ok(())
}

/// Swap `swap`'s copy into place: through the held data directory when there is one
/// (still the recorded directory, on its parent's mount), by one rename when nothing is there.
fn swap_in(swap: &Swap, held: Option<&datadirs::Held>) -> Result<&'static str> {
    let failed = |why: String| StackError::new("snapshot_failed", format!("replacing {}'s data at {}: {why}", swap.service, swap.target.display()));
    check_copy(swap)?;
    match (swap.old, held) {
        (Some(old), Some(held)) => {
            if held.identity() != old {
                return Err(failed("it is not the directory that was checked".into()));
            }
            match held.on_parent_mount() {
                Ok(true) => {}
                Ok(false) => return Err(failed("it is a mount point; Stack never swaps a mount".into())),
                Err(e) => return Err(failed(format!("which mount it is on cannot be told ({e})"))),
            }
            let name = |p: &Path| p.file_name().unwrap_or_default().to_os_string();
            match held.swap_in(&name(&swap.fresh), &name(&swap.aside)).map_err(|e| failed(e.to_string()))? {
                datadirs::Swapped::Exchanged => Ok("exchange"),
                datadirs::Swapped::Renamed => Ok("rename"),
            }
        }
        (None, _) => {
            if fs::symlink_metadata(&swap.target).is_ok() {
                return Err(failed("something was put there since it was checked".into()));
            }
            fs::rename(&swap.fresh, &swap.target).map_err(|e| failed(e.to_string()))?;
            Ok("rename")
        }
        (Some(_), None) => Err(failed("it was not held open when checked".into())),
    }
}

#[cfg(test)]
thread_local! {
    /// Tests fail the swap of the service at this index, as an I/O error would.
    static FAIL_SWAP: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    /// Tests fail putting this index back, as an I/O error would.
    static FAIL_UNDO: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    /// Tests stop the restore after this many swaps, as a crash would (the journal stays).
    static CRASH_AFTER: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    /// Tests fail recording a committed restore.
    static FAIL_COMMIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Every service's swap undone: the outcome of each, and whether all are back as they were.
fn undo_all(swaps: &[Swap]) -> (Vec<Value>, bool) {
    let mut whole = true;
    let mut out = Vec::new();
    for (i, swap) in swaps.iter().enumerate().rev() {
        #[cfg(test)]
        let undone = if FAIL_UNDO.with(std::cell::Cell::get) == Some(i) { Err("putting it back failed (test)".to_string()) } else { undo(swap) };
        #[cfg(not(test))]
        let undone = undo(swap);
        let _ = i;
        out.push(match undone {
            Ok(outcome) => json!({ "service": swap.service, "outcome": outcome, "data_dir": swap.dir }),
            Err(why) => {
                whole = false;
                manual_recovery(swap, why)
            }
        });
    }
    out.reverse();
    (out, whole)
}

/// A service whose data Stack leaves where it is for a person to sort out: why, and where its
/// old data and the restored copy are, among the places the restore used.
fn manual_recovery(swap: &Swap, why: String) -> Value {
    let mut v = json!({ "service": swap.service, "outcome": "manual_recovery", "data_dir": swap.dir, "why": why });
    if let Some(old) = swap.old {
        if let Some(at) = [&swap.target, &swap.fresh, &swap.aside].into_iter().find(|p| dir_at(p) == Some(old)) {
            v["old_data"] = json!(at);
        }
    }
    if let Some(at) = [&swap.target, &swap.fresh, &swap.aside].into_iter().find(|p| dir_at(p) == Some(swap.new)) {
        v["restored_copy"] = json!(at);
    }
    v
}

/// The error for a restore that changed nothing in the end: every service's data is as it was.
fn unchanged(cause: StackError, services: Vec<Value>) -> StackError {
    let mut e = StackError::new("snapshot_failed", format!("{}; every service's data is as it was", cause.message)).with_detail(json!({ "services": services, "cause": cause.code }));
    e.details.extend(cause.details);
    e.hint = cause.hint;
    e
}

/// The error for a restore that left data in a state the restore did not finish: what each
/// service holds and where its old data is, with the journal the next operation finishes from.
fn incomplete(message: String, services: Vec<Value>, journal: &Path) -> StackError {
    StackError::new("restore_incomplete", message)
        .hint("services left this way are not started; run the snapshot command again or `stack up`, which first finishes or undoes the interrupted restore. Data marked `manual_recovery` must be moved back by hand (details name where it is); then remove the journal named in details")
        .with_detail(json!({ "services": services, "journal": journal }))
}

impl Swap {
    fn rebind<'a>(&'a self, project: &'a Path) -> datadirs::Rebind<'a> {
        datadirs::Rebind { project, service: &self.service, dir: &self.dir, location: &self.target, from: self.old, to: self.new }
    }
}

/// Before a committed restore is recorded: the checkout is still the one that restored (its
/// token), each restored copy is still at its place as the very directory the restore made, and
/// each record still names this checkout's directory there (see [`datadirs::Rebind::matches`]).
/// Otherwise why, with what each service holds.
fn check_committed(state: &Path, root: &Path, journal: &Journal) -> std::result::Result<(), (String, Vec<Value>)> {
    let token = crate::checkout::token(root);
    let entries = datadirs::entries(state);
    let mut first = None;
    let services = journal
        .swaps
        .iter()
        .map(|swap| {
            let why = if token.as_deref() != Some(journal.token.as_str()) {
                Some(format!("{} is no longer the checkout that restored it", root.display()))
            } else if dir_at(&swap.target) != Some(swap.new) {
                Some(format!("{} is no longer the restored copy", swap.target.display()))
            } else {
                match &entries {
                    Err(e) => Some(format!("Stack's record of data directories cannot be read ({})", e.message)),
                    Ok(entries) if !entries.iter().any(|e| swap.rebind(root).matches(e, &journal.token)) => {
                        Some(format!("Stack's record no longer names {} as {}'s data directory for this checkout", swap.dir.display(), swap.service))
                    }
                    Ok(_) => None,
                }
            };
            match why {
                None => json!({ "service": swap.service, "outcome": "restored", "data_dir": swap.dir }),
                Some(why) => {
                    first.get_or_insert_with(|| why.clone());
                    manual_recovery(swap, why)
                }
            }
        })
        .collect();
    first.map_or(Ok(()), |why| Err((why, services)))
}

#[cfg(test)]
thread_local! {
    /// Tests fail recording a committed restore once its init markers are written, as a crash
    /// between them would.
    static FAIL_REBIND: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Record a committed restore, once [`check_committed`] passes: the init markers in one write,
/// each record bound to the directory that replaced it, the old data removed (kept where a
/// mount is inside it), the journal removed. Each step can run again after an interruption.
/// The error is `restore_incomplete`, with the journal and the old data kept.
fn commit(state: &Path, root: &Path, journal: &Journal, how: &[&str]) -> Result<Vec<Value>> {
    let path = journal_path(state, root);
    if let Err((why, services)) = check_committed(state, root, journal) {
        return Err(incomplete(
            format!("snapshot '{}' was restored, but {why}; nothing was recorded and the old data is kept", journal.snapshot),
            services,
            &path,
        ));
    }
    let recorded = (|| -> Result<()> {
        #[cfg(test)]
        if FAIL_COMMIT.with(std::cell::Cell::get) {
            return Err(StackError::new("state_invalid", "recording failed (test)"));
        }
        init_tasks::set_markers(state, root, &journal.markers)?;
        #[cfg(test)]
        if FAIL_REBIND.with(std::cell::Cell::get) {
            return Err(StackError::new("state_invalid", "binding failed (test)"));
        }
        let rebinds: Vec<datadirs::Rebind> = journal.swaps.iter().map(|s| s.rebind(root)).collect();
        datadirs::rebind(state, &journal.token, &rebinds)
    })();
    recorded.map_err(|e| {
        incomplete(
            format!("snapshot '{}' was restored, but recording it failed: {}; the restored data stays, and the next snapshot command or `stack up` records it", journal.snapshot, e.message),
            restored(journal, how),
            &path,
        )
    })?;
    let mut kept = Vec::new();
    for swap in &journal.swaps {
        let Some(old) = swap.old else { continue };
        let Some(at) = [&swap.fresh, &swap.aside].into_iter().find(|p| dir_at(p) == Some(old)) else { continue };
        if let Err(e) = datadirs::remove_tree(at, old) {
            kept.push(json!({ "service": swap.service, "old_data_kept": at, "why": e.to_string() }));
        }
    }
    match fs::remove_file(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(incomplete(format!("snapshot '{}' was restored and recorded, but its journal cannot be removed: {e}", journal.snapshot), restored(journal, how), &path))
        }
        _ => {}
    }
    Ok(kept)
}

/// The journal of an interrupted restore of this checkout, if there is one. One that cannot be
/// read is an error: which services it touched cannot be told.
fn read_journal(state: &Path, root: &Path) -> Result<Option<Journal>> {
    let path = journal_path(state, root);
    match fs::read_to_string(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_error(path.display(), e)),
        Ok(text) => serde_json::from_str(&text).map(Some).map_err(|e| {
            StackError::new("state_invalid", format!("{} cannot be read ({e})", path.display())).hint("remove it once the checkout's data directories are as they should be")
        }),
    }
}

/// Finish a restore of this checkout that was interrupted: undone when it had not committed,
/// recorded when it had. `None` when there is none. The caller holds the project lock and has
/// confirmed `stopped` stopped, which must cover every service the journal names ([`journaled`]
/// names them); otherwise nothing is touched.
pub fn recover_restore(state: &Path, root: &Path, stopped: &[String]) -> Result<Option<Value>> {
    let path = journal_path(state, root);
    let Some(journal) = read_journal(state, root)? else { return Ok(None) };
    let unconfirmed: Vec<&str> = journal.swaps.iter().map(|s| s.service.as_str()).filter(|s| !stopped.iter().any(|n| n == s)).collect();
    if !unconfirmed.is_empty() {
        return Err(StackError::new(
            "stop_unconfirmed",
            format!("an interrupted restore of snapshot '{}' covers {}, not confirmed stopped; nothing was changed", journal.snapshot, unconfirmed.join(", ")),
        )
        .hint("run `stack down`, then `stack up`"));
    }
    // Finishing or undoing it writes and removes beside each data directory: never inside the
    // old provider's state directory, refused as every other writer refuses it.
    let outcome = format!("the interrupted restore of snapshot '{}' was neither finished nor undone, and nothing was restored", journal.snapshot);
    for swap in &journal.swaps {
        for at in [&swap.dir, &swap.target, &swap.fresh, &swap.aside] {
            session::writable_natively_at(state, root, "snapshot_failed", &swap.service, at, &outcome)?;
        }
    }
    if journal.phase == "committed" {
        let kept = commit(state, root, &journal, &[])?;
        return Ok(Some(json!({ "snapshot": journal.snapshot, "interrupted_restore": "completed", "kept": kept })));
    }
    let (services, whole) = undo_all(&journal.swaps);
    if !whole {
        return Err(incomplete(format!("an interrupted restore of snapshot '{}' cannot be undone", journal.snapshot), services, &path));
    }
    let _ = fs::remove_file(&path);
    Ok(Some(json!({ "snapshot": journal.snapshot, "interrupted_restore": "rolled_back", "services": services })))
}

/// The services an interrupted restore of this checkout left, for the caller to confirm stopped
/// before [`recover_restore`]: every one the journal names, whether or not the configuration
/// still defines it. `None` when there is none; an error when the journal cannot be read.
pub fn journaled(state: &Path, root: &Path) -> Result<Option<Vec<String>>> {
    Ok(read_journal(state, root)?.map(|j| j.swaps.into_iter().map(|s| s.service).collect()))
}

/// `restore_incomplete` for a command that would start services or claim their data while a
/// restore of this checkout is still to be finished or undone (`restart`): it does neither.
pub fn refuse_pending(state: &Path, root: &Path, command: &str) -> Result<()> {
    let Some(services) = journaled(state, root)? else { return Ok(()) };
    Err(incomplete(
        format!("a snapshot restore of this checkout ({}) was interrupted; `{command}` changed nothing", services.join(", ")),
        services.iter().map(|s| json!({ "service": s, "outcome": "pending" })).collect(),
        &journal_path(state, root),
    ))
}

fn restored(journal: &Journal, how: &[&str]) -> Vec<Value> {
    journal.swaps.iter().enumerate().map(|(i, s)| json!({ "service": s.service, "outcome": "restored", "data_dir": s.dir, "replace": how.get(i) })).collect()
}

/// What a snapshot's init state makes the init marker of restored data (see [`crate::init_tasks`]):
/// done for the init list it completed; failed after the tasks it completed, so `up` resumes
/// from the failed one; none at all (init runs from the start) when it had not begun or
/// completed nothing.
fn restored_marker(name: &str, snap: &SnapService, data_dir: DirIdentity) -> Option<Marker> {
    let base = |status: &str, digest: String| Marker { data_dir: Some(data_dir.clone()), status: status.into(), digest, completed: Vec::new(), failed_task: None, source: format!("snapshot:{name}"), at: now() };
    if let Some(digest) = snap.init_digest.clone() {
        return Some(base("done", digest));
    }
    let resume = snap.init_resume.as_ref().filter(|r| !r.completed.is_empty())?;
    Some(Marker { completed: resume.completed.clone(), failed_task: resume.failed_task.clone(), ..base("failed", resume.digest.clone()) })
}

/// Restore each planned service from the snapshot `name` at `snapshot`, all or none (see above).
/// A plain copy adds a warning to `warnings`.
fn restore_services(ctx: &Ctx, name: &str, snapshot: &Path, image: Option<&packed::Image>, plan: &[(String, SnapService, DataDir)], warnings: &mut Vec<String>) -> Result<Vec<Value>> {
    restore_checked(ctx, name, snapshot, image, plan, warnings, || Ok(()))
}

fn restore_checked(
    ctx: &Ctx, name: &str, snapshot: &Path, image: Option<&packed::Image>, plan: &[(String, SnapService, DataDir)], warnings: &mut Vec<String>,
    before_swap: impl FnOnce() -> Result<()>,
) -> Result<Vec<Value>> {
    let Some((_, _, first)) = plan.first() else { return Ok(Vec::new()) };
    let token = first.token.clone();
    let path = journal_path(&ctx.state, &ctx.root);
    let untouched = || plan.iter().map(|(s, _, d)| json!({ "service": s, "outcome": "unchanged", "data_dir": d.dir })).collect::<Vec<_>>();
    // Every data directory may be replaced, and every snapshot copy is of one filesystem,
    // before anything is copied.
    if let Err(e) = all_replaceable(plan).and_then(|()| match image {
        Some(image) => image.check(),
        None => plan.iter().try_for_each(|(service, _, _)| one_mount(Tree::Stored(snapshot, service))),
    }) {
        return Err(refused_unchanged(e, untouched()));
    }
    // 1. Every copy, before anything is replaced.
    let mut swaps: Vec<Swap> = Vec::new();
    let mut copies = Vec::new();
    for (service, _, data) in plan {
        let parent = data.location.parent().expect("checked absolute with a parent");
        let label = data.location.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let fresh = unique(parent, &format!(".{label}.stack-restore"));
        let copied = fs::create_dir_all(parent).map_err(|e| io_error(parent.display(), e)).and_then(|()| match image {
            Some(image) => image.restore(service, &fresh),
            None => {
                let how = copy_one_mount(Tree::Stored(snapshot, service), &fresh)?;
                dir_at(&fresh).map(|id| (how, id)).ok_or_else(|| StackError::new("snapshot_failed", format!("the copy at {} is gone", fresh.display())))
            }
        });
        let (how, new) = match copied {
            Ok(v) => v,
            Err(e) => {
                // A packed restore owns its staging directory by identity. Its
                // name may now refer to somebody else's directory.
                if image.is_none() { remove_tree(&fresh); }
                swaps.iter().for_each(|s| discard(&s.fresh, s.new));
                return Err(refused_unchanged(e, untouched()));
            }
        };
        let old = data.held.as_ref().map(datadirs::Held::identity);
        swaps.push(Swap { service: service.clone(), dir: data.dir.clone(), target: data.location.clone(), fresh, aside: unique(parent, &format!(".{label}.stack-old")), old, new });
        copies.push(how);
    }
    // Checked again once copied: a mount put in a data directory meanwhile refuses it before
    // anything is journaled (one put there later still meets `swap_in`'s check of the root).
    if let Err(e) = all_replaceable(plan).and_then(|()| swaps.iter().try_for_each(check_copy)).and_then(|()| before_swap()) {
        swaps.iter().for_each(|s| discard(&s.fresh, s.new));
        return Err(refused_unchanged(e, untouched()));
    }
    // 2. The journal.
    let markers = plan
        .iter()
        .zip(&swaps)
        .map(|((service, snap, data), swap)| {
            let dir = DirIdentity { location: data.location.clone(), identity: swap.new, created: crate::session::dir_created(&swap.fresh) };
            (service.clone(), restored_marker(name, snap, dir))
        })
        .collect();
    let mut journal = Journal { snapshot: name.to_string(), phase: "swapping".into(), token, swaps, markers };
    if let Err(e) = write_json(&path, &journal) {
        journal.swaps.iter().for_each(|s| discard(&s.fresh, s.new));
        return Err(unchanged(e, untouched()));
    }
    // 3. The swaps.
    let mut how = Vec::new();
    for (i, (swap, (_, _, data))) in journal.swaps.iter().zip(plan).enumerate() {
        let _ = i;
        #[cfg(test)]
        if CRASH_AFTER.with(std::cell::Cell::get) == Some(i) {
            return Err(StackError::new("snapshot_failed", "crashed (test)"));
        }
        #[cfg(test)]
        let swapped = if FAIL_SWAP.with(std::cell::Cell::get) == Some(i) { Err(StackError::new("snapshot_failed", format!("replacing {}'s data failed (test)", swap.service))) } else { swap_in(swap, data.held.as_ref()) };
        #[cfg(not(test))]
        let swapped = swap_in(swap, data.held.as_ref());
        match swapped {
            Ok(h) => how.push(h),
            Err(e) => return Err(roll_back(&journal, &path, e, &swap.service)),
        }
    }
    // 4. Committed: the restore has happened.
    journal.phase = "committed".into();
    if let Err(e) = write_json(&path, &journal) {
        journal.phase = "swapping".into();
        return Err(roll_back(&journal, &path, e, "the journal"));
    }
    let kept = commit(&ctx.state, &ctx.root, &journal, &how)?;
    Ok(journal
        .swaps
        .iter()
        .zip(copies.iter().zip(&how))
        .map(|(s, (copy, replace))| {
            warnings.extend(copy_warning(&s.service, *copy));
            let mut v = json!({ "service": s.service, "data_dir": s.target, "copy": copy.how, "replace": replace });
            if let Some(k) = kept.iter().find(|k| k["service"] == json!(s.service)) {
                v["old_data_kept"] = k["old_data_kept"].clone();
            }
            v
        })
        .collect())
}

/// Undo every swap of a restore that failed at `failed`: `snapshot_failed` when every service
/// is back as it was (the journal removed), `restore_incomplete` otherwise (the journal kept).
fn roll_back(journal: &Journal, path: &Path, cause: StackError, failed: &str) -> StackError {
    let (services, whole) = undo_all(&journal.swaps);
    if whole {
        let _ = fs::remove_file(path);
        return unchanged(cause, services).with_detail(json!({ "failed": failed }));
    }
    incomplete(format!("{}; restoring snapshot '{}' failed and not every service could be put back as it was", cause.message, journal.snapshot), services, path)
        .with_detail(json!({ "failed": failed, "cause": cause.code }))
}

// ---- operations ---------------------------------------------------------------------------

/// The checkout's locked compile, writing nothing, on the runtime `ctx` selects.
/// The project as compiled, without writing: refused first, before the lock is read, when the
/// checkout's session is one under the retired supervisor (see [`session::refuse_retired`]).
fn compile_readonly(ctx: &Ctx) -> Result<Report> {
    session::refuse_retired(ctx)?;
    ctx.compile_locked(false)
}

#[derive(Debug, Serialize)]
pub struct SnapshotReport {
    pub name: String,
    pub project: ProjectId,
    pub services: Vec<String>,
    pub steps: Vec<Value>,
    pub restarted: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<session::Check>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meta: Option<Meta>,
    /// One warning per service with the logical size of its copied files.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// The services a save covers: those named, else every supported one.
fn chosen(report: &Report, named: &[String]) -> Result<Vec<String>> {
    let services: Vec<String> = if named.is_empty() {
        report.stack.services.keys().filter(|s| preset(report, s).is_some_and(|p| SUPPORTED.contains(&p))).cloned().collect()
    } else {
        named.to_vec()
    };
    for service in &services {
        match preset(report, service) {
            Some(p) if SUPPORTED.contains(&p) => {}
            _ if !report.stack.services.contains_key(service) => {
                return Err(StackError::new("unknown_service", format!("no service named '{service}'")))
            }
            other => {
                return Err(StackError::new(
                    "snapshot_unsupported",
                    format!("service '{service}' is {}; snapshots cover postgres and redis presets only", other.map_or("a custom command".to_string(), |p| format!("a {p} preset"))),
                )
                .hint("name only postgres or redis services with --service"))
            }
        }
    }
    if services.is_empty() {
        return Err(StackError::new("snapshot_unsupported", "this project has no postgres or redis service to snapshot"));
    }
    Ok(services)
}

pub fn save(ctx: &Ctx, name: &str, named: &[String], force: bool) -> Result<SnapshotReport> {
    save_as(ctx, name, named, force, false, None)
}

/// Opt in to an image. The default tree layout can take advantage of native
/// clones and remains readable by older versions of Stack.
pub fn save_packed(ctx: &Ctx, name: &str, named: &[String], force: bool) -> Result<SnapshotReport> {
    save_as(ctx, name, named, force, true, None)
}

fn save_as(
    ctx: &Ctx, name: &str, named: &[String], force: bool, packed: bool,
    preparing: Option<(&prepared::Build, &mut session::UpReport)>,
) -> Result<SnapshotReport> {
    let (build, startup) = preparing.unzip();
    if build.is_none() {
        prepared::require_idle(ctx)?;
    }
    valid_name(name)?;
    let project = project_id(&ctx.root);
    let report = compile_readonly(ctx)?;
    let services = chosen(&report, named)?;
    let final_dir = store(&ctx.state, &project).join(name);
    if generation(&ctx.state, &project, name)?.is_some() && !force {
        return Err(StackError::new("snapshot_exists", format!("snapshot '{name}' already exists for this project"))
            .hint(format!("pick another name, `stack snapshot rm {name}`, or `stack snapshot save {name} --force` to replace it")));
    }
    // A prepared build already holds the init lock. Publish its staging
    // directory only once the builder has successfully restarted and verified.
    let _run = build.is_none().then(|| init_tasks::run_lock(&ctx.state, &ctx.root)).transpose()?;
    let mut warnings = Vec::new();
    let mut staged = None;
    let startup = startup.zip(build);
    let stopped = session::with_stopped_for(ctx, &services, startup, |report, statuses, confirmed| {
        // Never a copy of data a restore left half done.
        let interrupted = recover_restore(&ctx.state, &ctx.root, confirmed)?;
        let _store = store_lock(&ctx.state, &project, LockMode::Exclusive)?;
        let base = store(&ctx.state, &project);
        fs::create_dir_all(&base).map_err(|e| io_error(base.display(), e))?;
        let recovered = recover_store(&base)?;
        let tmp = unique(&base, &format!(".tmp-{name}"));
        fs::create_dir(&tmp).map_err(|e| io_error(tmp.display(), e))?;
        fs::create_dir(tmp.join("data")).map_err(|e| io_error(tmp.display(), e))?;
        let built = (|| -> Result<(Meta, Vec<Value>)> {
            let source = build.and_then(|b| b.stage.as_ref()).map_or(ctx, |s| &s.data);
            let markers = init_tasks::read_markers(&source.state, &source.root)?;
            let digests = init_tasks::Digests::read(&ctx.root, &report.stack, &services)?;
            // Every service's data directory is checked before any is copied.
            let dirs = services.iter().map(|service| data_dir(source, statuses, service)).collect::<Result<Vec<_>>>()?;
            sources_on_one_mount(&services, &dirs)?;
            let mut copies = Vec::new();
            for (service, data) in services.iter().zip(&dirs) {
                let held = data.held.as_ref().expect("checked to exist");
                let copy = copy_one_mount(Tree::Held(&data.location, held), &tmp.join("data").join(service))?;
                copies.push(copy);
            }
            // Keep native clones cheap. On a non-cloning filesystem prepare
            // one indexed image for the many checkouts that will restore it.
            let packed = packed || (build.is_some() && copies.iter().any(|copy| copy.how == "copy"));
            let (digest, tallies) = manifest::save(&tmp, &services)?;
            let mut meta = Meta {
                name: name.to_string(), format: 1, project: project.id.clone(), created_at: now(), source: ctx.root.clone(),
                services: IndexMap::new(), manifest_digest: Some(digest),
                prepared_key: build.map(|b| b.key.clone()),
            };
            let mut copied = Vec::new();
            for ((service, data), copy) in services.iter().zip(&dirs).zip(copies) {
                let tally = tallies[service];
                // Even if the staging tree was cloned, packing writes an independent image.
                let copy = if packed {
                    Copied { how: "copy", bytes: tally.bytes }
                } else {
                    copy
                };
                warnings.extend(copy_warning(service, copy));
                let dir = &data.dir;
                let dir_str = dir.to_string_lossy().into_owned();
                let marker = markers.get(service);
                let init = digests.classify(service, marker, Some(&dir_str));
                let init_digest = matches!(init, InitState::Done | InitState::Stale).then(|| marker.map(|m| m.digest.clone())).flatten();
                let init_resume = (init == InitState::Failed)
                    .then(|| marker.map(|m| Resume { digest: m.digest.clone(), completed: m.completed.clone(), failed_task: m.failed_task.clone() }))
                    .flatten();
                let version = locked_version(report, service).unwrap_or_default();
                meta.services.insert(service.clone(), SnapService {
                    preset: preset(report, service).unwrap_or_default().to_string(),
                    major: major(&version),
                    version,
                    files: tally.files,
                    bytes: tally.bytes,
                    init,
                    init_digest,
                    init_resume,
                    marker: saved_marker(service, &tmp.join("data").join(service))?,
                });
                copied.push(json!({ "service": service, "from": dir, "copy": copy.how, "files": tally.files, "bytes": tally.bytes }));
            }
            if let Some(build) = build {
                build.verify(&project, report, &digests, &meta)?;
            }
            if packed {
                packed::seal(&tmp, &mut meta)?;
            }
            write_json(&tmp.join(META), &meta)?;
            if let Some((build, stage)) = build.and_then(|b| b.stage.as_ref().map(|s| (b, s))) {
                // Restore exactly the verified image a waiting checkout will
                // consume. All covered services are still confirmed stopped.
                let held = open_generation(&tmp).map_err(|e| io_error(tmp.display(), e))?;
                let generation = Generation::new((tmp.clone(), meta.clone(), held))?;
                let image = generation.verify()?;
                let (_, copied) = restore_verified(ctx, &stage.targets, &generation, image.as_ref(), true, || build.recheck(ctx))?;
                warnings.extend(copied);
                if let Some(pending) = prepared::Pending::read(ctx)? {
                    pending.clear(ctx)?;
                }
            }
            Ok((meta, copied))
        })();
        let (meta, copied) = match built {
            Ok(b) => b,
            Err(e) => {
                remove_tree(&tmp);
                return Err(e);
            }
        };
        if fs::symlink_metadata(&final_dir).is_ok() && !force {
            remove_tree(&tmp);
            return Err(StackError::new("snapshot_exists", format!("snapshot '{name}' was created while this one was saved")));
        }
        let published = if build.is_some() {
            staged = Some((_store, tmp));
            "pending"
        } else {
            publish(&base, name, &tmp, &final_dir).inspect_err(|_| remove_tree(&tmp))?
        };
        let mut out = json!({ "copied": copied, "meta": meta, "publish": published });
        if !recovered.is_empty() {
            out["recovered"] = json!(recovered);
        }
        if let Some(interrupted) = interrupted {
            out["interrupted_restore"] = interrupted;
        }
        Ok(out)
    });
    if let Some((_store, tmp)) = staged {
        if stopped.is_err() || crate::process::expired() {
            remove_tree(&tmp);
            stopped?;
            return Err(StackError::new("timed_out", "deadline reached before publishing prepared data"));
        }
        if let Some(build) = build {
            build.recheck(ctx).inspect_err(|_| remove_tree(&tmp))?;
        }
        publish(&store(&ctx.state, &project), name, &tmp, &final_dir).inspect_err(|_| remove_tree(&tmp))?;
        if let Err(e) = prepared::prune(&ctx.state, &project, name) {
            warnings.push(format!("could not prune prepared snapshots: {e}"));
        }
    }
    let stopped = stopped?;
    let meta = serde_json::from_value(stopped.result["meta"].clone()).ok();
    Ok(SnapshotReport { name: name.to_string(), project, services, steps: stopped.steps, restarted: stopped.restarted, checks: stopped.checks, meta, warnings })
}

pub fn restore(ctx: &Ctx, name: &str) -> Result<SnapshotReport> {
    prepared::require_idle(ctx)?;
    valid_name(name)?;
    let project = project_id(&ctx.root);
    let chosen = preflight(&ctx.state, &project, name)?;
    compatible(&chosen.meta, &compile_readonly(ctx)?)?;
    let services: Vec<String> = chosen.meta.services.keys().cloned().collect();
    let _run = init_tasks::run_lock(&ctx.state, &ctx.root)?;
    let mut warnings = Vec::new();
    let stopped = session::with_stopped(ctx, &services, |report, statuses, confirmed| {
        let _store = store_lock(&ctx.state, &project, LockMode::Exclusive)?;
        recover_store(&store(&ctx.state, &project))?;
        // Read again under the lock: it may have been replaced or removed meanwhile, by a
        // `save --force` of another checkout. Only the generation whose services were stopped
        // is restored; another is refused before anything is replaced.
        let now = read_generation(&ctx.state, &project, name)?;
        check_same(&chosen, &now, confirmed)?;
        compatible(&now.meta, report)?;
        let image = now.verify()?;
        // Even undoing a previous restore can move checkout data.
        let interrupted = recover_restore(&ctx.state, &ctx.root, confirmed)?;
        // Every directory is checked, and held, before any is replaced.
        let plan: Vec<(String, SnapService, DataDir)> =
            now.meta.services.iter().map(|(service, snap)| Ok((service.clone(), snap.clone(), restore_target(ctx, statuses, service)?))).collect::<Result<_>>()?;
        let restored = restore_services(ctx, name, &now.dir, image.as_ref(), &plan, &mut warnings)?;
        let mut out = json!({ "restored": restored });
        if let Some(interrupted) = interrupted {
            out["interrupted_restore"] = interrupted;
        }
        Ok(out)
    })?;
    Ok(SnapshotReport { name: name.to_string(), project, services, steps: stopped.steps, restarted: stopped.restarted, checks: stopped.checks, meta: Some(chosen.meta), warnings })
}

/// The generation read under the store lock (`now`) is the one `chosen` before its services
/// were stopped, and those services are all confirmed stopped: `snapshot_failed` otherwise, with
/// nothing replaced.
fn check_same(chosen: &Generation, now: &Generation, confirmed: &[String]) -> Result<()> {
    let name = &chosen.meta.name;
    if !chosen.same(now) {
        return Err(StackError::new("snapshot_failed", format!("snapshot '{name}' was replaced while its services were stopped for the restore; nothing was restored"))
            .hint(format!("retry `stack snapshot restore {name}` to restore the snapshot as it is now")));
    }
    if let Some(service) = now.meta.services.keys().find(|s| !confirmed.contains(s)) {
        return Err(StackError::new("stop_unconfirmed", format!("'{service}' was not confirmed stopped; nothing was restored")).hint("run `stack down`, then retry"));
    }
    Ok(())
}

/// `up --from-snapshot`: refuse a missing, damaged or incompatible snapshot before installing.
pub fn check_up(ctx: &Ctx, report: &Report, options: &UpOptions) -> Result<()> {
    if options.replace_stale && !options.prepared {
        return Err(StackError::new("usage", "--replace-stale requires --prepared"));
    }
    if options.prepared {
        if options.no_init || !options.reinit.is_empty() || options.from_snapshot.is_some() {
            return Err(StackError::new("usage", "--prepared cannot be combined with --no-init, --reinit or --from-snapshot"));
        }
        return prepared::check(report);
    }
    let Some(name) = options.from_snapshot.as_deref() else { return Ok(()) };
    valid_name(name)?;
    if report.stack.services.is_empty() {
        return Err(StackError::new("snapshot_unsupported", "this project defines no services to restore"));
    }
    let project = project_id(&ctx.root);
    compatible(&preflight(&ctx.state, &project, name)?.meta, report)
}

/// A verified generation, kept under the store lock from before `up` claims
/// any data (which can move an earlier checkout's data aside) through the copy.
pub(crate) struct Seed {
    _store: FileLock,
    generation: Generation,
    image: Option<packed::Image>,
}

pub(crate) fn prepare_seed(ctx: &Ctx, report: &Report, name: &str) -> Result<Seed> {
    valid_name(name)?;
    let project = project_id(&ctx.root);
    let _store = seed_lock(&ctx.state, &project)?;
    let generation = read_generation(&ctx.state, &project, name)?;
    compatible(&generation.meta, report)?;
    let image = generation.verify()?;
    Ok(Seed { _store, generation, image })
}

/// `up --from-snapshot`, under `up`'s project lock and before the first start: restore each
/// snapshotted service whose data directory does not exist yet. A service that already has
/// data keeps it (reported as skipped), so the same `up` can run on every checkout creation.
/// With the result, a warning for each service that needed a plain copy.
pub fn restore_before_start(ctx: &Ctx, report: &Report, statuses: &[DaemonStatus], name: &str) -> Result<(Value, Vec<String>)> {
    restore_seed(ctx, statuses, prepare_seed(ctx, report, name)?, None)
}

/// Named seeds may only fill missing directories. Prepared startup may
/// replace a stale set and must revalidate the key after copying.
pub(crate) struct PreparedRestore {
    pub(crate) replace: bool,
    pub(crate) clean_env: bool,
}

pub(crate) fn restore_seed(ctx: &Ctx, statuses: &[DaemonStatus], seed: Seed, mode: Option<PreparedRestore>) -> Result<(Value, Vec<String>)> {
    let replace = mode.as_ref().is_some_and(|m| m.replace);
    restore_verified(ctx, statuses, &seed.generation, seed.image.as_ref(), replace, || {
        if let Some(mode) = mode {
            let key = prepared::current_key(ctx, mode.clean_env)?;
            if seed.generation.meta.prepared_key.as_ref() != Some(&key) {
                return Err(StackError::new("snapshot_failed", "the project or init inputs changed during the prepared copy")
                    .hint("no database was replaced; check the changes and retry startup"));
            }
        }
        Ok(())
    })
}

fn restore_verified(
    ctx: &Ctx, statuses: &[DaemonStatus], generation: &Generation, image: Option<&packed::Image>, replace: bool,
    before_swap: impl FnOnce() -> Result<()>,
) -> Result<(Value, Vec<String>)> {
    let meta = &generation.meta;
    let name = &meta.name;
    let unresolved = crate::supervisor::unresolved(&crate::supervisor::dir(&ctx.state, &ctx.root));
    if !unresolved.is_empty() {
        return Err(StackError::new("stop_unconfirmed", "processes of this checkout's services may still run; nothing was restored")
            .hint("run `stack down`, which stops what it can show is this checkout's and names the rest, then retry")
            .details(unresolved));
    }
    let mut skipped = Vec::new();
    let mut plan = Vec::new();
    for (service, snap) in &meta.services {
        let data = restore_target(ctx, statuses, service)?;
        if data.exists && !replace {
            skipped.push(json!({ "service": service, "data_dir": data.dir, "reason": "data directory exists" }));
            continue;
        }
        // Never copy under a running daemon, even for a missing directory.
        if statuses.iter().any(|d| d.name == *service && session::may_run(d)) {
            return Err(StackError::new("snapshot_failed", format!("'{service}' is running; nothing was restored")).hint("run `stack down`, then retry"));
        }
        plan.push((service.clone(), snap.clone(), data));
    }
    let mut warnings = Vec::new();
    let restored = restore_checked(ctx, name, &generation.dir, image, &plan, &mut warnings, before_swap)?;
    Ok((json!({ "snapshot": name, "restored": restored, "skipped": skipped }), warnings))
}

/// `up`, under its project lock and before anything starts or claims data: finish a restore of
/// this checkout that was interrupted (see [`recover_restore`]), provided none of its services
/// may still run. `None` when there was none.
pub fn recover_before_start(ctx: &Ctx, statuses: &[DaemonStatus]) -> Result<Option<Value>> {
    let Some(services) = journaled(&ctx.state, &ctx.root)? else { return Ok(None) };
    let running: Vec<&String> = services.iter().filter(|s| statuses.iter().any(|d| d.name == **s && session::may_run(d))).collect();
    let unresolved = crate::supervisor::unresolved(&crate::supervisor::dir(&ctx.state, &ctx.root));
    if !running.is_empty() || !unresolved.is_empty() {
        return Err(StackError::new("stop_unconfirmed", "a snapshot restore of this checkout was interrupted, and its services may still run; nothing was changed")
            .hint("run `stack down`, then `stack up`")
            .with_detail(json!({ "running": running }))
            .details(unresolved));
    }
    recover_restore(&ctx.state, &ctx.root, &services)
}

#[derive(Debug, Serialize)]
pub struct ListReport {
    pub project: ProjectId,
    pub snapshots: Vec<Meta>,
}

pub fn list(ctx: &Ctx) -> Result<ListReport> {
    let project = project_id(&ctx.root);
    let mut snapshots = Vec::new();
    for name in names(&ctx.state, &project) {
        if let Some((_, meta, _)) = lookup(&store(&ctx.state, &project), &name)? {
            meta.check_format()?;
            snapshots.push(meta);
        }
    }
    Ok(ListReport { project, snapshots })
}

pub fn rm(ctx: &Ctx, name: &str) -> Result<Value> {
    valid_name(name)?;
    let project = project_id(&ctx.root);
    let _store = store_lock(&ctx.state, &project, LockMode::Exclusive)?;
    recover_store(&store(&ctx.state, &project))?;
    let dir = store(&ctx.state, &project).join(name);
    if !dir.join(META).is_file() {
        return Err(not_found(&ctx.state, &project, name));
    }
    remove_generation(&store(&ctx.state, &project), name)?;
    Ok(json!({ "removed": name, "project": project }))
}

/// Out of the listing in one step, then deleted. Caller holds the store lock.
fn remove_generation(base: &Path, name: &str) -> Result<()> {
    let dir = base.join(name);
    let gone = unique(base, &format!(".rm-{name}"));
    fs::rename(&dir, &gone).map_err(|e| io_error(dir.display(), e))?;
    remove_tree(&gone);
    Ok(())
}

#[cfg(test)]
mod tests;
