//! Page-mapping FTL types, ported from the deleted C `include/page.h`.
//!
//! [`PageFtl`] and [`PageFtlSegment`] are plain Rust types. C read them by
//! offset, which pinned `#[repr(C)]` and a `PAGE_FTL_STATIC_ASSERT`. Task 16b
//! removed both: C reaches the FTL through
//! `page_interface::ffi_page_ftl_module_init` and the `flash_operations` table.
//!
//! The safe accessors on [`PageFtl`] and the address mapping in [`page_map`]
//! are the native layer. Callers never touch raw pointers or `__atomic_*`.
//!
//! `page_ftl_get_free_page` and `page_ftl_update_map` from
//! `ftl/page/page-map.c` live in [`page_map`]. Read, write, garbage collection
//! and lifecycle live in [`page_read`], [`page_write`], [`page_gc`] and
//! [`page_core`]. [`page_interface`] bridges the flash operations over them.
//!
//! The read path also keeps a clean read-through cache in `page_cache`,
//! bounded by `PAGE_FTL_CACHE_PAGES` from `tuning.page_ftl.cache_pages` in
//! `ftl.yaml`.
//! C's removed cache held dirty requests. This one only mirrors programmed
//! pages and invalidates on a mapping change.
//!
//! Deliberate deviations from the C original:
//!
//! - C's `pgftl->rwlock` and its `PAGE_FTL_USE_GLOBAL_RWLOCK` switch (set for
//!   `USE_ZONE_DEVICE` builds) locked the whole device on top of the mutex
//!   (`ftl/page/page-core.c:341-367`). The port's dispatch already holds one
//!   exclusive borrow for the whole operation, so the lock had no reader
//!   concurrency left. C's per-bus lock array, `pgftl->bus_rwlock` and
//!   `page_ftl_init_bus_lock` (`page-core.c:183-205`), was never taken by any
//!   caller. The `Mutex<()>` below is the port's only lock and serializes every
//!   entry point.
//! - C's `pgftl->mutex` becomes the `Box<Mutex<()>>` field [`PageFtlLock`]
//!   takes, in its own allocation so locking never writes inside the FTL
//!   allocation another thread borrows. C's `pgftl->gc_mutex` is dropped. Both
//!   roles become the `&mut PageFtl` borrow. Every entry point two C threads
//!   can reach takes [`PageFtlLock`] for the whole operation, where C held the
//!   mutex in three narrower regions per write (`page-write.c:187-189`,
//!   `:201-203`, `:226-228`). `open` sets up before the collector exists and
//!   `close` takes the handle under the mutex, neither holding it across the
//!   join. The `Mutex` needs no init or destroy, where C ran
//!   `pthread_mutex_init`/`destroy`. `gc_mutex` guarded the dispatch switch
//!   (`page-core.c:338`), which the borrow already covers.
//! - The one global lock stays, and serial throughput is its intended ceiling
//!   (Issue #164). Its handoff spins on `try_lock` before parking so short
//!   critical sections avoid a wakeup.
//! - A poisoned guard is recovered, not propagated. `lock_recover` logs and
//!   takes the guarded state back, matching C, where a thread that died mid
//!   operation left the mutex free. Only the collector can poison a lock here,
//!   so `page_core::close` logs its join panic and skips compaction. The next
//!   `open` replays the durable journal instead of trusting state a panicked
//!   pass may have torn.
//! - `nr_free_pages` and `nr_valid_pages` are `AtomicI32` because the GC thread
//!   and callers both reach them, where C used `__atomic_*` builtins. `is_gc`
//!   existed only to hold `use_bits` at C's offset 16 and nothing read it, so
//!   it is gone.
//! - When a segment's `nr_free_pages` and its `use_bits` disagree, the port
//!   refuses the out-of-range page C hands out. C's `find_first_zero_bit`
//!   (`include/bits.h:63`, called from `page-map.c:71`) checks only
//!   `idx < size`, so a full bitmap returns the tail bucket's first zero bit at
//!   or past `pages_per_segment` and C allocates it. The port uses
//!   [`crate::bits::find_first_zero_bit`], which clamps to `size` and returns
//!   `BITS_NOT_FOUND`, so it warns and retries the next segment and never
//!   allocates at or past `pages_per_segment`.
//! - Rust owns the caller's request through [`crate::device::Request`], so
//!   `read_page` borrows and never frees it. C's `page_ftl_read` frees it on
//!   the zero-fill (`page-read.c:85`) and success (`:135`) paths, which
//!   `ffi_page_ftl_read` reproduces.
//! - `read_page` takes `&mut PageFtl`, replacing C's
//!   `pthread_mutex_lock(&pgftl->mutex)` around the `trans_map` read
//!   (`page-read.c:76-78`).
//! - `read_page` refuses `lpn >= map_entries()`. C reads `trans_map[lpn]` with
//!   no bound (`page-read.c:71-78`), so a sector past the table reads one entry
//!   past its end. The port uses the bound `update_map` already applies.
//! - `read_page` clears the request's `is_finish` word before submitting, so a
//!   reused request cannot return early on the previous completion's flag. C
//!   frees the request on its zero-fill and success paths and never sets the
//!   flag on error, so it can never observe a stale one.
//! - A negative `d_op->read` made C leak the page buffer and internal read
//!   request, because it nulls both locals before the cleanup label
//!   (`page-read.c:121-127`). The port releases both.
//! - The read path's separate page buffer is a `vec!`, which aborts on out of
//!   memory like the rest of the port, so C's `-ENOMEM` from the page `malloc`
//!   (`page-read.c:98-102`) has no equivalent. The internal request allocation
//!   keeps `-ENOMEM`.
//! - `ffi_page_ftl_read` returns `-EINVAL` for a `NULL` FTL or request, where
//!   C dereferences them (`page-read.c:71-74`).
//! - The write path's device write uses an internal request, not the caller's.
//!   C hands the caller's request to `d_op->write`, and `page_ftl_write_end_rq`
//!   frees it and the page buffer (`page-write.c:59-63`, `:213-218`, `:220`).
//!   `write_page` borrows the caller's request, `write_end_rq` returns the
//!   buffer to the worker and frees the internal request, and
//!   `ffi_page_ftl_write` frees the caller's on success.
//! - The write path replaces C's three `pthread_mutex_lock` regions with the
//!   `&mut PageFtl` borrow: free page allocation, `is_exist` probe and metadata
//!   update (`page-write.c:187-189`, `:201-203`, `:226-228`).
//! - The write path drops C's per-call `malloc`/`free` of the page buffer
//!   (`page-write.c:195-199`, `:61`). A per-worker thread-local holds one page
//!   buffer that `write_end_rq` returns, so a partial write allocates no buffer
//!   after the first call. The first `vec!` allocation aborts on out of memory.
//!   the internal request keeps `-ENOMEM`.
//! - C leaks the page buffer when the device write fails and the read request
//!   when the read-for-overwrite fails (`page-write.c:100-103`, `:220-225`),
//!   since the caller only frees its own request (`page-interface.c:140-144`).
//!   `page_write` returns the buffer and reclaims the read request.
//! - `write_page` keeps C's collapse of every read-for-overwrite failure to
//!   `-EFAULT` (`page-write.c:99-103`) and its `-ENOMEM` for the request
//!   allocation that fails first (`:91-94`).
//! - A `NULL` `request->data` is refused with `-EINVAL` before the splice,
//!   where C's `memcpy` faults (`page-write.c:211`). This also covers a zero
//!   `write_size` with `NULL` data, where C copies nothing and writes the page.
//! - C returns the device write's value verbatim (`page-write.c:221-225`), so a
//!   short positive write reaches the caller as a short count. `write_page`
//!   reports `EIO` for a non-negative mismatch and keeps the negated errno for
//!   a negative one.
//! - `ffi_page_ftl_write` returns `-EINVAL` for a `NULL` FTL or request, where
//!   C dereferences them.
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
//! - `read_valid_page` returns an owned `Vec<u8>` and `write_valid_page` a
//!   `Result`, instead of C's buffer out-parameter plus length, so the buffer
//!   and request are reclaimed on every path. C leaks both on a short read or
//!   write (`page-gc.c:148-152`, `:198-202`) and the buffer on a failed write
//!   (`page-write.c:220-224`), and hands the request to `page_ftl_read` /
//!   `page_ftl_write`, which free it themselves.
//! - The GC copy's page buffer is a `vec!`, which aborts on out of memory, so
//!   C's `-ENOMEM` from the page `malloc` (`page-gc.c:127-132`) has no
//!   equivalent. The request allocations keep `-ENOMEM` (`:135-140`, `:186-190`,
//!   `:88-92`).
//! - `read_valid_page` and `write_valid_page` keep C's collapse of every read
//!   or write failure, device errors included, to `-EFAULT` (`page-gc.c:148-152`,
//!   `:198-202`).
//! - C returns the erase's value verbatim and leaks the request when the
//!   backend fails without running the completion callback (`page-gc.c:97-101`).
//!   `segment_erase` reclaims the request and reports `EIO` for a non-negative
//!   failure, keeping the negated errno for a negative one.
//! - `segment_data_init` is C's `page_ftl_segment_data_init` (`page-core.c:110`).
//!   It returns `()` because C returns 0 unconditionally, so the error branch C
//!   checks at `page-gc.c:285-288` cannot be taken.
//! - `gc_from_list` builds the segment count with Rust's saturating float to
//!   `usize` cast, where C's cast is undefined for a negative or out of range
//!   `gc_ratio` (`page-gc.c:310`). The return keeps C's two quirks: draining the
//!   list reports one fewer segment than erased (`:317-321`), and a request sent
//!   to the read or write path reports that path's byte count (`:312-316`).
//! - `ffi_page_ftl_do_gc` and `ffi_page_ftl_gc_from_list` return `-EINVAL` for
//!   a `NULL` FTL or request, where C dereferences them (`page-gc.c:260`,
//!   `:309-312`).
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
//!   a `pthread_t`. The handle reaches the thread through a `Send` wrapper over
//!   the FTL pointer. A collector that panics poisons the lock and the join
//!   reports it. `close` logs the panic, skips compaction and still closes the
//!   device. The next `open` recovers from the durable journal.
//! - `open`'s error path runs `close`, which joined `pgftl->gc_thread`
//!   (`page-core.c:423`) even when the open never created it, so C joined its
//!   zeroed field. The port joins only a handle it holds and takes it out of
//!   the field, so a second close cannot join twice.
//! - The GC thread's exit request is keyed by FTL. C's single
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
//! - `close` reports `-ENODEV` when the device has no `d_op` or `close`
//!   (`page-core.c:462-465`), where C calls through the missing entry, and
//!   `open` reports `-EINVAL` for a device without an `open` (`:267-272`), where
//!   C calls a `NULL` function pointer.
//! - The core lifecycle refuses a `NULL` FTL, device, request or segment with
//!   `-EINVAL`, where C dereferences them and asserts on the device
//!   (`page-core.c:252`).
//! - C's GC thread loop body is a block inside the loop (`page-core.c:55-71`).
//!   The port splits it into `gc_thread_iteration` and `gc_pass` so a test can
//!   drive one turn, and builds the erase request per pass where C reuses one
//!   (`:38-42`). `page_ftl_do_gc` never reads the request.
//! - The thread's pause is `std::thread::sleep`. C asserts `nanosleep` returns 0
//!   (`page-core.c:55`), so an interrupting signal aborts the process there,
//!   while the port resumes the pause.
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
//!   the free count. Journal reserves and erase-done records reconstruct the
//!   same counters, and recovery checks the mapping for duplicates, unprogrammed
//!   pages and live mappings in erased segments.
//! - The device vtable gained a `flush` entry. Ramdisk treats it as a no-op,
//!   zone calls `fsync` on its write descriptor, and bluedbm and raspberry
//!   return success without a barrier because their libraries expose none.
//!   Those two backends stay outside the power-loss guarantee.
//! - The `ioctl` slot of [`crate::flash::flash_operations`] is narrowed to the
//!   one argument shape the two callers in this repository use
//!   (`integration-test.rs:322`, `example/rw_example.rs:97`), because C declares
//!   the operation variadic (`include/flash.h:59-60`) and stable Rust cannot
//!   define a variadic function. The field stays one pointer, and
//!   `page_ftl_ioctl_interface` implements C's `page-interface.c:291-327`.
//! - `ffi_page_ftl_module_init` returns `-EINVAL` for a `NULL` flash pointer
//!   (`page-interface.c:355`). Its `Box` allocation aborts on out of memory, so
//!   C's `malloc` failure returning `-ENOMEM` (`:357-362`) has no equivalent.
//! - C leaks the `struct page_ftl` when `device_module_init` fails, because it
//!   runs `page_ftl_module_exit` while `f_private` is still `NULL`
//!   (`page-interface.c:357-377`). The port's `Box` releases it.
//! - `ffi_page_ftl_module_exit` clears `f_private` after freeing, so a second
//!   exit is a logged no-op where C frees the same pointer twice
//!   (`page-interface.c:406-407`).
//! - The page-sized interface buffer is gone. C allocates it in
//!   `page_ftl_read_interface` (`page-interface.c:200-205`) and copies each chunk
//!   out of it (`:241`). `read_page` hands a whole-page request to the device
//!   directly and uses a separate page buffer only for a partial read, so C's
//!   `-ENOMEM` from that `malloc` has no equivalent. The per-chunk request keeps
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
//! - C leaks the ioctl request on its unknown command branch
//!   (`page-interface.c:320-322`). `page_ftl_ioctl_interface` owns the request
//!   through [`crate::device::Request`], which reclaims it there.
//! - `ffi_flash_write` and `ffi_flash_read` have no C counterpart: they drive
//!   `flash->f_op` for Rust callers, which C callers reach themselves
//!   (`integration-test.c:95`, `benchmark.c:646`). A `NULL` handle, a handle
//!   with no table and a table with no operation report `-EINVAL`, where C
//!   dereferences the first two and calls the third.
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

use core::ptr;
use core::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Mutex, MutexGuard, TryLockError};
use std::thread::JoinHandle;

use crate::device::device;
use crate::pr_warn;

#[cfg(not(feature = "no-journal"))]
pub(crate) mod journal;
#[cfg(feature = "no-journal")]
#[path = "journal/noop.rs"]
pub(crate) mod journal;
pub(crate) mod page_cache;
pub mod page_core;
pub mod page_gc;
pub mod page_interface;
pub mod page_map;
pub mod page_read;
pub mod page_write;

#[cfg(test)]
pub(crate) mod test_support;

/// GC tuning values generated from `ftl.yaml` by `tools/gen_config.py`
/// (`make config` regenerates, `make check-config` verifies them).
pub use crate::ftl_config::{
    PAGE_FTL_CACHE_PAGES, PAGE_FTL_GC_ALL, PAGE_FTL_GC_RATIO, PAGE_FTL_GC_THRESHOLD,
};

/// C's `enum { PAGE_FTL_IOCTL_TRIM = 0 }`.
pub const PAGE_FTL_IOCTL_TRIM: core::ffi::c_int = 0;

/// One segment (block) of the FTL, one per segment.
///
/// `use_bits` is a bitmap of `pages_per_segment` bits. `lpn_list` holds the
/// logical pages mapped into the segment, oldest first. Both are owned `Vec`s
/// where C used `malloc` (see `page_ftl_segment_data_init`, now
/// [`page_core::segment_data_init`]). The last element of `lpn_list` is C's
/// list head, the most recent page, which the GC walk reads first.
///
/// The counters are `AtomicI32` because the GC thread and callers both reach
/// them, where C used `__atomic_*` builtins.
#[derive(Debug)]
pub struct PageFtlSegment {
    /// Pages not yet programmed in this segment.
    pub nr_free_pages: AtomicI32,
    /// Pages currently mapped by an LPN.
    pub nr_valid_pages: AtomicI32,
    /// Bitmap of programmed pages.
    pub use_bits: Vec<u64>,
    /// LPNs currently mapped into this segment, oldest first.
    pub lpn_list: Vec<usize>,
}

impl PageFtlSegment {
    /// A segment with `use_bits` as its bitmap, `free_pages` free pages and no
    /// valid page: the state C's `page_ftl_segment_data_init` leaves a segment
    /// in.
    #[must_use]
    pub fn new(use_bits: Vec<u64>, free_pages: i32) -> Self {
        PageFtlSegment {
            nr_free_pages: AtomicI32::new(free_pages),
            nr_valid_pages: AtomicI32::new(0),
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

    /// Atomically read `nr_free_pages`, mirroring C's `__atomic_load_n(...,
    /// __ATOMIC_SEQ_CST)`.
    #[must_use]
    pub fn free_pages(&self) -> i32 {
        self.nr_free_pages.load(Ordering::SeqCst)
    }
}

/// The page FTL: the mapping table, the segment array and the lifecycle state.
///
/// `trans_map` is the page-level L2P table, `segments` the segment array and
/// `alloc_segnum` the round-robin cursor. `gc_list` names the segments queued
/// for collection, most recently queued first, its first element being C's
/// list head, and `gc_seg_bits` marks which are already queued. All four are
/// owned where C used `malloc` and freed them in `page_ftl_close`
/// ([`page_core::close`]).
///
/// `mutex` is the lock [`PageFtlLock`] takes and `gc_thread` the collector's
/// [`JoinHandle`]. See the deviations in [`crate::ftl`] for C's `gc_mutex` and
/// rwlocks. The journal and checkpoint state live in the journal field.
/// `cache` is the port's clean read-through page cache, accessed only under
/// [`PageFtlLock`].
pub struct PageFtl {
    /// One `u32` physical address per logical page, [`crate::device::PADDR_EMPTY`] when free.
    pub trans_map: Vec<u32>,
    /// Round-robin cursor for the next segment allocation.
    pub alloc_segnum: u64,
    /// One segment (block) per entry.
    pub segments: Vec<PageFtlSegment>,
    /// Backing device, owned by the device module.
    pub dev: *mut device,
    /// C's `pgftl->mutex`, the lock every entry point takes through
    /// [`PageFtlLock`]. It lives in its own allocation so locking never writes
    /// inside the FTL allocation another thread borrows.
    pub mutex: Box<Mutex<()>>,
    /// C's `pgftl->gc_thread`, the handle [`page_core::close`] joins. `None`
    /// outside an open and close pair.
    pub gc_thread: Option<JoinHandle<()>>,
    /// Flags the device was opened with.
    pub o_flags: core::ffi::c_int,
    /// Segments queued for collection, most recently queued first.
    pub gc_list: Vec<usize>,
    /// Bitmap of segments already queued in `gc_list`.
    pub gc_seg_bits: Vec<u64>,
    /// Clean read-through cache of mapped pages. `page_core::open` sizes it
    /// from `PAGE_FTL_CACHE_PAGES`; every access holds [`PageFtlLock`].
    pub(crate) cache: page_cache::PageCache,
    /// Reserved device segments at the end of the device, holding the two
    /// checkpoint slots and the journal. Zero for a directly built test FTL
    /// and for a build with the `no-journal` feature.
    pub(crate) reserved_segments: usize,
    /// On-device journal and checkpoint state, set by [`page_core::open`].
    pub(crate) journal: Option<journal::JournalState>,
}

impl PageFtl {
    /// An FTL with no buffers, no device and no lock held: C's `memset(0)` of
    /// `struct page_ftl`, with the empty buffers and the lock Rust needs where
    /// C had `NULL` pointers and an uninitialized `pthread_mutex_t`.
    /// [`page_core::open`] and the test fixtures build from here.
    #[must_use]
    pub fn new() -> PageFtl {
        PageFtl {
            trans_map: Vec::new(),
            alloc_segnum: 0,
            segments: Vec::new(),
            dev: ptr::null_mut(),
            mutex: Box::new(Mutex::new(())),
            gc_thread: None,
            o_flags: 0,
            gc_list: Vec::new(),
            gc_seg_bits: Vec::new(),
            cache: page_cache::PageCache::default(),
            reserved_segments: 0,
            journal: None,
        }
    }

    /// Borrow the backing device. Panics when `dev` is null, which C would
    /// dereference anyway.
    #[must_use]
    fn dev(&self) -> &device {
        // SAFETY: open and the fixtures install a live device before any method
        // that reads it runs. `new` leaves it null and nothing calls this yet.
        unsafe { self.dev.as_ref().expect("page FTL has no backing device") }
    }

    /// C's `page_ftl_get_map_size`: bytes in the L2P table.
    ///
    /// One extra `uint32_t` slot, so a full device still has a terminator.
    /// The reserved journal and checkpoint segments are not part of the
    /// logical capacity.
    /// When `page_size` is 0 the division diverges from C: C raises SIGFPE,
    /// Rust panics, and a panic crossing an `extern "C"` boundary aborts.
    #[must_use]
    pub fn map_size(&self) -> usize {
        let dev = self.dev();
        (self.user_segments() * dev.pages_per_segment() + 1) * core::mem::size_of::<u32>()
    }

    /// Segments the FTL may map user pages into. The trailing reserved segments
    /// hold the checkpoint slots and journal and are never allocated as data.
    #[must_use]
    pub fn user_segments(&self) -> usize {
        let dev = self.dev();
        dev.nr_segments().saturating_sub(self.reserved_segments)
    }

    /// Number of `uint32_t` slots in the L2P table, the unit [`page_map`]
    /// indexes with. C divides `page_ftl_get_map_size` by `sizeof(uint32_t)`
    /// at each call site.
    #[must_use]
    pub fn map_entries(&self) -> usize {
        self.map_size() / core::mem::size_of::<u32>()
    }

    /// C's `page_ftl_get_lpn`: logical page number of `sector`.
    #[must_use]
    pub fn lpn(&self, sector: usize) -> usize {
        sector / self.dev().page_size()
    }

    /// C's `page_ftl_get_page_offset`: byte offset of `sector` within its page.
    #[must_use]
    pub fn page_offset(&self, sector: usize) -> usize {
        sector % self.dev().page_size()
    }

    /// C's `page_ftl_get_free_pages`: sum of every segment's free-page count.
    #[must_use]
    pub fn free_pages(&self) -> usize {
        self.segments[..self.user_segments()]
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

/// C's `pthread_mutex_lock(&pgftl->mutex)` / `unlock`, as an RAII guard.
///
/// The native layer models `pgftl->mutex` as an exclusive `&mut PageFtl`
/// borrow, which only excludes another thread if whoever takes it also holds
/// the mutex. Every entry point two C threads can reach takes one first.
/// without it two callers could borrow the same FTL and hand out the same free
/// page, which C's lock in `page_ftl_get_free_page`'s callers prevents
/// (`ftl/page/page-write.c:187-189`).
///
/// [`page_core::open`] sets up before the collector exists and
/// [`page_core::close`] takes the handle under the mutex, releasing it before
/// the join. The operations `open` runs before the collector exists take their
/// borrow directly. The guard releases the mutex on drop, so it is held for
/// the lock's whole life even though nothing reads it.
pub struct PageFtlLock<'a> {
    _guard: MutexGuard<'a, ()>,
    pgftl: &'a mut PageFtl,
}

impl<'a> PageFtlLock<'a> {
    /// Take the FTL's mutex and borrow the FTL behind it.
    ///
    /// # Safety
    /// `pgftl` is a live, opened FTL that no other thread holds the mutex of,
    /// and it stays alive and unmoved until the lock is dropped.
    #[must_use]
    pub unsafe fn acquire(pgftl: *mut PageFtl) -> PageFtlLock<'a> {
        PageFtlLock {
            _guard: lock_recover(&(*pgftl).mutex),
            pgftl: &mut *pgftl,
        }
    }

    /// The FTL behind the lock.
    #[must_use]
    pub fn get(&mut self) -> &mut PageFtl {
        self.pgftl
    }
}

const SPIN_ATTEMPTS: usize = 1024;

/// Take `mutex`, spinning briefly before parking and recovering a guard a
/// panicking thread poisoned.
///
/// This is the crate's lock policy and every lock site goes through it. C has
/// no poisoning concept, so a thread that died mid operation left the mutex
/// free and the next caller carried on. Recovering keeps that behaviour instead
/// of turning one panic into a panic in every later caller. A poisoned guard is
/// logged and recovered, and `page_core::close` skips compaction after a
/// panicked pass, so the next `open` replays the durable journal.
///
/// A panic unwinding through an `extern "C"` entry point aborts, so only the
/// collector can poison a lock here. `page_core::close` logs that thread's
/// result and leaves the journal for recovery.
fn lock_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    for _ in 0..SPIN_ATTEMPTS {
        match mutex.try_lock() {
            Ok(guard) => return guard,
            Err(TryLockError::WouldBlock) => core::hint::spin_loop(),
            Err(TryLockError::Poisoned(poisoned)) => {
                pr_warn!("a page FTL lock was poisoned by a panicking thread");
                return poisoned.into_inner();
            }
        }
    }
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            pr_warn!("a page FTL lock was poisoned by a panicking thread");
            poisoned.into_inner()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::DEVICE_PAGE_SIZE;
    use core::mem::MaybeUninit;

    #[test]
    fn geometry_helpers_match_c() {
        let mut dev = unsafe { MaybeUninit::<device>::zeroed().assume_init() };
        dev.info.nr_bus = 2;
        dev.info.nr_chips = 2;
        dev.info.package.nr_blocks = 4;
        dev.info.package.block.nr_pages = 128;
        dev.info.package.block.page.size = DEVICE_PAGE_SIZE;

        let mut pgftl = PageFtl::new();
        pgftl.dev = &mut dev;

        // 4 segments * (2*2*128) pages * 8192 bytes.
        let total = 4 * 512 * DEVICE_PAGE_SIZE;
        assert_eq!(dev.total_size(), total);
        assert_eq!(pgftl.map_size(), (total / DEVICE_PAGE_SIZE + 1) * 4);
        assert_eq!(pgftl.map_entries(), total / DEVICE_PAGE_SIZE + 1);
        assert_eq!(pgftl.lpn(DEVICE_PAGE_SIZE + 7), 1);
        assert_eq!(pgftl.page_offset(DEVICE_PAGE_SIZE + 7), 7);
    }

    #[test]
    fn lock_spin_then_park_hands_off_and_recovers_poison() {
        let mutex = std::sync::Arc::new(Mutex::new(()));
        let guard = mutex.lock().expect("take the lock");
        let contender = {
            let mutex = std::sync::Arc::clone(&mutex);
            std::thread::spawn(move || {
                let _guard = lock_recover(&mutex);
            })
        };
        std::thread::yield_now();
        drop(guard);
        contender.join().expect("the contender finishes");

        let poisoned = std::sync::Arc::new(Mutex::new(()));
        let poisoner = {
            let poisoned = std::sync::Arc::clone(&poisoned);
            std::thread::spawn(move || {
                let _guard = poisoned.lock().expect("take the lock");
                panic!("poison the lock");
            })
        };
        assert!(poisoner.join().is_err());
        drop(lock_recover(&poisoned));
    }

    #[test]
    fn free_pages_sums_segments_and_sets_use_bit() {
        let mut dev = unsafe { MaybeUninit::<device>::zeroed().assume_init() };
        dev.info.package.nr_blocks = 1;

        let mut pgftl = PageFtl::new();
        pgftl.dev = &mut dev;
        pgftl.segments = vec![PageFtlSegment::new(vec![0u64; 1], 3)];

        assert_eq!(pgftl.free_pages(), 3);
        pgftl.segments[0].set_use_bit(5);
        assert!(pgftl.segments[0].use_bit(5));
        assert!(!pgftl.segments[0].use_bit(6));
    }
}
