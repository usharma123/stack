//! Names: SHA-256 over bytes, over canonical JSON and over file trees.

use crate::error::{io_error, Result, StackError};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn sha256(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// HMAC-SHA-256.
pub fn hmac(key: &[u8; 32], message: &[u8]) -> String {
    let pad = |byte: u8| std::array::from_fn::<u8, 64, _>(|i| key.get(i).unwrap_or(&0) ^ byte);
    let inner = Sha256::new().chain_update(pad(0x36)).chain_update(message).finalize();
    hex(&Sha256::new().chain_update(pad(0x5c)).chain_update(inner).finalize())
}

/// Canonical JSON: UTF-8, keys in byte order, no spaces, and no number but 64-bit integers.
/// Decimals are written as strings, so that every language writes the same bytes.
pub fn canon(value: &impl Serialize) -> Result<Vec<u8>> {
    fn integers_only(value: &Value) -> bool {
        match value {
            Value::Number(n) => n.is_i64(),
            Value::Array(items) => items.iter().all(integers_only),
            Value::Object(fields) => fields.values().all(integers_only),
            _ => true,
        }
    }
    let value = serde_json::to_value(value).map_err(|e| StackError::new("not_canonical", e.to_string()))?;
    if !integers_only(&value) {
        return Err(StackError::new("not_canonical", "a stored record holds a number that is not a 64-bit integer")
            .hint("write a decimal as a string, such as \"0.7\""));
    }
    Ok(serde_json::to_vec(&value).expect("a JSON value serializes"))
}

/// The name of a record: SHA-256 of its canonical JSON.
pub fn digest(value: &impl Serialize) -> Result<String> {
    Ok(sha256(&canon(value)?))
}

/// One file of an artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub path: String,
    pub sha256: String,
    pub size: u64,
    pub exec: bool,
}

/// Every file under `root`, in byte order of its path, links followed. `root` may be one file.
pub fn tree(root: &Path) -> Result<Vec<Entry>> {
    fn walk(path: &Path, name: String, out: &mut Vec<Entry>) -> Result<()> {
        let io = |e: io::Error| io_error(path.display(), e);
        let meta = fs::metadata(path).map_err(io)?;
        if meta.is_file() {
            let (size, sha256) = sha256_file(path).map_err(io)?;
            out.push(Entry { path: name, sha256, size, exec: meta.permissions().mode() & 0o111 != 0 });
        } else if !meta.is_dir() || fs::symlink_metadata(path).map_err(io)?.is_symlink() {
            return Err(StackError::new(
                "artifact_invalid",
                format!("{} is neither a file nor a plain directory", path.display()),
            ));
        } else {
            for entry in fs::read_dir(path).map_err(io)? {
                let entry = entry.map_err(io)?;
                let file = entry.file_name().into_string().map_err(|_| {
                    StackError::new("artifact_invalid", format!("{} is not UTF-8", entry.path().display()))
                })?;
                walk(&entry.path(), if name.is_empty() { file } else { format!("{name}/{file}") }, out)?;
            }
        }
        Ok(())
    }
    let root = root.canonicalize().map_err(|e| io_error(root.display(), e))?;
    let name = if root.is_file() {
        root.file_name().and_then(|n| n.to_str()).unwrap_or("file").to_string()
    } else {
        String::new()
    };
    let mut out = Vec::new();
    walk(&root, name, &mut out)?;
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

/// The name of an artifact with these files.
pub fn tree_digest(files: &[Entry]) -> String {
    digest(&json!({ "v": 1, "files": files })).expect("a file list is canonical")
}

fn sha256_file(path: &Path) -> io::Result<(u64, String)> {
    let (mut file, mut hasher, mut size) = (File::open(path)?, Sha256::new(), 0);
    let mut buf = vec![0; 1 << 20];
    loop {
        match file.read(&mut buf)? {
            0 => return Ok((size, hex(&hasher.finalize()))),
            n => {
                hasher.update(&buf[..n]);
                size += n as u64;
            }
        }
    }
}

/// Whether `text` has the form of the name of a record or artifact.
pub fn is_name(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tree_is_named_by_paths_bytes_and_mode_alone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("a");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub/x"), "abc").unwrap();
        fs::write(dir.path().join("elsewhere"), "abc").unwrap();
        std::os::unix::fs::symlink("../elsewhere", root.join("link")).unwrap();
        let files = tree(&root).unwrap();
        let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(
            files.iter().map(|f| (f.path.as_str(), f.sha256.as_str(), f.size, f.exec)).collect::<Vec<_>>(),
            [("link", abc, 3, false), ("sub/x", abc, 3, false)]
        );
        let before = tree_digest(&files);
        fs::set_permissions(root.join("sub/x"), fs::Permissions::from_mode(0o755)).unwrap();
        assert_ne!(before, tree_digest(&tree(&root).unwrap()));
        assert_eq!(tree(&root.join("sub/x")).unwrap()[0].path, "x");
        std::os::unix::fs::symlink(".", root.join("loop")).unwrap();
        assert_eq!(tree(&root).unwrap_err().code, "artifact_invalid");
    }

    #[test]
    fn a_record_with_a_decimal_has_no_name() {
        assert_eq!(digest(&json!({ "t": 0.7 })).unwrap_err().code, "not_canonical");
        assert_eq!(digest(&json!({ "t": u64::MAX })).unwrap_err().code, "not_canonical");
    }
}
