//! A compact index of the stored copy. Only the index itself is hashed. Paths read
//! from the index are comparison keys, never names to open on the filesystem.

use super::{datadirs, mounted_in, Generation, Tally};
use crate::datadirs::imp_boundary::{Boundary, Kernel};
use crate::error::{io_error, shown_archive_display, shown_archive_text, Result, StackError};
use crate::hash::{hex, sha256_hex};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Only an absent field opts out of verification. A present null or other
/// non-string value is damaged metadata, even for a format-1 snapshot.
pub(super) fn deserialize_digest<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Option<String>, D::Error> {
    String::deserialize(d).map(Some)
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    services: IndexMap<String, Vec<Entry>>,
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    File,
    Directory,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    #[serde(with = "path")]
    path: Vec<u8>,
    kind: Kind,
    size: u64,
    mode: libc::mode_t,
    mtime: i64,
    mtime_nsec: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
}

// A UTF-8 string or {"hex":"..."}. No literal file name can be mistaken for
// the encoding of a different one, even one named "hex:ff".
pub(super) mod path {
    use serde::{de::Error, Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Name {
        Text(String),
        Raw { hex: String },
    }

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        match std::str::from_utf8(bytes) {
            Ok(text) => s.serialize_str(text),
            Err(_) => serde_json::json!({ "hex": super::hex(bytes) }).serialize(s),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        match Name::deserialize(d)? {
            Name::Text(text) => Ok(text.into_bytes()),
            Name::Raw { hex } => (0..hex.len())
                .step_by(2)
                .map(|i| {
                    hex.get(i..i + 2).and_then(|pair| u8::from_str_radix(pair, 16).ok()).ok_or_else(|| D::Error::custom("invalid hex path"))
                })
                .collect(),
        }
    }
}

pub(super) fn with_boundary<T>(f: impl FnOnce(&dyn Boundary) -> T) -> T {
    #[cfg(test)]
    if let Some(boundary) = super::BOUNDARY.with(|b| b.borrow().clone()) {
        return f(&*boundary);
    }
    f(&Kernel)
}

/// Walk the generation's data exactly once. The service root itself is "." so
/// a chmod of the directory Postgres will open is covered too.
fn scan<'a>(dir: &Path, held: OwnedFd, services: impl Iterator<Item = &'a String>, code: &'static str) -> Result<Manifest> {
    let mut manifest = Manifest { services: services.map(|s| (s.clone(), Vec::new())).collect() };
    let mut record = |at: &Path, st: &libc::stat| {
        let mut parts = at.strip_prefix("data").expect("walk below data").iter();
        let Some(service) = parts.next() else { return Ok(()) };
        let entries = service
            .to_str()
            .and_then(|s| manifest.services.get_mut(s))
            .ok_or_else(|| io::Error::other(format!("unexpected service {}", service.display())))?;
        let relative = parts.as_path().as_os_str().as_bytes();
        let kind = match st.st_mode & libc::S_IFMT {
            libc::S_IFDIR => Kind::Directory,
            libc::S_IFREG if !relative.is_empty() => Kind::File,
            _ => return Err(io::Error::other(format!("{} is not a regular file or directory in a service", at.display()))),
        };
        entries.push(Entry {
            path: if relative.is_empty() { b"." } else { relative }.to_vec(),
            kind,
            size: st.st_size as u64,
            mode: st.st_mode & 0o7777,
            mtime: st.st_mtime,
            mtime_nsec: st.st_mtime_nsec as u32,
            sha256: None,
        });
        Ok(())
    };
    let nested = with_boundary(|boundary| datadirs::inspect_below(held, dir, Path::new("data"), boundary, Some(&mut record)))
        .map_err(|e| StackError::new(code, format!("cannot check snapshot data: {}", shown_archive_display(&e))))?;
    if let Some(n) = nested {
        return Err(mounted_in(dir, &n));
    }
    for (service, entries) in &mut manifest.services {
        if entries.is_empty() {
            return Err(StackError::new(code, format!("snapshot data for '{}' is missing", shown_archive_text(service))));
        }
        entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    }
    Ok(manifest)
}

/// Write the exact bytes whose digest goes in meta.json. Staging is private to
/// this save and is not published until meta.json has been written last.
pub(super) fn save(dir: &Path, services: &[String]) -> Result<(String, IndexMap<String, Tally>)> {
    let held = super::open_generation(dir).map_err(|e| io_error(dir.display(), e))?;
    let manifest = scan(dir, held.into(), services.iter(), "snapshot_failed")?;
    let mut tallies = IndexMap::new();
    for (service, entries) in &manifest.services {
        let mut tally = Tally::default();
        for entry in entries.iter().filter(|e| e.kind == Kind::File) {
            tally.files += 1;
            tally.bytes += entry.size;
        }
        tallies.insert(service.clone(), tally);
    }
    let path = dir.join("manifest.json");
    let bytes = serde_json::to_vec(&manifest).expect("snapshot metadata serializes");
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .and_then(|mut f| f.write_all(&bytes))
        .map_err(|e| io_error(path.display(), e))?;
    Ok((format!("sha256:{}", sha256_hex(&bytes)), tallies))
}

/// Check the generation held under the store lock, including services that
/// already have data and would be skipped by up.
pub(super) fn verify(generation: &Generation) -> Result<()> {
    let meta = &generation.meta;
    let Some(digest) = &meta.manifest_digest else { return Ok(()) };
    let invalid = |why: String| StackError::new("snapshot_invalid", format!("snapshot '{}': {why}", meta.name));
    let mut bytes = Vec::new();
    with_boundary(|boundary| datadirs::open_regular(&generation.held, c"manifest.json", boundary))
        .and_then(|mut file| file.read_to_end(&mut bytes))
        .map_err(|e| invalid(format!("cannot read manifest.json: {}", shown_archive_display(&e))))?;
    if format!("sha256:{}", sha256_hex(&bytes)) != *digest {
        return Err(invalid("manifest.json digest does not match meta.json".into()));
    }
    let saved: Manifest =
        serde_json::from_slice(&bytes).map_err(|e| invalid(format!("invalid manifest.json: {}", shown_archive_display(&e))))?;
    drop(bytes);
    if saved.services.len() != meta.services.len() || !meta.services.keys().all(|s| saved.services.contains_key(s)) {
        return Err(invalid("manifest.json and meta.json name different services".into()));
    }
    let held = generation.held.try_clone().map_err(|e| invalid(e.to_string()))?;
    let current = scan(&generation.dir, held, meta.services.keys(), "snapshot_invalid")?;
    for (service, expected) in &saved.services {
        if let Some(why) = differences(expected, &current.services[service]) {
            return Err(invalid(format!("{}: {why}", shown_archive_text(service))));
        }
    }
    Ok(())
}

impl Entry {
    fn shown(&self) -> String {
        match std::str::from_utf8(&self.path) {
            Ok(text) => shown_archive_text(text),
            Err(_) => format!("hex:{}", shown_archive_text(&hex(&self.path))),
        }
    }

    fn change(&self, now: &Self) -> Option<String> {
        if self.kind != now.kind {
            Some("kind changed".into())
        } else if self.size != now.size {
            Some(format!("size changed ({} -> {})", self.size, now.size))
        } else if self.mode != now.mode {
            Some(format!("mode changed ({:04o} -> {:04o})", self.mode, now.mode))
        } else if (self.mtime, self.mtime_nsec) != (now.mtime, now.mtime_nsec) {
            Some("mtime changed".into())
        } else {
            None
        }
    }
}

/// Merge the two raw-byte-sorted lists. Report a few examples, regardless of
/// how many entries were changed by one edit to the store.
fn differences(mut expected: &[Entry], mut current: &[Entry]) -> Option<String> {
    let mut examples = Vec::new();
    let mut count = 0;
    while !expected.is_empty() || !current.is_empty() {
        let (entry, change) = match (expected.first(), current.first()) {
            (Some(a), Some(b)) if a.path == b.path => {
                expected = &expected[1..];
                current = &current[1..];
                let Some(change) = a.change(b) else { continue };
                (a, change)
            }
            (Some(a), b) if b.is_none_or(|b| a.path < b.path) => {
                expected = &expected[1..];
                (a, "missing".into())
            }
            (_, Some(b)) => {
                current = &current[1..];
                (b, "extra".into())
            }
            _ => unreachable!(),
        };
        count += 1;
        if examples.len() < 3 {
            examples.push(format!("{} {change}", entry.shown()));
        }
    }
    if count > examples.len() {
        examples.push(format!("{} more", count - examples.len()));
    }
    (count != 0).then(|| examples.join(", "))
}
