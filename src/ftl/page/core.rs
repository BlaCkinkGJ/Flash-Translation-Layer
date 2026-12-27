//! Page FTL core lifecycle, journal recovery and request dispatch, ported from
//! `ftl/page/page-core.c`.
//!
//! `open_without_collector`, `close_with_status` and [`submit_request`] mirror C's `page_ftl_open`,
//! `page_ftl_close` and `page_ftl_submit_request`. The statics mirror the
//! file's: `alloc_bitmap`, `init_segment`, `init_map`, the GC thread's
//! `gc_thread_iteration` turn and `gc_pass` body. The collector parks instead of
//! sleeping one second and runs bounded passes until free pages recover or the
//! GC list empties. C's `page_ftl_segment_data_init` lives here as
//! [`segment_data_init`], which
//! [`crate::ftl::page::gc`] calls. `page_ftl_free_segments` and
//! `page_ftl_init_bus_lock` have no port: the buffers are owned here and the
//! lock array is deleted (see the deviations in [`crate::ftl::page`]).
//!
//! `open_without_collector` recovers the newest on-device checkpoint and journal through the
//! journal module, and `close_with_status` compacts the journal into a new checkpoint
//! before releasing the state. The `no-journal` feature skips both steps.

use core::ffi::c_int;
use core::mem;
use core::sync::atomic::{AtomicBool, Ordering};
use std::ffi::CStr;
use std::io;
use std::sync::{Arc, Mutex};

#[cfg(test)]
use crate::bits;
#[cfg(test)]
use crate::device::device_address;
use crate::device::{DeviceDirection, PADDR_EMPTY};
use crate::ftl::page;
use crate::ftl::page::cache::PageCache;
use crate::ftl::page::journal;
use crate::ftl::page::LpnReverseIndex;
use crate::ftl::page::{PageFtl, PageFtlSegment, PageRequest, PAGE_FTL_CACHE_PAGES};
use crate::{pr_debug, pr_err, pr_warn};

/// C's `BITS_TO_UINT64_ALIGN`: the bytes one bitmap of `bits` bits takes, one
/// `u64` bucket per 64 bits.
fn bits_to_bytes(bits: usize) -> usize {
    (bits / 64 + 1) * mem::size_of::<u64>()
}

/// C's `page_ftl_alloc_bitmap` (`ftl/page/page-core.c:85`): a zeroed bitmap of
/// `bits` bits, or `None` where C reports `-ENOMEM` through its out parameter.
fn alloc_bitmap(bits: usize) -> Option<Vec<u64>> {
    let words = bits_to_bytes(bits) / mem::size_of::<u64>();
    let mut bitmap = Vec::new();
    bitmap.try_reserve_exact(words).ok()?;
    bitmap.resize(words, 0);
    Some(bitmap)
}

/// C's `page_ftl_segment_data_init` (`ftl/page/page-core.c:110`): reset a
/// segment to empty: restore the free page count, clear the valid count and
/// `use_bits`, and drop the LPN list.
pub fn segment_data_init(pgftl: &mut PageFtl, segnum: usize) {
    let pages_per_segment = pgftl.dev().pages_per_segment();
    let segment = &mut pgftl.segments[segnum];

    segment
        .nr_free_pages
        .store(pages_per_segment as i32, Ordering::SeqCst);
    segment.nr_valid_pages.store(0, Ordering::SeqCst);
    segment.use_bits.fill(0);
    segment.lpn_list.clear();
}

/// C's `page_ftl_init_segment` (`ftl/page/page-core.c:134`): build the segment
/// array with one zeroed bitmap per segment.
///
/// The array is a local until every bitmap is built. C assigns `pgftl->segments`
/// only after the loop and leaks earlier bitmaps when a later one fails. A
/// failing bitmap here drops the local array and the bitmaps built so far.
fn init_segment(pgftl: &mut PageFtl) -> c_int {
    let nr_segments = pgftl.dev().nr_segments();
    let pages_per_segment = pgftl.dev().pages_per_segment();

    let mut segments: Vec<PageFtlSegment> = Vec::new();
    if segments.try_reserve_exact(nr_segments).is_err() {
        pr_err!("memory allocation failed");
        return -libc::ENOMEM;
    }

    let initialized = (0..nr_segments).try_for_each(|segnum| {
        let Some(use_bits) = alloc_bitmap(pages_per_segment) else {
            pr_err!("initialize the use bitmap failed (segnum: {})", segnum);
            return Err(-libc::ENOMEM);
        };
        segments.push(PageFtlSegment::new(use_bits, pages_per_segment as i32));
        pr_debug!(
            "initialize the segment {} (bits: {}, size: {})",
            segnum,
            pages_per_segment,
            pages_per_segment / 8
        );
        Ok(())
    });
    initialized.map_or_else(
        |err| err,
        |()| {
            pgftl.segments = segments;
            0
        },
    )
}

/// C's `page_ftl_init_map` (`ftl/page/page-core.c:213`): allocate the L2P table
/// and point every entry at [`PADDR_EMPTY`].
fn init_map(pgftl: &mut PageFtl) -> c_int {
    let entries = pgftl.map_entries();

    let mut trans_map: Vec<u32> = Vec::new();
    if trans_map.try_reserve_exact(entries).is_err() {
        pr_err!("cannot allocate the memory for mapping table");
        return -libc::ENOMEM;
    }
    trans_map.resize(entries, PADDR_EMPTY);
    pgftl.trans_map = trans_map;

    0
}

/// Allocate the per-LPN reverse index with every entry unmapped.
fn init_lpn_reverse_index(pgftl: &mut PageFtl) -> c_int {
    let entries = pgftl.map_entries();
    let pages = pgftl.dev().pages_per_segment();
    debug_assert!(pages <= usize::from(u16::MAX));

    let Some(reverse_index) = LpnReverseIndex::try_new(entries) else {
        pr_err!("cannot allocate the memory for the reverse index");
        return -libc::ENOMEM;
    };
    pgftl.lpn_reverse_index = reverse_index;

    0
}

/// C's `page_ftl_submit_request` (`ftl/page/page-core.c:329`): dispatch one
/// request to the read, write or collection path.
///
/// Returns C's `ssize_t`: 0 for an erase, the byte count the read or write
/// path reports, or a negated errno. The `&mut PageFtl` borrow replaces C's
/// `gc_mutex` hold across `page_ftl_do_gc`.
///
/// # Errors
/// `EINVAL` for a flag C does not define, otherwise the dispatched path's error.
pub fn submit_request(pgftl: &mut PageFtl, request: &mut PageRequest) -> io::Result<isize> {
    match request.direction() {
        Some(DeviceDirection::Write) => {
            page::write::write_page(pgftl, request).map(|len| len as isize)
        }
        Some(DeviceDirection::Read) => {
            page::read::read_page(pgftl, request, true).map(|len| len as isize)
        }
        Some(DeviceDirection::Erase) => page::gc::do_gc(pgftl).map(|()| 0),
        None => {
            pr_err!("invalid flag detected");
            Err(io::Error::from_raw_os_error(libc::EINVAL))
        }
    }
}

/// C's GC thread loop body (`ftl/page/page-core.c:57-71`): skip while more than
/// [`crate::ftl::page::PAGE_FTL_GC_THRESHOLD`] of the pages are free, otherwise
/// collect one bounded pass. `page_ftl_do_gc` never reads its request, so this
/// builds one per pass where C reused one.
fn gc_pass(pgftl: &mut PageFtl) -> io::Result<isize> {
    let free_pages = pgftl.free_pages();
    if !page::gc::threshold_reached(pgftl, free_pages) {
        return Ok(0);
    }
    page::gc::run_gc_pass(pgftl)
}

/// Whether the collector has a collectible segment while free pages are under
/// the trigger watermark.
fn collector_work_pending(pgftl: &PageFtl) -> bool {
    !pgftl.gc_list.is_empty()
        && page::gc::threshold_reached(pgftl, pgftl.free_pages())
        && page::gc::can_collect(pgftl)
}

/// Wake the collector when this FTL has a running collector thread.
pub(crate) fn wake_collector(pgftl: &PageFtl) {
    if let Some(handle) = pgftl.gc_thread.as_ref() {
        handle.thread().unpark();
    }
}

/// One turn of the GC thread loop (`ftl/page/page-core.c:55-70`): run one pass
/// and stop when it fails. Returns whether the loop continues. The thread
/// checks the exit request before taking the lock, so this runs only when no
/// exit is asked.
fn gc_thread_iteration(pgftl: &mut PageFtl) -> bool {
    match gc_pass(pgftl) {
        Ok(_) => true,
        Err(err) => {
            let errno = err.raw_os_error().unwrap_or(libc::EIO);
            pr_err!(
                "critical garbage collection error detected (errno: {})",
                -errno
            );
            false
        }
    }
}

/// Spawn the collector thread over the shared page FTL.
///
/// # Errors
/// Returns the thread spawn error.
pub(crate) fn spawn_collector(
    state: Arc<Mutex<PageFtl>>,
    stop: Arc<AtomicBool>,
) -> io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("page-ftl-gc".to_string())
        .spawn(move || gc_thread_main(state, stop))
}

/// C's `page_ftl_gc_thread` (`ftl/page/page-core.c:33`): wait for a wakeup,
/// then run bounded passes until free pages recover or the GC list empties.
fn gc_thread_main(state: Arc<Mutex<PageFtl>>, stop: Arc<AtomicBool>) {
    std::iter::repeat_with(|| {
        if stop.load(Ordering::SeqCst) {
            return false;
        }
        // `pgftl` is a MutexGuard over the shared PageFtl.
        let mut pgftl = crate::ftl::lock_recover(&state);
        if stop.load(Ordering::SeqCst) {
            return false;
        }
        if collector_work_pending(&pgftl) {
            gc_thread_iteration(&mut pgftl)
        } else {
            #[cfg(test)]
            pgftl.collector_parks.fetch_add(1, Ordering::SeqCst);
            // Release the state mutex before parking. An unpark that arrives
            // before park sets the thread token, so the next park returns
            // immediately.
            drop(pgftl);
            std::thread::park();
            true
        }
    })
    .take_while(|&keep_going| keep_going)
    .for_each(drop);
}
/// C's `page_ftl_open` setup without a collector thread.
///
/// The shared page FTL handle spawns the collector under its state mutex after
/// this returns success. Tests call this directly when they drive internals
/// without a background thread.
pub fn open_without_collector(pgftl: &mut PageFtl, name: Option<&CStr>, flags: c_int) -> c_int {
    let err = open_setup(pgftl, name, flags);
    if err != 0 {
        return open_failed(pgftl, err);
    }
    0
}

/// The part of open that runs before the collector exists. Returns 0 or the
/// negated errno that open reports through its exception path.
fn open_setup(pgftl: &mut PageFtl, name: Option<&CStr>, flags: c_int) -> c_int {
    #[cfg(test)]
    pgftl.collector_parks.store(0, Ordering::SeqCst);
    if !pgftl.has_device() {
        pr_err!("page FTL has no device");
        return -libc::EINVAL;
    }

    if flags & libc::O_CREAT == 0 {
        pr_warn!("current version needs to O_CREAT flag");
    }

    if pgftl.dev_mut().open(name, flags).is_err() {
        pr_err!("device open failed");
        return -libc::EINVAL;
    }

    let total_segments = pgftl.dev().nr_segments();
    let pages_per_segment = pgftl.dev().pages_per_segment();
    let page_size = pgftl.dev().page_size();
    let Some(reserved) = journal::reserved_segments(total_segments, pages_per_segment, page_size)
    else {
        pr_err!(
            "device geometry ({} segments, {} pages per segment, {} byte pages) cannot fit journal and checkpoints",
            total_segments,
            pages_per_segment,
            page_size
        );
        return -libc::EINVAL;
    };
    pgftl.reserved_segments = reserved;

    let err = init_map(pgftl);
    if err != 0 {
        return err;
    }
    let err = init_lpn_reverse_index(pgftl);
    if err != 0 {
        return err;
    }
    let err = init_segment(pgftl);
    if err != 0 {
        return err;
    }
    pgftl.gc_list = Vec::new();

    let nr_segments = pgftl.dev().nr_segments();
    let Some(gc_seg_bits) = alloc_bitmap(nr_segments) else {
        pr_err!("memory allocation failed");
        return -libc::ENOMEM;
    };
    pgftl.gc_seg_bits = gc_seg_bits;

    pgftl.o_flags = flags;
    let cache_pages = PAGE_FTL_CACHE_PAGES.min(pgftl.map_entries().saturating_sub(1));
    *pgftl.cache.borrow_mut() = PageCache::new(cache_pages, pgftl.dev().page_size());

    match journal::recover(pgftl) {
        Ok(state) => {
            pgftl.journal = state;
            0
        }
        Err(err) => {
            pr_err!("page FTL recovery failed ({})", err);
            -(err.raw_os_error().unwrap_or(libc::EIO))
        }
    }
}

/// Open's exception path: release what the call allocated and report `err`.
fn open_failed(pgftl: &mut PageFtl, err: c_int) -> c_int {
    let _ = close_with_status(pgftl, false);
    err
}

/// C's `page_ftl_close` cleanup: compact the journal into a checkpoint,
/// release every allocation and close the device.
///
/// A panicked collector left the mapping half updated, so this close skips the
/// checkpoint and leaves the durable journal for recovery.
///
/// Returns the device's result, and 0 when there is no device to close.
pub(crate) fn close_with_status(pgftl: &mut PageFtl, collector_panicked: bool) -> c_int {
    if collector_panicked {
        pr_err!("the garbage collection thread panicked, leaving the journal for recovery");
    } else {
        let dirty = pgftl
            .journal
            .as_ref()
            .is_some_and(|journal| journal.dirty && !journal.broken);
        if dirty {
            if let Err(err) = journal::compact(pgftl) {
                pr_warn!("checkpoint compaction on close failed ({})", err);
            }
        }
    }

    // C's `page_ftl_free_segments` and four `free` calls
    // (`ftl/page/page-core.c:382-405`, `:431-450`) become dropping the owned
    // buffers here: segment bitmaps and LPN lists, the segment array, the L2P
    // table, the reverse index, the GC list and `gc_seg_bits`.
    pgftl.segments = Vec::new();
    pgftl.trans_map = Vec::new();
    pgftl.lpn_reverse_index = LpnReverseIndex::default();
    pgftl.gc_list = Vec::new();
    pgftl.gc_seg_bits = Vec::new();
    pgftl.journal = None;
    pgftl.reserved_segments = 0;
    pgftl.cache.borrow_mut().clear();

    if pgftl.has_device() {
        return pgftl.dev_mut().close();
    }
    0
}

/// Close an FTL with no running collector.
pub(crate) fn close(pgftl: &mut PageFtl) -> c_int {
    close_with_status(pgftl, false)
}

/// Flush pending writes to the device backend.
///
/// With an attached journal this uses the same failure handling as the data
/// paths: a failed device flush marks the journal broken. Without one, such
/// as under the `no-journal` feature or a directly built test FTL, it calls
/// the backend flush directly so pending writes become durable.
#[must_use]
pub fn flush(pgftl: &mut PageFtl) -> c_int {
    if !pgftl.has_device() {
        return -libc::ENODEV;
    }
    let result = if pgftl.journal.is_some() {
        journal::flush_journal(pgftl)
    } else {
        pgftl.dev_mut().flush()
    };
    result.map_or_else(|err| -(err.raw_os_error().unwrap_or(libc::EIO)), |()| 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::DEVICE_PAGE_SIZE;
    use crate::ftl::page::interface::PageFtlHandle;
    use crate::ftl::page::test_support::{self, CoreFixture, TestFaults};
    use crate::ftl::Ftl;
    use std::sync::Arc;

    /// Two segments of four pages: small enough that a write and an overwrite
    /// reach the collection queue.
    const NR_SEGMENTS: usize = 2;
    const PAGES_PER_SEGMENT: usize = 4;
    /// Payload length every dispatch test uses.
    const LEN: usize = 16;
    /// The flag pair C's callers pass, `page-interface.c:192`.
    const FLAGS: c_int = libc::O_CREAT | libc::O_RDWR;

    /// A native request the dispatch can drive. `data` must outlive the call.
    fn request(flag: DeviceDirection, sector: usize, data: &mut [u8]) -> PageRequest<'_> {
        PageRequest::new(flag, sector, data)
    }

    /// An opened FTL of [`NR_SEGMENTS`] segments with [`PAGES_PER_SEGMENT`]
    /// pages each.
    fn opened_fixture() -> CoreFixture {
        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        assert_eq!(open_without_collector(f.pgftl.as_mut(), None, FLAGS), 0);
        f
    }

    fn into_handle(mut fixture: CoreFixture) -> (PageFtlHandle, Arc<TestFaults>) {
        let pgftl = std::mem::replace(&mut fixture.pgftl, Box::new(PageFtl::new()));
        let faults = Arc::clone(&fixture.faults);
        (PageFtlHandle::new(*pgftl), faults)
    }

    fn opened_handle() -> (PageFtlHandle, Arc<TestFaults>) {
        let fixture = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        let (mut handle, faults) = into_handle(fixture);
        assert_eq!(handle.open(None, FLAGS), 0);
        (handle, faults)
    }

    /// Whether `segment`'s `use_bits` bitmap is clear.
    fn use_bits_clear(segment: &PageFtlSegment) -> bool {
        segment.use_bits.iter().all(|&word| word == 0)
    }

    #[test]
    fn open_close_lifecycle_releases_every_resource() {
        let (mut handle, _faults) = opened_handle();

        {
            let pgftl = crate::ftl::lock_recover(&handle.state);
            // The device is open: its backend filled the store, bad segment
            // bitmap and geometry the FTL then read.
            assert_eq!(pgftl.dev().board().badseg_bitmap_len(), 1);
            assert_eq!(
                pgftl.dev().nr_segments(),
                NR_SEGMENTS + journal::RESERVED_SEGMENTS
            );
            assert_eq!(pgftl.dev().pages_per_segment(), PAGES_PER_SEGMENT);

            assert!(!pgftl.trans_map.is_empty());
            assert_eq!(pgftl.map_entries(), NR_SEGMENTS * PAGES_PER_SEGMENT + 1);
            assert_eq!(pgftl.trans_map[0], PADDR_EMPTY);
            assert_eq!(pgftl.trans_map[pgftl.map_entries() - 1], PADDR_EMPTY);
            assert_eq!(pgftl.lpn_reverse_index.len(), pgftl.map_entries());
            assert!((0..pgftl.lpn_reverse_index.len())
                .all(|lpn| pgftl.lpn_reverse_index.locate(lpn).is_none()));
            assert!(!pgftl.segments.is_empty());
            assert!(!pgftl.gc_seg_bits.is_empty());
            assert!(pgftl.gc_list.is_empty());
            assert_eq!(pgftl.alloc_segnum, 0);
            assert_eq!(pgftl.o_flags, FLAGS);
            assert_eq!(
                pgftl.cache.borrow().capacity(),
                PAGE_FTL_CACHE_PAGES.min(NR_SEGMENTS * PAGES_PER_SEGMENT)
            );
            assert!(pgftl.cache.borrow().is_empty());
            assert!(pgftl.gc_thread.is_some(), "the GC thread is running");
        }
        assert!(!handle.stop.load(Ordering::SeqCst));

        assert_eq!(handle.close(), 0);

        // Everything the open allocated is gone again and the thread is joined.
        {
            let pgftl = crate::ftl::lock_recover(&handle.state);
            assert!(pgftl.trans_map.is_empty());
            assert!(pgftl.lpn_reverse_index.is_empty());
            assert!(pgftl.segments.is_empty());
            assert!(pgftl.gc_seg_bits.is_empty());
            assert!(pgftl.gc_list.is_empty());
            assert!(pgftl.cache.borrow().is_empty());
            assert_eq!(pgftl.cache.borrow().capacity(), 0);
            assert!(pgftl.gc_thread.is_none());

            // The device is closed too: the ramdisk released its bitmap.
            assert_eq!(pgftl.dev().board().badseg_bitmap_len(), 0);
        }

        // A second lifecycle without `O_CREAT`, which C warns about and
        // accepts. The open reinitializes everything the close released.
        let reopened = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        let (mut reopened, _) = into_handle(reopened);
        assert_eq!(reopened.open(None, libc::O_RDWR), 0);
        {
            let pgftl = crate::ftl::lock_recover(&reopened.state);
            assert_eq!(pgftl.o_flags, libc::O_RDWR);
            assert!(!pgftl.trans_map.is_empty());
            assert!(!pgftl.segments.is_empty());
            assert!(pgftl.gc_thread.is_some());
        }
        assert_eq!(reopened.close(), 0);
        assert!(crate::ftl::lock_recover(&reopened.state)
            .trans_map
            .is_empty());
    }

    #[test]
    fn gc_stop_requests_are_per_ftl() {
        // C's one global flag means one FTL's close stops every collector
        // (`ftl/page/page-core.c:24`, `:422`). Each handle owns its stop flag,
        // so two FTLs shut down independently.
        let (mut first, _first_faults) = opened_handle();
        let (mut second, _second_faults) = opened_handle();

        assert!(!first.stop.load(Ordering::SeqCst));
        assert!(!second.stop.load(Ordering::SeqCst));

        first.stop.store(true, Ordering::SeqCst);
        assert!(first.stop.load(Ordering::SeqCst));
        assert!(!second.stop.load(Ordering::SeqCst));

        assert_eq!(first.close(), 0);
        assert!(crate::ftl::lock_recover(&first.state).gc_thread.is_none());
        assert!(crate::ftl::lock_recover(&second.state).gc_thread.is_some());
        assert_eq!(second.close(), 0);
        assert!(crate::ftl::lock_recover(&second.state).gc_thread.is_none());
    }

    #[test]
    fn segment_and_bitmap_allocation_matches_c() {
        let mut f = CoreFixture::new(NR_SEGMENTS + 1, PAGES_PER_SEGMENT);
        assert_eq!(open_without_collector(f.pgftl.as_mut(), None, FLAGS), 0);

        let pgftl = f.pgftl.as_mut();
        let mut bitmaps = Vec::new();
        for segment in &pgftl.segments[..=NR_SEGMENTS] {
            assert!(!segment.use_bits.is_empty());
            assert_eq!(segment.free_pages(), PAGES_PER_SEGMENT as i32);
            assert_eq!(segment.nr_valid_pages.load(Ordering::SeqCst), 0);
            assert!(segment.lpn_list.is_empty());
            assert!(use_bits_clear(segment), "the bitmap starts zeroed");
            bitmaps.push(segment.use_bits.as_ptr() as usize);
        }
        bitmaps.sort_unstable();
        bitmaps.dedup();
        assert_eq!(bitmaps.len(), NR_SEGMENTS + 1, "one bitmap per segment");

        // The C ABI entry point resets a segment the way the erase path does.
        pgftl.segments[0].set_use_bit(3);
        pgftl.segments[0].nr_free_pages.store(0, Ordering::SeqCst);
        pgftl.segments[0]
            .nr_valid_pages
            .store(PAGES_PER_SEGMENT as i32, Ordering::SeqCst);
        pgftl.segments[0].lpn_list.push(1);

        let segment = &pgftl.segments[0];
        let _ = segment;
        segment_data_init(pgftl, 0);

        let segment = &pgftl.segments[0];
        assert_eq!(segment.free_pages(), PAGES_PER_SEGMENT as i32);
        assert_eq!(segment.nr_valid_pages.load(Ordering::SeqCst), 0);
        assert!(use_bits_clear(segment));
        assert!(segment.lpn_list.is_empty());
    }

    #[test]
    fn submit_request_dispatches_write_read_and_erase() {
        let mut f = opened_fixture();
        let pgftl = f.pgftl.as_mut();

        // A write maps the logical page to a page of the first segment.
        let mut payload = vec![0x5au8; LEN];
        let mut write_rq = request(DeviceDirection::Write, 0, &mut payload);
        assert_eq!(submit_request(pgftl, &mut write_rq).unwrap(), LEN as isize);
        assert_eq!(
            pgftl.trans_map[0],
            device_address::from_segment_page(0, 0).lpn
        );
        assert_eq!(pgftl.segments[0].free_pages(), PAGES_PER_SEGMENT as i32 - 1);
        assert_eq!(pgftl.segments[0].nr_valid_pages.load(Ordering::SeqCst), 1);

        // A read of the same logical page comes back through the read path.
        let mut buf = vec![0u8; LEN];
        let mut read_rq = request(DeviceDirection::Read, 0, &mut buf);
        assert_eq!(submit_request(pgftl, &mut read_rq).unwrap(), LEN as isize);
        assert_eq!(buf, payload);

        // An erase with nothing queued collects nothing and reports 0.
        let mut erase_rq = PageRequest::erase();
        assert_eq!(submit_request(pgftl, &mut erase_rq).unwrap(), 0);
        assert_eq!(pgftl.segments[0].free_pages(), PAGES_PER_SEGMENT as i32 - 1);
        assert_eq!(pgftl.segments[0].nr_valid_pages.load(Ordering::SeqCst), 1);

        // An undefined flag is C's `-EINVAL` (`page-core.c:372-374`).
        let mut bad_rq = PageRequest::from_parts(None, 0, None, 0);
        assert_eq!(
            submit_request(pgftl, &mut bad_rq)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EINVAL)
        );
        // A second write and read advance the same dispatch counters.
        let mut payload = vec![0x5bu8; LEN];
        let mut write_rq = request(DeviceDirection::Write, DEVICE_PAGE_SIZE, &mut payload);
        assert_eq!(submit_request(pgftl, &mut write_rq).unwrap(), LEN as isize);
        let mut buf = vec![0u8; LEN];
        let mut read_rq = request(DeviceDirection::Read, DEVICE_PAGE_SIZE, &mut buf);
        assert_eq!(submit_request(pgftl, &mut read_rq).unwrap(), LEN as isize);
        assert_eq!(buf, payload);

        // The write landed on a fresh page of the same segment.
        assert_eq!(pgftl.segments[0].free_pages(), PAGES_PER_SEGMENT as i32 - 2);
        assert_eq!(pgftl.segments[0].nr_valid_pages.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn erase_dispatch_collects_a_queued_segment() {
        // The extra segment keeps the overwrite above the relocation reserve.
        let mut f = CoreFixture::new(NR_SEGMENTS + 1, PAGES_PER_SEGMENT);
        assert_eq!(open_without_collector(f.pgftl.as_mut(), None, FLAGS), 0);
        let pgftl = f.pgftl.as_mut();

        // Fill the first segment, then overwrite its first page: the copy lands
        // in the second segment and queues the first for collection.
        for lpn in 0..PAGES_PER_SEGMENT {
            let mut payload = vec![0x40 + lpn as u8; LEN];
            let mut rq = request(DeviceDirection::Write, lpn * DEVICE_PAGE_SIZE, &mut payload);
            assert_eq!(submit_request(pgftl, &mut rq).unwrap(), LEN as isize);
        }
        let mut payload = vec![0xa0u8; LEN];
        let mut rq = request(DeviceDirection::Write, 0, &mut payload);
        assert_eq!(submit_request(pgftl, &mut rq).unwrap(), LEN as isize);

        assert_eq!(pgftl.gc_list.len(), 1);

        // The erase dispatch routes to `page_ftl_do_gc`: the victim's three
        // remaining pages move, then the segment is erased and reset.
        let mut erase_rq = PageRequest::erase();
        assert_eq!(submit_request(pgftl, &mut erase_rq).unwrap(), 0);

        let victim = &pgftl.segments[0];
        assert_eq!(victim.free_pages(), PAGES_PER_SEGMENT as i32);
        assert_eq!(victim.nr_valid_pages.load(Ordering::SeqCst), 0);
        assert!(use_bits_clear(victim));
        assert!(victim.lpn_list.is_empty());
        assert!(pgftl.gc_list.is_empty());
        assert_eq!(pgftl.gc_seg_bits[0], 0, "the gc bit is cleared");

        // Every logical page still resolves to its payload.
        let other = &pgftl.segments[1];
        assert_eq!(other.free_pages(), 0);
        assert_eq!(other.nr_valid_pages.load(Ordering::SeqCst), 4);
        for lpn in 0..PAGES_PER_SEGMENT {
            let mut buf = vec![0u8; LEN];
            let mut rq = request(DeviceDirection::Read, lpn * DEVICE_PAGE_SIZE, &mut buf);
            assert_eq!(submit_request(pgftl, &mut rq).unwrap(), LEN as isize);
            if lpn == 0 {
                assert_eq!(buf, vec![0xa0u8; LEN], "the overwritten page");
            } else {
                assert_eq!(buf, vec![0x40 + lpn as u8; LEN], "the relocated page");
            }
        }
        test_support::assert_lpn_reverse_index_consistent(pgftl);
    }

    #[test]
    fn gc_thread_iteration_runs_one_pass_or_stops() {
        // Twelve segments: C's ratio bound is `nr_segments * 0.1`, so a device
        // needs at least ten segments before a pass collects anything.
        const SEGMENTS: usize = 12;
        const FILL: usize = SEGMENTS * PAGES_PER_SEGMENT - 8;

        let mut f = CoreFixture::new(SEGMENTS, PAGES_PER_SEGMENT);
        assert_eq!(open_without_collector(f.pgftl.as_mut(), None, FLAGS), 0);

        // The thread loop checks the exit request before this runs, so a pass
        // is the only thing left to test here.
        let pgftl = f.pgftl.as_mut();
        assert_eq!(pgftl.free_pages(), SEGMENTS * PAGES_PER_SEGMENT);

        // Above the threshold the pass is skipped (`page-core.c:57-61`): every
        // page is free.
        assert_eq!(gc_pass(pgftl).unwrap(), 0);
        assert!(pgftl.gc_list.is_empty());

        // Fill all but eight pages, then overwrite one page of the first
        // segment. Seven of forty eight pages are free, under the threshold, so
        // the pass runs.
        for lpn in 0..FILL {
            let mut payload = vec![0x11u8; LEN];
            let mut rq = request(DeviceDirection::Write, lpn * DEVICE_PAGE_SIZE, &mut payload);
            assert_eq!(submit_request(pgftl, &mut rq).unwrap(), LEN as isize);
        }
        let mut payload = vec![0x22u8; LEN];
        let mut rq = request(DeviceDirection::Write, 0, &mut payload);
        assert_eq!(submit_request(pgftl, &mut rq).unwrap(), LEN as isize);

        assert_eq!(pgftl.free_pages(), 7);
        assert_eq!(pgftl.gc_list.len(), 1);

        assert!(gc_thread_iteration(pgftl));

        // The victim was drained, relocated into the free tail and reset.
        let victim = &pgftl.segments[0];
        assert_eq!(victim.free_pages(), PAGES_PER_SEGMENT as i32);
        assert_eq!(victim.nr_valid_pages.load(Ordering::SeqCst), 0);
        assert!(victim.lpn_list.is_empty());
        assert!(pgftl.gc_list.is_empty());
        assert_eq!(pgftl.gc_seg_bits[0], 0, "the gc bit is cleared");
        // The erased segment's four pages are back, and the three relocated
        // pages took three of the free tail: 7 + 4 - 3.
        assert_eq!(pgftl.free_pages(), 8);
        test_support::assert_lpn_reverse_index_consistent(pgftl);

        // A failing pass stops the loop. Queue the victim by hand with an LPN
        // the mapping still holds and pin the counters under the threshold so
        // the pass reaches the copy.
        pgftl.segments[0].lpn_list.push(1);
        pgftl.segments[0].nr_valid_pages.store(1, Ordering::SeqCst);
        pgftl.gc_list.insert(0, 0);
        bits::set_bit(&mut pgftl.gc_seg_bits, 0);
        for segment in &pgftl.segments[..SEGMENTS] {
            segment.nr_free_pages.store(0, Ordering::SeqCst);
        }
        // One free page outside the victim satisfies the relocation reserve,
        // so the pass reaches the copy and fails on the injected read.
        pgftl.segments[1].nr_free_pages.store(1, Ordering::SeqCst);
        assert!(!f.with_failing_read(|f| gc_thread_iteration(f.pgftl.as_mut())));

        // The pass stopped where it failed: the victim was unlinked, its gc
        // bit is still raised, and nothing was relocated.
        assert!(f.pgftl.gc_list.is_empty());
        assert_eq!(f.pgftl.gc_seg_bits[0] & 1, 1, "the gc bit stays raised");
        assert_eq!(
            f.pgftl.segments[0].nr_free_pages.load(Ordering::SeqCst),
            0,
            "the victim's free pages stay pinned"
        );
    }

    #[test]
    fn close_releases_a_queued_gc_list_and_the_segment_lists() {
        // A segment queued for collection when the FTL is closed: C frees the
        // list (`page-core.c:442-445`) and each segment's LPN list
        // (`:431-435`, `:386-395`).
        let mut f = CoreFixture::new(NR_SEGMENTS + 1, PAGES_PER_SEGMENT);
        assert_eq!(open_without_collector(f.pgftl.as_mut(), None, FLAGS), 0);
        let pgftl = f.pgftl.as_mut();
        for lpn in 0..PAGES_PER_SEGMENT {
            let mut payload = vec![0x40 + lpn as u8; LEN];
            let mut rq = request(DeviceDirection::Write, lpn * DEVICE_PAGE_SIZE, &mut payload);
            assert_eq!(submit_request(pgftl, &mut rq).unwrap(), LEN as isize);
        }
        let mut payload = vec![0xa0u8; LEN];
        let mut rq = request(DeviceDirection::Write, 0, &mut payload);
        assert_eq!(submit_request(pgftl, &mut rq).unwrap(), LEN as isize);

        assert_eq!(pgftl.gc_list.len(), 1);
        assert!(!pgftl.segments[1].lpn_list.is_empty());

        assert_eq!(close(f.pgftl.as_mut()), 0);
        assert!(f.pgftl.gc_list.is_empty());
        assert!(f.pgftl.segments.is_empty());
    }

    #[test]
    fn flush_reports_device_failure_and_marks_the_journal_broken() {
        let mut f = opened_fixture();
        assert_eq!(flush(f.pgftl.as_mut()), 0);

        f.faults.fail_flush.store(true, Ordering::SeqCst);
        assert_eq!(flush(f.pgftl.as_mut()), -libc::EIO);
        if let Some(journal) = f.pgftl.journal.as_ref() {
            assert!(journal.broken, "a failed flush marks the journal broken");
        }
        f.faults.fail_flush.store(false, Ordering::SeqCst);
    }

    #[test]
    fn handle_flush_dispatches_to_the_ftl() {
        let (mut handle, faults) = opened_handle();
        assert_eq!(handle.flush(), 0);
        faults.fail_flush.store(true, Ordering::SeqCst);
        assert_eq!(handle.flush(), -libc::EIO);
        faults.fail_flush.store(false, Ordering::SeqCst);
        assert_eq!(handle.close(), 0);
    }

    /// Wait until the collector has parked `expected` times.
    fn wait_for_collector_parks(handle: &PageFtlHandle, expected: usize) -> bool {
        let parked = || {
            crate::ftl::lock_recover(&handle.state)
                .collector_parks
                .load(Ordering::SeqCst)
                >= expected
        };
        #[cfg(miri)]
        {
            (0..10_000).any(|_| {
                parked() || {
                    std::thread::yield_now();
                    false
                }
            })
        }
        #[cfg(not(miri))]
        {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            std::iter::repeat_with(|| {
                if parked() {
                    Some(true)
                } else if std::time::Instant::now() >= deadline {
                    Some(false)
                } else {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                    None
                }
            })
            .find_map(|decision| decision)
            .unwrap_or(false)
        }
    }

    #[test]
    fn collector_wakes_and_restores_free_pages_above_the_threshold() {
        const SEGMENTS: usize = 8;
        const PAGES: usize = 2;
        const FILL: usize = 12;

        let fixture = CoreFixture::new(SEGMENTS, PAGES);
        let (mut handle, _faults) = into_handle(fixture);
        assert_eq!(handle.open(None, FLAGS), 0);
        assert!(
            wait_for_collector_parks(&handle, 1),
            "the idle collector did not park"
        );

        {
            let mut pgftl = crate::ftl::lock_recover(&handle.state);
            for lpn in 0..FILL {
                let mut payload = vec![0x11u8; LEN];
                let mut rq = request(DeviceDirection::Write, lpn * DEVICE_PAGE_SIZE, &mut payload);
                assert_eq!(
                    page::write::write_page_no_collect(&mut pgftl, &mut rq).unwrap(),
                    LEN
                );
            }
            for lpn in 0..PAGES {
                let mut payload = vec![0x22u8; LEN];
                let mut rq = request(DeviceDirection::Write, lpn * DEVICE_PAGE_SIZE, &mut payload);
                assert_eq!(
                    page::write::write_page_no_collect(&mut pgftl, &mut rq).unwrap(),
                    LEN
                );
            }
            assert!(page::gc::threshold_reached(&pgftl, pgftl.free_pages()));
            assert!(!pgftl.gc_list.is_empty());
        }

        assert!(
            wait_for_collector_parks(&handle, 2),
            "the collector did not run and park again"
        );
        {
            let pgftl = crate::ftl::lock_recover(&handle.state);
            assert!(!page::gc::threshold_reached(&pgftl, pgftl.free_pages()));
            assert!(pgftl.gc_list.is_empty());
            assert_eq!(pgftl.segments[0].free_pages(), PAGES as i32);
        }
        assert_eq!(handle.close(), 0);
    }

    #[test]
    fn threshold_crossing_write_wakes_the_parked_collector() {
        const SEGMENTS: usize = 8;
        const PAGES: usize = 2;

        let fixture = CoreFixture::new(SEGMENTS, PAGES);
        let (mut handle, _faults) = into_handle(fixture);
        assert_eq!(handle.open(None, FLAGS), 0);
        assert!(
            wait_for_collector_parks(&handle, 1),
            "the idle collector did not park"
        );

        // Queue segment 0 while free pages stay above the threshold, then let
        // the wake from that queue drain so the collector parks again.
        {
            let mut pgftl = crate::ftl::lock_recover(&handle.state);
            for lpn in 0..PAGES {
                let mut payload = vec![0x11u8; LEN];
                let mut rq = request(DeviceDirection::Write, lpn * DEVICE_PAGE_SIZE, &mut payload);
                assert_eq!(
                    page::write::write_page_no_collect(&mut pgftl, &mut rq).unwrap(),
                    LEN
                );
            }
            let mut payload = vec![0x22u8; LEN];
            let mut rq = request(DeviceDirection::Write, 0, &mut payload);
            assert_eq!(page::write::write_page(&mut pgftl, &mut rq).unwrap(), LEN);
            assert!(!page::gc::threshold_reached(&pgftl, pgftl.free_pages()));
            assert_eq!(pgftl.gc_list.len(), 1);
        }
        assert!(
            wait_for_collector_parks(&handle, 2),
            "the collector did not park with the queued segment"
        );

        // Fresh unmapped writes invalidate nothing. The crossing write is the
        // only signal the parked collector receives.
        {
            let mut pgftl = crate::ftl::lock_recover(&handle.state);
            let mut lpn = PAGES;
            while !page::gc::threshold_reached(&pgftl, pgftl.free_pages()) {
                let mut payload = vec![0x33u8; LEN];
                let mut rq = request(DeviceDirection::Write, lpn * DEVICE_PAGE_SIZE, &mut payload);
                assert_eq!(page::write::write_page(&mut pgftl, &mut rq).unwrap(), LEN);
                lpn += 1;
            }
            assert!(
                pgftl.free_pages() > page::gc::relocation_reserve_pages(&pgftl),
                "the crossing write reached the relocation reserve"
            );
            assert_eq!(pgftl.gc_list.len(), 1);
        }

        assert!(
            wait_for_collector_parks(&handle, 3),
            "the threshold crossing did not wake the collector"
        );
        {
            let pgftl = crate::ftl::lock_recover(&handle.state);
            assert!(!page::gc::threshold_reached(&pgftl, pgftl.free_pages()));
            assert!(pgftl.gc_list.is_empty());
            assert_eq!(pgftl.segments[0].free_pages(), PAGES as i32);
        }
        assert_eq!(handle.close(), 0);
    }

    #[test]
    fn failed_write_still_wakes_the_collector_after_threshold_crossing() {
        const SEGMENTS: usize = 8;
        const PAGES: usize = 2;

        let fixture = CoreFixture::new(SEGMENTS, PAGES);
        let (mut handle, faults) = into_handle(fixture);
        assert_eq!(handle.open(None, FLAGS), 0);
        assert!(
            wait_for_collector_parks(&handle, 1),
            "the idle collector did not park"
        );

        {
            let pgftl = crate::ftl::lock_recover(&handle.state);
            for (segnum, segment) in pgftl.segments.iter().enumerate() {
                let free = match segnum {
                    0 | 1 => PAGES as i32,
                    _ => 0,
                };
                segment.nr_free_pages.store(free, Ordering::SeqCst);
            }
            assert!(!page::gc::threshold_reached(&pgftl, pgftl.free_pages()));
        }

        faults.short_write.store(true, Ordering::SeqCst);
        let mut payload = vec![0x5au8; LEN];
        let written = Ftl::write(&mut handle, &mut payload, 0);
        assert_eq!(written, 0, "the injected short write must fail");
        {
            let pgftl = crate::ftl::lock_recover(&handle.state);
            assert!(page::gc::threshold_reached(&pgftl, pgftl.free_pages()));
        }
        assert!(
            wait_for_collector_parks(&handle, 2),
            "the failed write did not wake the collector"
        );

        faults.short_write.store(false, Ordering::SeqCst);
        assert_eq!(handle.close(), 0);
    }

    #[test]
    fn sustained_writes_cross_the_gc_threshold_without_efault() {
        #[cfg(miri)]
        const SEGMENTS: usize = 6;
        #[cfg(miri)]
        const PAGES: usize = 2;
        #[cfg(miri)]
        const RUN_FOR: std::time::Duration = std::time::Duration::ZERO;
        #[cfg(not(miri))]
        const SEGMENTS: usize = 12;
        #[cfg(not(miri))]
        const PAGES: usize = 8;
        #[cfg(not(miri))]
        const RUN_FOR: std::time::Duration = std::time::Duration::from_millis(1050);
        const WORKING_SET: usize = (SEGMENTS / 2) * PAGES;

        let fixture = CoreFixture::new(SEGMENTS, PAGES);
        let (mut handle, _faults) = into_handle(fixture);
        assert_eq!(handle.open(None, FLAGS), 0);

        let mut payload = vec![0u8; DEVICE_PAGE_SIZE];
        let started = std::time::Instant::now();
        let mut writes = 0usize;
        while writes < WORKING_SET * 2 || started.elapsed() < RUN_FOR {
            let lpn = writes % WORKING_SET;
            payload[0] = (writes & 0xff) as u8;
            let ret = Ftl::write(&mut handle, &mut payload, lpn * DEVICE_PAGE_SIZE);
            assert_eq!(
                ret, DEVICE_PAGE_SIZE as isize,
                "write {writes} at lpn {lpn} failed"
            );
            writes += 1;
        }
        assert!(
            writes >= WORKING_SET * 2,
            "the workload did not recycle pages across the threshold"
        );
        assert_eq!(handle.close(), 0);
    }

    #[test]
    fn unopened_ftls_are_rejected_or_noop() {
        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        let mut bare: PageFtl = PageFtl::new();

        assert_eq!(
            open_without_collector(&mut bare, None, FLAGS),
            -libc::EINVAL,
            "a page FTL without a device"
        );

        // Closing an FTL that was never opened has nothing to release, no
        // thread to join and reports the device's result.
        assert_eq!(close(f.pgftl.as_mut()), 0);

        // The same without a device: nothing to close or release.
        assert_eq!(close(&mut bare), 0);

        // The guards ran before anything was touched.
        assert!(f.pgftl.trans_map.is_empty());
        assert!(f.pgftl.segments.is_empty());
        assert!(f.pgftl.gc_seg_bits.is_empty());
        assert!(f.pgftl.gc_thread.is_none());
    }

    #[test]
    fn failed_device_open_maps_to_einval_and_leaves_nothing_allocated() {
        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        let ret = f.with_failing_open(|f| open_without_collector(f.pgftl.as_mut(), None, FLAGS));
        assert_eq!(ret, -libc::EINVAL, "C maps every device failure to EINVAL");
        assert!(f.pgftl.trans_map.is_empty());
        assert!(f.pgftl.segments.is_empty());
        assert!(f.pgftl.gc_seg_bits.is_empty());
        assert!(f.pgftl.gc_thread.is_none());
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri aborts on the huge reservation")]
    fn allocation_failure_is_reported_as_enomem() {
        // The L2P table is `(total_size / page_size + 1) * 4` bytes, so 2^44
        // segments of four pages ask for a 256TiB allocation, which `malloc`
        // refuses as C's `-ENOMEM` (`page-core.c:217-220`).
        let mut f = CoreFixture::new(1usize << 44, PAGES_PER_SEGMENT);
        let ret = open_without_collector(f.pgftl.as_mut(), None, FLAGS);
        assert_eq!(ret, -libc::ENOMEM);

        // The failed open released everything it had taken.
        assert!(f.pgftl.trans_map.is_empty());
        assert!(f.pgftl.segments.is_empty());
        assert!(f.pgftl.gc_seg_bits.is_empty());
        assert!(f.pgftl.gc_thread.is_none());
    }

    #[test]
    fn dispatch_rejects_a_logical_page_past_the_table() {
        // The dispatch reports the read and write paths' bound the same way:
        // a sector past the map never reaches the device.
        let mut f = opened_fixture();
        let pgftl = f.pgftl.as_mut();
        let page_size = pgftl.dev().page_size();
        let sector = pgftl.map_entries() * page_size;

        let mut payload = vec![0u8; LEN];
        let mut write_rq = request(DeviceDirection::Write, sector, &mut payload);
        assert_eq!(
            submit_request(pgftl, &mut write_rq)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EINVAL)
        );

        let mut buf = vec![0u8; LEN];
        let mut read_rq = request(DeviceDirection::Read, sector, &mut buf);
        assert_eq!(
            submit_request(pgftl, &mut read_rq)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EINVAL)
        );

        // The device never saw a request: the segments are untouched.
        for segment in &pgftl.segments[..NR_SEGMENTS] {
            assert_eq!(segment.free_pages(), PAGES_PER_SEGMENT as i32);
            assert_eq!(segment.nr_valid_pages.load(Ordering::SeqCst), 0);
        }
    }
}
