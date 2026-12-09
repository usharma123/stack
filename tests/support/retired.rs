//! The programs and files of the provider Stack 0.1.x ran, for the tests' guard that Stack never
//! runs one or writes one: each program is a failing sentinel first on a sandbox's `PATH`, and a
//! scenario ends by looking for the files.
//!
//! Include it with `#[path = "support/retired.rs"] mod retired;`.
#![allow(dead_code)]

use std::path::Path;

/// The programs of that provider.
pub const PROGRAMS: [&str; 2] = ["mise", "pitchfork"];
/// Names only that provider (or Stack 0.1.x for it) gave a file or directory.
const FILES: [&str; 6] = ["mise-version.json", "mise.first", ".mise-daemon-version", "mise.lock", "mise.toml", "mise"];
/// The suffix of the environment files Stack 0.1.x cached for it.
const ENV_SUFFIX: &str = ".provider-env.json";
/// Paths only Stack 0.1.x wrote under, for it.
const PATHS: [&str; 2] = [".stack/provider-config", ".config/mise"];

/// Whether `path` is one of those files; the sentinels in `bin` are not.
pub fn is_retired_file(path: &Path, bin: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let s = path.to_string_lossy();
    (FILES.contains(&name.as_ref()) && !path.starts_with(bin)) || name.ends_with(ENV_SUFFIX) || PATHS.iter().any(|p| s.contains(p))
}
