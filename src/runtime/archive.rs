//! The tool-profile extractor: unpacks verified tool archives (`.tar.gz`) and raw executables
//! into a directory Stack owns, for the store and for `stack setup`.
//!
//! A toolchain needs what bundle extraction refuses on purpose (`oci.rs` takes no links at all),
//! so this is a separate extractor with its own rules:
//!
//! - **Kept:** regular files with their executable bits (as `0o755`, else `0o644`; set-id and
//!   sticky bits dropped), directories, symbolic links that resolve inside the tree, and hard
//!   links to a file already extracted into it.
//! - **Refused:** absolute paths and `..` components (in entry names and hard-link targets),
//!   hard links to an entry that comes later in the archive (a forward hard link: writers put
//!   the file first, and accepting one would mean holding the link until its target appears),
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
//! Several archives may be unpacked into one tree (a toolchain's components); links are checked
//! once all are in, when [`Extractor::finish`] is called.

use std::cell::Cell;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{Read, Write};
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

/// How an artifact is packed. More formats come (ZIP for Windows toolchains), so match on it
/// with that in mind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) enum Format {
    /// A gzip-compressed tar archive.
    #[serde(rename = "tar.gz")]
    TarGz,
    /// A single executable, stored as it is.
    #[serde(rename = "bin")]
    Bin,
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
        }
    }

    /// Unpacks one artifact read from `src`.
    pub(crate) fn add(&mut self, src: impl Read, unpack: &Unpack) -> Result<(), Error> {
        match unpack.format {
            Format::TarGz => {
                let stream = Budget { inner: flate2::read::GzDecoder::new(src), left: self.expanded.clone(), exceeded: self.exceeded.clone() };
                match self.add_tar(stream, unpack) {
                    // Whatever failed reading past the budget failed because of it.
                    Err(Error::Io(_)) if self.exceeded.get() => {
                        refused(format!("archive expands to more than {} bytes", self.limits.expanded()))
                    }
                    other => other,
                }
            }
            Format::Bin => {
                if unpack.strip != 0 || !unpack.include.is_empty() {
                    return refused("a raw executable takes no strip or include");
                }
                let name = unpack.name.unwrap_or_default();
                let rel = relative(Path::new(name)).filter(|r| r.components().count() == 1).ok_or_else(|| {
                    Error::Refused(format!("{} is not a file name for a raw executable", shown(Path::new(name))))
                })?;
                self.count_entry()?;
                self.write_file(&rel, src, true, None)
            }
        }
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
        let include = unpack
            .include
            .iter()
            .map(|i| relative(Path::new(i)).ok_or_else(|| Error::Refused(format!("include path {} is not relative", shown(Path::new(i))))))
            .collect::<Result<Vec<_>, _>>()?;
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
    /// its bytes against the limit, and flushes it.
    fn write_file(&mut self, rel: &Path, mut src: impl Read, executable: bool, announced: Option<u64>) -> Result<(), Error> {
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
        Ok(())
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
        // The target must be a file already in the tree, reached through directories only.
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
