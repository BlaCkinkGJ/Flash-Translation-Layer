//! Page-mapping FTL implementation modules.
//!
//! [`page_core`] owns the `PageFtl` lifecycle, journal recovery and request
//! dispatch. [`page_read`], [`page_write`], [`page_gc`], [`page_map`] and
//! [`page_interface`] implement the data paths, collection, mapping and the
//! `Ftl` trait. The shared page types and `Ftl` trait live in
//! [`crate::ftl`].

pub mod page_core;

#[path = "gc.rs"]
pub mod page_gc;
#[path = "interface.rs"]
pub mod page_interface;
#[path = "map.rs"]
pub mod page_map;
#[path = "read.rs"]
pub mod page_read;
#[path = "write.rs"]
pub mod page_write;

#[cfg(test)]
pub(crate) mod test_support;
