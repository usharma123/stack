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
//!   symbolic links that are absolute, climb out lexically or, once everything is unpacked,
//!   resolve outside the tree or nowhere ([`Extractor::finish`]), anything written through a
//!   link or onto an existing entry, devices, FIFOs, sparse and other special entries, and more
//!   entries or bytes than [`Limits`] allows.
//! - **Shaped:** `strip` leading components are removed from every name (and hard-link target),
//!   entries left with nothing are skipped, and with an `include` list only entries under one
//!   of its paths (after `strip`) are kept.
//!
//! Several archives may be unpacked into one tree (a toolchain's components); links are checked
//! once all are in, when [`Extractor::finish`] is called.

use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

/// How an artifact is packed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize)]
pub enum Format {
    /// A gzip-compressed tar archive.
    #[serde(rename = "tar.gz")]
    TarGz,
    /// A single executable, stored as it is.
    #[serde(rename = "bin")]
    Bin,
}

impl Format {
    /// The name stack.lock records (`tar.gz`, `bin`).
    pub fn as_str(self) -> &'static str {
        match self {
            Format::TarGz => "tar.gz",
            Format::Bin => "bin",
        }
    }

    pub fn parse(name: &str) -> Option<Format> {
        match name {
            "tar.gz" => Some(Format::TarGz),
            "bin" => Some(Format::Bin),
            _ => None,
        }
    }
}

/// Bounds on what one [`Extractor`] unpacks, across every archive added to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Archive entries read, skipped ones included.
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

/// How to unpack one artifact.
#[derive(Debug, Clone, Copy)]
pub struct Unpack<'a> {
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
pub enum Error {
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
pub struct Summary {
    pub entries: u64,
    pub bytes: u64,
}

/// Unpacks artifacts into `root`, which the caller created empty and no one else writes.
pub struct Extractor {
    root: PathBuf,
    limits: Limits,
    done: Summary,
    /// Directories under `root` this extractor created or found to be directories (not links).
    /// Nothing else writes the tree, so they stay directories.
    dirs: HashSet<PathBuf>,
    /// Every symbolic link created, relative to `root`, for [`Extractor::finish`].
    links: Vec<PathBuf>,
}

impl Extractor {
    pub fn new(root: &Path, limits: Limits) -> Self {
        Extractor { root: root.to_path_buf(), limits, done: Summary::default(), dirs: HashSet::new(), links: Vec::new() }
    }

    /// Unpacks one artifact read from `src`.
    pub fn add(&mut self, src: impl Read, unpack: &Unpack) -> Result<(), Error> {
        match unpack.format {
            Format::TarGz => self.add_tar(flate2::read::GzDecoder::new(src), unpack),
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
    /// through any other links, to an entry inside the tree. Returns what was unpacked.
    pub fn finish(self) -> Result<Summary, Error> {
        let root = self.root.canonicalize()?;
        for link in &self.links {
            match self.root.join(link).canonicalize() {
                Ok(target) if target.starts_with(&root) => {}
                Ok(_) => return refused(format!("link {} resolves outside the extracted tree", shown(link))),
                Err(_) => return refused(format!("link {} does not resolve inside the extracted tree", shown(link))),
            }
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
        for entry in archive.entries()? {
            let mut entry = entry?;
            self.count_entry()?;
            let kind = entry.header().entry_type();
            if matches!(kind, tar::EntryType::XGlobalHeader | tar::EntryType::XHeader | tar::EntryType::GNULongName | tar::EntryType::GNULongLink) {
                continue;
            }
            let name = entry.path()?.into_owned();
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
                    let size = entry.header().size()?;
                    self.write_file(&rel, &mut entry, executable, Some(size))?;
                }
                tar::EntryType::Symlink => {
                    let target = entry.link_name()?.ok_or_else(|| Error::Refused(format!("link {} has no target", shown(&rel))))?.into_owned();
                    self.make_symlink(&rel, &target)?;
                }
                tar::EntryType::Link => {
                    let target = entry.link_name()?.ok_or_else(|| Error::Refused(format!("hard link {} has no target", shown(&rel))))?.into_owned();
                    let target = relative(&target)
                        .and_then(|t| stripped(&t, unpack.strip))
                        .filter(|t| include.is_empty() || include.iter().any(|i| t.starts_with(i)))
                        .ok_or_else(|| Error::Refused(format!("hard link {} points outside the extracted tree", shown(&rel))))?;
                    self.make_hard_link(&rel, &target)?;
                }
                other => return refused(format!("entry {} is a {other:?} entry, which a tool archive may not hold", shown(&rel))),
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
