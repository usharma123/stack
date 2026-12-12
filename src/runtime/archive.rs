//! The tool-profile extractor: unpacks verified tool archives (`.tar.gz`, `.zip`) and raw
//! executables into a directory Stack owns, for the store and for `stack setup`.
//!
//! A toolchain needs what bundle extraction refuses on purpose (`oci.rs` takes no links at all),
//! so this is a separate extractor with its own rules:
//!
//! - **Kept:** regular files with their executable bits (as `0o755`, else `0o644`; set-id and
//!   sticky bits dropped), directories, symbolic links that resolve inside the tree, and hard
//!   links to a regular file the same archive already extracted.
//! - **Refused:** absolute paths and `..` components (in entry names and hard-link targets),
//!   hard links to an entry that comes later in the archive (a forward hard link: writers put
//!   the file first, as pnpm 12's archives do, and accepting one would mean holding the link
//!   until its target appears), hard links to a file another archive of the tree extracted (so
//!   the order artifacts are added in changes nothing) or to another hard link,
//!   symbolic links that are absolute, climb out lexically or, once everything is unpacked,
//!   climb above the tree at any step of their resolution or resolve nowhere
//!   ([`Extractor::finish`], [`resolve`]), anything written through a link or onto an existing
//!   entry, devices, FIFOs, sparse and other special entries, and more entries, file bytes or
//!   expanded bytes than [`Limits`] allows.
//! - **Shaped:** `strip` leading components are removed from every name (and hard-link target),
//!   entries left with nothing are skipped, and with an `include` list only entries under one
//!   of its paths (after `strip`) are kept.
//!
//! The tar reader runs in raw mode: GNU long-name and long-link records and PAX extended headers
//! are read here, each held to [`MAX_METADATA`] bytes, rather than buffered whole by the reader.
//! PAX bodies are read record by record by their length fields, as POSIX defines them; a body
//! that is not all well-formed records is refused. A name given two different ways (a GNU long
//! name and a PAX `path` that disagree; agreeing ones are fine) or a key given twice, a PAX
//! `size` that disagrees with its header, a base-256 size wider than 64 bits, GNU sparse
//! records, and a global PAX header that sets `path`, `linkpath`, `size` or a sparse key are
//! refused, so no other tar reader can see a different archive in the same bytes. Other global
//! keys (`comment`, times, owners) are ignored.
//!
//! A ZIP archive is read from its central directory, after the reader has checked that every
//! local header agrees with its central entry, that no entries overlap or hide between listed
//! ones and that no name is listed twice (a reader that saw only one of two would unpack a
//! different tree); data before the first local header is refused. Entries are `Stored` or `Deflated`
//! and never encrypted. Names are checked as raw bytes: a NUL or a backslash is refused. An
//! entry's type comes from the Unix mode in its external attributes: a directory, a regular file
//! (executable when any `0o111` bit is set) or a symbolic link (its target is its body, at most
//! [`MAX_METADATA`] bytes); any other type is refused. An entry whose name ends in `/` is a
//! directory whatever its mode (DOS-made archives mark directories by name, and the reader gives
//! their entries a regular-file mode unless the DOS directory attribute is set); one with no
//! mode at all is a regular file. Each body must
//! be exactly as long as its central entry says, and counts against [`Limits`] as a tar body
//! does.
//!
//! Several archives may be unpacked into one tree (a toolchain's components). They may share
//! directories; any file, link or hard link two of them both write is refused. Symbolic links
//! are checked once all are in, when [`Extractor::finish`] is called, so one may point into
//! another archive's files.

use std::cell::Cell;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{Read, Seek, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

/// Most bytes one GNU long-name or long-link record, or one PAX extended header, may hold.
/// Linux's `PATH_MAX` is 4,096 bytes, so no usable name comes close, and the PAX headers of tool
/// archives carry a path, a link path, times, ids and now and then an extended attribute: a few
/// hundred bytes. Sixteen times `PATH_MAX` leaves room without letting one header ask for much.
pub(crate) const MAX_METADATA: u64 = 64 * 1024;

/// Expanded bytes allowed per entry on top of the file bytes, as in `oci.rs`: the 512-byte
/// header and up to 511 bytes of padding, with room to spare for the metadata records. See
/// [`Limits::expanded`].
const ENTRY_OVERHEAD: u64 = 8 * 1024;

/// Most symbolic links one resolution follows: Linux's `MAXSYMLINKS`.
const MAX_HOPS: u32 = 40;

/// How an artifact is packed: one type for the store and the lock.
///
/// Declared in the order of the names it is written as ([`Format::as_str`]), so the derived
/// `Ord` sorts formats as their names sort: the store's identity and the lock's artifact order
/// agree by construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) enum Format {
    /// A single executable, stored as it is (written as the artifact's `name`).
    #[serde(rename = "bin")]
    Bin,
    /// A gzip-compressed tar archive.
    #[serde(rename = "tar.gz")]
    TarGz,
    /// A ZIP archive (Bun's releases).
    #[serde(rename = "zip")]
    Zip,
}

impl Format {
    /// The name the store and the lock write it as.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Format::Bin => "bin",
            Format::TarGz => "tar.gz",
            Format::Zip => "zip",
        }
    }
}

/// Bounds on what one [`Extractor`] unpacks, across every archive added to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limits {
    /// Archive entries read, skipped and metadata ones included.
    pub entries: u64,
    /// Bytes of file content written.
    pub bytes: u64,
}

impl Default for Limits {
    /// Well above the largest toolchain in the catalog (a Rust toolchain is about 30,000
    /// entries and 1 GiB).
    fn default() -> Self {
        Limits { entries: 500_000, bytes: 8 * 1024 * 1024 * 1024 }
    }
}

impl Limits {
    /// Bytes of decompressed tar stream allowed across every archive: `bytes` plus
    /// [`ENTRY_OVERHEAD`] for each entry and the end marker. Bodies `strip` or `include` skip and
    /// metadata records are read through it too, so an archive cannot make the extractor
    /// decompress much more than it may write.
    pub(crate) fn expanded(&self) -> u64 {
        self.bytes.saturating_add(self.entries.saturating_add(1).saturating_mul(ENTRY_OVERHEAD))
    }
}

/// How to unpack one artifact.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Unpack<'a> {
    pub format: Format,
    /// Leading path components removed from every entry name (archives only).
    pub strip: usize,
    /// Keep only entries under one of these relative paths, after `strip` (archives only);
    /// empty keeps everything.
    pub include: &'a [String],
    /// The file name a raw executable is written as ([`Format::Bin`] only).
    pub name: Option<&'a str>,
}

/// Why an artifact was not unpacked.
#[derive(Debug)]
pub(crate) enum Error {
    /// The archive breaks a rule (see the module documentation).
    Refused(String),
    /// Reading the archive or writing the tree failed.
    Io(std::io::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Refused(why) => f.write_str(why),
            Error::Io(e) => write!(f, "{e}"),
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

fn refused<T>(why: impl Into<String>) -> Result<T, Error> {
    Err(Error::Refused(why.into()))
}

/// An entry name as shown in a message: quoted, with control characters escaped, since the
/// archive chose it.
fn shown(path: &Path) -> String {
    format!("{:?}", path.as_os_str())
}

/// What an [`Extractor`] unpacked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Summary {
    pub entries: u64,
    pub bytes: u64,
}

/// Unpacks artifacts into `root`, which the caller created empty and no one else writes.
pub(crate) struct Extractor {
    root: PathBuf,
    limits: Limits,
    done: Summary,
    /// Decompressed bytes still allowed ([`Limits::expanded`]), shared with the reader of the
    /// archive being added.
    expanded: Rc<Cell<u64>>,
    /// Set by that reader when it runs out, so the read error it caused is reported as such.
    exceeded: Rc<Cell<bool>>,
    /// Directories under `root` this extractor created or found to be directories (not links).
    /// Nothing else writes the tree, so they stay directories.
    dirs: HashSet<PathBuf>,
    /// Every symbolic link created, relative to `root`, for [`Extractor::finish`].
    links: Vec<PathBuf>,
    /// The regular files the archive being added has written, relative to `root`: the only
    /// targets its hard links may have. Emptied at the start of each [`Extractor::add`].
    archive_files: HashSet<PathBuf>,
}

impl Extractor {
    pub(crate) fn new(root: &Path, limits: Limits) -> Self {
        Extractor {
            root: root.to_path_buf(),
            limits,
            done: Summary::default(),
            expanded: Rc::new(Cell::new(limits.expanded())),
            exceeded: Rc::new(Cell::new(false)),
            dirs: HashSet::new(),
            links: Vec::new(),
            archive_files: HashSet::new(),
        }
    }

    /// Unpacks one artifact read from `src` (a ZIP archive is read from its end, hence `Seek`).
    pub(crate) fn add(&mut self, src: impl Read + Seek, unpack: &Unpack) -> Result<(), Error> {
        self.archive_files.clear();
        let result = match unpack.format {
            Format::TarGz => {
                let stream = Budget { inner: flate2::read::GzDecoder::new(src), left: self.expanded.clone(), exceeded: self.exceeded.clone() };
                self.add_tar(stream, unpack)
            }
            Format::Zip => self.add_zip(src, unpack),
            Format::Bin => {
                if unpack.strip != 0 || !unpack.include.is_empty() {
                    return refused("a raw executable takes no strip or include");
                }
                let name = unpack.name.unwrap_or_default();
                let rel = relative(Path::new(name)).filter(|r| r.components().count() == 1).ok_or_else(|| {
                    Error::Refused(format!("{} is not a file name for a raw executable", shown(Path::new(name))))
                })?;
                self.count_entry()?;
                self.write_file(&rel, src, true, None).map(drop)
            }
        };
        match result {
            // Whatever failed reading past the budget failed because of it.
            Err(Error::Io(_)) if self.exceeded.get() => refused(format!("archive expands to more than {} bytes", self.limits.expanded())),
            other => other,
        }
    }

    /// Supply a missing link between existing parts of a merged toolchain. Only
    /// write in a directory this extractor made, and check the link again at finish.
    pub(crate) fn link_if_missing(&mut self, name: &Path, target: &Path) -> Result<(), Error> {
        let name = relative(name).ok_or_else(|| Error::Refused("invalid toolchain link path".into()))?;
        let Some(dir) = name.parent().filter(|d| self.dirs.contains(*d)) else { return Ok(()) };
        if fs::symlink_metadata(self.root.join(&name)).is_ok() {
            return Ok(());
        }
        let Ok(file) = resolve(&self.root, &dir.join(target)) else { return Ok(()) };
        if fs::symlink_metadata(self.root.join(file))?.is_file() {
            self.count_entry()?;
            self.make_symlink(&name, target)?;
        }
        Ok(())
    }

    /// Checks every symbolic link in the tree now that everything is unpacked: each must resolve,
    /// step by step through any other links, to an entry inside the tree without climbing above
    /// it on the way ([`resolve`]). Returns what was unpacked.
    pub(crate) fn finish(self) -> Result<Summary, Error> {
        for link in &self.links {
            resolve(&self.root, link).map_err(|e| match e {
                Error::Refused(why) => Error::Refused(format!("link {} {why}", shown(link))),
                io => io,
            })?;
        }
        Ok(self.done)
    }

    fn count_entry(&mut self) -> Result<(), Error> {
        self.done.entries += 1;
        if self.done.entries > self.limits.entries {
            return refused(format!("archive has more than {} entries", self.limits.entries));
        }
        Ok(())
    }

    fn add_tar(&mut self, src: impl Read, unpack: &Unpack) -> Result<(), Error> {
        let include = includes(unpack)?;
        let mut archive = tar::Archive::new(src);
        let mut pending = Pending::default();
        for entry in archive.entries()?.raw(true) {
            let mut entry = entry?;
            self.count_entry()?;
            // A base-256 size (high bit set) whose value needs more than the 64 bits the reader
            // keeps: refused, since the reader would silently drop the high bytes.
            let size_field = &entry.header().as_old().size;
            if size_field[0] & 0x80 != 0 && (size_field[0] != 0x80 || size_field[1..4].iter().any(|b| *b != 0)) {
                return refused("archive has an entry whose size does not fit in 64 bits");
            }
            let kind = entry.header().entry_type();
            if let Some(what) = Pending::record_kind(kind) {
                let size = entry.size();
                if size > MAX_METADATA {
                    return refused(format!("archive has a {what} of {size} bytes, more than the {MAX_METADATA} allowed"));
                }
                let mut body = Vec::with_capacity(size as usize);
                (&mut entry).take(MAX_METADATA).read_to_end(&mut body)?;
                pending.record(kind, what, body)?;
                continue;
            }
            let (name, link) = pending.describe(entry.header(), entry.size())?;
            let Some(rel) = relative(&name) else {
                return refused(format!("entry {} is absolute or climbs out with ..", shown(&name)));
            };
            let Some(rel) = stripped(&rel, unpack.strip) else { continue };
            if !include.is_empty() && !include.iter().any(|i| rel.starts_with(i)) {
                continue;
            }
            match kind {
                tar::EntryType::Directory => self.make_dir(&rel)?,
                tar::EntryType::Regular | tar::EntryType::Continuous => {
                    let executable = entry.header().mode()? & 0o111 != 0;
                    let size = entry.size();
                    self.write_file(&rel, &mut entry, executable, Some(size))?;
                    self.archive_files.insert(rel);
                }
                tar::EntryType::Symlink => {
                    let target = link.ok_or_else(|| Error::Refused(format!("link {} has no target", shown(&rel))))?;
                    self.make_symlink(&rel, &target)?;
                }
                tar::EntryType::Link => {
                    let target = link.ok_or_else(|| Error::Refused(format!("hard link {} has no target", shown(&rel))))?;
                    let target = relative(&target)
                        .and_then(|t| stripped(&t, unpack.strip))
                        .filter(|t| include.is_empty() || include.iter().any(|i| t.starts_with(i)))
                        .ok_or_else(|| Error::Refused(format!("hard link {} points outside the extracted tree", shown(&rel))))?;
                    self.make_hard_link(&rel, &target)?;
                }
                other => return refused(format!("entry {} is a {other:?} entry, which a tool archive may not hold", shown(&rel))),
            }
        }
        if !pending.is_empty() {
            return refused("archive ends with a long-name or PAX record describing an entry that never comes");
        }
        Ok(())
    }

    fn add_zip(&mut self, src: impl Read + Seek, unpack: &Unpack) -> Result<(), Error> {
        let include = includes(unpack)?;
        let mut zip = zip::ZipArchive::new(src).map_err(zip_error)?;
        // Names listed twice (the reader keeps one of them), local headers that disagree with
        // the central directory, overlapping entries and entries hidden between listed ones:
        // each lets another reader see a different archive in the same bytes.
        zip.validate_header_consistency().map_err(zip_error)?;
        // Nothing before the first entry, measured in the file itself: `header_start` is where a
        // local header physically is, whether the archive's own offsets count a preamble (a
        // shifted archive, `offset()` above zero) or include it (`offset()` zero).
        let mut first = if zip.is_empty() { zip.offset() } else { u64::MAX };
        for index in 0..zip.len() {
            first = first.min(zip.by_index_data(index).map_err(zip_error)?.header_start());
        }
        if first != 0 {
            return refused(format!("archive has {first} bytes before its first entry"));
        }
        for index in 0..zip.len() {
            self.count_entry()?;
            let (raw, method, encrypted, size, mode) = {
                let meta = zip.by_index_data(index).map_err(zip_error)?;
                (meta.name_raw().to_vec(), meta.compression(), meta.encrypted(), meta.size(), meta.unix_mode())
            };
            let name = Path::new(OsStr::from_bytes(&raw));
            if raw.contains(&0) {
                return refused(format!("entry {} has a NUL byte in its name", shown(name)));
            }
            if raw.contains(&b'\\') {
                return refused(format!("entry {} has a backslash in its name", shown(name)));
            }
            if encrypted {
                return refused(format!("entry {} is encrypted", shown(name)));
            }
            if !matches!(method, zip::CompressionMethod::Stored | zip::CompressionMethod::Deflated) {
                return refused(format!("entry {} is compressed with {method:?}; a tool archive may use only Stored or Deflated", shown(name)));
            }
            let Some(rel) = relative(name) else {
                return refused(format!("entry {} is absolute or climbs out with ..", shown(name)));
            };
            // The reader turns DOS attributes into a Unix mode before this sees them (the
            // directory attribute into a directory type, anything else into a regular file), so
            // the mode is a Unix mode or none at all. A directory is an entry whose mode says so
            // or whose name ends in `/`; anything else is what its mode says, a regular file if
            // it has none.
            let mode = mode.unwrap_or(0);
            let kind = match mode & 0o170000 {
                _ if raw.ends_with(b"/") => ZipKind::Dir,
                0o040000 => ZipKind::Dir,
                0o100000 | 0 => ZipKind::File,
                0o120000 => ZipKind::Symlink,
                other => return refused(format!("entry {} has file type {other:o}, which a tool archive may not hold", shown(name))),
            };
            if kind == ZipKind::Dir && size != 0 {
                return refused(format!("directory {} has {size} bytes of content", shown(name)));
            }
            let Some(rel) = stripped(&rel, unpack.strip) else { continue };
            if !include.is_empty() && !include.iter().any(|i| rel.starts_with(i)) {
                continue;
            }
            match kind {
                ZipKind::Dir => self.make_dir(&rel)?,
                ZipKind::File => {
                    let entry = zip.by_index(index).map_err(zip_error)?;
                    let body = Budget { inner: entry, left: self.expanded.clone(), exceeded: self.exceeded.clone() };
                    let written = self.write_file(&rel, body.take(size.saturating_add(1)), mode & 0o111 != 0, Some(size)).map_err(|e| corrupt(&rel, e))?;
                    if written != size {
                        return refused(format!("entry {} unpacks to {written} bytes, but the archive says {size}", shown(&rel)));
                    }
                    self.archive_files.insert(rel);
                }
                ZipKind::Symlink => {
                    if size == 0 || size > MAX_METADATA {
                        return refused(format!("link {} has a target of {size} bytes; a link target is 1 to {MAX_METADATA} bytes", shown(&rel)));
                    }
                    let entry = zip.by_index(index).map_err(zip_error)?;
                    let mut target = Vec::new();
                    Budget { inner: entry, left: self.expanded.clone(), exceeded: self.exceeded.clone() }
                        .take(size + 1)
                        .read_to_end(&mut target)
                        .map_err(|e| corrupt(&rel, e.into()))?;
                    if target.len() as u64 != size {
                        return refused(format!("link {} has a target of {} bytes, but the archive says {size}", shown(&rel), target.len()));
                    }
                    if target.contains(&0) {
                        return refused(format!("link {} has a NUL byte in its target", shown(&rel)));
                    }
                    self.make_symlink(&rel, Path::new(OsStr::from_bytes(&target)))?;
                }
            }
        }
        Ok(())
    }

    /// Makes sure every directory above `rel` exists as a real directory, creating the missing
    /// ones. Refuses a path that passes through a link or a file.
    fn parents(&mut self, rel: &Path) -> Result<(), Error> {
        let Some(parent) = rel.parent() else { return Ok(()) };
        let mut at = PathBuf::new();
        for part in parent.components() {
            at.push(part);
            if self.dirs.contains(&at) {
                continue;
            }
            let path = self.root.join(&at);
            match fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => return refused(format!("entry {} passes through {}, which is not a directory", shown(rel), shown(&at))),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => fs::DirBuilder::new().mode(0o755).create(&path)?,
                Err(e) => return Err(e.into()),
            }
            self.dirs.insert(at.clone());
        }
        Ok(())
    }

    fn make_dir(&mut self, rel: &Path) -> Result<(), Error> {
        self.parents(rel)?;
        if self.dirs.contains(rel) {
            return Ok(());
        }
        let path = self.root.join(rel);
        match fs::DirBuilder::new().mode(0o755).create(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if !fs::symlink_metadata(&path)?.is_dir() {
                    return refused(format!("directory {} replaces an entry already extracted", shown(rel)));
                }
            }
            Err(e) => return Err(e.into()),
        }
        self.dirs.insert(rel.to_path_buf());
        Ok(())
    }

    /// Writes a new file at `rel` (never over an existing entry, never through a link), counting
    /// its bytes against the limit, and flushes it. Returns how many bytes it wrote.
    fn write_file(&mut self, rel: &Path, mut src: impl Read, executable: bool, announced: Option<u64>) -> Result<u64, Error> {
        let left = self.limits.bytes - self.done.bytes;
        if announced.is_some_and(|n| n > left) {
            return refused(format!("archive unpacks to more than {} bytes", self.limits.bytes));
        }
        self.parents(rel)?;
        let path = self.root.join(rel);
        let mut file = match fs::OpenOptions::new().write(true).create_new(true).mode(if executable { 0o755 } else { 0o644 }).open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return refused(format!("entry {} replaces an entry already extracted", shown(rel)))
            }
            Err(e) => return Err(e.into()),
        };
        // Whatever the umask: the store seals from these, `stack setup` runs it.
        file.set_permissions(fs::Permissions::from_mode(if executable { 0o755 } else { 0o644 }))?;
        let written = std::io::copy(&mut (&mut src).take(left.saturating_add(1)), &mut file)?;
        self.done.bytes += written;
        if written > left {
            return refused(format!("archive unpacks to more than {} bytes", self.limits.bytes));
        }
        file.flush()?;
        flush(&file)?;
        Ok(written)
    }

    fn make_symlink(&mut self, rel: &Path, target: &Path) -> Result<(), Error> {
        // Lexically first: the target, read from the link's own directory, stays in the tree.
        // Links through other links are checked by `finish`, once every link exists.
        let mut depth = rel.components().count() - 1;
        for part in target.components() {
            match part {
                Component::Normal(_) => depth += 1,
                Component::CurDir => {}
                Component::ParentDir if depth > 0 => depth -= 1,
                Component::ParentDir => return refused(format!("link {} points outside the extracted tree", shown(rel))),
                Component::RootDir | Component::Prefix(_) => return refused(format!("link {} has an absolute target", shown(rel))),
            }
        }
        self.parents(rel)?;
        match std::os::unix::fs::symlink(target, self.root.join(rel)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return refused(format!("link {} replaces an entry already extracted", shown(rel)))
            }
            Err(e) => return Err(e.into()),
        }
        self.links.push(rel.to_path_buf());
        Ok(())
    }

    fn make_hard_link(&mut self, rel: &Path, target: &Path) -> Result<(), Error> {
        // The target must be a regular file this archive already wrote (not another archive's,
        // not another hard link), reached through directories only.
        if !self.archive_files.contains(target) {
            return refused(format!("hard link {} does not point to a file extracted before it from the same archive", shown(rel)));
        }
        let mut at = PathBuf::new();
        let parts: Vec<_> = target.components().collect();
        for (i, part) in parts.iter().enumerate() {
            at.push(part);
            let meta = fs::symlink_metadata(self.root.join(&at)).ok();
            let fits = if i + 1 == parts.len() { meta.is_some_and(|m| m.is_file()) } else { meta.is_some_and(|m| m.is_dir()) };
            if !fits {
                return refused(format!("hard link {} does not point to a file extracted before it", shown(rel)));
            }
        }
        self.parents(rel)?;
        match fs::hard_link(self.root.join(target), self.root.join(rel)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => refused(format!("hard link {} replaces an entry already extracted", shown(rel))),
            Err(e) => Err(e.into()),
        }
    }
}

/// What a ZIP entry is, from its Unix mode (or its name, when it has none).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ZipKind {
    Dir,
    File,
    Symlink,
}

/// A ZIP reader's failure: an I/O error as such, anything else a refusal.
fn zip_error(e: zip::result::ZipError) -> Error {
    match e {
        zip::result::ZipError::Io(e) => Error::Io(e),
        other => Error::Refused(format!("archive is not a ZIP archive Stack unpacks: {other}")),
    }
}

/// A ZIP entry's body failing to inflate, or to match its CRC-32 or its declared size, as the
/// reader reports it (`InvalidData`): the archive is corrupt, which is a refusal, not an I/O
/// failure.
fn corrupt(rel: &Path, e: Error) -> Error {
    match e {
        Error::Io(e) if e.kind() == std::io::ErrorKind::InvalidData => Error::Refused(format!("entry {} is corrupt: {e}", shown(rel))),
        other => other,
    }
}

/// An artifact's `include` paths, each relative.
fn includes(unpack: &Unpack) -> Result<Vec<PathBuf>, Error> {
    unpack
        .include
        .iter()
        .map(|i| relative(Path::new(i)).ok_or_else(|| Error::Refused(format!("include path {} is not relative", shown(Path::new(i))))))
        .collect()
}

/// The GNU long-name and long-link records and the PAX extended header read so far for the
/// entry that follows them.
#[derive(Default)]
struct Pending {
    name: Option<Vec<u8>>,
    link: Option<Vec<u8>>,
    pax: Option<Vec<u8>>,
}

impl Pending {
    /// What a metadata entry of `kind` is called, if it is one.
    fn record_kind(kind: tar::EntryType) -> Option<&'static str> {
        if kind.is_gnu_longname() {
            Some("GNU long-name record")
        } else if kind.is_gnu_longlink() {
            Some("GNU long-link record")
        } else if kind.is_pax_local_extensions() {
            Some("PAX extended header")
        } else if kind.is_pax_global_extensions() {
            Some("PAX global header")
        } else {
            None
        }
    }

    fn is_empty(&self) -> bool {
        self.name.is_none() && self.link.is_none() && self.pax.is_none()
    }

    /// Keeps a record for the next entry. A global header is parsed and checked (it may not
    /// set anything that shapes extraction), then dropped.
    fn record(&mut self, kind: tar::EntryType, what: &str, body: Vec<u8>) -> Result<(), Error> {
        let slot = if kind.is_gnu_longname() {
            &mut self.name
        } else if kind.is_gnu_longlink() {
            &mut self.link
        } else if kind.is_pax_local_extensions() {
            pax_records(&body, what)?;
            &mut self.pax
        } else {
            for (key, _) in pax_records(&body, what)? {
                if shapes_extraction(key) {
                    return refused(format!("archive's PAX global header sets {}, which would apply to every entry after it", String::from_utf8_lossy(key)));
                }
            }
            return Ok(());
        };
        if slot.is_some() {
            return refused(format!("archive has two {what}s for one entry"));
        }
        *slot = Some(body);
        Ok(())
    }

    /// The name and link target of the entry with `header` and `size`, after the records before
    /// it, which this consumes.
    fn describe(&mut self, header: &tar::Header, size: u64) -> Result<(PathBuf, Option<PathBuf>), Error> {
        let mut name = self.name.take().map(trim_nul);
        let mut link = self.link.take().map(trim_nul);
        if let Some(pax) = self.pax.take() {
            let mut seen: Vec<&[u8]> = Vec::new();
            for (key, value) in pax_records(&pax, "PAX extended header")? {
                if shapes_extraction(key) {
                    if seen.contains(&key) {
                        return refused(format!("archive's PAX extended header gives {} twice", String::from_utf8_lossy(key)));
                    }
                    seen.push(key);
                }
                let (slot, field) = match key {
                    b"path" => (&mut name, "path"),
                    b"linkpath" => (&mut link, "linkpath"),
                    b"size" => {
                        // The reader runs raw and moves on by the header's size, so a PAX size
                        // that differs would split the archive differently from other readers.
                        if std::str::from_utf8(value).ok().and_then(|v| v.parse::<u64>().ok()) != Some(size) {
                            return refused("archive's PAX size disagrees with its entry header");
                        }
                        continue;
                    }
                    k if k.starts_with(b"GNU.sparse") => return refused("archive has a GNU sparse entry, which a tool archive may not hold"),
                    _ => continue,
                };
                // A GNU record and a PAX record may both name the entry, as some writers do,
                // but only if they agree.
                match slot {
                    Some(given) if given.as_slice() != value => {
                        return refused(format!("archive gives an entry's {field} two different ways (PAX and GNU records)"));
                    }
                    _ => *slot = Some(value.to_vec()),
                }
            }
        }
        let name = name.unwrap_or_else(|| header.path_bytes().into_owned());
        let link = link.or_else(|| header.link_name_bytes().map(|l| l.into_owned())).filter(|l| !l.is_empty());
        let path = |bytes: Vec<u8>| {
            if bytes.contains(&0) {
                return refused(format!("entry {} has a NUL byte in its name", shown(Path::new(OsStr::from_bytes(&bytes)))));
            }
            Ok(PathBuf::from(OsString::from_vec(bytes)))
        };
        Ok((path(name)?, link.map(path).transpose()?))
    }
}

/// Whether a PAX key changes what is extracted or where: `path`, `linkpath`, `size` and the GNU
/// sparse keys. Times, owners, `comment`, character sets and vendor keys (extended attributes,
/// which Stack does not apply) do not.
fn shapes_extraction(key: &[u8]) -> bool {
    matches!(key, b"path" | b"linkpath" | b"size") || key.starts_with(b"GNU.sparse")
}

/// One PAX record: its key and value.
type PaxRecord<'a> = (&'a [u8], &'a [u8]);

/// The `(key, value)` records of a PAX header body, read by their length fields as POSIX defines
/// them: `<length> <key>=<value>\n`, the decimal length counting the whole record, so a value
/// may hold newlines. The whole body must be records; an empty, short, unterminated or
/// keyless record is refused.
fn pax_records<'a>(body: &'a [u8], what: &str) -> Result<Vec<PaxRecord<'a>>, Error> {
    let bad = || Error::Refused(format!("archive has a malformed {what}"));
    // Every header record has at least one record: an empty body is as malformed as an empty
    // record.
    if body.is_empty() {
        return Err(bad());
    }
    let mut records = Vec::new();
    let mut rest = body;
    while !rest.is_empty() {
        let space = rest.iter().position(|b| *b == b' ').ok_or_else(bad)?;
        let digits = &rest[..space];
        if digits.is_empty() || digits.len() > 19 || digits[0] == b'0' || !digits.iter().all(u8::is_ascii_digit) {
            return Err(bad());
        }
        let len: usize = std::str::from_utf8(digits).ok().and_then(|d| d.parse().ok()).ok_or_else(bad)?;
        // At least `<digits> k=\n`.
        if len > rest.len() || len < space + 4 {
            return Err(bad());
        }
        let (record, after) = rest.split_at(len);
        let Some(pair) = record[space + 1..].strip_suffix(b"\n") else { return Err(bad()) };
        let eq = pair.iter().position(|b| *b == b'=').filter(|eq| *eq > 0).ok_or_else(bad)?;
        records.push((&pair[..eq], &pair[eq + 1..]));
        rest = after;
    }
    Ok(records)
}

/// A GNU long-name record's text without the NULs that end it.
fn trim_nul(mut bytes: Vec<u8>) -> Vec<u8> {
    while bytes.last() == Some(&0) {
        bytes.pop();
    }
    bytes
}

/// A reader that fails once more than `left` bytes have come through it, setting `exceeded`.
struct Budget<R> {
    inner: R,
    left: Rc<Cell<u64>>,
    exceeded: Rc<Cell<bool>>,
}

impl<R: Read> Read for Budget<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        match self.left.get().checked_sub(n as u64) {
            Some(left) => {
                self.left.set(left);
                Ok(n)
            }
            None => {
                self.exceeded.set(true);
                Err(std::io::Error::other("archive exceeds its expansion budget"))
            }
        }
    }
}

/// One step of a path being resolved.
enum Step {
    Up,
    Name(OsString),
}

/// `path`'s steps, last first (so the next one is popped off the end). `.` is no step.
fn steps(path: &Path) -> Result<Vec<Step>, Error> {
    let mut out = Vec::new();
    for part in path.components() {
        match part {
            Component::Normal(name) => out.push(Step::Name(name.to_os_string())),
            Component::ParentDir => out.push(Step::Up),
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) => return refused("has an absolute target"),
        }
    }
    out.reverse();
    Ok(out)
}

/// What `rel`, a path in the tree under `root`, leads to with every symbolic link on the way
/// followed, as the kernel would follow them, but one component at a time from `root` and
/// refusing any step that would climb above it, even if a later step would come back in (a link
/// to `../<the tree's own name>/x` resolves inside by the end, through a directory that is not
/// the tree's). Returns the path, relative to `root`, of the file or directory reached.
///
/// The walk is for containment. The path as given must also resolve under the filesystem's own
/// rules, which a component walk cannot see in full: `tool/` or `tool/.` where `tool` is a file,
/// a target written with a trailing slash, the kernel's own link limit.
///
/// The tree must be one nothing else is changing (a staging tree, a sealed entry).
pub(crate) fn resolve(root: &Path, rel: &Path) -> Result<PathBuf, Error> {
    let mut todo = steps(rel)?;
    let mut at = PathBuf::new();
    let mut at_file = false;
    let mut hops = 0;
    while let Some(step) = todo.pop() {
        if at_file {
            return refused("does not resolve inside the extracted tree (it passes through a file)");
        }
        match step {
            Step::Up => {
                if !at.pop() {
                    return refused("resolves outside the extracted tree");
                }
            }
            Step::Name(name) => {
                let next = at.join(&name);
                let meta = match fs::symlink_metadata(root.join(&next)) {
                    Ok(meta) => meta,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        return refused("does not resolve inside the extracted tree");
                    }
                    Err(e) => return Err(e.into()),
                };
                if meta.file_type().is_symlink() {
                    hops += 1;
                    if hops > MAX_HOPS {
                        return refused(format!("does not resolve inside the extracted tree (more than {MAX_HOPS} links)"));
                    }
                    todo.extend(steps(&fs::read_link(root.join(&next))?)?);
                } else {
                    at_file = !meta.is_dir();
                    at = next;
                }
            }
        }
    }
    // The walk above reads paths by their components, which drop a trailing `/` or `/.`; the
    // kernel reads those as "must be a directory". So the path, exactly as given (and every link
    // target on the way, exactly as written), must also resolve as the filesystem resolves it.
    if let Err(e) = fs::metadata(root.join(rel)) {
        return match e.kind() {
            std::io::ErrorKind::PermissionDenied => Err(e.into()),
            _ => refused(format!("does not resolve inside the extracted tree as the filesystem reads it ({e})")),
        };
    }
    Ok(at)
}

/// `path` without `.` components, if it is relative and has no `..`; `None` otherwise. An empty
/// result (the archive's own root, `./`) is returned as an empty path.
fn relative(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::Normal(name) => out.push(name),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

/// `rel` without its first `strip` components, or `None` when nothing would be left.
fn stripped(rel: &Path, strip: usize) -> Option<PathBuf> {
    let out: PathBuf = rel.components().skip(strip).collect();
    (!out.as_os_str().is_empty()).then_some(out)
}

/// `fsync`, not `F_FULLFSYNC`: the store flushes the drive's cache once, at its receipt.
pub(crate) fn flush(file: &fs::File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: a valid open descriptor.
    if unsafe { libc::fsync(file.as_raw_fd()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
