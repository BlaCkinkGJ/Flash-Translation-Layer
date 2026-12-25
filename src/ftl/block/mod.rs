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
//! `M = max(1, N / 8)` slots, where `N` is the number of device segments not
//! marked bad in `dev.badseg_bitmap`. The logical capacity is
//! `L = N - M - 1` logical blocks, leaving one segment reserved so a merge
//! target is always available while every log slot is active. Quarantined
//! segments still count in `N`; they stay out of the free list and can make a
//! later merge return `ENOSPC`.
//!
//! Every physical page is programmed once between erases, in increasing page
//! order within its segment. A merge target is filled from page 0 upwards and
//! a log block appends the same way, which keeps the zone backend's write
//! pointer contract intact.
//!
//! The first version persists only a clean-close checkpoint. Power-loss
//! recovery and journaling for both FTL modules are tracked as required
//! follow-up work in issue #177.

use ::core::ffi::c_int;
use ::core::ptr;
use anyhow::Result;
use std::collections::VecDeque;
use std::io;
use std::sync::{Mutex, MutexGuard};

use crate::device::device;

pub mod checkpoint;
pub mod core;
mod device_io;
pub mod interface;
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
}

/// One log block slot. A slot is inactive when `owner == PADDR_EMPTY`.
pub struct LogSlot {
    /// Physical segment holding this log block, or `PADDR_EMPTY`.
    pub pbn: u32,
    /// Logical block that owns this log block, or `PADDR_EMPTY`.
    pub owner: u32,
    /// Allocation age used to choose the oldest active log block as a victim.
    pub age: u64,
    /// Next page index to program in `pbn`. The slot is full at `P`.
    pub next_page: u32,
    /// Newest log page index for each logical page offset, or `PADDR_EMPTY`.
    pub page_map: Vec<u32>,
}

impl LogSlot {
    /// An inactive slot with a clear `page_map` of `pages_per_segment` entries.
    #[must_use]
    pub fn new(pages_per_segment: usize) -> Self {
        Self {
            pbn: crate::device::PADDR_EMPTY,
            owner: crate::device::PADDR_EMPTY,
            age: 0,
            next_page: 0,
            page_map: vec![crate::device::PADDR_EMPTY; pages_per_segment],
        }
    }

    /// Reset this slot after its log block has been merged and erased.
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
    /// LBN to log slot index, [`crate::device::PADDR_EMPTY`] when no active log.
    pub log_of: Vec<u32>,
    /// Shared pool of `M` log block slots.
    pub log_blocks: Vec<LogSlot>,
    /// State of each device segment.
    pub segments: Vec<SegmentKind>,
    /// Erased segments available for a data or log block, in allocation order.
    pub free_segments: VecDeque<u32>,
    /// Bitmap of segments quarantined after an erase failure.
    pub quarantine: Vec<u64>,
    /// Number of logical blocks, `L = N - M - 1`.
    pub logical_blocks: usize,
    /// Number of log block slots, `M = max(1, N / 8)`.
    pub log_slots: usize,
    /// Next allocation age assigned to a log slot.
    pub next_age: u64,
    /// Logical capacity in bytes, `L * pages_per_segment * page_size`.
    pub capacity: usize,
    /// Backing device, owned by the device module.
    pub dev: *mut device,
    /// Lock serializing every public operation on this FTL.
    pub mutex: Box<Mutex<()>>,
    /// Flags the device was opened with.
    pub o_flags: c_int,
    /// Clean-close checkpoint path, or `None` when no usable name was given.
    pub checkpoint: Option<Box<str>>,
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
            log_slots: 0,
            next_age: 0,
            capacity: 0,
            dev: ptr::null_mut(),
            mutex: Box::new(Mutex::new(())),
            o_flags: 0,
            checkpoint: None,
        }
    }

    /// Borrow the backing device.
    #[must_use]
    fn dev(&self) -> &device {
        // SAFETY: open installs a live device before any method that reads it
        // can be reached, and close clears the FTL after the device operation.
        unsafe { self.dev.as_ref().expect("block FTL has no backing device") }
    }

    /// Page size in bytes of the backing device.
    #[must_use]
    pub fn page_size(&self) -> usize {
        self.dev().page_size()
    }

    /// Number of pages in one segment.
    #[must_use]
    pub fn pages_per_segment(&self) -> usize {
        self.dev().pages_per_segment()
    }

    /// Size of one segment in bytes.
    #[must_use]
    pub fn segment_size(&self) -> usize {
        self.pages_per_segment() * self.page_size()
    }

    /// Number of logical blocks currently exposed by this FTL.
    #[must_use]
    pub fn logical_blocks(&self) -> usize {
        self.logical_blocks
    }

    /// Number of log block slots in the shared pool.
    #[must_use]
    pub fn log_slots(&self) -> usize {
        self.log_slots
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

/// The block FTL's mutex guard and exclusive state borrow.
///
/// Every public read, write and trim entry point takes this guard for the whole
/// transfer. The lock uses the shared spin and poison-recovery policy in
/// `crate::ftl::lock::lock_recover`.
pub struct BlockFtlLock<'a> {
    _guard: MutexGuard<'a, ()>,
    ftl: &'a mut BlockFtl,
}

impl<'a> BlockFtlLock<'a> {
    /// Take the FTL's mutex and borrow its state.
    ///
    /// # Safety
    /// `ftl` is a live, unmoved block FTL that no other caller currently holds
    /// the mutex of, and it stays alive until the lock is dropped.
    #[must_use]
    pub unsafe fn acquire(ftl: *mut BlockFtl) -> BlockFtlLock<'a> {
        Self {
            _guard: crate::ftl::lock::lock_recover(&(*ftl).mutex),
            ftl: &mut *ftl,
        }
    }

    /// The FTL behind the lock.
    #[must_use]
    pub fn get(&mut self) -> &mut BlockFtl {
        self.ftl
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

/// Collect an exact-size iterator into a pre-reserved vector.
pub(crate) fn try_collect<T>(len: usize, iter: impl IntoIterator<Item = T>) -> Result<Vec<T>> {
    let mut values = Vec::new();
    values
        .try_reserve_exact(len)
        .map_err(|_| allocation_error())?;
    values.extend(iter);
    Ok(values)
}

/// Collect fallible items into a pre-reserved vector.
pub(crate) fn try_collect_results<T>(
    len: usize,
    iter: impl IntoIterator<Item = Result<T>>,
) -> Result<Vec<T>> {
    let mut values = Vec::new();
    values
        .try_reserve_exact(len)
        .map_err(|_| allocation_error())?;
    iter.into_iter().try_fold(values, |mut values, value| {
        values.push(value?);
        Ok(values)
    })
}

/// Collect an exact-size iterator into a pre-reserved deque.
pub(crate) fn try_collect_deque<T>(
    len: usize,
    iter: impl IntoIterator<Item = T>,
) -> Result<VecDeque<T>> {
    let mut values = VecDeque::new();
    values
        .try_reserve_exact(len)
        .map_err(|_| allocation_error())?;
    iter.into_iter().try_fold(values, |mut values, value| {
        values.push_back(value);
        Ok(values)
    })
}

/// Clone `value` into a pre-reserved vector of `len` entries.
pub(crate) fn try_vec<T: Clone>(len: usize, value: T) -> Result<Vec<T>> {
    try_collect(len, std::iter::repeat_n(value, len))
}
