//! Page-mapping FTL implementation.
//!
//! [`PageFtl`] owns a [`crate::device::Device`] over one
//! [`crate::device::DeviceBackend`] and implements the flash-level `Ftl` trait
//! in [`interface`]. C reaches it only through the flash handle, whose callback
//! shims convert raw arguments before calling the trait.
//!
//! The safe accessors on [`PageFtl`] and the address mapping in [`map`] are
//! the native layer. Read, write, garbage collection, lifecycle and journal
//! recovery live in [`read`], [`mod@write`], [`gc`], [`core`] and `journal`.
//! The read path keeps clean copies in [`cache`], sized by
//! [`PAGE_FTL_CACHE_PAGES`].
//!
//! Deliberate deviations from the C original:
//!
//! - C's `pgftl->rwlock` and its `PAGE_FTL_USE_GLOBAL_RWLOCK` switch (set for
//!   `USE_ZONE_DEVICE` builds) locked the whole device on top of the mutex
//!   (`ftl/page/page-core.c:341-367`). The port's dispatch already holds one
//!   exclusive borrow for the whole operation, so the lock had no reader
//!   concurrency left. C's per-bus lock array, `pgftl->bus_rwlock` and
//!   `page_ftl_init_bus_lock` (`page-core.c:183-205`), was never taken by any
//!   caller. Each open FTL has a `PageFtlHandle` mutex that serializes every
//!   entry point with its collector, and `PageFtl` itself holds no lock.
//! - The flash handle keeps an outer lock for its `RefCell` borrow, while the
//!   production `PageFtlHandle` owns its state in an `Arc<Mutex<PageFtl>>`.
//!   The collector thread holds a clone of that state and the stop flag, so no
//!   raw pointer or manual `Send` wrapper crosses to the collector. C's
//!   `gc_mutex` is dropped.
//! - The per-FTL state mutex is the port's throughput ceiling (Issue #164).
//!   Its handoff spins on `try_lock` before parking so short critical sections
//!   avoid a wakeup.
//! - A poisoned guard is recovered, not propagated. `lock_recover` logs and
//!   takes the guarded state back, matching C, where a thread that died mid
//!   operation left the mutex free. Only the collector can poison a lock here,
//!   so `page::core::close` logs its join panic and skips compaction. The next
//!   `open` replays the durable journal instead of trusting state a panicked
//!   pass may have torn.
//! - `nr_free_pages` and `nr_valid_pages` are plain `i32` counts, not C's
//!   `__atomic_*` builtins. Every `PageFtl` access runs through the
//!   `PageFtlHandle` state mutex or with an exclusive `&mut PageFtl`, and the
//!   collector and callers share that lock. A future shared read that touches a
//!   counter without the exclusive guard must restore an atomic with the
//!   ordering that access needs. `is_gc` existed only to hold `use_bits` at C's
//!   offset 16 and nothing read it, so it is gone.
//! - The GC copy reuses one page buffer and one victim LPN snapshot held on
//!   `PageFtl` for the FTL's lifetime instead of allocating per live page. The
//!   `use_bits` allocator derives the next sequential page from the segment's
//!   free count and falls back to a bitmap scan from that page, wrapping once,
//!   when it is already used.
//! - When a segment's `nr_free_pages` and its `use_bits` disagree, the port
//!   refuses the out-of-range page C hands out. C's `find_first_zero_bit`
//!   (called from `page-map.c:71`) checks only
//!   `idx < size`, so a full bitmap returns the tail bucket's first zero bit at
//!   or past `pages_per_segment` and C allocates it. The port uses
//!   [`crate::bits::find_first_zero_bit`], which clamps to `size` and returns
//!   `BITS_NOT_FOUND`, so it warns and retries the next segment and never
//!   allocates at or past `pages_per_segment`.
//! - `read_page` borrows a native [`PageRequest`] and never owns a caller
//!   allocation. Each device I/O goes through [`crate::device::Device`], which
//!   maps the backend result to `io::Result`.
//! - `read_page` takes `&PageFtl` and the backend `read` takes `&self`, so a
//!   read never needs mutable access to the FTL or device. The flash handle
//!   lock still serializes data-path calls. The installed device lives in a
//!   `OnceCell` because it is set only during construction.
//! - `read_page` refuses `lpn >= map_entries()`. C reads `trans_map[lpn]` with
//!   no bound (`page-read.c:71-78`), so a sector past the table reads one entry
//!   past its end. The port uses the bound `update_map` already applies.
//! - `read_page` clears the request's `is_finish` word before submitting, so a
//!   reused request cannot return early on the previous completion's flag. C
//!   frees the request on its zero-fill and success paths and never sets the
//!   flag on error, so it can never observe a stale one.
//! - A failed read drops its scratch `Vec` instead of leaking it.
//! - The read path's scratch buffer is a `vec!`, which aborts on out of memory
//!   like the rest of the port.
//! - The write path borrows a native [`PageRequest`] and the device layer
//!   consumes whole-page slices, so no request allocation or C completion
//!   callback exists between the FTL and the backend.
//! - The write path replaces C's three `pthread_mutex_lock` regions with the
//!   `&mut PageFtl` borrow: free page allocation, `is_exist` probe and metadata
//!   update (`page-write.c:187-189`, `:201-203`, `:226-228`).
//! - The write path drops C's per-call `malloc`/`free` of the page buffer
//!   (`page-write.c:195-199`, `:61`). A per-worker thread-local holds one page
//!   buffer that `write_page` returns after the synchronous device write, so a
//!   partial write allocates no buffer after the first call. The first `vec!`
//!   allocation aborts on out of memory.
//! - `write_page` keeps C's collapse of every read-for-overwrite failure to
//!   `-EFAULT` (`page-write.c:99-103`).
//! - A `NULL` `request->data` is refused with `-EINVAL` before the splice,
//!   where C's `memcpy` faults (`page-write.c:211`). This also covers a zero
//!   `write_size` with `NULL` data, where C copies nothing and writes the page.
//! - C returns the device write's value verbatim (`page-write.c:221-225`), so a
//!   short positive write reaches the caller as a short count. `write_page`
//!   reports `EIO` for a non-negative mismatch and keeps the negated errno for
//!   a negative one.
//! - `write_page` refuses `lpn >= map_entries()`. C writes `lpn > nr_entries`
//!   (`page-write.c:175-179`) and lets the first slot past the table through,
//!   then reads `trans_map` one entry past its end. The port uses the bound
//!   `update_map` already applies.
//! - `do_gc` takes `&mut PageFtl` for the whole call, where C drops
//!   `pgftl->mutex` around the valid page copy and the erase
//!   (`page-gc.c:259-261`, `:283-290`). The borrow keeps the copy's
//!   `read_page`/`write_page` calls from interleaving with another writer.
//! - `submit_request` is C's `page_ftl_submit_request` (`page-core.c:329`),
//!   replacing C's `gc_mutex` hold around the erase case (`:360-369`) with the
//!   `&mut PageFtl` borrow.
//! - `read_valid_page` writes into the caller's reused `GcScratch` slice and
//!   both helpers return a `Result` instead of C's buffer out-parameter plus
//!   length, so only the request is local and it is reclaimed on every path.
//!   C allocates a page buffer per call, leaks the buffer and request on a
//!   short read or write (`page-gc.c:148-152`, `:198-202`), and leaks the
//!   buffer on a failed write (`page-write.c:220-224`). C hands the request to
//!   `page_ftl_read` / `page_ftl_write`, which free it themselves.
//! - The GC copy's scratch page is a `Vec` retained on `PageFtl` and resized on
//!   first use, which aborts on out of memory, so C's `-ENOMEM` from the page
//!   `malloc` (`page-gc.c:127-132`) has no equivalent. The request allocations
//!   keep `-ENOMEM` (`:135-140`, `:186-190`, `:88-92`).
//! - `read_valid_page` and `write_valid_page` keep C's collapse of every read
//!   or write failure, device errors included, to `-EFAULT` (`page-gc.c:148-152`,
//!   `:198-202`).
//! - `segment_erase` calls `Device::erase_segment`, which reports `EIO` for a
//!   non-negative failure and keeps the negated errno for a negative one.
//! - `segment_data_init` resets one segment in place and returns `()`.
//! - `gc_from_list` builds the segment count with Rust's saturating float to
//!   `usize` cast, where C's cast is undefined for a negative or out of range
//!   `gc_ratio` (`page-gc.c:310`). The return keeps C's two quirks: draining the
//!   list reports one fewer segment than erased (`:317-321`), and a request sent
//!   to the read or write path reports that path's byte count (`:312-316`).
//! - `submit_request` returns `-EINVAL` for a flag C does not define without
//!   releasing C's `gc_mutex`, which C holds across the whole switch
//!   (`page-core.c:338`, `:370-374`), so C's next dispatch blocks forever. The
//!   port holds the borrow, not a lock.
//! - `open` has no lock failure to report. C's two `pthread_mutex_init` calls,
//!   the bus array's `malloc` and its `pthread_rwlock_init` could fail
//!   (`page-core.c:189-200`, `:254-263`), and C reports a mixture of negated
//!   errno, positive pthread code and a usually zero `errno`. `Mutex::new`
//!   cannot fail and the array is gone. What remains is the collector's spawn,
//!   reported as the negated `io::Error` errno where C reported `-status` from
//!   `pthread_create` (`:303-307`).
//! - C tests `gc_thread_status < 0` after `pthread_create` (`page-core.c:305`),
//!   but the call returns a positive error code, so C ignores a collector that
//!   never started and reports a successful open. The port fails the open on a
//!   spawn error.
//! - The collector is a `std::thread` and `pgftl->gc_thread` its
//!   `Option<JoinHandle<()>>`, where C called `pthread_create`/`pthread_join` on
//!   a `pthread_t`. The thread owns a clone of the shared state mutex and stop
//!   flag. A collector that panics poisons the state mutex and the join reports
//!   it. `close` logs the panic, skips compaction and still closes the device.
//!   The next `open` recovers from the durable journal.
//! - `open`'s error path runs `close`, which joined `pgftl->gc_thread`
//!   (`page-core.c:423`) even when the open never created it, so C joined its
//!   zeroed field. The port joins only a handle it holds and takes it out of
//!   the field, so a second close cannot join twice.
//! - The GC thread's exit request is a per-handle `AtomicBool`. C's single
//!   `static int is_gc_thread_exit` (`page-core.c:24`, `:302`, `:422`) lets one
//!   FTL's close stop every collector, and an `open` between another FTL's
//!   close and its thread's next turn leaves that thread waiting forever.
//! - `init_segment` builds the segment array and `use_bits` bitmaps as owning
//!   `Vec`s, so C's wrap of `sizeof(segment) * nr_segments` (`page-core.c:142-146`)
//!   is gone and `Vec::try_reserve_exact` reports `-ENOMEM` instead of taking a
//!   short allocation the loop then writes past. Every other `malloc` buffer
//!   keeps the same trade (`page-core.c:85-100`, `:213-221`, `:291-296`).
//! - Partial allocation paths reclaim what they took. C leaves the segment
//!   array and bitmaps unreachable when a later bitmap fails (`page-core.c:148-183`),
//!   and its `close` frees the bus rwlock array on the error path (`:452-460`)
//!   even when it was never initialized. The owned buffers are dropped with the
//!   local the loop was filling.
//! - Device backends implement `DeviceBackend`, so the page FTL never calls a
//!   missing operation pointer. A missing device is reported with `-EINVAL`
//!   by `open`.
//! - C's GC thread loop body is a block inside the loop (`page-core.c:55-71`).
//!   The port splits it into `gc_thread_iteration` and `gc_pass` so a test can
//!   drive one turn, and builds the erase request per pass where C reuses one
//!   (`:38-42`). `page_ftl_do_gc` never reads the request.
//! - C's fixed one-second sleep (`page-core.c:35`, `:55`) is gone. The collector
//!   parks until a wakeup signal from a threshold crossing, a newly queued
//!   segment, a synchronous collection, or close. One wakeup loops bounded
//!   passes until free pages recover above the watermark or the GC list empties.
//! - User allocation stops at the `PAGE_FTL_GC_RESERVE_SEGMENTS` relocation
//!   reserve. A write that reaches it runs one bounded collection pass and
//!   fails with `EFAULT` when free pages remain at or below the reserve. GC
//!   refuses to copy a victim whose live pages do not fit in the free pages
//!   outside the victim, so exhaustion fails at the reserve instead of leaving
//!   a half-copied victim. A small geometry still collects at least one
//!   segment per pass.
//! - The page FTL keeps an on-device journal and two alternating checkpoint
//!   slots in the last reserved segments. Data allocation, GC and the mapping
//!   table stop at `user_segments`. A slot takes one segment for ramdisk and
//!   file, two for bluedbm and three for raspberry, so the reserved count is
//!   three, five and seven. With the default 64 segment ramdisk the cost is
//!   48 MiB of the 1 GiB device. The host `.ckpt` file is gone, so recovery
//!   needs no host filesystem.
//! - A page write journals a claim record, programs and flushes the data
//!   page, then journals a commit record. GC journals erase begin and done
//!   around the backend erase. `journal::recover` loads the newest valid
//!   checkpoint, replays the complete journal prefix, discards an incomplete
//!   tail, resolves an interrupted erase and rejects corrupt durable state
//!   instead of opening empty.
//! - Building with the `no-journal` feature replaces journal entry points with
//!   no-ops. That mode reserves no segments, skips recovery and checkpoint
//!   writes and has no persistence guarantee.
//! - Segment free page counts, not the mapping, decide `use_bits`. A page an
//!   overwrite invalidated is still programmed and still counted until the
//!   erase (`page-write.c:43-47`), so the programmed pages are the prefix below
//!   the free count. Journal claims and erase-done records reconstruct the
//!   same counters, and recovery checks the mapping for duplicates, unprogrammed
//!   pages and live mappings in erased segments.
//! - `DeviceBackend` carries a `flush` method. Ramdisk treats it as a no-op,
//!   zone calls `fsync` on its write descriptor, and bluedbm and raspberry
//!   return success without a barrier because their libraries expose none.
//!   Those two backends stay outside the power-loss guarantee.
//! - `Ftl::flush` flushes the attached journal through `journal::flush_journal`,
//!   which marks the journal broken on a device flush failure. Without a
//!   journal, including the `no-journal` feature, it calls the backend
//!   `Device::flush` directly so pending file-backend pages reach the file.
//! - The `ioctl` slot of [`crate::ffi_flash::flash_operations`] is narrowed to
//!   the one argument shape the two callers in this repository use
//!   (`integration-test.rs:322`, `example/rw_example.rs:97`), because C declares
//!   the operation variadic (`include/flash.h:59-60`) and stable Rust cannot
//!   define a variadic function. The field stays one pointer, and the
//!   `Ftl::ioctl` implementation handles the trim command.
//! - The page sized staging buffer is gone. C allocates it in
//!   `page_ftl_read_interface` (`page-interface.c:200-205`) and copies each chunk
//!   out of it (`:241`). `read_page` hands a whole-page request to the device
//!   directly and stages only a partial one in its own scratch page, so C's
//!   `-ENOMEM` from that `malloc` has no equivalent. The per chunk request keeps
//!   `-ENOMEM` (`page-interface.c:222-227`), and the read interface reports
//!   `-EINVAL` for every other failure as C does (`:236-239`).
//! - A whole-page overwrite does not read the page it replaces. C always runs
//!   `page_ftl_read_for_overwrite` (`page-write.c:93-103`), so a device read
//!   failure fails the write with `-EFAULT`. Nothing of the old page survives a
//!   write that covers it, so `write_page` skips that read. A partial write
//!   keeps C's behaviour.
//! - C lets a `NULL` write buffer reach the `memcpy` in `page_ftl_write`
//!   (`page-write.c:211`), which faults there. The port refuses it with
//!   `-EINVAL` before the splice, and the write interface reports its
//!   accumulated count, which is 0 for the first chunk.
//! - `tests/integration.rs` drives C's `integration-test.c` scenario over the
//!   same ABI with deterministic wait jitter. C reseeds `srand()` from
//!   `time(NULL)` inside every loop (`integration-test.c:55`, `:91`, `:129`) and
//!   draws `rand() % 500` for the same three bases (`:74`, `:107`, `:145`). The
//!   port gives each worker one fixed xorshift stream. The `is_check` index is
//!   bounded against the range, where C stores whatever the device returned
//!   (`:71`). A missing block fails the suite, where C prints and returns 0
//!   (`:240-252`). Each read retry is bounded by a thirty second deadline, where
//!   C's reader spins forever (`:60-65`), so a lost block fails instead of
//!   hanging the CI job.

use ::core::ffi::c_int;
use std::cell::{OnceCell, RefCell};
use std::thread::JoinHandle;

use crate::device::{device_address, Device, PADDR_EMPTY};
use crate::ftl::page::cache::PageCache;

pub mod cache;
pub mod core;
pub mod gc;
pub mod interface;
pub mod map;
pub mod read;
pub mod request;
pub mod write;

#[cfg(not(feature = "no-journal"))]
pub(crate) mod journal;
#[cfg(feature = "no-journal")]
#[path = "journal/noop.rs"]
pub(crate) mod journal;

pub use request::PageRequest;

#[cfg(test)]
pub(crate) mod test_support;

/// GC tuning values generated from `ftl.yaml` by `tools/gen_config.py`
/// (`make config` regenerates, `make check-config` verifies them).
pub use crate::ftl_config::{
    PAGE_FTL_CACHE_PAGES, PAGE_FTL_GC_ALL, PAGE_FTL_GC_RATIO, PAGE_FTL_GC_RESERVE_SEGMENTS,
    PAGE_FTL_GC_THRESHOLD,
};

/// C's `enum { PAGE_FTL_IOCTL_TRIM = 0 }`.
pub const PAGE_FTL_IOCTL_TRIM: c_int = 0;

const _: () = assert!(
    (1usize
        << (crate::device::DEVICE_NR_BUS_BITS
            + crate::device::DEVICE_NR_CHIPS_BITS
            + crate::device::DEVICE_NR_PAGES_BITS))
        <= u16::MAX as usize,
    "pages_per_segment must fit in u16"
);

/// Index of a mapped LPN inside its segment's `lpn_list`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct LpnReverseIndexEntry {
    /// Index of the LPN inside that segment's `lpn_list`.
    pub(crate) lpn_list_index: u16,
}

/// State of one LPN in the reverse index.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LpnLocation {
    /// The LPN is not mapped to any segment.
    Unmapped,
    /// The LPN is mapped at this `lpn_list` index.
    Mapped(LpnReverseIndexEntry),
}

/// Segment index holding `lpn`, or `None` when `trans_map[lpn]` is empty.
#[must_use]
pub(crate) fn segment_of_lpn(trans_map: &[u32], lpn: usize) -> Option<usize> {
    let paddr = *trans_map.get(lpn)?;
    (paddr != PADDR_EMPTY).then(|| device_address::from(paddr).block() as usize)
}

/// Per-LPN reverse index into segment `lpn_list`s.
#[derive(Debug, Default)]
pub(crate) struct LpnReverseIndex {
    entries: Vec<LpnLocation>,
}

impl LpnReverseIndex {
    /// Allocate a table with `entries` unmapped LPN slots.
    #[must_use]
    pub(crate) fn try_new(entries: usize) -> Option<Self> {
        let mut locations: Vec<LpnLocation> = Vec::new();
        locations.try_reserve_exact(entries).ok()?;
        locations.resize(entries, LpnLocation::Unmapped);
        Some(Self { entries: locations })
    }

    /// Number of LPN slots in the table.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the table has no slots.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Return the mapped location of `lpn`, or `None` when unmapped.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn locate(&self, lpn: usize) -> Option<LpnReverseIndexEntry> {
        match self.entries.get(lpn) {
            Some(LpnLocation::Mapped(entry)) => Some(*entry),
            _ => None,
        }
    }

    /// Record `lpn` as mapped at `lpn_list_index`.
    pub(crate) fn insert(&mut self, lpn: usize, lpn_list_index: u16) {
        debug_assert!(matches!(self.entries[lpn], LpnLocation::Unmapped));
        self.entries[lpn] = LpnLocation::Mapped(LpnReverseIndexEntry { lpn_list_index });
    }

    /// Clear `lpn` and return the entry it held.
    ///
    /// # Panics
    /// When `lpn` is not mapped.
    pub(crate) fn remove(&mut self, lpn: usize) -> LpnReverseIndexEntry {
        match ::core::mem::replace(&mut self.entries[lpn], LpnLocation::Unmapped) {
            LpnLocation::Mapped(entry) => entry,
            LpnLocation::Unmapped => panic!("unmapped LPN {lpn} has no reverse index entry"),
        }
    }

    /// Update the `lpn_list` index of an already mapped `lpn`.
    ///
    /// # Panics
    /// When `lpn` is not mapped.
    pub(crate) fn update_lpn_list_index(&mut self, lpn: usize, lpn_list_index: u16) {
        match &mut self.entries[lpn] {
            LpnLocation::Mapped(entry) => entry.lpn_list_index = lpn_list_index,
            LpnLocation::Unmapped => panic!("unmapped LPN {lpn} has no reverse index entry"),
        }
    }
}

/// One segment (block) of the FTL, one per segment.
///
/// `use_bits` is a bitmap of `pages_per_segment` bits. `lpn_list` holds the
/// logical pages mapped into the segment in no particular order. Both are
/// owned `Vec`s where C used `malloc` (see `page_ftl_segment_data_init`, now
/// [`core::segment_data_init`]). The list reserves room for a whole segment
/// on its first push, and clearing it on erase keeps that capacity.
/// `PageFtl::lpn_reverse_index` maps each mapped LPN to its current index in
/// this list, while `segment_of_lpn` resolves the segment from `trans_map`.
///
/// `nr_free_pages` and `nr_valid_pages` are plain counts protected by the
/// `PageFtlHandle` state mutex, or by the exclusive `&mut PageFtl` borrow in
/// direct tests. The collector thread and client calls take the same lock.
/// Restore an atomic if a future shared read touches a counter without the
/// exclusive guard. The allocator derives the next sequential page from
/// `nr_free_pages` before falling back to `use_bits`.
#[derive(Debug)]
pub struct PageFtlSegment {
    /// Pages not yet programmed in this segment.
    pub nr_free_pages: i32,
    /// Pages currently mapped by an LPN.
    pub nr_valid_pages: i32,
    /// Bitmap of programmed pages.
    pub use_bits: Vec<u64>,
    /// LPNs currently mapped into this segment, in no particular order.
    pub lpn_list: Vec<usize>,
}

impl PageFtlSegment {
    /// A segment with `use_bits` as its bitmap, `free_pages` free pages and no
    /// valid page: the state C's `page_ftl_segment_data_init` leaves a segment
    /// in.
    #[must_use]
    pub fn new(use_bits: Vec<u64>, free_pages: i32) -> Self {
        PageFtlSegment {
            nr_free_pages: free_pages,
            nr_valid_pages: 0,
            use_bits,
            lpn_list: Vec::new(),
        }
    }

    /// Set the bit for `page` in this segment's `use_bits` bitmap.
    pub fn set_use_bit(&mut self, page: u64) {
        crate::bits::set_bit(&mut self.use_bits, page);
    }

    /// Return whether `page` is marked used in this segment.
    #[must_use]
    pub fn use_bit(&self, page: u64) -> bool {
        crate::bits::get_bit(&self.use_bits, page)
    }

    /// Push `lpn` onto this segment's list and return its index, reserving room
    /// for one whole segment on the first push.
    pub fn push_lpn(&mut self, lpn: usize, pages_per_segment: usize) -> u16 {
        if self.lpn_list.capacity() == 0 {
            self.lpn_list.reserve_exact(pages_per_segment);
        }
        debug_assert!(self.lpn_list.len() < usize::from(u16::MAX));
        let lpn_list_index = self.lpn_list.len() as u16;
        self.lpn_list.push(lpn);
        lpn_list_index
    }

    /// Read `nr_free_pages`.
    #[must_use]
    pub fn free_pages(&self) -> i32 {
        self.nr_free_pages
    }
}

/// The page FTL: the mapping table, the segment array and the lifecycle state.
///
/// `trans_map` is the page-level L2P table, `lpn_reverse_index` maps each
/// mapped LPN to its index inside that segment's `lpn_list`, `segments` is
/// the segment array and `alloc_segnum` the round-robin cursor. `gc_list`
/// names the segments queued
/// for collection, most recently queued first, its first element being C's
/// list head, and `gc_seg_bits` marks which are already queued. All are owned
/// where C used `malloc` and freed them in `page_ftl_close` (`core::close`).
///
/// `gc_thread` is the collector's [`JoinHandle`]. See the module
/// documentation for C's `gc_mutex` and rwlocks. The journal and checkpoint
/// state live in the journal field.
pub struct PageFtl {
    /// One `u32` physical address per logical page, [`crate::device::PADDR_EMPTY`] when free.
    pub trans_map: Vec<u32>,
    /// Reverse index from each LPN to its `lpn_list` index.
    pub(crate) lpn_reverse_index: LpnReverseIndex,
    /// Round-robin cursor for the next segment allocation.
    pub alloc_segnum: u64,
    /// One segment (block) per entry.
    pub segments: Vec<PageFtlSegment>,
    /// Backing device, installed once for the FTL's whole lifetime.
    pub(crate) dev: OnceCell<Device>,
    /// C's `pgftl->gc_thread`, the handle the shared FTL wrapper joins. `None`
    /// outside an open and close pair.
    pub gc_thread: Option<JoinHandle<()>>,
    /// Flags the device was opened with.
    pub o_flags: c_int,
    /// Segments queued for collection, most recently queued first.
    pub gc_list: Vec<usize>,
    /// Bitmap of segments already queued in `gc_list`.
    pub gc_seg_bits: Vec<u64>,
    /// Reserved device segments at the end of the device, holding the two
    /// checkpoint slots and the journal. Zero for a directly built test FTL
    /// and for a build with the `no-journal` feature.
    pub(crate) reserved_segments: usize,
    /// On-device journal and checkpoint state, set by
    /// [`core::open_without_collector`].
    pub(crate) journal: Option<journal::JournalState>,
    /// Clean read-through cache of mapped pages, sized by
    /// [`PAGE_FTL_CACHE_PAGES`] at open.
    pub(crate) cache: RefCell<PageCache>,
    /// Reusable GC copy page buffer and victim LPN snapshot, held for the
    /// FTL's lifetime and cleared on close.
    pub(crate) gc_scratch: gc::GcScratch,
    /// Test-only count of collector turns that ended parked.
    #[cfg(test)]
    pub(crate) collector_parks: ::core::sync::atomic::AtomicUsize,
}

impl PageFtl {
    /// An FTL with no buffers and no device.
    /// [`core::open_without_collector`] and the test fixtures build from here.
    #[must_use]
    pub fn new() -> PageFtl {
        PageFtl {
            trans_map: Vec::new(),
            lpn_reverse_index: LpnReverseIndex::default(),
            alloc_segnum: 0,
            segments: Vec::new(),
            dev: OnceCell::new(),
            gc_thread: None,
            o_flags: 0,
            gc_list: Vec::new(),
            gc_seg_bits: Vec::new(),
            reserved_segments: 0,
            journal: None,
            cache: RefCell::new(PageCache::default()),
            gc_scratch: gc::GcScratch::default(),
            #[cfg(test)]
            collector_parks: ::core::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Install the owned backing device once.
    ///
    /// # Panics
    /// Panics if a backing device is already installed.
    pub fn install_device(&self, dev: Device) {
        assert!(
            self.dev.set(dev).is_ok(),
            "page FTL already has a backing device"
        );
    }

    /// Whether a backing device handle is installed.
    #[must_use]
    pub(crate) fn has_device(&self) -> bool {
        self.dev.get().is_some()
    }

    /// Borrow the backing device.
    ///
    /// # Panics
    /// When no backing device is installed.
    #[must_use]
    pub(crate) fn dev(&self) -> &Device {
        self.dev.get().expect("page FTL has no backing device")
    }

    /// Borrow the backing device mutably.
    ///
    /// # Panics
    /// When no backing device is installed.
    pub(crate) fn dev_mut(&mut self) -> &mut Device {
        self.dev.get_mut().expect("page FTL has no backing device")
    }

    /// Total device size in bytes, or `None` when no device is installed.
    #[must_use]
    pub fn device_total_size(&self) -> Option<usize> {
        self.dev.get().map(Device::total_size)
    }

    /// C's `page_ftl_get_map_size`: bytes in the L2P table.
    ///
    /// One extra `uint32_t` slot, so a full device still has a terminator.
    /// The reserved journal and checkpoint segments are not part of the
    /// logical capacity.
    ///
    /// # Panics
    /// When no backing device is installed.
    #[must_use]
    pub fn map_size(&self) -> usize {
        let dev = self.dev();
        (self.user_segments() * dev.pages_per_segment() + 1) * ::core::mem::size_of::<u32>()
    }

    /// Segments the FTL may map user pages into. The trailing reserved segments
    /// hold the checkpoint slots and journal and are never allocated as data.
    ///
    /// # Panics
    /// When no backing device is installed.
    #[must_use]
    pub fn user_segments(&self) -> usize {
        let dev = self.dev();
        dev.nr_segments().saturating_sub(self.reserved_segments)
    }

    /// Number of `uint32_t` slots in the L2P table, the unit [`map`]
    /// indexes with. C divides `page_ftl_get_map_size` by `sizeof(uint32_t)`
    /// at each call site.
    ///
    /// # Panics
    /// When no backing device is installed.
    #[must_use]
    pub fn map_entries(&self) -> usize {
        self.map_size() / ::core::mem::size_of::<u32>()
    }

    /// C's `page_ftl_get_lpn`: logical page number of `sector`.
    ///
    /// # Panics
    /// When no backing device is installed or its page size is zero.
    #[must_use]
    pub fn lpn(&self, sector: usize) -> usize {
        sector / self.dev().page_size()
    }

    /// C's `page_ftl_get_page_offset`: byte offset of `sector` within its page.
    ///
    /// # Panics
    /// When no backing device is installed or its page size is zero.
    #[must_use]
    pub fn page_offset(&self, sector: usize) -> usize {
        sector % self.dev().page_size()
    }

    /// C's `page_ftl_get_free_pages`: sum of every segment's free-page count.
    ///
    /// # Panics
    /// When no backing device is installed.
    #[must_use]
    pub fn free_pages(&self) -> usize {
        let user = self.user_segments().min(self.segments.len());
        self.segments[..user]
            .iter()
            .map(|seg| seg.free_pages() as usize)
            .sum()
    }
}

impl Default for PageFtl {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::ramdisk::Ramdisk;
    use crate::device::{Device, Geometry, DEVICE_PAGE_SIZE};

    #[test]
    fn geometry_helpers_match_c() {
        let mut dev = Device::new(Ramdisk::new());
        dev.board_mut().set_geometry(Geometry {
            nr_bus: 2,
            nr_chips: 2,
            nr_blocks: 4,
            pages_per_block: 128,
            page_size: DEVICE_PAGE_SIZE,
        });
        let total = 4 * 512 * DEVICE_PAGE_SIZE;
        assert_eq!(dev.total_size(), total);

        let pgftl = PageFtl::new();
        pgftl.install_device(dev);
        assert_eq!(pgftl.map_size(), (total / DEVICE_PAGE_SIZE + 1) * 4);
        assert_eq!(pgftl.map_entries(), total / DEVICE_PAGE_SIZE + 1);
        assert_eq!(pgftl.lpn(DEVICE_PAGE_SIZE + 7), 1);
        assert_eq!(pgftl.page_offset(DEVICE_PAGE_SIZE + 7), 7);
    }

    #[test]
    fn free_pages_sums_segments_and_sets_use_bit() {
        let mut dev = Device::new(Ramdisk::new());
        dev.board_mut().set_geometry(Geometry {
            nr_blocks: 1,
            ..Geometry::default()
        });
        let mut pgftl = PageFtl::new();
        pgftl.install_device(dev);
        pgftl.segments = vec![PageFtlSegment::new(vec![0u64; 1], 3)];

        assert_eq!(pgftl.free_pages(), 3);
        pgftl.segments[0].set_use_bit(5);
        assert!(pgftl.segments[0].use_bit(5));
        assert!(!pgftl.segments[0].use_bit(6));
    }
}
