//! Stack's native runtime: tools fetched, checked and unpacked by Stack itself into a verified,
//! machine-wide store, with no provider in between.
//!
//! - [`platform`]: the machine's platform name, C library and CPU baseline.
//! - [`policy`]: `[lock]`, the platforms a stack locks and whether each must be covered.
//! - [`fetch`]: HTTPS-only streaming downloads, hashed and counted as they are written.
//! - [`archive`]: the tool-profile extractor (`.tar.gz`, `.zip` and raw executables).
//! - [`store`]: `$STACK_DATA_DIR/store/`, entries installed once under a lock and sealed
//!   read-only before they appear, found by their receipt and verified against their content
//!   manifest on request.
//! - [`task`]: a task's `run` body as the command Stack starts for it.
//! - [`compile`]: `stack compile` and `stack inspect` on `stack.lock` version 4.
//! - [`env`]: a command's environment, composed in process.

pub(crate) mod archive;
pub(crate) mod catalog;
pub(crate) mod compile;
pub(crate) mod env;
pub mod fetch;
pub(crate) mod lock;
pub mod platform;
pub mod policy;
pub mod preset;
pub(crate) mod resolve;
pub(crate) mod store;
pub mod task;

#[cfg(test)]
pub(crate) mod testutil;

use std::path::PathBuf;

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
