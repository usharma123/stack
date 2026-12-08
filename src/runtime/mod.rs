//! Stack's native runtime: tools fetched, checked and unpacked by Stack itself into a verified,
//! machine-wide store, with no provider in between.
//!
//! - [`platform`]: the machine's platform name, C library and CPU baseline.
//!
//! mise is still the provider.

pub mod platform;
