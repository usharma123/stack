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
//!
//! mise is still the provider: only `stack setup`'s download of mise itself goes through
//! [`fetch`] and [`archive`] so far, and nothing reads the store yet.

#[cfg_attr(not(test), allow(dead_code, reason = "the store is its other caller, and nothing calls the store until the native install path lands"))]
pub(crate) mod archive;
#[cfg_attr(not(test), allow(dead_code, reason = "nothing outside the runtime resolves tools until native compile lands"))]
pub(crate) mod catalog;
#[cfg_attr(not(test), allow(dead_code, reason = "the session wiring that runs commands natively calls it in a later change"))]
pub(crate) mod env;
pub mod fetch;
#[cfg_attr(not(test), allow(dead_code, reason = "nothing outside the runtime reads or writes a version 4 lock until native compile lands"))]
pub(crate) mod lock;
pub mod platform;
#[cfg_attr(not(test), allow(dead_code, reason = "nothing outside the runtime resolves tools until native compile lands"))]
pub(crate) mod resolve;
#[cfg_attr(not(test), allow(dead_code, reason = "nothing calls the store until the native install path lands"))]
pub(crate) mod store;
pub mod task;

#[cfg(test)]
pub(crate) mod testutil;

use std::path::PathBuf;

/// Stack's data directory: `$STACK_DATA_DIR`, else `$XDG_DATA_HOME/stack`, else
/// `~/.local/share/stack`. `stack setup`'s binaries go in its `bin`, the store in its `store`.
pub fn data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("STACK_DATA_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(dir) = std::env::var_os("XDG_DATA_HOME") {
        return PathBuf::from(dir).join("stack");
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    home.join(".local/share/stack")
}
