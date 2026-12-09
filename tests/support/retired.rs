//! The programs and files of the provider Stack 0.1.x ran, for the tests' guard that Stack never
//! runs one or writes one: each program is a failing sentinel first on a sandbox's `PATH`, and a
//! scenario ends by looking for the files.
//!
//! Include it with `#[path = "support/retired.rs"] mod retired;`.
#![allow(dead_code)]

use std::path::Path;

/// The programs of that provider.
pub const PROGRAMS: [&str; 2] = ["mise", "pitchfork"];
/// The prefixes of the variables those programs read.
pub const VARIABLE_PREFIXES: [&str; 2] = ["MISE_", "PITCHFORK_"];
/// Variables those programs read for where they keep their data, state, configuration and logs.
pub const VARIABLES: [&str; 9] = ["MISE_DATA_DIR", "MISE_CONFIG_DIR", "MISE_CACHE_DIR", "MISE_STATE_DIR", "MISE_GLOBAL_CONFIG_FILE", "MISE_SYSTEM_CONFIG_FILE", "PITCHFORK_CONFIG_DIR", "PITCHFORK_STATE_DIR", "PITCHFORK_LOGS_DIR"];
/// The variable naming the old provider's state directory, whose services' data Stack still
/// finds (and refuses) until 0.3.0.
pub const STATE_DIR_VAR: &str = "MISE_STATE_DIR";
/// The marker that provider's presets wrote in a data directory, which Stack still reads.
pub const DATA_MARKER: &str = ".mise-daemon-version";
/// Names only that provider (or Stack 0.1.x for it) gave a file or directory.
const FILES: [&str; 5] = ["mise-version.json", "mise.first", "mise.lock", "mise.toml", "mise"];
/// The suffix of the environment files Stack 0.1.x cached for it.
const ENV_SUFFIX: &str = ".provider-env.json";
/// The provider configuration directory Stack 0.1.x generated in a project.
pub const CONFIG_DIR: &str = ".config/mise";
/// Paths only Stack 0.1.x wrote under, for it.
const PATHS: [&str; 2] = [".stack/provider-config", CONFIG_DIR];

/// Whether `path` is one of those files; the sentinels in `bin` are not.
pub fn is_retired_file(path: &Path, bin: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let s = path.to_string_lossy();
    ((FILES.contains(&name.as_ref()) || name == DATA_MARKER) && !path.starts_with(bin)) || name.ends_with(ENV_SUFFIX) || PATHS.iter().any(|p| s.contains(p))
}
