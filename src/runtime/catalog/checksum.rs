//! Upstream checksum files, read strictly: the line for exactly one file name, with exactly one
//! SHA-256 for it.
//!
//! Lines are `sha256sum`'s, read at fixed positions: the digest, then exactly two characters,
//! `  ` (text mode) or ` *` (binary mode), then the file name up to the line ending (`\n` or
//! `\r\n`), compared byte for byte with the one asked for. Nothing else is trimmed, so a file
//! literally named `*jq` (text mode) or ` jq` is never `jq`, and `foo.tar.gz.sig`,
//! `dist/foo.tar.gz` and `xfoo.tar.gz` are other files. Lines about other files, and lines not
//! in this shape, are not looked at, so a file listing more than Stack needs is fine.

/// Why a checksum file gives no digest for a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChecksumError {
    /// No line names the file.
    Missing,
    /// More than one line names it.
    Duplicate,
    /// Its digest is not 64 characters long.
    Length(usize),
    /// Its digest is not hexadecimal.
    NotHex,
}

impl std::fmt::Display for ChecksumError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ChecksumError::Missing => f.write_str("no line names it"),
            ChecksumError::Duplicate => f.write_str("more than one line names it"),
            ChecksumError::Length(n) => write!(f, "its digest has {n} characters, not 64"),
            ChecksumError::NotHex => f.write_str("its digest is not hexadecimal"),
        }
    }
}

/// The lowercase SHA-256 that `text` gives for `file`.
pub(crate) fn find(text: &str, file: &str) -> Result<String, ChecksumError> {
    let mut found = None;
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        // The digest ends at the first space; the two characters from there are the separator.
        let Some(end) = line.find(' ') else { continue };
        let (digest, rest) = line.split_at(end);
        let name = match rest.get(..2) {
            Some("  ") | Some(" *") => &rest[2..],
            _ => continue,
        };
        if name != file {
            continue;
        }
        if found.is_some() {
            return Err(ChecksumError::Duplicate);
        }
        found = Some(digest);
    }
    let digest = found.ok_or(ChecksumError::Missing)?;
    sha256(digest)
}

/// `digest` as lowercase hex, if it is a SHA-256 in hex.
pub(crate) fn sha256(digest: &str) -> Result<String, ChecksumError> {
    if digest.len() != 64 {
        return Err(ChecksumError::Length(digest.chars().count()));
    }
    if !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ChecksumError::NotHex);
    }
    Ok(digest.to_ascii_lowercase())
}
