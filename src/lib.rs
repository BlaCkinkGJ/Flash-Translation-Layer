//! NAND flash translation layer library.
//!
//! The library implements a page-mapping FTL over a device backend and exports
//! a C ABI declared by the headers in `include/`. Rust callers reach the same
//! entry points through the modules below, while the C-facing symbols carry the
//! `ffi_` prefix. The device table selects the backend at compile time through
//! the `zone`, `bluedbm` and `raspberry` cargo features, with the RAM disk as
//! the default.
//!
//! Unsafe code stays inside the C ABI wrappers and the device adapter shims.
//! Every unsafe operation in a safe function carries a `SAFETY:` comment that
//! explains the invariant it relies on.

#![cfg_attr(not(test), deny(clippy::undocumented_unsafe_blocks))]

pub mod bits;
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
