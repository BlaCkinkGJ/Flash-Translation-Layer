//! Flash translation layer modules and their shared lock policy.
//!
//! [`page`] is the page-mapping FTL (`PAGE_FTL_MODULE = 0`). [`block`] is the
//! block-mapping FTL (`BLOCK_FTL_MODULE = 1`) with per-LBN append-only log
//! blocks and synchronous merges. Both modules sit over the shared device
//! layer and use `lock::lock_recover` for their serializing mutexes.

pub mod block;
pub(crate) mod lock;
pub mod page;
