//! Page FTL core lifecycle, journal recovery and request dispatch, ported from
//! `ftl/page/page-core.c`.
//!
//! [`open`], [`close`] and [`submit_request`] mirror C's `page_ftl_open`,
//! `page_ftl_close` and `page_ftl_submit_request`. The statics mirror the
//! file's: `alloc_bitmap`, `init_segment`, `init_map`, the GC thread's
//! `gc_thread_iteration` turn and `gc_pass` body. C's
//! `page_ftl_segment_data_init` lives here as [`segment_data_init`], which
//! [`crate::ftl::page_gc`] calls. `page_ftl_free_segments` and
//! `page_ftl_init_bus_lock` have no port: the buffers are owned here and the
//! lock array is deleted (see the deviations in [`crate::ftl`]).
//!
//! [`open`] recovers the newest on-device checkpoint and journal through the
//! journal module, and [`close`] compacts the journal into a new checkpoint
//! before releasing the state. The `no-journal` feature skips both steps.

use core::ffi::{c_char, c_int};
use core::mem::size_of;
use core::ptr;
use core::sync::atomic::Ordering;
use core::time::Duration;
use std::collections::HashSet;
use std::io;
use std::sync::{Mutex, MutexGuard};

#[cfg(test)]
use crate::bits;
#[cfg(test)]
use crate::device::device_address;
use crate::device::{device_request, DeviceDirection, PADDR_EMPTY};
#[cfg(not(feature = "no-journal"))]
use crate::ftl::journal;
use crate::ftl::page_gc;
use crate::ftl::page_read;
use crate::ftl::page_write;
use crate::ftl::{PageFtl, PageFtlLock, PageFtlSegment, PAGE_FTL_GC_RATIO, PAGE_FTL_GC_THRESHOLD};
use crate::{pr_debug, pr_err, pr_warn};

/// C's `req.tv_sec = 1` (`ftl/page/page-core.c:35`), the pause between two GC
/// thread turns.
const GC_THREAD_INTERVAL: Duration = Duration::from_secs(1);

/// The FTLs whose collector has been asked to stop, keyed by FTL address.
///
/// C keeps one `static int is_gc_thread_exit` for the whole process
/// (`ftl/page/page-core.c:24`), so one FTL's close (`:422`) stops every
/// collector. Keying by FTL here lets two FTLs shut down independently.
/// `close` removes the key after the join.
static GC_THREAD_STOP: Mutex<Option<HashSet<usize>>> = Mutex::new(None);

/// The GC thread stop set, taken through [`crate::ftl::lock_recover`]. The set
/// holds addresses whose updates cannot panic, so recovery only ever sees a
/// poison another thread left behind.
fn gc_thread_stop() -> MutexGuard<'static, Option<HashSet<usize>>> {
    crate::ftl::lock_recover(&GC_THREAD_STOP)
}

/// Ask the collector of the FTL at `key` to stop, C's
/// `__atomic_store_n(&is_gc_thread_exit, 1)`.
fn request_gc_stop(key: usize) {
    gc_thread_stop()
        .get_or_insert_with(HashSet::new)
        .insert(key);
}

/// Forget the stop request of the FTL at `key`, C's
/// `__atomic_store_n(&is_gc_thread_exit, 0)`.
fn clear_gc_stop(key: usize) {
    if let Some(stops) = gc_thread_stop().as_mut() {
        stops.remove(&key);
    }
}

/// Whether the collector of the FTL at `key` has been asked to stop, C's
/// `__atomic_load_n(&is_gc_thread_exit)`.
fn gc_stop_requested(key: usize) -> bool {
    gc_thread_stop()
        .as_ref()
        .is_some_and(|stops| stops.contains(&key))
}

/// C's `BITS_TO_UINT64_ALIGN` (`include/bits.h:17`): the bytes one bitmap of
/// `bits` bits takes, one `u64` bucket per 64 bits.
fn bits_to_bytes(bits: usize) -> usize {
    (bits / 64 + 1) * size_of::<u64>()
}

/// C's `page_ftl_alloc_bitmap` (`ftl/page/page-core.c:85`): a zeroed bitmap of
/// `bits` bits, or `None` where C reports `-ENOMEM` through its out parameter.
fn alloc_bitmap(bits: usize) -> Option<Vec<u64>> {
    let words = bits_to_bytes(bits) / size_of::<u64>();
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

    for segnum in 0..nr_segments {
        let Some(use_bits) = alloc_bitmap(pages_per_segment) else {
            pr_err!("initialize the use bitmap failed (segnum: {})", segnum);
            return -libc::ENOMEM;
        };
        segments.push(PageFtlSegment::new(use_bits, pages_per_segment as i32));
        pr_debug!(
            "initialize the segment {} (bits: {}, size: {})",
            segnum,
            pages_per_segment,
            pages_per_segment / 8
        );
    }
    pgftl.segments = segments;

    0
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

/// C's `page_ftl_submit_request` (`ftl/page/page-core.c:329`): dispatch one
/// request to the read, write or collection path.
///
/// Returns C's `ssize_t`: 0 for an erase, the byte count the read or write
/// path reports, or a negated errno. The `&mut PageFtl` borrow replaces C's
/// `gc_mutex` hold across `page_ftl_do_gc`.
///
/// # Errors
/// `EINVAL` for a flag C does not define, otherwise the dispatched path's error.
pub fn submit_request(pgftl: &mut PageFtl, request: &mut device_request) -> io::Result<isize> {
    match request.direction() {
        Some(DeviceDirection::Write) => {
            page_write::write_page(pgftl, request).map(|len| len as isize)
        }
        Some(DeviceDirection::Read) => page_read::read_page(pgftl, request).map(|len| len as isize),
        Some(DeviceDirection::Erase) => page_gc::do_gc(pgftl).map(|()| 0),
        None => {
            pr_err!("invalid flag detected: {}", request.flag);
            Err(io::Error::from_raw_os_error(libc::EINVAL))
        }
    }
}

/// C's GC thread loop body (`ftl/page/page-core.c:57-71`): skip while more than
/// [`PAGE_FTL_GC_THRESHOLD`] of the pages are free, otherwise collect up to
/// [`PAGE_FTL_GC_RATIO`] of the segments. `page_ftl_do_gc` never reads its
/// request, so this builds one per pass where C reused one.
fn gc_pass(pgftl: &mut PageFtl) -> io::Result<isize> {
    let total_pages = pgftl.user_segments() * pgftl.dev().pages_per_segment();
    let free_pages = pgftl.free_pages();
    if free_pages as f64 > total_pages as f64 * PAGE_FTL_GC_THRESHOLD {
        return Ok(0);
    }

    // SAFETY: every field of `device_request` accepts an all-zero bit pattern,
    // and this request only carries the erase flag into `gc_from_list`.
    let mut request = unsafe { core::mem::MaybeUninit::<device_request>::zeroed().assume_init() };
    request.flag = DeviceDirection::Erase.into();
    page_gc::gc_from_list(pgftl, &mut request, PAGE_FTL_GC_RATIO)
}

/// One turn of C's GC thread loop after the sleep (`ftl/page/page-core.c:55-70`):
/// run one pass and stop when it fails. Returns whether the loop continues. The
/// thread checks the exit request before taking the lock, so this runs only
/// when no exit is asked.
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

/// The FTL pointer the collector thread carries, as a `Send` handle.
///
/// A Rust thread's closure must be `Send` and [`PageFtl`] is not, so the
/// pointer is wrapped. C passed the same pointer to `pthread_create` with no
/// such bound. Safety follows C: the FTL stays alive and unmoved until the join
/// in [`close`], and the collector touches nothing but it.
struct GcThreadTarget(*mut PageFtl);

// SAFETY: `open` spawns the thread over an FTL it holds alive until `close`
// joins it, and `GcThreadTarget` is a plain pointer wrapper whose only
// operation is to be moved into that thread.
unsafe impl Send for GcThreadTarget {}

/// C's `page_ftl_gc_thread` (`ftl/page/page-core.c:33`): sleep, then run one
/// [`gc_thread_iteration`] until the exit flag is raised or a pass fails. The
/// target stays alive until the join in [`close`], the contract C's
/// `pthread_create` relies on.
fn gc_thread_main(target: GcThreadTarget) {
    let pgftl = target.0;
    assert!(!pgftl.is_null(), "the garbage collector has no page FTL");
    // No startup field read: `open` checked the device, and `close` may join
    // while the allocation is still owned.

    loop {
        std::thread::sleep(GC_THREAD_INTERVAL);
        let exit_requested = gc_stop_requested(pgftl as usize);
        // Leave before taking the FTL: `close` joins this thread while it
        // still holds the fixture, and an exit request needs no pass.
        if exit_requested {
            break;
        }
        // C's thread reaches the FTL through `page_ftl_gc_from_list`, which
        // takes `pgftl->mutex` itself (`page-gc.c:259`, `:283`). The native
        // path owns the borrow, so the mutex is held here.
        // SAFETY: the target FTL stays live and unmoved until `close` joins
        // this thread.
        let mut lock = unsafe { PageFtlLock::acquire(pgftl) };
        if !gc_thread_iteration(lock.get()) {
            break;
        }
    }
}

/// C's `page_ftl_open` (`ftl/page/page-core.c:240`): bring an FTL up on its
/// `dev`.
///
/// Returns 0 or a negated errno. A failure releases everything by running
/// [`close`], C's `exception` label. This is the only open entry point: C
/// builds the FTL through `ffi_page_ftl_module_init` and reaches [`open`]
/// through the `flash_operations` table.
///
/// # Safety
/// `pgftl` is a live, unmoved FTL with a device or `NULL`, `name` is `NULL` or
/// a NUL terminated string, and the allocation stays alive and unmoved until
/// [`close`] joins the collector this call spawns.
pub unsafe fn open(pgftl: *mut PageFtl, name: *const c_char, flags: c_int) -> c_int {
    open_impl(pgftl, name, flags, true)
}

/// [`open`] with no collector thread. Tests that drive the FTL internals
/// directly hold a borrow without the lock, so a live collector would race. The
/// collector has its own tests.
///
/// # Safety
/// Same pointer and string contract as [`open`], without the thread lifetime.
#[cfg(test)]
pub(crate) unsafe fn open_without_collector(
    pgftl: *mut PageFtl,
    name: *const c_char,
    flags: c_int,
) -> c_int {
    open_impl(pgftl, name, flags, false)
}

/// # Safety
/// Same pointer and string contract as [`open`]. When `spawn_collector` is
/// true, the allocation must stay alive and unmoved until [`close`] joins the
/// collector.
unsafe fn open_impl(
    pgftl: *mut PageFtl,
    name: *const c_char,
    flags: c_int,
    spawn_collector: bool,
) -> c_int {
    let err = open_setup(&mut *pgftl, name, flags);
    if err != 0 {
        return open_failed(pgftl, err);
    }

    let key = pgftl as usize;
    clear_gc_stop(key);
    if !spawn_collector {
        return 0;
    }
    // C's `pthread_create`. The spawn error's errno is C's `status`, reported
    // negated. `EAGAIN` is the fallback for an `io::Error` that carries none,
    // the code resource exhaustion produces.
    let target = GcThreadTarget(pgftl);
    let collector = std::thread::Builder::new()
        // `Builder::name` takes a `String` on this toolchain.
        .name("page-ftl-gc".to_string())
        .spawn(move || gc_thread_main(target));
    match collector {
        Ok(handle) => {
            // Under the mutex, so an early-waking collector cannot be in a pass
            // while the owner writes these fields.
            let _guard = crate::ftl::lock_recover(&(*pgftl).mutex);
            (*pgftl).gc_thread = Some(handle);
            0
        }
        Err(err) => {
            pr_err!("garbage collection thread creation failed");
            let errno = err.raw_os_error().unwrap_or(libc::EAGAIN);
            open_failed(pgftl, -errno)
        }
    }
}

#[cfg(not(feature = "no-journal"))]
fn reserved_journal_segments(
    total_segments: usize,
    pages_per_segment: usize,
    page_size: usize,
) -> Option<usize> {
    journal::reserved_segments(total_segments, pages_per_segment, page_size)
}

#[cfg(feature = "no-journal")]
fn reserved_journal_segments(
    _total_segments: usize,
    _pages_per_segment: usize,
    _page_size: usize,
) -> Option<usize> {
    Some(0)
}

#[cfg(not(feature = "no-journal"))]
fn recover_journal(pgftl: &mut PageFtl) -> c_int {
    match journal::recover(pgftl) {
        Ok(state) => {
            pgftl.journal = Some(state);
            0
        }
        Err(err) => {
            pr_err!("page FTL recovery failed ({})", err);
            -(err.raw_os_error().unwrap_or(libc::EIO))
        }
    }
}

#[cfg(feature = "no-journal")]
fn recover_journal(_pgftl: &mut PageFtl) -> c_int {
    0
}

#[cfg(not(feature = "no-journal"))]
fn compact_journal_on_close(pgftl: &mut PageFtl, collector_panicked: bool) {
    if collector_panicked {
        pr_err!("the garbage collection thread panicked, leaving the journal for recovery");
        return;
    }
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

#[cfg(feature = "no-journal")]
fn compact_journal_on_close(_pgftl: &mut PageFtl, collector_panicked: bool) {
    if collector_panicked {
        pr_err!("the garbage collection thread panicked");
    }
}

/// The part of [`open`] that runs before the collector exists, so it may hold
/// the `&mut PageFtl`. Returns 0 or the negated errno [`open`] passes to
/// `close` through its exception path.
///
/// # Safety
/// `pgftl` is a live, unmoved FTL and `name` is `NULL` or a NUL terminated
/// string.
unsafe fn open_setup(pgftl: &mut PageFtl, name: *const c_char, flags: c_int) -> c_int {
    if pgftl.dev.is_null() {
        pr_err!("page FTL has no device");
        return -libc::EINVAL;
    }

    if flags & libc::O_CREAT == 0 {
        pr_warn!("current version needs to O_CREAT flag");
    }

    let dev = pgftl.dev;
    // SAFETY: `dev` is non-null from the check above, and `d_op` is NULL or a
    // live table installed by the backend.
    let Some(device_open) = (unsafe { (*dev).d_op.as_ref() }).and_then(|ops| ops.open) else {
        pr_err!("device open failed");
        return -libc::EINVAL;
    };
    // SAFETY: `dev` is live and `name` follows the open contract documented
    // above.
    if unsafe { device_open(dev, name, flags) } != 0 {
        pr_err!("device open failed");
        return -libc::EINVAL;
    }

    let total_segments = pgftl.dev().nr_segments();
    let pages_per_segment = pgftl.dev().pages_per_segment();
    let page_size = pgftl.dev().page_size();
    let Some(reserved) = reserved_journal_segments(total_segments, pages_per_segment, page_size)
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

    let mut err = init_map(pgftl);
    if err != 0 {
        return err;
    }
    err = init_segment(pgftl);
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
    recover_journal(pgftl)
}

/// C's `open` exception path: release what the call allocated and report
/// `err`.
fn open_failed(pgftl: *mut PageFtl, err: c_int) -> c_int {
    // SAFETY: `open` owns the live, unmoved FTL pointer and no collector exists
    // when setup fails, which is the contract `close` expects.
    let _ = unsafe { close(pgftl) };
    err
}

/// C's `page_ftl_close` (`ftl/page/page-core.c:414`): compact the journal into
/// a checkpoint, stop the GC thread, release every allocation and close the
/// device.
///
/// A panicked collector left the mapping half updated, so this close skips the
/// checkpoint and leaves the durable journal for recovery.
///
/// Returns the device's result, and 0 when there is no device to close.
///
/// # Safety
/// `pgftl` came from [`open`] or is an empty structure, no other caller uses
/// it while this runs, and it stays alive and unmoved until the join ends.
pub unsafe fn close(pgftl: *mut PageFtl) -> c_int {
    let key = pgftl as usize;
    request_gc_stop(key);

    // Take the handle under the mutex: the collector may be in a pass, and
    // `gc_thread` sits in the allocation its borrow covers.
    let collector = {
        let _guard = crate::ftl::lock_recover(&(*pgftl).mutex);
        (*pgftl).gc_thread.take()
    };
    // C joins whatever `gc_thread` holds, including the zeroed field `open`
    // left behind on failure. The port joins only the thread it spawned and
    // takes the handle out, so a second close cannot join twice.
    let collector_panicked = match collector {
        Some(collector) => collector.join().is_err(),
        None => false,
    };
    clear_gc_stop(key);

    // The collector is gone, so the rest may borrow the FTL again.
    let pgftl = &mut *pgftl;

    compact_journal_on_close(pgftl, collector_panicked);

    // C's `page_ftl_free_segments` and four `free` calls
    // (`ftl/page/page-core.c:382-405`, `:431-450`) become dropping the owned
    // buffers here: segment bitmaps and LPN lists, the segment array, the L2P
    // table, the GC list and `gc_seg_bits`.
    pgftl.segments = Vec::new();
    pgftl.trans_map = Vec::new();
    pgftl.gc_list = Vec::new();
    pgftl.gc_seg_bits = Vec::new();
    #[cfg(not(feature = "no-journal"))]
    {
        pgftl.journal = None;
    }
    pgftl.reserved_segments = 0;

    // SAFETY: `dev` is non-null on the left of the condition, and a non-null
    // `d_op` points at the backend's vtable.
    if !pgftl.dev.is_null() && !unsafe { (*pgftl.dev).d_op }.is_null() {
        let dev = pgftl.dev;
        // SAFETY: the vtable pointer was just checked non-null.
        return match unsafe { (*(*dev).d_op).close } {
            // SAFETY: `dev` is the live device the vtable was installed into.
            Some(device_close) => unsafe { device_close(dev) },
            None => -libc::ENODEV,
        };
    }
    0
}

/// C-ABI entry point for [`submit_request`], mirroring C's
/// `page_ftl_submit_request`.
///
/// # Safety
/// `pgftl` is `NULL` or a live page FTL and `request` is `NULL` or a live
/// request.
#[no_mangle]
pub unsafe extern "C" fn ffi_page_ftl_submit_request(
    pgftl: *mut PageFtl,
    request: *mut device_request,
) -> isize {
    if pgftl.is_null() || request.is_null() {
        pr_err!("null detected");
        return -(libc::EINVAL as isize);
    }
    // SAFETY: the null checks above keep `pgftl` live and `PageFtlLock` holds
    // its mutex for this entry point.
    let mut lock = unsafe { PageFtlLock::acquire(pgftl) };
    match submit_request(lock.get(), &mut *request) {
        Ok(ret) => ret,
        Err(err) => -(err.raw_os_error().unwrap_or(libc::EIO) as isize),
    }
}

/// C-ABI entry point for [`segment_data_init`], mirroring C's
/// `page_ftl_segment_data_init`.
///
/// # Safety
/// `pgftl` is `NULL` or a live page FTL and `segment` is `NULL` or points into
/// its segment array.
#[no_mangle]
pub unsafe extern "C" fn ffi_page_ftl_segment_data_init(
    pgftl: *mut PageFtl,
    segment: *mut PageFtlSegment,
) -> c_int {
    if pgftl.is_null() || segment.is_null() {
        pr_err!("page FTL or segment is null detected");
        return -libc::EINVAL;
    }

    // SAFETY: the null check above and the FFI contract keep `pgftl` live and
    // exclusively borrowed for this call.
    let pgftl = unsafe { &mut *pgftl };
    // C assumed `segment` is in `pgftl.segments` via `segment_number`
    // arithmetic. The lookup refuses an out-of-array pointer instead of
    // resetting at a computed offset.
    match pgftl
        .segments
        .iter()
        .position(|seg| ptr::eq(seg, segment as *const PageFtlSegment))
    {
        Some(segnum) => {
            segment_data_init(pgftl, segnum);
            0
        }
        None => {
            pr_err!("segment does not belong to the page FTL");
            -libc::EINVAL
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::{Request, DEVICE_PAGE_SIZE};
    use crate::ftl::test_support::{self, CoreFixture};
    use core::ffi::c_void;

    /// Two user segments of four pages, plus the reserved journal segments
    /// when the journal is enabled, small enough that a write and overwrite
    /// reach the queue.
    const NR_SEGMENTS: usize = 2;
    const PAGES_PER_SEGMENT: usize = 4;
    /// Payload length every dispatch test uses.
    const LEN: usize = 16;
    /// The flag pair C's callers pass, `page-interface.c:192`.
    const FLAGS: c_int = libc::O_CREAT | libc::O_RDWR;

    /// A request the dispatch can drive. `data` must outlive the call.
    fn request(flag: DeviceDirection, sector: usize, data: &mut [u8]) -> Request {
        let mut request = Request::new().expect("allocate a request");
        request.flag = flag.into();
        request.sector = sector;
        request.data_len = data.len();
        request.data = data.as_mut_ptr() as *mut c_void;
        request.end_rq = None;
        request
    }

    /// An opened FTL of [`NR_SEGMENTS`] segments with [`PAGES_PER_SEGMENT`]
    /// pages each.
    fn opened_fixture() -> CoreFixture {
        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        assert_eq!(
            unsafe {
                open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), ptr::null(), FLAGS)
            },
            0
        );
        f
    }

    fn opened_fixture_with_collector() -> CoreFixture {
        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        assert_eq!(
            unsafe { open(core::ptr::addr_of_mut!(*f.pgftl), ptr::null(), FLAGS) },
            0
        );
        f
    }

    /// Whether `segment`'s `use_bits` bitmap is clear.
    fn use_bits_clear(segment: &PageFtlSegment) -> bool {
        segment.use_bits.iter().all(|&word| word == 0)
    }

    #[test]
    fn open_close_lifecycle_releases_every_resource() {
        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        let dev = f.dev;
        let key = core::ptr::addr_of!(*f.pgftl) as usize;

        assert_eq!(
            unsafe { open(core::ptr::addr_of_mut!(*f.pgftl), ptr::null(), FLAGS) },
            0
        );

        // The device is open: its backend filled the store, bad segment bitmap
        // and geometry the FTL then read.
        assert!(!unsafe { (*dev).badseg_bitmap }.is_null());
        assert_eq!(
            unsafe { (*dev).info.package.nr_blocks },
            NR_SEGMENTS + test_support::reserved_segments()
        );
        assert_eq!(
            unsafe { (*dev).info.package.block.nr_pages },
            PAGES_PER_SEGMENT
        );

        // The open holds no lock. The collector takes it once a second, so this
        // reads it in the same case C's `pthread_mutex_trylock` reads it.
        assert!(unsafe { (*core::ptr::addr_of!(*f.pgftl)).mutex.try_lock().is_ok() });
        {
            let mut lock = unsafe { PageFtlLock::acquire(core::ptr::addr_of_mut!(*f.pgftl)) };
            let pgftl = lock.get();
            assert!(!pgftl.trans_map.is_empty());
            assert_eq!(pgftl.map_entries(), NR_SEGMENTS * PAGES_PER_SEGMENT + 1);
            assert_eq!(pgftl.trans_map[0], PADDR_EMPTY);
            assert_eq!(pgftl.trans_map[pgftl.map_entries() - 1], PADDR_EMPTY);
            assert!(!pgftl.segments.is_empty());
            assert!(!pgftl.gc_seg_bits.is_empty());
            assert!(pgftl.gc_list.is_empty());
            assert_eq!(pgftl.alloc_segnum, 0);
            assert_eq!(pgftl.o_flags, FLAGS);
            assert!(pgftl.gc_thread.is_some(), "the GC thread is running");
        }
        assert!(!gc_stop_requested(key));

        assert_eq!(unsafe { close(core::ptr::addr_of_mut!(*f.pgftl)) }, 0);

        // Everything the open allocated is gone again and the thread is joined.
        let pgftl = f.pgftl.as_mut();
        assert!(pgftl.trans_map.is_empty());
        assert!(pgftl.segments.is_empty());
        assert!(pgftl.gc_seg_bits.is_empty());
        assert!(pgftl.gc_list.is_empty());
        assert!(pgftl.gc_thread.is_none());

        // The device is closed too: the ramdisk released its bitmap.
        assert!(unsafe { (*dev).badseg_bitmap }.is_null());

        // A second lifecycle without `O_CREAT`, which C warns about and
        // accepts. The open reinitializes everything the close released.
        let mut reopened = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        assert_eq!(
            unsafe {
                open(
                    core::ptr::addr_of_mut!(*reopened.pgftl),
                    ptr::null(),
                    libc::O_RDWR,
                )
            },
            0
        );
        {
            let mut lock =
                unsafe { PageFtlLock::acquire(core::ptr::addr_of_mut!(*reopened.pgftl)) };
            let pgftl = lock.get();
            assert_eq!(pgftl.o_flags, libc::O_RDWR);
            assert!(!pgftl.trans_map.is_empty());
            assert!(!pgftl.segments.is_empty());
            assert!(pgftl.gc_thread.is_some());
        }
        assert_eq!(
            unsafe { close(core::ptr::addr_of_mut!(*reopened.pgftl)) },
            0
        );
        assert!(reopened.pgftl.trans_map.is_empty());
    }

    #[test]
    #[cfg(feature = "no-journal")]
    fn no_journal_mode_uses_full_device() {
        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        assert_eq!(
            unsafe {
                open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), ptr::null(), FLAGS)
            },
            0
        );
        {
            let pgftl = f.pgftl.as_mut();
            assert_eq!(pgftl.reserved_segments, 0);
            assert_eq!(pgftl.user_segments(), NR_SEGMENTS);
            assert_eq!(pgftl.map_entries(), NR_SEGMENTS * PAGES_PER_SEGMENT + 1);
            assert_eq!(pgftl.free_pages(), NR_SEGMENTS * PAGES_PER_SEGMENT);
        }
        assert_eq!(unsafe { close(core::ptr::addr_of_mut!(*f.pgftl)) }, 0);
    }

    #[test]
    fn gc_stop_requests_are_per_ftl() {
        // C's one global flag means one FTL's close stops every collector
        // (`ftl/page/page-core.c:24`, `:422`). The port keys the request by
        // FTL, letting two FTLs shut down independently.
        let mut first = opened_fixture_with_collector();
        let mut second = opened_fixture_with_collector();
        let first_key = core::ptr::addr_of!(*first.pgftl) as usize;
        let second_key = core::ptr::addr_of!(*second.pgftl) as usize;
        assert_ne!(first_key, second_key);

        assert!(!gc_stop_requested(first_key));
        assert!(!gc_stop_requested(second_key));

        request_gc_stop(first_key);
        assert!(gc_stop_requested(first_key));
        assert!(!gc_stop_requested(second_key), "the request is keyed");

        // Both lifecycle ends join their own thread, and the close releases
        // the key it set.
        assert_eq!(unsafe { close(core::ptr::addr_of_mut!(*first.pgftl)) }, 0);
        assert!(!gc_stop_requested(first_key));
        assert!(first.pgftl.gc_thread.is_none());
        assert_eq!(unsafe { close(core::ptr::addr_of_mut!(*second.pgftl)) }, 0);
        assert!(!gc_stop_requested(second_key));
        assert!(second.pgftl.gc_thread.is_none());
    }

    #[test]
    fn segment_and_bitmap_allocation_matches_c() {
        let mut f = CoreFixture::new(NR_SEGMENTS + 1, PAGES_PER_SEGMENT);
        assert_eq!(
            unsafe {
                open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), ptr::null(), FLAGS)
            },
            0
        );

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

        let segment: *mut PageFtlSegment = &mut pgftl.segments[0];
        assert_eq!(unsafe { ffi_page_ftl_segment_data_init(pgftl, segment) }, 0);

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
        let mut erase_rq = request(DeviceDirection::Erase, 0, &mut []);
        assert_eq!(submit_request(pgftl, &mut erase_rq).unwrap(), 0);
        assert_eq!(pgftl.segments[0].free_pages(), PAGES_PER_SEGMENT as i32 - 1);
        assert_eq!(pgftl.segments[0].nr_valid_pages.load(Ordering::SeqCst), 1);

        // An undefined flag is C's `-EINVAL` (`page-core.c:372-374`).
        let mut bad_rq = request(DeviceDirection::Write, 0, &mut payload);
        bad_rq.flag = 3;
        assert_eq!(
            submit_request(pgftl, &mut bad_rq)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EINVAL)
        );
        unsafe {
            assert_eq!(
                ffi_page_ftl_submit_request(pgftl, bad_rq.as_ptr()),
                -(libc::EINVAL as isize)
            );
        }

        // A write and a read cross the C ABI with the byte counts C's callers
        // compare against (`ftl/page/page-interface.c:113-124`).
        let mut abi_payload = vec![0x5bu8; LEN];
        let abi_rq = request(DeviceDirection::Write, DEVICE_PAGE_SIZE, &mut abi_payload);
        assert_eq!(
            unsafe { ffi_page_ftl_submit_request(pgftl, abi_rq.as_ptr()) },
            LEN as isize
        );
        let mut abi_buf = vec![0u8; LEN];
        let abi_rq = request(DeviceDirection::Read, DEVICE_PAGE_SIZE, &mut abi_buf);
        assert_eq!(
            unsafe { ffi_page_ftl_submit_request(pgftl, abi_rq.as_ptr()) },
            LEN as isize
        );
        assert_eq!(abi_buf, abi_payload);

        // The write landed on a fresh page of the same segment.
        assert_eq!(pgftl.segments[0].free_pages(), PAGES_PER_SEGMENT as i32 - 2);
        assert_eq!(pgftl.segments[0].nr_valid_pages.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn erase_dispatch_collects_a_queued_segment() {
        let mut f = opened_fixture();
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
        let mut erase_rq = request(DeviceDirection::Erase, 0, &mut []);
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
    }

    #[test]
    fn gc_thread_iteration_runs_one_pass_or_stops() {
        // Twelve segments: C's ratio bound is `nr_segments * 0.1`, so a device
        // needs at least ten segments before a pass collects anything.
        const SEGMENTS: usize = 12;
        const FILL: usize = SEGMENTS * PAGES_PER_SEGMENT - 8;

        let mut f = CoreFixture::new(SEGMENTS, PAGES_PER_SEGMENT);
        assert_eq!(
            unsafe {
                open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), ptr::null(), FLAGS)
            },
            0
        );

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
        assert!(!unsafe { f.with_failing_read(|f| gc_thread_iteration(f.pgftl.as_mut())) });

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
        let mut f = opened_fixture();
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

        assert_eq!(unsafe { close(core::ptr::addr_of_mut!(*f.pgftl)) }, 0);
        assert!(f.pgftl.gc_list.is_empty());
        assert!(f.pgftl.segments.is_empty());
    }

    #[test]
    fn null_pointers_are_rejected_on_every_abi_entry() {
        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        let request = request(DeviceDirection::Write, 0, &mut []);
        let mut bare = PageFtl::new();

        unsafe {
            assert_eq!(
                open(core::ptr::addr_of_mut!(bare), ptr::null(), FLAGS),
                -libc::EINVAL,
                "a page FTL without a device"
            );
            assert_eq!(
                ffi_page_ftl_submit_request(ptr::null_mut(), request.as_ptr()),
                -libc::EINVAL as isize
            );
            assert_eq!(
                ffi_page_ftl_submit_request(f.pgftl.as_mut(), ptr::null_mut()),
                -(libc::EINVAL as isize)
            );
            assert_eq!(
                ffi_page_ftl_segment_data_init(ptr::null_mut(), ptr::null_mut()),
                -libc::EINVAL
            );
            assert_eq!(
                ffi_page_ftl_segment_data_init(f.pgftl.as_mut(), ptr::null_mut()),
                -libc::EINVAL
            );

            // Closing an FTL that was never opened has nothing to release, no
            // thread to join and reports the device's result.
            assert_eq!(close(core::ptr::addr_of_mut!(*f.pgftl)), 0);

            // The same without a device: nothing to close or release.
            assert_eq!(close(core::ptr::addr_of_mut!(bare)), 0);
        }

        // The guards ran before anything was touched.
        assert!(f.pgftl.trans_map.is_empty());
        assert!(f.pgftl.segments.is_empty());
        assert!(f.pgftl.gc_seg_bits.is_empty());
        assert!(f.pgftl.gc_thread.is_none());
    }

    #[test]
    fn failed_device_open_maps_to_einval_and_leaves_nothing_allocated() {
        // The device's own open fails.
        let mut f = CoreFixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        let real = unsafe { &*(*f.dev).d_op };
        let failing = crate::device::device_operations {
            open: Some(test_support::failing_open),
            write: real.write,
            read: real.read,
            erase: real.erase,
            close: real.close,
            flush: real.flush,
        };
        let ret = unsafe {
            f.with_ops(&failing, |f| {
                open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), ptr::null(), FLAGS)
            })
        };
        assert_eq!(ret, -libc::EINVAL, "C maps every device failure to EINVAL");
        assert!(f.pgftl.trans_map.is_empty());
        assert!(f.pgftl.segments.is_empty());
        assert!(f.pgftl.gc_seg_bits.is_empty());
        assert!(f.pgftl.gc_thread.is_none());

        // A device with no operations at all.
        let empty = crate::device::device_operations {
            open: None,
            write: None,
            read: None,
            erase: None,
            close: None,
            flush: None,
        };
        let ret = unsafe {
            f.with_ops(&empty, |f| {
                open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), ptr::null(), FLAGS)
            })
        };
        assert_eq!(ret, -libc::EINVAL);
        assert!(f.pgftl.trans_map.is_empty());
        assert!(f.pgftl.segments.is_empty());
        assert!(f.pgftl.gc_thread.is_none());
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri aborts on the huge reservation")]
    fn allocation_failure_is_reported_as_enomem() {
        // The L2P table is `(total_size / page_size + 1) * 4` bytes, so 2^44
        // segments of four pages ask for a 256TiB allocation, which `malloc`
        // refuses as C's `-ENOMEM` (`page-core.c:217-220`).
        let mut f = CoreFixture::new(1usize << 44, PAGES_PER_SEGMENT);
        let ret = unsafe {
            open_without_collector(core::ptr::addr_of_mut!(*f.pgftl), ptr::null(), FLAGS)
        };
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
