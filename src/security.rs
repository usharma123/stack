//! Environment shared by command planning, local probes, fnox and execution.
//! Never edit the server's environment. MCP calls may use different policies.

use std::ffi::OsStr;
use std::process::Command;

// PATH is composed by the native runtime from project tools and the caller's
// search path. It is always supplied by the plan, never inherited implicitly.
const CLEAN_KEYS: &[&str] = &[
    "HOME", "TMPDIR", "USER", "LOGNAME", "SHELL", "TERM", "COLORTERM", "NO_COLOR", "CI",
    "LANG", "LC_ALL", "LC_CTYPE", "LC_COLLATE", "TZ",
    "XDG_CACHE_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_CONFIG_HOME",
    "STACK_STATE_DIR", "STACK_CACHE_DIR", "STACK_DATA_DIR",
];

pub(crate) fn inherit(key: &OsStr, clean: bool) -> bool {
    !clean || key.to_str().is_some_and(|k| CLEAN_KEYS.contains(&k))
}

/// Apply before removing withheld keys or adding the project's environment.
/// Preserve Unix bytes even when the caller's values are not UTF-8.
pub(crate) fn base(command: &mut Command, clean: bool) {
    if clean {
        command.env_clear().envs(std::env::vars_os().filter(|(key, _)| inherit(key, clean)));
    }
}
