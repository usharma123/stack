//! stack: compose reusable development bundles and run them on Stack's own runtime.

/// The name the shared test support files use for this crate.
#[cfg(test)]
extern crate self as stack;

pub mod checkout;
pub mod commands;
pub mod compose;
pub mod contract;
pub mod cow;
pub mod datadirs;
pub mod diagnostics;
pub mod discover;
pub mod doctor;
pub mod duration;
pub mod error;
pub mod fleet;
pub mod gc_agent;
pub mod git;
pub mod gitdir;
pub mod hash;
pub mod identity;
pub mod init;
pub mod init_tasks;
pub mod labels;
pub mod ignore;
pub mod lease;
pub mod lock;
pub mod logs;
pub mod manifest;
pub mod mcp;
pub mod mounts;
pub mod oci;
pub mod out;
pub mod pgtemplate;
pub mod ports;
pub mod process;
pub mod progress;
pub mod procinfo;
pub mod project;
mod receipt;
pub mod run;
pub mod runtime;
pub mod secrets;
mod security;
pub mod session;
pub mod setup;
pub mod shell;
pub mod skills;
pub mod slots;
pub mod snapshot;
pub mod source;
pub mod state;
pub mod stopping;
pub mod supervisor;
pub mod timing;
pub mod tool;
pub mod wire;
