//! A local, indexed physical copy for repeated restores to non-cloning filesystems.
//! Only one payload and its index survive publication. As with tree snapshots,
//! integrity covers the index and file metadata, not a per-restore hash of all data.
//! Never interpret an index entry as a path. All opens are relative to held parents.

use super::{
    datadirs, manifest, open_generation, remove_tree, Copied, Generation, Meta, RUN_FILES,
};
use crate::error::{io_error, shown_archive_display, Result, StackError};
use crate::hash::sha256_hex;
use indexmap::IndexMap;
use rustix::fs::{self as sys, Mode, OFlags, SeekFrom};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::ffi::CString;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

pub(super) const FORMAT: u32 = 2;
const MAX_INDEX: usize = 32 << 20;
const MAX_DEPTH: usize = 128;
const BUFFER: usize = 256 << 10;

#[derive(Serialize, Deserialize)]
struct Index {
    identity: Identity,
    services: IndexMap<String, Tree>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Identity {
    device: u64,
    inode: u64,
    size: u64,
    changed: (i64, i64),
    modified: (i64, i64),
}

#[derive(Serialize, Deserialize)]
struct Tree {
    mode: u32,
    start: u64,
    entries: Vec<Entry>,
}

// A depth-first listing. Depth zero means a direct child of the service root.
// The payload concatenates all data ranges in this order, without padding.
#[derive(Serialize, Deserialize)]
struct Entry {
    depth: usize,
    #[serde(with = "manifest::path")]
    name: Vec<u8>,
    mode: u32,
    size: Option<u64>,
    ranges: Vec<(u64, u64)>,
}

fn validate_mode(mode: u32, directory: bool) -> io::Result<()> {
    let allowed = if directory { 0o3777 } else { 0o777 };
    if mode > allowed {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "unsupported special mode in packed snapshot",
        ));
    }
    Ok(())
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid packed snapshot")
}

fn identity(file: &File) -> io::Result<Identity> {
    let m = file.metadata()?;
    if !m.is_file() || m.mode() & 0o7777 != 0o400 || m.nlink() != 1 {
        return Err(invalid());
    }
    Ok(Identity {
        device: m.dev(),
        inode: m.ino(),
        size: m.len(),
        changed: (m.ctime(), m.ctime_nsec()),
        modified: (m.mtime(), m.mtime_nsec()),
    })
}

impl Index {
    fn validate(&self, meta: &Meta) -> io::Result<()> {
        let mut bytes = 0u64;
        if self.services.is_empty() || !self.services.keys().eq(meta.services.keys()) {
            return Err(invalid());
        }
        for (name, tree) in &self.services {
            validate_mode(tree.mode, true)?;
            if tree.start != bytes {
                return Err(invalid());
            }
            let mut names = vec![HashSet::new()];
            let mut logical = 0u64;
            let mut files = 0u64;
            for e in &tree.entries {
                validate_mode(e.mode, e.size.is_none())?;
                let n = e.name.as_slice();
                if e.depth >= names.len()
                    || e.depth > MAX_DEPTH
                    || matches!(n, b"" | b"." | b"..")
                    || n.contains(&b'/')
                    || n.contains(&0)
                    || (e.depth == 0 && RUN_FILES.iter().any(|excluded| excluded.as_bytes() == n))
                {
                    return Err(invalid());
                }
                names.truncate(e.depth + 1);
                if !names[e.depth].insert(n) {
                    return Err(invalid());
                }
                if let Some(size) = e.size {
                    if size > i64::MAX as u64 {
                        return Err(invalid());
                    }
                    files += 1;
                    logical = logical.checked_add(size).ok_or_else(invalid)?;
                    let mut end = 0;
                    for &(at, len) in &e.ranges {
                        if at < end || at > size || len == 0 || len > size - at {
                            return Err(invalid());
                        }
                        end = at + len;
                        bytes = bytes.checked_add(len).ok_or_else(invalid)?;
                    }
                } else {
                    if !e.ranges.is_empty() {
                        return Err(invalid());
                    }
                    names.push(HashSet::new());
                }
            }
            let service = &meta.services[name];
            if files != service.files || logical != service.bytes {
                return Err(invalid());
            }
        }
        if self.identity.size != bytes {
            return Err(invalid());
        }
        Ok(())
    }
}

struct Writer {
    file: File,
    buffer: Vec<u8>,
    written: u64,
}

impl Writer {
    // Never read a large sparse file one zero at a time. On filesystems that
    // don't expose extents the same zero-block filter works on sequential input.
    fn ranges(&mut self, file: &File, size: u64) -> io::Result<Vec<(u64, u64)>> {
        let mut ranges: Vec<(u64, u64)> = Vec::new();
        let mut pos = 0;
        while pos < size {
            let end = match sys::seek(file, SeekFrom::Data(pos)) {
                Ok(start) if start >= pos && start < size => {
                    pos = start;
                    match sys::seek(file, SeekFrom::Hole(start)) {
                        Ok(end) if end > start && end <= size => end,
                        Ok(_) => return Err(invalid()),
                        Err(_) => size,
                    }
                }
                Ok(_) => return Err(invalid()),
                Err(rustix::io::Errno::NXIO) => break,
                Err(_) => size,
            };
            while pos < end {
                let len = (end - pos).min(BUFFER as u64) as usize;
                file.read_exact_at(&mut self.buffer[..len], pos)?;
                for block in self.buffer[..len].chunks(4096) {
                    let n = block.len() as u64;
                    if block.iter().any(|&b| b != 0) {
                        if let Some(range) = ranges.last_mut().filter(|r| r.0 + r.1 == pos) {
                            range.1 += n;
                        } else {
                            ranges.push((pos, n));
                        }
                        self.file.write_all(block)?;
                        self.written += n;
                    }
                    pos += n;
                }
            }
        }
        if file.metadata()?.len() != size {
            return Err(invalid());
        }
        Ok(ranges)
    }

    fn walk(&mut self, dir: &OwnedFd, depth: usize, entries: &mut Vec<Entry>) -> io::Result<()> {
        if depth > MAX_DEPTH {
            return Err(invalid());
        }
        for child in sys::Dir::read_from(dir)? {
            let child = child?;
            let item = child.file_name();
            if matches!(item.to_bytes(), b"." | b"..") {
                continue;
            }
            let name = item.to_bytes().to_vec();
            let st = sys::statat(dir, item, sys::AtFlags::SYMLINK_NOFOLLOW)?;
            let mode = (st.st_mode & 0o7777) as _;
            if sys::FileType::from_raw_mode(st.st_mode) == sys::FileType::Directory {
                let sub = manifest::with_boundary(|b| datadirs::open_child_dir(dir, item, b))?;
                entries.push(Entry {
                    name,
                    depth,
                    mode,
                    size: None,
                    ranges: Vec::new(),
                });
                self.walk(&sub, depth + 1, entries)?;
            } else {
                let file = manifest::with_boundary(|b| datadirs::open_regular(dir, item, b))?;
                let size = file.metadata()?.len();
                let ranges = self.ranges(&file, size)?;
                entries.push(Entry {
                    name,
                    depth,
                    mode,
                    size: Some(size),
                    ranges,
                });
            }
        }
        Ok(())
    }
}

// Transform only a verified private staging tree. A failed conversion is never
// published, even on --force. Use the usual mount-aware discard for the tree.
pub(super) fn seal(dir: &Path, meta: &mut Meta) -> Result<()> {
    let build = || -> io::Result<Vec<u8>> {
        let held = open_generation(dir)?.into();
        let data = manifest::with_boundary(|b| datadirs::open_child_dir(&held, c"data", b))?;
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(dir.join("image"))?;
        let mut writer = Writer {
            file,
            buffer: vec![0; BUFFER],
            written: 0,
        };
        let mut services = IndexMap::new();
        for name in meta.services.keys() {
            let child = CString::new(name.as_bytes())?;
            let root = manifest::with_boundary(|b| datadirs::open_child_dir(&data, &child, b))?;
            let mut tree = Tree {
                mode: File::from(root.try_clone()?).metadata()?.mode() & 0o7777,
                start: writer.written,
                entries: Vec::new(),
            };
            writer.walk(&root, 0, &mut tree.entries)?;
            services.insert(name.clone(), tree);
        }
        writer.file.set_permissions(Permissions::from_mode(0o400))?;
        writer.file.sync_all()?;
        let index = Index {
            services,
            identity: identity(&writer.file)?,
        };
        index.validate(meta)?;
        let encoded = serde_json::to_vec(&index)?;
        if encoded.len() > MAX_INDEX {
            return Err(io::Error::other("packed snapshot index exceeds 32 MiB"));
        }
        Ok(encoded)
    };
    let bytes = build().map_err(|e| match e.kind() {
        io::ErrorKind::Unsupported => StackError::new("snapshot_unsupported", e.to_string()),
        _ => io_error(dir.display(), e),
    })?;
    let path = dir.join("manifest.json");
    fs::remove_file(&path).map_err(|e| io_error(path.display(), e))?;
    let mut index = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| io_error(path.display(), e))?;
    index
        .write_all(&bytes)
        .and_then(|()| index.sync_all())
        .map_err(|e| io_error(path.display(), e))?;
    remove_tree(&dir.join("data"));
    if !matches!(fs::symlink_metadata(dir.join("data")), Err(e) if e.kind() == io::ErrorKind::NotFound)
    {
        return Err(StackError::new(
            "snapshot_failed",
            "could not remove the staging copy after packing",
        ));
    }
    meta.format = FORMAT;
    meta.manifest_digest = Some(format!("sha256:{}", sha256_hex(&bytes)));
    // Validate the names that will be published, not just the open writer.
    let root = open_generation(dir).map_err(bad_image)?.into();
    Image::read(&root, meta).map(drop)
}

pub(super) struct Image {
    root: OwnedFd,
    payload: File,
    index: Index,
}

fn bad_image(err: io::Error) -> StackError {
    StackError::new(
        "snapshot_invalid",
        format!(
            "cannot verify packed snapshot: {}",
            shown_archive_display(&err)
        ),
    )
}

impl Image {
    pub(super) fn open(generation: &Generation) -> Result<Self> {
        Self::read(&generation.held, &generation.meta)
    }

    fn read(root: &OwnedFd, meta: &Meta) -> Result<Self> {
        let mut bytes = Vec::new();
        manifest::with_boundary(|b| datadirs::open_regular(root, c"manifest.json", b))
            .and_then(|f| f.take(MAX_INDEX as u64 + 1).read_to_end(&mut bytes))
            .map_err(bad_image)?;
        if bytes.len() > MAX_INDEX
            || meta.manifest_digest.as_deref() != Some(&format!("sha256:{}", sha256_hex(&bytes)))
        {
            return Err(bad_image(invalid()));
        }
        let index: Index = serde_json::from_slice(&bytes).map_err(|e| bad_image(e.into()))?;
        index.validate(meta).map_err(bad_image)?;
        let payload = manifest::with_boundary(|b| datadirs::open_regular(root, c"image", b))
            .map_err(bad_image)?;
        if identity(&payload).map_err(bad_image)? != index.identity {
            return Err(bad_image(invalid()));
        }
        Ok(Self {
            root: root.try_clone().map_err(bad_image)?,
            payload,
            index,
        })
    }

    pub(super) fn check(&self) -> Result<()> {
        let current = manifest::with_boundary(|b| datadirs::open_regular(&self.root, c"image", b))
            .map_err(bad_image)?;
        if identity(&current).map_err(bad_image)? != self.index.identity
            || identity(&self.payload).map_err(bad_image)? != self.index.identity
        {
            return Err(bad_image(invalid()));
        }
        Ok(())
    }

    pub(super) fn restore(&self, service: &str, to: &Path) -> Result<(Copied, [u64; 2])> {
        let tree = self
            .index
            .services
            .get(service)
            .ok_or_else(|| bad_image(invalid()))?;
        let failed = |e| io_error(to.display(), e);
        DirBuilder::new().mode(0o700).create(to).map_err(failed)?;
        let root = open_generation(to).map_err(failed)?;
        let meta = root.metadata().map_err(failed)?;
        let id = [meta.dev(), meta.ino()];
        let result = (|| {
            let extracted = root
                .try_clone()
                .and_then(|fd| self.extract(tree, fd.into()));
            // A truncated or substituted source is invalid even if a read failed.
            self.check()?;
            let bytes = extracted.map_err(failed)?;
            if super::dir_at(to) != Some(id) {
                return Err(StackError::new(
                    "snapshot_failed",
                    format!("the copy at {} was replaced", to.display()),
                ));
            }
            Ok((Copied { how: "copy", bytes }, id))
        })();
        result.inspect_err(|_| super::discard(to, id))
    }

    fn extract(&self, tree: &Tree, root: OwnedFd) -> io::Result<u64> {
        let mut dirs = vec![(root, tree.mode)];
        let mut buf = vec![0; BUFFER];
        let mut offset = tree.start;
        let mut logical = 0;
        for entry in &tree.entries {
            finish(&mut dirs, entry.depth + 1)?;
            let parent = &dirs[entry.depth].0;
            let name = CString::new(entry.name.as_slice())?;
            if let Some(size) = entry.size {
                let flags = OFlags::WRONLY
                    | OFlags::CREATE
                    | OFlags::EXCL
                    | OFlags::NOFOLLOW
                    | OFlags::CLOEXEC;
                let file = File::from(sys::openat(
                    parent,
                    name.as_c_str(),
                    flags,
                    Mode::from_raw_mode((entry.mode & 0o700) as _),
                )?);
                let mut end = 0;
                for &(start, len) in &entry.ranges {
                    end = start;
                    while end < start + len {
                        let n = (start + len - end).min(BUFFER as u64) as usize;
                        self.payload.read_exact_at(&mut buf[..n], offset)?;
                        file.write_all_at(&buf[..n], end)?;
                        end += n as u64;
                        offset += n as u64;
                    }
                }
                if end < size {
                    file.set_len(size)?;
                }
                if file.metadata()?.mode() & 0o7777 != entry.mode {
                    file.set_permissions(Permissions::from_mode(entry.mode))?;
                }
                logical += size;
            } else {
                sys::mkdirat(parent, name.as_c_str(), Mode::from_raw_mode(0o700))?;
                let child =
                    manifest::with_boundary(|b| datadirs::open_child_dir(parent, &name, b))?;
                dirs.push((child, entry.mode));
            }
        }
        finish(&mut dirs, 0)?;
        Ok(logical)
    }
}

// Finalize a directory only after its last child. An archive with many sibling
// directories needs only one open descriptor per level.
fn finish(dirs: &mut Vec<(OwnedFd, u32)>, keep: usize) -> io::Result<()> {
    while dirs.len() > keep {
        let (dir, mode) = dirs.pop().unwrap();
        File::from(dir).set_permissions(Permissions::from_mode(mode))?;
    }
    Ok(())
}
