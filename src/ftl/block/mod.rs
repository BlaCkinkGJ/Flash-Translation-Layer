//! Block-mapping FTL module with per-LBN append-only log blocks.
//!
//! [`BlockFtl`] maps a logical block number (LBN) to a physical segment and
//! sends every page update to a log block owned by that LBN. A merge copies
//! the newest page for every logical page offset into a fresh data segment,
//! then erases the old data and log segments. The physical block is a device
//! segment, so the geometry and backend request contracts match the rest of
//! the crate.
//!
//! One log block pool is shared by every LBN. It has
//! `M = max(1, N / 8)` entries, where `N` is the number of usable user
//! segments after the trailing journal and checkpoint area is reserved. The
//! logical capacity is `L = N - M - 1` logical blocks, leaving one segment
//! reserved so a merge target is always available while every log block is
//! active. Quarantined segments still count in `N` and stay out of the free
//! list, so a later merge can return `ENOSPC`.
//!
//! Every physical page is programmed once between erases, in increasing page
//! order within its segment. A merge target is filled from page 0 upwards and
//! a log block appends the same way, which keeps the zone backend's write
//! pointer contract intact.

use ::core::ffi::c_int;
use std::cell::OnceCell;
use std::collections::VecDeque;
use std::io;

use anyhow::Result;

use crate::device::Device;

pub mod core;
mod device_io;
pub mod interface;
pub(crate) mod journal;
pub mod map;
pub mod merge;
pub mod read;
pub mod write;

#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;

/// C's `enum { BLOCK_FTL_IOCTL_TRIM = 0 }`.
pub const BLOCK_FTL_IOCTL_TRIM: c_int = 0;

/// One logical block owns one data segment, and one log block owns one
/// update segment per active LBN.
pub const LOG_BLOCKS_DIVISOR: usize = 8;

/// One physical segment is one data block or one log block.
pub const RESERVED_SEGMENTS: usize = 1;

/// Split usable segments into `(max_log_blocks, logical_blocks)`.
pub(crate) fn split_geometry(usable_segments: usize) -> Option<(usize, usize)> {
    let max_log_blocks = (usable_segments / LOG_BLOCKS_DIVISOR).max(1);
    if usable_segments <= max_log_blocks.checked_add(RESERVED_SEGMENTS)? {
        return None;
    }
    let logical_blocks = usable_segments
        .checked_sub(max_log_blocks)?
        .checked_sub(RESERVED_SEGMENTS)?;
    Some((max_log_blocks, logical_blocks))
}

/// State of one physical segment in the block FTL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SegmentKind {
    /// Erased and available for a data block or log block.
    Free,
    /// A fully programmed data block referenced by `block_map`.
    Data,
    /// An append-only log block owned by one logical block.
    Log,
    /// A device segment marked bad in `dev.badseg_bitmap`.
    Bad,
    /// A segment retired after a failed erase. It stays out of the free list.
    Quarantined,
    /// A reserved segment waiting for erase completion or merge rollback.
    Pending,
}

/// State of one log block entry. An entry is inactive when `owner == PADDR_EMPTY`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogBlock {
    /// Physical segment holding this log block, or `PADDR_EMPTY`.
    pub pbn: u32,
    /// Logical block that owns this log block, or `PADDR_EMPTY`.
    pub owner: u32,
    /// Allocation age used to choose the oldest active log block as a victim.
    pub age: u64,
    /// Next page index to program in `pbn`. The log block is full at `P`.
    pub next_page: u32,
    /// Newest log page index for each logical page offset, or `PADDR_EMPTY`.
    pub page_map: Vec<u32>,
}

impl LogBlock {
    /// Reset this entry after its log block has been merged and erased.
    pub fn reset(&mut self) {
        self.pbn = crate::device::PADDR_EMPTY;
        self.owner = crate::device::PADDR_EMPTY;
        self.age = 0;
        self.next_page = 0;
        self.page_map.fill(crate::device::PADDR_EMPTY);
    }
}

/// The block FTL state, its log pool, and the backing device handle.
pub struct BlockFtl {
    /// LBN to data segment mapping, [`crate::device::PADDR_EMPTY`] when unmapped.
    pub block_map: Vec<u32>,
    /// LBN to active log block index, [`crate::device::PADDR_EMPTY`] when none.
    pub log_of: Vec<u32>,
    /// Shared pool of `M` log block entries.
    pub log_blocks: Vec<LogBlock>,
    /// State of each device segment.
    pub segments: Vec<SegmentKind>,
    /// Erased segments available for a data or log block, in allocation order.
    pub free_segments: VecDeque<u32>,
    /// Bitmap of segments quarantined after an erase failure.
    pub quarantine: Vec<u64>,
    /// Number of logical blocks, `L = N - M - 1`.
    pub logical_blocks: usize,
    /// Maximum number of log blocks, `M = max(1, N / 8)`.
    pub max_log_blocks: usize,
    /// Next allocation age assigned to a log block.
    pub next_age: u64,
    /// Logical capacity in bytes, `L * pages_per_segment * page_size`.
    pub capacity: usize,
    /// Number of trailing device segments reserved for journal and checkpoints.
    pub(crate) reserved_segments: usize,
    /// On-device journal cursor and checkpoint slots, or `None` without a journal.
    pub(crate) journal: Option<journal::JournalState>,
    /// Backing device, installed once for the FTL's whole lifetime.
    pub(crate) dev: OnceCell<Device>,
    /// Flags the device was opened with.
    pub o_flags: c_int,
}

impl BlockFtl {
    /// An FTL with no buffers and no backing device installed.
    #[must_use]
    pub fn new() -> Self {
        Self {
            block_map: Vec::new(),
            log_of: Vec::new(),
            log_blocks: Vec::new(),
            segments: Vec::new(),
            free_segments: VecDeque::new(),
            quarantine: Vec::new(),
            logical_blocks: 0,
            max_log_blocks: 0,
            next_age: 0,
            capacity: 0,
            reserved_segments: 0,
            journal: None,
            dev: OnceCell::new(),
            o_flags: 0,
        }
    }

    /// Install the owned backing device once.
    ///
    /// # Panics
    /// Panics if a backing device is already installed.
    pub fn install_device(&self, dev: Device) {
        assert!(
            self.dev.set(dev).is_ok(),
            "block FTL already has a backing device"
        );
    }

    /// Borrow the backing device.
    ///
    /// # Panics
    /// When no backing device is installed.
    #[must_use]
    pub(crate) fn dev(&self) -> &Device {
        self.dev.get().expect("block FTL has no backing device")
    }

    /// Mutably borrow the backing device.
    ///
    /// # Panics
    /// When no backing device is installed.
    #[must_use]
    pub(crate) fn dev_mut(&mut self) -> &mut Device {
        self.dev.get_mut().expect("block FTL has no backing device")
    }

    /// Page size in bytes of the backing device.
    ///
    /// # Panics
    /// When no backing device is installed.
    #[must_use]
    pub fn page_size(&self) -> usize {
        self.dev().page_size()
    }

    /// Number of pages in one segment.
    ///
    /// # Panics
    /// When no backing device is installed.
    #[must_use]
    pub fn pages_per_segment(&self) -> usize {
        self.dev().pages_per_segment()
    }

    /// Size of one segment in bytes.
    ///
    /// # Panics
    /// When no backing device is installed.
    #[must_use]
    pub fn segment_size(&self) -> usize {
        self.pages_per_segment() * self.page_size()
    }

    /// Number of logical blocks currently exposed by this FTL.
    #[must_use]
    pub fn logical_blocks(&self) -> usize {
        self.logical_blocks
    }

    /// Maximum number of log blocks in the shared pool.
    #[must_use]
    pub fn max_log_blocks(&self) -> usize {
        self.max_log_blocks
    }

    /// Logical capacity in bytes.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }
}

impl Default for BlockFtl {
    fn default() -> Self {
        Self::new()
    }
}

/// Build an anyhow error that carries a raw OS error code.
pub(crate) fn os_error(code: c_int) -> anyhow::Error {
    io::Error::from_raw_os_error(code).into()
}

/// Extract a raw OS error code from an anyhow error chain.
pub(crate) fn optional_errno(error: &anyhow::Error) -> Option<c_int> {
    error
        .downcast_ref::<io::Error>()
        .and_then(io::Error::raw_os_error)
}

/// Extract a raw OS error code, defaulting to `EIO`.
pub(crate) fn errno(error: &anyhow::Error) -> c_int {
    optional_errno(error).unwrap_or(libc::EIO)
}

fn allocation_error() -> anyhow::Error {
    os_error(libc::ENOMEM)
}

fn reserved_vec<T>(len: usize) -> Result<Vec<T>> {
    let mut values = Vec::new();
    values
        .try_reserve_exact(len)
        .map_err(|_| allocation_error())?;
    Ok(values)
}

fn reserved_deque<T>(len: usize) -> Result<VecDeque<T>> {
    let mut values = VecDeque::new();
    values
        .try_reserve_exact(len)
        .map_err(|_| allocation_error())?;
    Ok(values)
}

/// Collect an exact-size iterator into a pre-reserved vector.
pub(crate) fn try_collect<T>(len: usize, iter: impl IntoIterator<Item = T>) -> Result<Vec<T>> {
    try_collect_results(len, iter.into_iter().map(Ok))
}

/// Collect fallible items into a pre-reserved vector.
pub(crate) fn try_collect_results<T>(
    len: usize,
    iter: impl IntoIterator<Item = Result<T>>,
) -> Result<Vec<T>> {
    iter.into_iter()
        .try_fold(reserved_vec(len)?, |mut values, value| {
            values.push(value?);
            Ok(values)
        })
}

/// Collect an exact-size iterator into a pre-reserved deque.
pub(crate) fn try_collect_deque<T>(
    len: usize,
    iter: impl IntoIterator<Item = T>,
) -> Result<VecDeque<T>> {
    iter.into_iter()
        .try_fold(reserved_deque(len)?, |mut values, value| {
            values.push_back(value);
            Ok(values)
        })
}

/// Clone `value` into a pre-reserved vector of `len` entries.
pub(crate) fn try_vec<T: Clone>(len: usize, value: T) -> Result<Vec<T>> {
    try_collect(len, std::iter::repeat_n(value, len))
}
