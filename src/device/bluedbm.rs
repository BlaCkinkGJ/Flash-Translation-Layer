//! `BlueDBM` backend, the Rust port of `device/bluedbm/bluedbm.c`.
//!
//! [`Bluedbm`] drives a Flash Board Tester through libmemio, kept one to one
//! with the C. The geometry, the order of operations, the DMA buffer ownership
//! and free ordering, the return values and the error codes match, apart from
//! the deviations listed below.
//! The C ABI layer keeps the C entry points with the `ffi_` prefix
//! (`ffi_bluedbm_device_init` / `ffi_bluedbm_device_exit` /
//! `ffi_bluedbm_close`). `src/device/mod.rs` installs the backend through the
//! init and exit pair. `ffi_bluedbm_close` is the C close entry, reachable as
//! before and dispatched through `dev->d_op` like the ramdisk's.
//! `device/bluedbm/bluedbm.c` is gone.
//!
//! libmemio is bound by hand below with `extern "C"` plus
//! `#[link(name = "memio")]`, as the issue asks. It must be
//! `pnuoslab/Flash-Board-Tester` at `afb9e5a` or later, where `memio_trim`
//! takes a context argument for the erase callback. The library is not
//! installed in this repository's build environment, so the cargo commands
//! that link it cannot be observed here. See the module tests and the issue
//! notes.
//!
//! C to Rust table (C line, C symbol, Rust item):
//!
//! | C | symbol | Rust |
//! |---|--------|------|
//! | 22 | `g_badseg_counter` | `EraseCounters::badseg` |
//! | 23 | `g_erase_counter` | `EraseCounters::erase` |
//! | 34 | `bluedbm_erase_end_request` | [`erase_end_request`] |
//! | 52 | `bluedbm_clear` | [`Bluedbm::clear`] |
//! | 87 | `bluedbm_wait_erase_finish` | [`Bluedbm::wait_erase_finish`] |
//! | 115 | `bluedbm_open` | [`Bluedbm::open`] + [`Bluedbm::open_storage`] |
//! | 199 | `bluedbm_end_rw_request` | [`end_rw_request`] |
//! | 238 | `bluedbm_write` | [`Bluedbm::write`] |
//! | 327 | `bluedbm_read` | [`Bluedbm::read`] |
//! | 405 | `bluedbm_erase` | [`Bluedbm::erase`] |
//! | 499 | `bluedbm_close` | [`Bluedbm::close`] |
//! | 522 | `__bluedbm_dops` | the `DeviceOperations` vtable |
//! | 536 | `bluedbm_device_init` | [`ffi_bluedbm_device_init`] |
//! | 565 | `bluedbm_device_exit` | [`ffi_bluedbm_device_exit`] |
//! | 13 | `bluedbm_dma_t` | [`BluedbmDma`] |
//! | 20 | `struct bluedbm` | [`Bluedbm`] |
//!
//! Deliberate deviations from the C original, each idiomatic rather than
//! literal:
//!
//! - The geometry is the `bluedbm` section of `ftl.yaml`, generated into
//!   `src/ftl_config.rs` and `include/ftl-config.h`: bus 3 bits, chip 3 bits,
//!   page 7 bits, block 19 bits and 8192 byte pages. The bus, chip and page
//!   run puts the segment field of a `device_address` at bit 13.
//! - `struct bluedbm`'s fields become `Cell`s behind `&self`, because
//!   [`DeviceOperations`] hands out `&self` and `open` / `close` mutate the
//!   handle in place. C mutates `dev->d_private` the same way. `o_flags` stays,
//!   because C reads it in the `O_CREAT` check. `size` is dropped. C stores
//!   `device_get_total_size` in it and never reads it back, and neither does
//!   the port.
//! - C reaches `struct bluedbm` by casting `dev->d_private`. The port holds it
//!   as `self`, the backend the vtable was built from, so the type behind the
//!   vtable can never disagree with it.
//! - The two counters are one [`EraseCounters`] allocation reached through the
//!   `ctx` that `memio_trim` hands back, where C has process globals (`gint *`
//!   sized by `calloc`). The allocation is never freed, because libmemio can
//!   deliver a trim completion after `memio_close` returns, and the callback
//!   must not land on freed memory. C had the same window and covered it by
//!   nulling the globals. The bound the callback checks is the vector's
//!   length, and the `g_atomic_int_*` calls become the matching [`AtomicI32`]
//!   operations. C indexed its arrays unchecked (issue #16).
//! - `erase` refuses a segment at or past the board with `-EINVAL` before it
//!   trims. C computes the segment and hands the address to `memio_trim`, which
//!   checks alignment only and returns the byte count it enqueued, so nothing
//!   below answers for an address outside the board. The FTL trims whole
//!   segments whose index is below `nr_segments`, so this never fires on its
//!   path.
//! - `wait_erase_finish` returns when its range runs past the counters or
//!   overflows. C would read the array out of range and then block.
//! - The seven libmemio calls go through [`MemioApi`], a struct of function
//!   pointers filled from the `extern "C"` block, where C names the symbols
//!   directly. That is the same seam `raspberry` uses, and without it no test
//!   can drive `clear` or `erase`, because libmemio is absent from every machine
//!   here. The signatures and the call order are C's. The completion callback
//!   has no backend to ask, so the DMA structure carries the one entry point it
//!   needs. A test build drops the `#[link]` and defines the seven symbols in
//!   the test module, so the suite links without the library.
//! - `bluedbm_open` is split at the `memio_open` call. [`Bluedbm::open`] fills
//!   the geometry and opens the handle. [`Bluedbm::open_storage`] takes the
//!   handle and allocates the bitmap and the two counters. The split lets the
//!   unit tests drive the allocation and the `O_CREAT` check with a non-null
//!   handle and no libmemio, without changing the order of operations.
//! - The `malloc` of the small DMA and request structures cannot fail in Rust:
//!   `Box` aborts on OOM, as in [`crate::device::ramdisk`]. C's `-errno`
//!   (write) and `-ENOMEM` (read) returns for that allocation go with it.
//! - On a re-open, C overwrites `dev->badseg_bitmap` and the two counter
//!   globals and leaks the old buffers. The port frees the bitmap and clears
//!   the counters in place, so the two paths cannot disagree.
//! - A failed `memio_alloc_dma` returns `-ENOMEM` from `write` and `read`. C
//!   carries on and copies through the `NULL` buffer it was handed.
//! - When `memio_write` / `memio_read` returns a negative value, C returns it
//!   and leaks the DMA and request structures. The port does the same: libmemio
//!   may have run `end_rw_request` before returning, so freeing them here could
//!   double free.
//! - [`Bluedbm::erase`] calls `request->end_rq` before the trim, as C does,
//!   and C's `(uint32_t)` cast of `device_get_pages_per_segment` is kept for
//!   the `erase_size` product.

use core::cell::Cell;
use core::ffi::{c_char, c_int, c_void};
use core::mem::size_of;
use core::ptr;
use core::slice;
use core::sync::atomic::{AtomicI32, AtomicU64, AtomicUsize, Ordering};

use crate::bits;
// The geometry is the shared, generated `ftl.yaml` bluedbm section, not a
// private copy, so this backend and the rest of the crate pack the same
// address.
use crate::device::{
    device, device_request, DeviceOperations, DEVICE_NR_BUS_BITS as BLUEDBM_NR_BUS_BITS,
    DEVICE_NR_CHIPS_BITS as BLUEDBM_NR_CHIPS_BITS, DEVICE_NR_PAGES_BITS as BLUEDBM_NR_PAGES_BITS,
    DEVICE_PAGE_SIZE,
};
use crate::{pr_err, pr_warn};

/// C's `BLUEDBM_NR_BLOCKS`: the number of blocks (segments) in the board.
const BLUEDBM_NR_BLOCKS: usize = 4096;

/// Width of the bus/chip/page run below the segment field (C's
/// `DEVICE_NR_PAGES_BITS + DEVICE_NR_CHIPS_BITS + DEVICE_NR_BUS_BITS`).
const BLUEDBM_BLOCK_SHIFT: u32 =
    BLUEDBM_NR_BUS_BITS + BLUEDBM_NR_CHIPS_BITS + BLUEDBM_NR_PAGES_BITS;

/// C's `REQTYPE_IO_READ` / `REQTYPE_IO_WRITE` from `bdbm_drv.h`, the value
/// `async_bdbm_req.type` carries.
const REQTYPE_IO_READ: u32 = 0x000001;
const REQTYPE_IO_WRITE: u32 = 0x000004;

/// C's `enum _dma_type` from `libmemio.h`.
const DMA_WRITE_BUF: c_int = 1;
const DMA_READ_BUF: c_int = 2;

/// `memio_t` from `libmemio.h`, opaque here. C only ever holds a pointer to it
/// (the header defines it in C++ terms with a `std::queue` member), and so does
/// the port. Its layout is never read, so an opaque zero-sized type is enough.
#[repr(C)]
struct memio_t {
    _private: [u8; 0],
}

/// The per request bookkeeping `bluedbm.c` keeps in `bluedbm_dma_t`.
///
/// The first three fields are C's. The fourth is the port's: the completion
/// callback runs without a backend to ask, so the entry point it needs travels
/// with the request. Nothing outside this module reads the structure, so it
/// carries no `repr(C)`.
struct BluedbmDma {
    tag: u32,
    data: *mut c_char,
    d_private: *mut c_void,
    /// The completion callback has no backend to ask, so the one entry point it
    /// needs travels with the request.
    free_dma: unsafe extern "C" fn(c_int, c_int),
}

/// Signature of `memio_trim`'s `end_req` callback, C's
/// `void (*end_req)(uint64_t, uint8_t, void *)`. The third argument is the
/// `ctx` the caller passed to `memio_trim`, handed back unchanged.
type EraseEndReqFn = unsafe extern "C" fn(segnum: u64, is_bad: u8, ctx: *mut c_void);

/// Signature of `async_bdbm_req.end_req`, C's
/// `void (*end_req)(struct async_bdbm_req *)`.
type RwEndReqFn = unsafe extern "C" fn(rw_req: *mut AsyncBdbmReq);

/// Mirrors `async_bdbm_req` in `libmemio.h`.
///
/// The C++ header declares it as plain C data, so this is its exact layout:
/// `type`, `end_req`, `private_data`. `type` is renamed `type_` because `type`
/// is a Rust keyword. The names are not part of the ABI, only the order is.
#[repr(C)]
struct AsyncBdbmReq {
    type_: u32,
    end_req: Option<RwEndReqFn>,
    private_data: *mut c_void,
}

// libmemio, bound by hand. The C ABI names are the ones `bluedbm.c` calls.
//
// The upstream `libmemio.cpp` declares none of these `extern "C"` and its
// header is C++ (`std::queue`, `bool`). If an installed build mangles the
// names, this `extern "C"` block will not link. A narrow C++ wrapper compiled
// with `g++` would be needed instead. The library is not installed here, so
// that could not be observed. See the module docs.
macro_rules! memio_symbols {
    ($(#[$attribute:meta])*) => {
        $(#[$attribute])*
        extern "C" {
            fn memio_open() -> *mut memio_t;
            fn memio_close(mio: *mut memio_t);
            fn memio_read(
                mio: *mut memio_t,
                lba: u32,
                len: u64,
                data: *mut u8,
                is_async: c_int,
                req: *mut c_void,
                dma_tag: c_int,
            ) -> c_int;
            fn memio_write(
                mio: *mut memio_t,
                lba: u32,
                len: u64,
                data: *mut u8,
                is_async: c_int,
                req: *mut c_void,
                dma_tag: c_int,
            ) -> c_int;
            fn memio_trim(
                mio: *mut memio_t,
                lba: u32,
                len: u64,
                end_req: EraseEndReqFn,
                ctx: *mut c_void,
            ) -> c_int;
            fn memio_alloc_dma(type_: c_int, buf: *mut *mut c_char) -> c_int;
            fn memio_free_dma(type_: c_int, dma_tag: c_int);
        }
    };
}

// A real build asks the linker for the library. A test build supplies the
// symbols itself, so `cargo test --lib --features bluedbm` links on a machine
// where libmemio is not installed.
#[cfg(not(test))]
memio_symbols!(#[link(name = "memio")]);
#[cfg(test)]
memio_symbols!();

/// The libmemio entry points the backend calls, as a table of function
/// pointers.
///
/// C names the symbols directly. The port routes them through this struct so a
/// unit test can stand in for the board, the way [`crate::device::raspberry`]
/// does with its `NandApi`. The signatures and the call order are C's.
#[derive(Clone, Copy)]
struct MemioApi {
    open: unsafe extern "C" fn() -> *mut memio_t,
    close: unsafe extern "C" fn(*mut memio_t),
    read: unsafe extern "C" fn(*mut memio_t, u32, u64, *mut u8, c_int, *mut c_void, c_int) -> c_int,
    write:
        unsafe extern "C" fn(*mut memio_t, u32, u64, *mut u8, c_int, *mut c_void, c_int) -> c_int,
    trim: unsafe extern "C" fn(*mut memio_t, u32, u64, EraseEndReqFn, *mut c_void) -> c_int,
    alloc_dma: unsafe extern "C" fn(c_int, *mut *mut c_char) -> c_int,
    free_dma: unsafe extern "C" fn(c_int, c_int),
}

impl MemioApi {
    /// The library entry points, the direct calls C makes.
    fn system() -> Self {
        Self {
            open: memio_open,
            close: memio_close,
            read: memio_read,
            write: memio_write,
            trim: memio_trim,
            alloc_dma: memio_alloc_dma,
            free_dma: memio_free_dma,
        }
    }
}

/// Erase bookkeeping for one board, one counter per segment.
///
/// C kept both arrays in process globals, because `memio_trim`'s callback
/// carried no context. The callback now receives the address of this
/// structure, so its length is the bound the callback checks.
struct EraseCounters {
    /// Blocks erased per segment since the counter was last cleared.
    erase: Vec<AtomicI32>,
    /// Non-zero once the segment is reported bad.
    badseg: Vec<AtomicI32>,
    /// Updates the callback had to drop, and the last segment number behind
    /// them. The callback may not log, so it records and the FTL thread
    /// reports.
    dropped: AtomicUsize,
    last_dropped: AtomicU64,
}

impl EraseCounters {
    /// Zeroed counters for `nr_segments` segments, or `None` when an
    /// allocation fails. Both buffers are reserved before they grow, so the
    /// caller can report `-ENOMEM` the way the `calloc` it replaced did.
    fn try_new(nr_segments: usize) -> Option<Self> {
        let mut erase = Vec::new();
        let mut badseg = Vec::new();
        erase.try_reserve_exact(nr_segments).ok()?;
        badseg.try_reserve_exact(nr_segments).ok()?;
        erase.resize_with(nr_segments, || AtomicI32::new(0));
        badseg.resize_with(nr_segments, || AtomicI32::new(0));
        Some(Self {
            erase,
            badseg,
            dropped: AtomicUsize::new(0),
            last_dropped: AtomicU64::new(0),
        })
    }

    /// Allocate the structure itself, so a failed allocation reports `-ENOMEM`
    /// like the two vectors do instead of aborting. The caller owns the pointer
    /// and never frees it.
    ///
    /// # Safety
    /// The returned pointer is written once and then only read through the
    /// shared references the callback and the wait take.
    unsafe fn allocate(nr_segments: usize) -> Option<*mut Self> {
        let counters = Self::try_new(nr_segments)?;
        let raw = std::alloc::alloc(std::alloc::Layout::new::<Self>()).cast::<Self>();
        if raw.is_null() {
            return None;
        }
        raw.write(counters);
        Some(raw)
    }

    /// Clear every counter without moving the buffers, so a callback that is
    /// still indexing them keeps reading a live allocation.
    fn reset(&self) {
        for counter in self.erase.iter().chain(self.badseg.iter()) {
            counter.store(0, Ordering::SeqCst);
        }
        self.dropped.store(0, Ordering::SeqCst);
        self.last_dropped.store(0, Ordering::SeqCst);
    }

    /// Report the updates the callback had to drop.
    ///
    /// The callback cannot report them itself: libmemio runs it on the device
    /// manager's thread and forbids blocking or allocating there, which logging
    /// does both. The FTL thread calls this after a trim instead.
    fn report_dropped(&self) {
        let dropped = self.dropped.swap(0, Ordering::SeqCst);
        if dropped != 0 {
            pr_err!(
                "erase callback dropped {} update(s) (last segnum: {})",
                dropped,
                self.last_dropped.load(Ordering::SeqCst)
            );
        }
    }
}

/// `BlueDBM` backend, the Rust form of C's `struct bluedbm`.
///
/// The fields are `Cell`s because [`DeviceOperations`] hands out `&self` and
/// `open` / `close` mutate the handle in place. There is no lock, matching C.
pub struct Bluedbm {
    mio: Cell<*mut memio_t>,
    o_flags: Cell<c_int>,
    api: MemioApi,
    /// Never freed, see [`Bluedbm::context`].
    counters: Cell<*mut EraseCounters>,
}

// The backend contract in [`DeviceOperations`] says an implementation is
// callable from any thread and the caller must not issue overlapping requests,
// which is the deal C's `bluedbm` makes. `Cell` is what would otherwise make
// this `!Sync`.
//
// The counters are the one piece of state two threads reach at once: libmemio's
// device manager thread runs [`erase_end_request`] while the FTL thread runs
// [`Bluedbm::wait_erase_finish`]. Both sides touch only the atomic elements of
// that allocation, the callback with `fetch_add` and `store` and the wait with
// `load`, `store` and `swap`, so neither can observe a torn value and no
// non-atomic field is written. The allocation itself is never freed, so the
// callback cannot outlive it.
// SAFETY: shared state is limited to the atomic erase counters described above.
unsafe impl Sync for Bluedbm {}

/// Fill the flash geometry, the first block of C's `bluedbm_open`: the bus and
/// chip counts, the block count, the pages per block and the page size.
///
/// Factored out so the unit tests check the geometry without opening memio.
///
/// # Safety
/// `dev` is the device this backend was installed into.
unsafe fn configure_geometry(dev: *mut device) {
    (*dev).info.nr_bus = 1usize << BLUEDBM_NR_BUS_BITS;
    (*dev).info.nr_chips = 1usize << BLUEDBM_NR_CHIPS_BITS;
    (*dev).info.package.nr_blocks = BLUEDBM_NR_BLOCKS;
    (*dev).info.package.block.nr_pages = 1usize << BLUEDBM_NR_PAGES_BITS;
    (*dev).info.package.block.page.size = DEVICE_PAGE_SIZE;
}

impl Bluedbm {
    /// A backend with no memio handle, the state C's `memset(bdbm, 0, ...)`
    /// leaves behind.
    fn new() -> Self {
        Self::with_api(MemioApi::system())
    }

    /// A backend that calls `api` instead of libmemio, so the unit tests can
    /// drive `clear` and `erase` without the board.
    fn with_api(api: MemioApi) -> Self {
        Self {
            mio: Cell::new(ptr::null_mut()),
            o_flags: Cell::new(0),
            api,
            counters: Cell::new(ptr::null_mut()),
        }
    }

    /// The context handed to `memio_trim`, which is how the erase callback
    /// reaches this board's counters.
    ///
    /// It points at the counters, and those are never freed. `memio_close` does
    /// not drain the erase requests it issued (its wait tests
    /// `mio->rr[i].done`, which is never initialised), so a trim completion can
    /// land after [`Bluedbm::close`] returns and after the backend itself is
    /// uninstalled, and a board whose geometry changes between two opens keeps
    /// the previous allocation for the same reason. One allocation per size is
    /// the price of a callback that cannot land on freed memory. Before the
    /// first open the pointer is null, and the callback drops the update, which
    /// is what C's null check did.
    fn context(&self) -> *mut c_void {
        self.counters.get().cast::<c_void>()
    }

    /// The body of C's `bluedbm_open` after `memio_open` succeeds. Record the
    /// handle and the flags, allocate the bad segment bitmap and the two
    /// counters, and clear the board when `O_CREAT` is set.
    ///
    /// Split out of [`DeviceOperations::open`] so the unit tests can drive it
    /// with a non-null handle and no `O_CREAT`, without libmemio. The order of
    /// operations matches C.
    ///
    /// # Safety
    /// `dev` is the device this backend was installed into.
    unsafe fn open_storage(&self, dev: *mut device, mio: *mut memio_t, flags: c_int) -> c_int {
        // C stores `device_get_total_size` in `bdbm->size` and never reads it.
        self.o_flags.set(flags);
        self.mio.set(mio);

        let nr_segments = (*dev).nr_segments();

        // C leaves the previous bitmap in place and leaks it. Release it the
        // way `close` does.
        if !(*dev).badseg_bitmap.is_null() {
            libc::free((*dev).badseg_bitmap as *mut c_void);
            (*dev).badseg_bitmap = ptr::null_mut();
        }
        let badseg = libc::calloc(
            nr_segments.div_ceil(bits::BITS_PER_UINT64),
            size_of::<u64>(),
        ) as *mut u64;
        if badseg.is_null() {
            pr_err!("memory allocation failed");
            return -libc::ENOMEM;
        }
        (*dev).badseg_bitmap = badseg;

        // One counter per segment, cleared rather than reallocated on a
        // re-open so a callback that is still indexing them keeps a live
        // buffer.
        let installed = self.counters.get();
        if installed.is_null() {
            let Some(fresh) = EraseCounters::allocate(nr_segments) else {
                pr_err!("memory allocation failed");
                return -libc::ENOMEM;
            };
            self.counters.set(fresh);
        } else if (*installed).erase.len() == nr_segments {
            (*installed).reset();
        } else {
            // The geometry changed, so the old arrays are too small. They are
            // left alone rather than freed, for the same reason as in
            // `context`.
            let Some(fresh) = EraseCounters::allocate(nr_segments) else {
                pr_err!("memory allocation failed");
                return -libc::ENOMEM;
            };
            self.counters.set(fresh);
        }

        if self.o_flags.get() & libc::O_CREAT != 0 {
            let _ = self.clear(dev);
            libc::sleep(1);
            self.wait_erase_finish(dev, 0, nr_segments);
        }

        0
    }

    /// Clear every segment in the board, mirroring C's `bluedbm_clear`.
    ///
    /// # Safety
    /// `dev` is the device this backend was installed into.
    unsafe fn clear(&self, dev: *mut device) -> c_int {
        let mio = self.mio.get();
        if mio.is_null() {
            pr_err!("mio must be specified.");
            return -libc::EINVAL;
        }

        let pages_per_segment = (*dev).pages_per_segment();
        let erase_size = pages_per_segment * (*dev).page_size();
        // C's `addr.format.block = segnum` with the BlueDBM bit counts, so the
        // segment sits at bit 13.
        for segnum in 0..(*dev).nr_segments() {
            let lpn = (segnum as u32) << BLUEDBM_BLOCK_SHIFT;
            (self.api.trim)(
                mio,
                lpn,
                erase_size as u64,
                erase_end_request,
                self.context(),
            );
        }
        0
    }

    /// Wait for the erase of `nr_segments` segments starting at `segnum` to
    /// finish. Mirrors C's `bluedbm_wait_erase_finish`. A segment is marked bad
    /// when its bad counter is non-zero, and its erase counter is cleared once
    /// every block in the segment has been erased. Sleeps one second between
    /// polls, as C does.
    ///
    /// # Safety
    /// `dev` is the device this backend was installed into, and
    /// `(*dev).badseg_bitmap` is a live allocation of
    /// `nr_segments.div_ceil(64)` u64s when a segment can be reported bad. The
    /// counters may be missing or shorter than the range asked for, in which
    /// case this returns without polling.
    unsafe fn wait_erase_finish(&self, dev: *mut device, segnum: usize, nr_segments: usize) {
        let Some(counters) = self.counters.get().as_ref() else {
            pr_err!("erase wait has no counters (segnum: {})", segnum);
            return;
        };
        // `open_storage` sizes the counters and the bad segment bitmap from the
        // same `nr_segments`, so the smaller of the two is the range both take.
        let len = (*dev).nr_segments().min(counters.erase.len());
        let Some(end_segment) = segnum.checked_add(nr_segments) else {
            pr_err!(
                "erase wait overflows (segnum: {}, segments: {})",
                segnum,
                nr_segments
            );
            return;
        };
        if end_segment > len {
            pr_err!(
                "erase wait past the counters (segnum: {}, segments: {}, counters: {})",
                segnum,
                nr_segments,
                len
            );
            return;
        }
        // Report what an earlier callback had to drop, then what this one
        // drops while the loop polls.
        counters.report_dropped();
        let blocks_per_segment = (*dev).blocks_per_segment();
        let mut segnum = segnum;
        while segnum < end_segment {
            if counters.badseg[segnum].load(Ordering::SeqCst) != 0 {
                let words = (*dev).nr_segments().div_ceil(bits::BITS_PER_UINT64);
                let bitmap = slice::from_raw_parts_mut((*dev).badseg_bitmap, words);
                bits::set_bit(bitmap, segnum as u64);
                segnum += 1;
                continue;
            }

            if counters.erase[segnum].load(Ordering::SeqCst) as usize == blocks_per_segment {
                counters.erase[segnum].store(0, Ordering::SeqCst);
                segnum += 1;
                continue;
            }
            libc::sleep(1);
        }
        counters.report_dropped();
    }
}

impl DeviceOperations for Bluedbm {
    /// Open the board, mirroring C's `bluedbm_open`.
    ///
    /// # Safety
    /// `dev` is the device this backend was installed into.
    unsafe fn open(&self, dev: *mut device, _name: *const c_char, flags: c_int) -> c_int {
        configure_geometry(dev);

        let mio = (self.api.open)();
        if mio.is_null() {
            pr_err!("memio open failed");
            let ret = -libc::EFAULT;
            let _ = self.close(dev);
            return ret;
        }

        let ret = self.open_storage(dev, mio, flags);
        if ret < 0 {
            // C reaches `bluedbm_close` through its `exception` label on every
            // allocation failure in the open sequence.
            let _ = self.close(dev);
        }
        ret
    }

    /// Write one page, mirroring C's `bluedbm_write`.
    ///
    /// # Safety
    /// `dev` is the device this backend was installed into and `request` is a
    /// live request.
    unsafe fn write(&self, dev: *mut device, request: *mut device_request) -> isize {
        let mio = self.mio.get();
        if mio.is_null() {
            pr_err!("memio global structure doesn't exist");
            return -(libc::EFAULT as isize);
        }
        if (*request).data.is_null() {
            pr_err!("you do not pass the data pointer to NULL");
            return -(libc::ENODATA as isize);
        }
        if (*request).paddr.lpn == crate::device::PADDR_EMPTY {
            pr_err!("physical address is not specified...");
            return -(libc::EINVAL as isize);
        }
        if (*request).flag != crate::device::DeviceDirection::Write as u32 {
            pr_err!(
                "request type is not matched (expected: {}, current: {})",
                crate::device::DeviceDirection::Write as u32,
                (*request).flag
            );
            return -(libc::EINVAL as isize);
        }
        let page_size = (*dev).page_size();
        if (*request).data_len != page_size {
            // C passes `(request->data_len, page_size)` to this format string,
            // so the two print under the wrong labels. Kept as C has it.
            pr_err!(
                "data write size is must be {} (current: {})",
                (*request).data_len,
                page_size
            );
            return -(libc::EINVAL as isize);
        }

        let lpn = (*request).paddr.lpn;

        let dma = Box::into_raw(Box::new(BluedbmDma {
            tag: 0,
            data: ptr::null_mut(),
            d_private: ptr::null_mut(),
            free_dma: self.api.free_dma,
        }));
        (*dma).tag = (self.api.alloc_dma)(DMA_WRITE_BUF, ptr::addr_of_mut!((*dma).data)) as u32;
        (*dma).d_private = request as *mut c_void;
        if (*dma).data.is_null() {
            pr_err!("DMA allocation failed");
            drop(Box::from_raw(dma));
            return -(libc::ENOMEM as isize);
        }
        ptr::copy_nonoverlapping(
            (*request).data as *const u8,
            (*dma).data.cast::<u8>(),
            page_size,
        );

        let write_rq = Box::into_raw(Box::new(AsyncBdbmReq {
            type_: REQTYPE_IO_WRITE,
            end_req: Some(end_rw_request),
            private_data: dma as *mut c_void,
        }));

        let ret = (self.api.write)(
            mio,
            lpn,
            page_size as u64,
            (*dma).data.cast::<u8>(),
            0,
            write_rq as *mut c_void,
            (*dma).tag as c_int,
        );
        // C returns the value and leaks both structures. libmemio may have run
        // `end_rw_request` before returning a negative value, so freeing them
        // here could double free.
        ret as isize
    }

    /// Read one page, mirroring C's `bluedbm_read`.
    ///
    /// # Safety
    /// `dev` is the device this backend was installed into and `request` is a
    /// live request.
    unsafe fn read(&self, dev: *mut device, request: *mut device_request) -> isize {
        let mio = self.mio.get();
        if mio.is_null() {
            pr_err!("memio global structure doesn't exist");
            return -(libc::EFAULT as isize);
        }
        if (*request).data.is_null() {
            pr_err!("you do not pass the data pointer to NULL");
            return -(libc::ENODATA as isize);
        }
        if (*request).flag != crate::device::DeviceDirection::Read as u32 {
            pr_err!(
                "request type is not matched (expected: {}, current: {})",
                crate::device::DeviceDirection::Read as u32,
                (*request).flag
            );
            return -(libc::EINVAL as isize);
        }
        if (*request).paddr.lpn == crate::device::PADDR_EMPTY {
            pr_err!("physical address is not specified...");
            return -(libc::EINVAL as isize);
        }
        let page_size = (*dev).page_size();
        if (*request).data_len != page_size {
            // C passes `(request->data_len, page_size)` here too, so the two
            // print under the wrong labels, as in `write`.
            pr_err!(
                "data read size is must be {} (current: {})",
                (*request).data_len,
                page_size
            );
            return -(libc::EINVAL as isize);
        }

        let lpn = (*request).paddr.lpn;

        let dma = Box::into_raw(Box::new(BluedbmDma {
            tag: 0,
            data: ptr::null_mut(),
            d_private: ptr::null_mut(),
            free_dma: self.api.free_dma,
        }));
        (*dma).tag = (self.api.alloc_dma)(DMA_READ_BUF, ptr::addr_of_mut!((*dma).data)) as u32;
        (*dma).d_private = request as *mut c_void;
        if (*dma).data.is_null() {
            pr_err!("DMA allocation failed");
            drop(Box::from_raw(dma));
            return -(libc::ENOMEM as isize);
        }

        let read_rq = Box::into_raw(Box::new(AsyncBdbmReq {
            type_: REQTYPE_IO_READ,
            end_req: Some(end_rw_request),
            private_data: dma as *mut c_void,
        }));

        let ret = (self.api.read)(
            mio,
            lpn,
            page_size as u64,
            (*dma).data.cast::<u8>(),
            0,
            read_rq as *mut c_void,
            (*dma).tag as c_int,
        );
        // C returns the value and leaks both structures. libmemio may have run
        // `end_rw_request` before returning a negative value, so freeing them
        // here could double free.
        ret as isize
    }

    /// Erase a segment, mirroring C's `bluedbm_erase`.
    ///
    /// # Safety
    /// `dev` is the device this backend was installed into and `request` is a
    /// live request.
    unsafe fn erase(&self, dev: *mut device, request: *mut device_request) -> c_int {
        let mio = self.mio.get();
        if mio.is_null() {
            pr_err!("memio global structure doesn't exist");
            return -libc::EFAULT;
        }
        if (*request).flag != crate::device::DeviceDirection::Erase as u32 {
            pr_err!(
                "request type is not matched (expected: {}, current: {})",
                crate::device::DeviceDirection::Erase as u32,
                (*request).flag
            );
            return -libc::EINVAL;
        }
        if (*request).paddr.lpn == crate::device::PADDR_EMPTY {
            pr_err!("physical address is not specified...");
            return -libc::EINVAL;
        }

        let page_size = (*dev).page_size();
        // C's `(uint32_t)device_get_pages_per_segment`.
        let pages_per_segment = (*dev).pages_per_segment() as u32;
        // C's `segnum = addr.format.block` with the BlueDBM bit counts.
        let segnum = (*request).paddr.lpn >> BLUEDBM_BLOCK_SHIFT;
        if segnum as usize >= (*dev).nr_segments() {
            pr_err!(
                "invalid segment detected (segnum: {}, max: {})",
                segnum,
                (*dev).nr_segments()
            );
            return -libc::EINVAL;
        }

        if let Some(end_rq) = (*request).end_rq {
            end_rq(request);
        }
        let erase_size = pages_per_segment as usize * page_size;
        let lpn = segnum << BLUEDBM_BLOCK_SHIFT;
        (self.api.trim)(
            mio,
            lpn,
            erase_size as u64,
            erase_end_request,
            self.context(),
        );
        self.wait_erase_finish(dev, segnum as usize, 1);
        0
    }

    /// Close the board, mirroring C's `bluedbm_close`.
    ///
    /// # Safety
    /// `dev` is the device this backend was installed into.
    unsafe fn close(&self, dev: *mut device) -> c_int {
        if !self.mio.get().is_null() {
            (self.api.close)(self.mio.get());
            self.mio.set(ptr::null_mut());
        }
        if !(*dev).badseg_bitmap.is_null() {
            libc::free((*dev).badseg_bitmap as *mut c_void);
            (*dev).badseg_bitmap = ptr::null_mut();
        }
        // The counters stay allocated, here and at uninstall. The wait leaves a
        // segment as soon as one block reports bad, so up to
        // `blocks_per_segment - 1` callbacks for it can still be in flight, and
        // they index these vectors.
        0
    }
}

/// The `memio_trim` erase callback, mirroring C's `bluedbm_erase_end_request`.
///
/// It counts one erase for `segnum` and, when `is_bad`, one bad detection.
/// `ctx` is the [`EraseCounters`] the trim was issued with, which is what lets
/// this reach them without a process global.
///
/// It touches atomics only. libmemio runs it on the device manager's thread and
/// its header forbids blocking or allocating here, so a rejected segment is
/// recorded with [`EraseCounters::report_dropped`] left to report it.
///
/// # Safety
/// `ctx` is a live [`EraseCounters`] or null, and it outlives the call.
unsafe extern "C" fn erase_end_request(segnum: u64, is_bad: u8, ctx: *mut c_void) {
    let Some(counters) = ctx.cast::<EraseCounters>().as_ref() else {
        return;
    };
    // Compared in `u64` so a 32 bit target cannot truncate a segment far
    // outside the board into a small in range one. The index below is safe
    // because this check bounds it.
    if segnum >= counters.erase.len() as u64 {
        // The number goes first, so a count the FTL thread reads always has the
        // segment behind it already recorded.
        counters.last_dropped.store(segnum, Ordering::SeqCst);
        counters.dropped.fetch_add(1, Ordering::SeqCst);
        return;
    }
    let segnum = segnum as usize;
    counters.erase[segnum].fetch_add(1, Ordering::SeqCst);
    if is_bad != 0 {
        counters.badseg[segnum].fetch_add(1, Ordering::SeqCst);
    }
}

/// The read/write completion callback, mirroring C's `bluedbm_end_rw_request`.
///
/// A write frees its DMA write buffer. A read copies the DMA buffer back into
/// the user request first, then frees its DMA read buffer. Both then free the
/// DMA and request structures and run the user's `end_rq`.
unsafe extern "C" fn end_rw_request(rw_req: *mut AsyncBdbmReq) {
    if rw_req.is_null() {
        pr_warn!("NULL rw_req detected");
        return;
    }

    let dma = (*rw_req).private_data as *mut BluedbmDma;
    if dma.is_null() {
        pr_warn!("NULL request detected (rw_req: {:p})", rw_req);
        drop(Box::from_raw(rw_req));
        return;
    }
    let user_rq = (*dma).d_private as *mut device_request;
    assert!(!user_rq.is_null());

    match (*rw_req).type_ {
        REQTYPE_IO_WRITE => ((*dma).free_dma)(DMA_WRITE_BUF, (*dma).tag as c_int),
        REQTYPE_IO_READ => {
            ptr::copy_nonoverlapping(
                (*dma).data as *const u8,
                (*user_rq).data as *mut u8,
                (*user_rq).data_len,
            );
            ((*dma).free_dma)(DMA_READ_BUF, (*dma).tag as c_int);
        }
        _ => pr_warn!("unknown request type detected (flag: {})", (*rw_req).type_),
    }
    drop(Box::from_raw(dma));
    drop(Box::from_raw(rw_req));

    if let Some(end_rq) = (*user_rq).end_rq {
        end_rq(user_rq);
    }
}

/// Close the board, mirroring C's `bluedbm_close` reached through `dev->d_op`.
///
/// # Safety
/// `dev` is `NULL` or a live device.
#[no_mangle]
pub unsafe extern "C" fn ffi_bluedbm_close(dev: *mut device) -> c_int {
    if dev.is_null() {
        return -libc::EINVAL;
    }
    match (*dev).d_op.as_ref().and_then(|ops| ops.close) {
        Some(close) => close(dev),
        None => -libc::ENODEV,
    }
}

/// Initialize the `BlueDBM` backend, mirroring C's `bluedbm_device_init`. C
/// allocates the `struct bluedbm`, zeroes it, and installs the vtable. The
/// init ignores `flags` and does not open the board, and neither does this.
///
/// # Safety
/// `dev` is `NULL` or a live device with no backend installed yet.
#[no_mangle]
pub unsafe extern "C" fn ffi_bluedbm_device_init(dev: *mut device, flags: u64) -> c_int {
    let _ = flags;
    if dev.is_null() {
        return -libc::EINVAL;
    }
    (*dev).install_backend(Bluedbm::new());
    (*dev).d_submodule_exit = Some(ffi_bluedbm_device_exit);
    0
}

/// Deallocate the `BlueDBM` backend, mirroring C's `bluedbm_device_exit`.
///
/// # Safety
/// `dev` is `NULL` or a device whose backend is a [`Bluedbm`] from
/// [`ffi_bluedbm_device_init`].
#[no_mangle]
pub unsafe extern "C" fn ffi_bluedbm_device_exit(dev: *mut device) -> c_int {
    if dev.is_null() || (*dev).d_private.is_null() {
        return 0;
    }
    let _ = ffi_bluedbm_close(dev);
    (*dev).uninstall_backend::<Bluedbm>();
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bits;
    use crate::device::{device_address, DeviceDirection, DeviceModule, Request, PADDR_EMPTY};
    use core::mem::MaybeUninit;
    use core::ptr::NonNull;

    fn zeroed_device() -> device {
        unsafe { MaybeUninit::<device>::zeroed().assume_init() }
    }

    /// A backend with a non-null but never dereferenced memio handle, so the
    /// argument checks of write / read / erase can be reached without the
    /// library.
    fn backend_with_handle() -> Bluedbm {
        let backend = Bluedbm::new();
        backend.mio.set(NonNull::<memio_t>::dangling().as_ptr());
        backend
    }

    // The symbols the declaration block names. A test build drops the
    // `#[link]`, so these stand in for the library and the suite links without
    // it. No test calls them: the tests that reach memio use [`MemioApi`].
    #[no_mangle]
    unsafe extern "C" fn memio_open() -> *mut memio_t {
        NonNull::<memio_t>::dangling().as_ptr()
    }
    #[no_mangle]
    unsafe extern "C" fn memio_close(_mio: *mut memio_t) {}
    #[no_mangle]
    unsafe extern "C" fn memio_read(
        _mio: *mut memio_t,
        _lba: u32,
        _len: u64,
        _data: *mut u8,
        _is_async: c_int,
        _req: *mut c_void,
        _dma_tag: c_int,
    ) -> c_int {
        -1
    }
    #[no_mangle]
    unsafe extern "C" fn memio_write(
        _mio: *mut memio_t,
        _lba: u32,
        _len: u64,
        _data: *mut u8,
        _is_async: c_int,
        _req: *mut c_void,
        _dma_tag: c_int,
    ) -> c_int {
        -1
    }
    #[no_mangle]
    unsafe extern "C" fn memio_trim(
        _mio: *mut memio_t,
        _lba: u32,
        _len: u64,
        _end_req: EraseEndReqFn,
        _ctx: *mut c_void,
    ) -> c_int {
        -1
    }
    #[no_mangle]
    unsafe extern "C" fn memio_alloc_dma(_type_: c_int, _buf: *mut *mut c_char) -> c_int {
        -1
    }
    #[no_mangle]
    unsafe extern "C" fn memio_free_dma(_type_: c_int, _dma_tag: c_int) {}

    // Counts the trims the backend issued, per test thread, because libtest
    // runs the unit tests in parallel inside one binary.
    thread_local! {
        static TRIMS: Cell<usize> = const { Cell::new(0) };
    }

    fn trims() -> usize {
        TRIMS.with(Cell::get)
    }

    /// Hands out a page sized buffer the test leaks, so the read path can
    /// reach the library call it wraps.
    unsafe extern "C" fn fake_alloc_dma(_type_: c_int, buf: *mut *mut c_char) -> c_int {
        let page = Box::into_raw(vec![0u8; DEVICE_PAGE_SIZE].into_boxed_slice());
        *buf = page as *mut c_char;
        1
    }

    /// The buffer `fake_alloc_dma` hands out is leaked, so there is nothing to
    /// release.
    unsafe extern "C" fn fake_free_dma(_type_: c_int, _tag: c_int) {}

    /// Fails the request, so a caller can check the code is passed back.
    unsafe extern "C" fn fake_read(
        _mio: *mut memio_t,
        _lba: u32,
        _len: u64,
        _data: *mut u8,
        _is_async: c_int,
        _req: *mut c_void,
        _tag: c_int,
    ) -> c_int {
        -1
    }

    /// Report the erase of every block in the segment, the way the device
    /// manager does from its own thread. `nr_punits` is 64, the value
    /// libmemio reports for this board.
    unsafe extern "C" fn fake_trim(
        _mio: *mut memio_t,
        lba: u32,
        _len: u64,
        end_req: EraseEndReqFn,
        ctx: *mut c_void,
    ) -> c_int {
        TRIMS.with(|count| count.set(count.get() + 1));
        let segnum = u64::from(lba >> BLUEDBM_BLOCK_SHIFT);
        for _ in 0..1usize << (BLUEDBM_NR_BUS_BITS + BLUEDBM_NR_CHIPS_BITS) {
            end_req(segnum, 0, ctx);
        }
        0
    }

    fn fake_api() -> MemioApi {
        MemioApi {
            read: fake_read,
            trim: fake_trim,
            alloc_dma: fake_alloc_dma,
            free_dma: fake_free_dma,
            ..MemioApi::system()
        }
    }

    /// Counters installed, plus the fake memio table, for the paths that issue
    /// a trim.
    fn fake_backend(nr_segments: usize) -> Bluedbm {
        let backend = Bluedbm::with_api(fake_api());
        let counters = unsafe { EraseCounters::allocate(nr_segments) }.expect("allocate counters");
        backend.counters.set(counters);
        backend
    }

    /// A backend carrying `nr_segments` counters, the state
    /// [`Bluedbm::open_storage`] installs without libmemio.
    fn backend_with_counters(nr_segments: usize) -> Bluedbm {
        let backend = Bluedbm::new();
        let counters = unsafe { EraseCounters::allocate(nr_segments) }.expect("allocate counters");
        backend.counters.set(counters);
        backend
    }

    #[test]
    fn geometry_matches_the_bluedbm_build() {
        let mut dev = zeroed_device();
        unsafe { configure_geometry(&mut dev) };

        // The Makefile's bluedbm geometry: 3/3/7/19 bits, 4096 segments.
        assert_eq!(dev.info.nr_bus, 8);
        assert_eq!(dev.info.nr_chips, 8);
        assert_eq!(dev.info.package.block.nr_pages, 128);
        assert_eq!(dev.page_size(), 8192);
        assert_eq!(dev.nr_segments(), BLUEDBM_NR_BLOCKS);
        assert_eq!(dev.blocks_per_segment(), 64);
        assert_eq!(dev.pages_per_segment(), 8192);
        assert_eq!(dev.total_size(), 256usize << 30);

        // The segment field sits at bit 13, the BlueDBM bus/chip/page run.
        assert_eq!(BLUEDBM_BLOCK_SHIFT, 13);
        let address = device_address::from(2u32 << BLUEDBM_BLOCK_SHIFT);
        assert_eq!(address.lpn >> BLUEDBM_BLOCK_SHIFT, 2);
    }

    #[test]
    fn write_rejects_bad_requests_in_c_order() {
        let mut dev = zeroed_device();
        unsafe { configure_geometry(&mut dev) };
        let backend = backend_with_handle();
        let page_size = dev.page_size();
        let mut request = Request::new().expect("allocate a request");
        let mut page = [0u8; 1];

        unsafe {
            // NULL data pointer.
            request.data = ptr::null_mut();
            request.data_len = page_size;
            request.flag = DeviceDirection::Write.into();
            request.paddr = device_address::from(0u32);
            assert_eq!(
                backend.write(&mut dev, request.as_ptr()),
                -(libc::ENODATA as isize)
            );

            // Unassigned physical address.
            request.data = page.as_mut_ptr() as *mut c_void;
            request.paddr = device_address::from(PADDR_EMPTY);
            assert_eq!(
                backend.write(&mut dev, request.as_ptr()),
                -(libc::EINVAL as isize)
            );

            // Wrong direction.
            request.paddr = device_address::from(0u32);
            request.flag = DeviceDirection::Read.into();
            assert_eq!(
                backend.write(&mut dev, request.as_ptr()),
                -(libc::EINVAL as isize)
            );

            // Short write.
            request.flag = DeviceDirection::Write.into();
            request.data_len = page_size - 1;
            assert_eq!(
                backend.write(&mut dev, request.as_ptr()),
                -(libc::EINVAL as isize)
            );

            // A null handle fails before any argument check.
            let bare = Bluedbm::new();
            assert_eq!(
                bare.write(&mut dev, request.as_ptr()),
                -(libc::EFAULT as isize)
            );
        }
    }

    #[test]
    fn read_rejects_bad_requests_in_c_order() {
        let mut dev = zeroed_device();
        unsafe { configure_geometry(&mut dev) };
        let backend = backend_with_handle();
        let page_size = dev.page_size();
        let mut request = Request::new().expect("allocate a request");
        let mut page = [0u8; 1];

        unsafe {
            request.data = ptr::null_mut();
            request.data_len = page_size;
            request.flag = DeviceDirection::Read.into();
            request.paddr = device_address::from(0u32);
            assert_eq!(
                backend.read(&mut dev, request.as_ptr()),
                -(libc::ENODATA as isize)
            );

            request.data = page.as_mut_ptr() as *mut c_void;
            request.flag = DeviceDirection::Write.into();
            assert_eq!(
                backend.read(&mut dev, request.as_ptr()),
                -(libc::EINVAL as isize)
            );

            request.flag = DeviceDirection::Read.into();
            request.paddr = device_address::from(PADDR_EMPTY);
            assert_eq!(
                backend.read(&mut dev, request.as_ptr()),
                -(libc::EINVAL as isize)
            );

            request.paddr = device_address::from(0u32);
            request.data_len = page_size - 1;
            assert_eq!(
                backend.read(&mut dev, request.as_ptr()),
                -(libc::EINVAL as isize)
            );

            // A null handle fails before any argument check.
            let bare = Bluedbm::new();
            assert_eq!(
                bare.read(&mut dev, request.as_ptr()),
                -(libc::EFAULT as isize)
            );
        }
    }

    #[test]
    fn erase_rejects_bad_requests_and_fails_without_a_handle() {
        let mut dev = zeroed_device();
        unsafe { configure_geometry(&mut dev) };
        let backend = backend_with_handle();
        let mut request = Request::new().expect("allocate a request");

        unsafe {
            request.paddr = device_address::from(0u32);
            request.flag = DeviceDirection::Write.into();
            assert_eq!(backend.erase(&mut dev, request.as_ptr()), -libc::EINVAL);

            request.flag = DeviceDirection::Erase.into();
            request.paddr = device_address::from(PADDR_EMPTY);
            assert_eq!(backend.erase(&mut dev, request.as_ptr()), -libc::EINVAL);

            // A segment past the board would trim nothing and wait for a count
            // the callback drops, so `erase` refuses it.
            let past_the_board = ((dev.nr_segments() as u64) << BLUEDBM_BLOCK_SHIFT) as u32;
            request.paddr = device_address::from(past_the_board);
            assert_eq!(backend.erase(&mut dev, request.as_ptr()), -libc::EINVAL);

            let bare = Bluedbm::new();
            assert_eq!(bare.erase(&mut dev, request.as_ptr()), -libc::EFAULT);
            assert_eq!(bare.clear(&mut dev), -libc::EINVAL);
        }
    }

    #[test]
    fn open_storage_allocates_the_bitmap_and_the_counters() {
        let mut dev = zeroed_device();
        unsafe { configure_geometry(&mut dev) };
        let backend = Bluedbm::new();
        let handle = NonNull::<memio_t>::dangling().as_ptr();

        unsafe {
            // No `O_CREAT`, so nothing reaches memio_trim.
            assert_eq!(backend.open_storage(&mut dev, handle, 0), 0);
            assert_eq!(backend.mio.get(), handle);
            assert!(!dev.badseg_bitmap.is_null());
            let counters = &*backend.counters.get();
            assert_eq!(counters.erase.len(), dev.nr_segments());
            assert_eq!(counters.badseg.len(), dev.nr_segments());

            // A count from before a second open is gone afterwards, so the
            // counters are replaced rather than reused.
            counters.erase[7].store(3, Ordering::SeqCst);
            assert_eq!(backend.open_storage(&mut dev, handle, 0), 0);
            let reinstalled = &*backend.counters.get();
            assert_eq!(reinstalled.erase[7].load(Ordering::SeqCst), 0);

            // Clear the handle so close never hands the dangling pointer to
            // memio_close, then close releases the bitmap. The counters stay,
            // because a block erase of a bad segment can still complete.
            backend.mio.set(ptr::null_mut());
            assert_eq!(backend.close(&mut dev), 0);
            assert!(dev.badseg_bitmap.is_null());
            assert_eq!((*backend.counters.get()).erase.len(), dev.nr_segments());
        }
    }

    #[test]
    fn erase_end_request_counts_erases_and_bad_segments() {
        let backend = backend_with_counters(4);
        let ctx = backend.context();

        unsafe {
            erase_end_request(2, 0, ctx);
            erase_end_request(2, 1, ctx);
            let counters = &*backend.counters.get();
            assert_eq!(counters.erase[2].load(Ordering::SeqCst), 2);
            assert_eq!(counters.badseg[2].load(Ordering::SeqCst), 1);
            assert_eq!(counters.badseg[0].load(Ordering::SeqCst), 0);

            // A callback with no counters behind the context does nothing, and
            // cannot even record it.
            erase_end_request(0, 1, ptr::null_mut());
        }
    }

    #[test]
    fn counters_ignore_an_index_past_the_allocation() {
        let backend = backend_with_counters(3);
        let ctx = backend.context();

        unsafe {
            // One past the end is dropped, and the counters in range still
            // count.
            erase_end_request(3, 1, ctx);
            let counters = &*backend.counters.get();
            assert_eq!(counters.erase[2].load(Ordering::SeqCst), 0);
            assert_eq!(counters.badseg[2].load(Ordering::SeqCst), 0);

            erase_end_request(2, 0, ctx);
            assert_eq!(counters.erase[2].load(Ordering::SeqCst), 1);

            // A segment number that cannot become an index is recorded for the
            // wait to report, and no counter moves.
            erase_end_request(u64::MAX, 1, ctx);
            assert_eq!(counters.badseg[2].load(Ordering::SeqCst), 0);
            assert_eq!(counters.dropped.load(Ordering::SeqCst), 2);
            assert_eq!(counters.last_dropped.load(Ordering::SeqCst), u64::MAX);

            // The wait drains the record and reports it.
            let mut dev = zeroed_device();
            configure_geometry(&mut dev);
            backend.wait_erase_finish(&mut dev, 0, 0);
            assert_eq!(counters.dropped.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn close_keeps_the_counters_for_a_late_callback() {
        let mut dev = zeroed_device();
        unsafe { configure_geometry(&mut dev) };
        let backend = Bluedbm::new();
        let nr_segments = dev.nr_segments();

        unsafe {
            assert_eq!(
                backend.open_storage(&mut dev, NonNull::<memio_t>::dangling().as_ptr(), 0),
                0
            );
            backend.mio.set(ptr::null_mut());
            assert_eq!(backend.close(&mut dev), 0);

            // The wait leaves a bad segment while its other blocks are still
            // in flight, so a callback can arrive after close. It must find the
            // arrays it indexed before.
            let counters = &*backend.counters.get();
            assert_eq!(counters.erase.len(), nr_segments);
            erase_end_request(0, 0, backend.context());
            assert_eq!(counters.erase[0].load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn wait_erase_finish_marks_bad_and_clears_erased_segments() {
        let mut dev = zeroed_device();
        unsafe { configure_geometry(&mut dev) };
        let nr_segments = dev.nr_segments();
        let backend = backend_with_counters(nr_segments);

        unsafe {
            dev.badseg_bitmap = libc::calloc(
                nr_segments.div_ceil(bits::BITS_PER_UINT64),
                size_of::<u64>(),
            ) as *mut u64;

            // A bad segment sets its bit without polling.
            erase_end_request(2, 1, backend.context());
            backend.wait_erase_finish(&mut dev, 2, 1);
            let bitmap = slice::from_raw_parts(dev.badseg_bitmap, 1);
            assert!(bits::get_bit(bitmap, 2));

            // A fully erased segment has its counter cleared.
            let counters = &*backend.counters.get();
            counters.erase[3].store(dev.blocks_per_segment() as i32, Ordering::SeqCst);
            backend.wait_erase_finish(&mut dev, 3, 1);
            assert_eq!(counters.erase[3].load(Ordering::SeqCst), 0);

            // A range past the counters returns instead of polling for an
            // update the callback drops, and a range that cannot be counted
            // returns instead of overflowing.
            backend.wait_erase_finish(&mut dev, nr_segments, 1);
            backend.wait_erase_finish(&mut dev, usize::MAX, 1);

            libc::free(dev.badseg_bitmap as *mut c_void);
        }
    }

    #[test]
    fn open_with_create_clears_every_segment() {
        let mut dev = zeroed_device();
        unsafe { configure_geometry(&mut dev) };
        let backend = Bluedbm::with_api(fake_api());

        unsafe {
            let before = trims();
            assert_eq!(
                backend.open_storage(
                    &mut dev,
                    NonNull::<memio_t>::dangling().as_ptr(),
                    libc::O_CREAT
                ),
                0
            );
            // `TRIMS` counts the whole test binary, so this is a delta.
            // `clear` trims every segment, and the wait clears each counter
            // once its blocks are reported.
            assert_eq!(trims() - before, dev.nr_segments());
            let counters = &*backend.counters.get();
            assert!(counters
                .erase
                .iter()
                .all(|counter| counter.load(Ordering::SeqCst) == 0));
            assert!(counters
                .badseg
                .iter()
                .all(|counter| counter.load(Ordering::SeqCst) == 0));

            backend.mio.set(ptr::null_mut());
            assert_eq!(backend.close(&mut dev), 0);
        }
    }

    #[test]
    fn erase_waits_for_every_block_of_the_segment() {
        let mut dev = zeroed_device();
        unsafe { configure_geometry(&mut dev) };
        let backend = fake_backend(dev.nr_segments());
        backend.mio.set(NonNull::<memio_t>::dangling().as_ptr());
        let mut request = Request::new().expect("allocate a request");

        unsafe {
            // The fake reports every block of the segment, so the wait sees a
            // finished erase and clears the counter it polled.
            request.flag = DeviceDirection::Erase.into();
            request.paddr = device_address::from(5u32 << BLUEDBM_BLOCK_SHIFT);
            assert_eq!(backend.erase(&mut dev, request.as_ptr()), 0);
            let counters = &*backend.counters.get();
            assert_eq!(counters.erase[5].load(Ordering::SeqCst), 0);
            assert_eq!(counters.badseg[5].load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn read_reports_the_code_the_library_returned() {
        let mut dev = zeroed_device();
        unsafe { configure_geometry(&mut dev) };
        let backend = Bluedbm::with_api(fake_api());
        backend.mio.set(NonNull::<memio_t>::dangling().as_ptr());
        let mut request = Request::new().expect("allocate a request");
        let mut page = vec![0u8; dev.page_size()];

        unsafe {
            request.flag = DeviceDirection::Read.into();
            request.paddr = device_address::from(0u32);
            request.data = page.as_mut_ptr() as *mut c_void;
            request.data_len = dev.page_size();
            assert_eq!(backend.read(&mut dev, request.as_ptr()), -1);
        }
    }

    #[test]
    fn open_and_close_use_the_library_entry_points() {
        let mut dev = zeroed_device();
        let backend = Bluedbm::new();

        unsafe {
            // The stub behind `memio_open` hands back a non-null handle, so the
            // open and close paths run without a board.
            assert_eq!(backend.open(&mut dev, ptr::null(), 0), 0);
            assert!(!backend.mio.get().is_null());
            assert_eq!(backend.close(&mut dev), 0);
            assert!(backend.mio.get().is_null());
        }
    }

    #[test]
    fn wait_without_counters_returns() {
        let mut dev = zeroed_device();
        unsafe { configure_geometry(&mut dev) };
        let backend = Bluedbm::new();

        unsafe {
            // No counters installed, so there is nothing to poll.
            backend.wait_erase_finish(&mut dev, 0, 1);
        }
    }

    #[test]
    fn a_new_geometry_installs_a_fresh_counter_allocation() {
        let mut dev = zeroed_device();
        unsafe { configure_geometry(&mut dev) };
        let backend = backend_with_counters(1);

        unsafe {
            // The counters are too short for this geometry, so `open_storage`
            // installs a new allocation and leaves the old one alone.
            assert_eq!(
                backend.open_storage(&mut dev, NonNull::<memio_t>::dangling().as_ptr(), 0),
                0
            );
            let counters = &*backend.counters.get();
            assert_eq!(counters.erase.len(), dev.nr_segments());
        }
    }

    #[test]
    fn dma_allocation_failures_are_reported() {
        let mut dev = zeroed_device();
        unsafe { configure_geometry(&mut dev) };
        let backend = backend_with_handle();
        let mut request = Request::new().expect("allocate a request");
        let mut page = vec![0u8; dev.page_size()];

        unsafe {
            // The stub behind `memio_alloc_dma` fails, so neither direction
            // reaches the library with a null buffer.
            request.data = page.as_mut_ptr() as *mut c_void;
            request.data_len = dev.page_size();
            request.paddr = device_address::from(0u32);

            request.flag = DeviceDirection::Write.into();
            assert_eq!(
                backend.write(&mut dev, request.as_ptr()),
                -(libc::ENOMEM as isize)
            );

            request.flag = DeviceDirection::Read.into();
            assert_eq!(
                backend.read(&mut dev, request.as_ptr()),
                -(libc::ENOMEM as isize)
            );
        }
    }

    // Counts what `end_rw_request` released.
    thread_local! {
        static FREED: Cell<usize> = const { Cell::new(0) };
    }

    unsafe extern "C" fn counting_free_dma(_type_: c_int, _tag: c_int) {
        FREED.with(|count| count.set(count.get() + 1));
    }

    #[test]
    fn end_rw_request_releases_the_dma_for_both_directions() {
        unsafe {
            for type_ in [REQTYPE_IO_WRITE, REQTYPE_IO_READ] {
                let mut dma_page = vec![0u8; DEVICE_PAGE_SIZE];
                let mut user_page = vec![0u8; 16];
                let mut request = Request::new().expect("allocate a request");
                request.data = user_page.as_mut_ptr() as *mut c_void;
                request.data_len = user_page.len();

                let before = FREED.with(Cell::get);
                let dma = Box::into_raw(Box::new(BluedbmDma {
                    tag: 1,
                    data: dma_page.as_mut_ptr() as *mut c_char,
                    d_private: request.as_ptr() as *mut c_void,
                    free_dma: counting_free_dma,
                }));
                let rw_req = Box::into_raw(Box::new(AsyncBdbmReq {
                    type_,
                    end_req: None,
                    private_data: dma as *mut c_void,
                }));

                // The callback frees the DMA buffer, copies a read back, and
                // releases both structures.
                end_rw_request(rw_req);
                assert_eq!(FREED.with(Cell::get) - before, 1);
            }
        }
    }

    #[test]
    fn end_rw_request_tolerates_null_and_a_null_dma() {
        unsafe {
            end_rw_request(ptr::null_mut());

            let rw_req = Box::into_raw(Box::new(AsyncBdbmReq {
                type_: REQTYPE_IO_WRITE,
                end_req: None,
                private_data: ptr::null_mut(),
            }));
            // `end_rw_request` frees the request on this path.
            end_rw_request(rw_req);
        }
    }

    #[test]
    fn init_close_exit_round_trip() {
        unsafe {
            assert_eq!(ffi_bluedbm_device_init(ptr::null_mut(), 0), -libc::EINVAL);
            assert_eq!(ffi_bluedbm_device_exit(ptr::null_mut()), 0);
            assert_eq!(ffi_bluedbm_close(ptr::null_mut()), -libc::EINVAL);

            let mut dev: *mut device = ptr::null_mut();
            assert_eq!(
                crate::device::ffi_device_module_init(DeviceModule::Bluedbm as u64, &mut dev, 0),
                0
            );
            assert!((*dev).d_submodule_exit.is_some());
            assert!(!(*dev).d_op.is_null());
            assert!(!(*dev).d_private.is_null());

            // No geometry, no handle, nothing to free.
            assert_eq!(ffi_bluedbm_close(dev), 0);
            assert_eq!(crate::device::ffi_device_module_exit(dev), 0);

            // A device with no backend installed has no close to dispatch to.
            let mut bare = zeroed_device();
            assert_eq!(ffi_bluedbm_close(&mut bare), -libc::ENODEV);
        }
    }
}
