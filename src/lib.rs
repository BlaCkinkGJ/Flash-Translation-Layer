//! NAND flash translation layer library.
//!
//! A page-mapping FTL over a device backend, exporting the C ABI declared in
//! `include/`. Rust callers reach the same entry points through the modules
//! below, while C-facing symbols carry the `ffi_` prefix. The `zone`, `bluedbm`
//! and `raspberry` cargo features pick the backend, defaulting to the ramdisk.
//!
//! Unsafe code stays in the C ABI wrappers at the flash boundary, the
//! hardware bindings and the collector's raw pointer handoff. Every unsafe
//! operation in a safe function carries a `SAFETY:` comment explaining the
//! invariant it relies on.

#![cfg_attr(test, allow(clippy::cognitive_complexity))]
#![cfg_attr(not(test), deny(clippy::undocumented_unsafe_blocks))]

pub mod bits;
#[cfg(any(feature = "bluedbm", test))]
#[cfg_attr(not(any(feature = "bluedbm", loom)), allow(dead_code))]
pub(crate) mod completion;
pub mod crc32;
pub mod device;
pub mod flash;
pub mod ftl;
pub mod ftl_config;
pub mod list;
pub mod log;
pub mod lru;
pub mod module;
