//! One test binary for the integration tests that act only on the processes they start, never on
//! this one's environment, working directory or signal handlers, so they can share a process:
//! each module was a crate of its own in tests/, and every binary Cargo links costs CI time. A
//! test that changes process-wide state, or that CI selects with `--test <name>`, stays a crate of
//! its own in tests/.

#[cfg(unix)]
#[path = "../support/child.rs"]
mod child;

#[cfg(unix)]
#[path = "../support/python.rs"]
mod python;

#[path = "../support/native.rs"]
mod native;

mod artifacts;
mod cli_dx;
mod compile;
mod down_commands;
mod fleet;
mod oci_auth;
mod oci_pull;
mod parallel_safety;
mod platform_hosts;
mod platform_variants;
mod skills;
mod startup_deadline;
mod supervisor;
