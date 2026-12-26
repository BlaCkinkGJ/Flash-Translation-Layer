//! Flash translation layer modules and their shared lock policy.
//!
//! [`page`] is the page-mapping FTL (`PAGE_FTL_MODULE = 0`) with on-device
//! journal recovery. [`block`] is the block-mapping FTL
//! (`BLOCK_FTL_MODULE = 1`) with per-LBN append-only log blocks and
//! synchronous merges. Both sit over the shared device layer.

pub mod block;
#[cfg(not(feature = "no-journal"))]
pub(crate) mod journal;
#[cfg(feature = "no-journal")]
#[path = "journal/noop.rs"]
pub(crate) mod journal;
pub(crate) mod lock;
pub mod page;
