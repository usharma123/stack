//! Stack's native runtime: tools fetched, checked and unpacked by Stack itself into a verified,
//! machine-wide store, with no provider in between.
//!
//! - [`platform`]: the machine's platform name, C library and CPU baseline.
//! - [`fetch`]: HTTPS-only streaming downloads, hashed and counted as they are written.
//! - [`archive`]: the tool-profile extractor (`.tar.gz`, `.zip` and raw executables).
//! - [`store`]: `$STACK_DATA_DIR/store/`, entries installed once under a lock and sealed
//!   read-only before they appear, found by their receipt and verified against their content
//!   manifest on request.
//! - [`task`]: a task's `run` body as the command Stack starts for it, as `mise run` did.
//! - [`compile`]: `stack compile` and `stack inspect` on `stack.lock` version 4.
//! - [`env`]: a command's environment, composed in process.
//!
//! The default path is still the provider: the native one is selected per process
//! ([`Mode`]), and nothing installs from the store yet.

#[cfg_attr(not(test), allow(dead_code, reason = "the store is its other caller, and nothing calls the store until the native install path lands"))]
pub(crate) mod archive;
#[cfg_attr(not(test), allow(dead_code, reason = "nothing outside the runtime resolves tools until native compile lands"))]
pub(crate) mod catalog;
pub(crate) mod compile;
#[cfg_attr(not(test), allow(dead_code, reason = "the session wiring that runs commands natively calls it in a later change"))]
pub(crate) mod env;
pub mod fetch;
#[cfg_attr(not(test), allow(dead_code, reason = "nothing outside the runtime reads or writes a version 4 lock until native compile lands"))]
pub(crate) mod lock;
pub mod platform;
pub mod preset;
#[cfg_attr(not(test), allow(dead_code, reason = "nothing outside the runtime resolves tools until native compile lands"))]
pub(crate) mod resolve;
#[cfg_attr(not(test), allow(dead_code, reason = "nothing calls the store until the native install path lands"))]
pub(crate) mod store;
pub mod task;

#[cfg(test)]
pub(crate) mod testutil;

use std::path::PathBuf;

// TEMPORARY: deleted at the 0.2.0 cutover, when the native runtime is the only one.
/// Which runtime resolves, locks and installs tools: chosen once by the CLI and MCP entry
/// points ([`Mode::from_env`]) and passed to library code as a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// The default path, unchanged.
    #[default]
    Default,
    /// Stack's own catalog, `stack.lock` version 4 and the store.
    Native,
}

impl Mode {
    /// The process's choice: `STACK_RUNTIME` unset or empty is [`Mode::Default`], exactly
    /// `native` is [`Mode::Native`], and anything else is a `usage` error rather than a silent
    /// fallback.
    pub fn from_env() -> crate::error::Result<Mode> {
        Mode::parse(std::env::var_os("STACK_RUNTIME").as_deref())
    }

    /// [`Mode::from_env`] for a given value.
    pub fn parse(value: Option<&std::ffi::OsStr>) -> crate::error::Result<Mode> {
        match value {
            None => Ok(Mode::Default),
            Some(v) if v.is_empty() => Ok(Mode::Default),
            Some(v) if v == "native" => Ok(Mode::Native),
            Some(v) => Err(crate::error::StackError::new("usage", format!("STACK_RUNTIME={} is not a runtime Stack has; leave it unset", v.to_string_lossy()))),
        }
    }
}

/// Stack's data directory: `$STACK_DATA_DIR`, else `$XDG_DATA_HOME/stack`, else
/// `~/.local/share/stack`. `stack setup`'s binaries go in its `bin`, the store in its `store`.
///
/// Always absolute: a relative setting is taken against the directory Stack was launched in,
/// once, here, so the store, its leases and every path built from them (an executable run with
/// another working directory, a supervisor's spec) name the same files wherever they are used.
pub fn data_dir() -> PathBuf {
    let dir = if let Some(dir) = std::env::var_os("STACK_DATA_DIR") {
        PathBuf::from(dir)
    } else if let Some(dir) = std::env::var_os("XDG_DATA_HOME") {
        PathBuf::from(dir).join("stack")
    } else {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
        home.join(".local/share/stack")
    };
    absolute(dir)
}

/// `dir` against the current directory when it is relative (unchanged when that cannot be read).
fn absolute(dir: PathBuf) -> PathBuf {
    std::path::absolute(&dir).unwrap_or(dir)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    #[test]
    fn a_relative_data_directory_is_taken_against_the_launch_directory() {
        let here = std::env::current_dir().unwrap();
        assert_eq!(super::absolute(PathBuf::from("data")), here.join("data"));
        assert_eq!(super::absolute(PathBuf::from("./data/x")), here.join("data/x"));
        assert_eq!(super::absolute(PathBuf::from("/abs/data")), Path::new("/abs/data"));
        assert!(super::data_dir().is_absolute());
    }
}
