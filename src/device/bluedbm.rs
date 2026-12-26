//! `BlueDBM` backend.
//!
//! [`Bluedbm`] drives a Flash Board Tester through libmemio. The backend uses
//! the generated `bluedbm` geometry, issues asynchronous page requests and
//! waits for the native completion callback before returning success.

use core::ffi::{c_char, c_int, c_void};
use core::ptr;
use core::slice;
use core::sync::atomic::{AtomicI32, AtomicU64, AtomicUsize, Ordering};
use std::ffi::CStr;
use std::sync::Arc;

use crate::completion::ThreadCompletion;
use crate::device::{
    device_address, Board, DeviceBackend, Geometry, DEVICE_NR_BUS_BITS, DEVICE_NR_CHIPS_BITS,
    DEVICE_NR_PAGES_BITS, DEVICE_PAGE_SIZE, PADDR_EMPTY,
};
use crate::{pr_err, pr_warn};

/// Number of blocks (segments) in the board.
const BLUEDBM_NR_BLOCKS: usize = 4096;

/// Width of the bus, chip and page bits below the segment field.
const BLUEDBM_BLOCK_SHIFT: u32 = DEVICE_NR_BUS_BITS + DEVICE_NR_CHIPS_BITS + DEVICE_NR_PAGES_BITS;

/// `REQTYPE_IO_READ` from `bdbm_drv.h`.
const REQTYPE_IO_READ: u32 = 0x000001;
/// `REQTYPE_IO_WRITE` from `bdbm_drv.h`.
const REQTYPE_IO_WRITE: u32 = 0x000004;

/// `DMA_WRITE_BUF` from `libmemio.h`.
const DMA_WRITE_BUF: c_int = 1;
/// `DMA_READ_BUF` from `libmemio.h`.
const DMA_READ_BUF: c_int = 2;

/// Opaque `memio_t` handle. The backend only keeps a pointer.
#[repr(C)]
struct memio_t {
    _private: [u8; 0],
}

/// Per-request DMA state passed to the native completion callback.
struct BluedbmDma {
    tag: u32,
    data: *mut c_char,
    completion: Option<Arc<ThreadCompletion>>,
    read_dst: *mut u8,
    read_len: usize,
    free_dma: unsafe extern "C" fn(c_int, c_int),
}

/// `memio_trim` completion callback signature.
type EraseEndReqFn = unsafe extern "C" fn(segnum: u64, is_bad: u8, ctx: *mut c_void);

/// `async_bdbm_req.end_req` callback signature.
type RwEndReqFn = unsafe extern "C" fn(rw_req: *mut AsyncBdbmReq);

/// Mirrors `async_bdbm_req` from `libmemio.h`.
#[repr(C)]
struct AsyncBdbmReq {
    type_: u32,
    end_req: Option<RwEndReqFn>,
    private_data: *mut c_void,
}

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

#[cfg(not(test))]
memio_symbols!(#[link(name = "memio")]);
#[cfg(test)]
memio_symbols!();

/// Libmemio entry points used by the backend, replaceable in unit tests.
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
    #[must_use]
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

/// Atomic erase bookkeeping for one board.
struct EraseCounters {
    erase: Vec<AtomicI32>,
    badseg: Vec<AtomicI32>,
    dropped: AtomicUsize,
    last_dropped: AtomicU64,
}

impl EraseCounters {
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

    /// Allocate the counters in a stable allocation. The allocation is never
    /// freed because libmemio can deliver a trim callback after close.
    fn allocate(nr_segments: usize) -> Option<*mut Self> {
        let counters = Self::try_new(nr_segments)?;
        // SAFETY: `Layout::new::<Self>()` describes the value written below.
        let raw = unsafe { std::alloc::alloc(std::alloc::Layout::new::<Self>()) }.cast::<Self>();
        if raw.is_null() {
            return None;
        }
        // SAFETY: `raw` is a fresh non-null allocation for one `Self`.
        unsafe { raw.write(counters) };
        Some(raw)
    }

    fn reset(&self) {
        self.erase
            .iter()
            .chain(&self.badseg)
            .for_each(|counter| counter.store(0, Ordering::SeqCst));
        self.dropped.store(0, Ordering::SeqCst);
        self.last_dropped.store(0, Ordering::SeqCst);
    }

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

/// Native `BlueDBM` backend.
pub struct Bluedbm {
    mio: *mut memio_t,
    o_flags: c_int,
    api: MemioApi,
    /// Never freed, see [`Bluedbm::context`].
    counters: *mut EraseCounters,
}

// SAFETY: the FTL serializes every backend call under its state mutex. The
// raw pointers are handles owned for the backend lifetime and the async
// completion path already synchronizes through `ThreadCompletion`.
unsafe impl Send for Bluedbm {}

impl Bluedbm {
    /// Open-memio backend with no handle yet.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::with_api(MemioApi::system())
    }

    #[must_use]
    fn with_api(api: MemioApi) -> Self {
        Self {
            mio: ptr::null_mut(),
            o_flags: 0,
            api,
            counters: ptr::null_mut(),
        }
    }

    fn context(&self) -> *mut c_void {
        self.counters.cast::<c_void>()
    }

    fn set_geometry(board: &mut Board) {
        board.set_geometry(Geometry {
            nr_bus: 1usize << DEVICE_NR_BUS_BITS,
            nr_chips: 1usize << DEVICE_NR_CHIPS_BITS,
            nr_blocks: BLUEDBM_NR_BLOCKS,
            pages_per_block: 1usize << DEVICE_NR_PAGES_BITS,
            page_size: DEVICE_PAGE_SIZE,
        });
    }

    fn open_storage_board(&mut self, board: &mut Board, mio: *mut memio_t, flags: c_int) -> c_int {
        self.o_flags = flags;
        self.mio = mio;
        let nr_segments = board.nr_segments();
        if !board.allocate_badseg_bitmap() {
            pr_err!("memory allocation failed");
            return -libc::ENOMEM;
        }

        if self.counters.is_null() {
            let Some(fresh) = EraseCounters::allocate(nr_segments) else {
                pr_err!("memory allocation failed");
                return -libc::ENOMEM;
            };
            self.counters = fresh;
        } else {
            // SAFETY: `counters` lives for the backend's whole life.
            let same = unsafe { (*self.counters).erase.len() } == nr_segments;
            if same {
                // SAFETY: `counters` is live.
                unsafe { (*self.counters).reset() };
            } else {
                let Some(fresh) = EraseCounters::allocate(nr_segments) else {
                    pr_err!("memory allocation failed");
                    return -libc::ENOMEM;
                };
                self.counters = fresh;
            }
        }

        if flags & libc::O_CREAT != 0 {
            let _ = self.clear_board(board);
            // SAFETY: `sleep` has no pointer preconditions.
            unsafe { libc::sleep(1) };
            self.wait_erase_finish_board(board, 0, nr_segments);
        }
        0
    }

    fn clear_board(&self, board: &Board) -> c_int {
        if self.mio.is_null() {
            pr_err!("mio must be specified.");
            return -libc::EINVAL;
        }
        let erase_size = board.pages_per_segment() * board.page_size();
        (0..board.nr_segments()).for_each(|segnum| {
            let lpn = (segnum as u32) << BLUEDBM_BLOCK_SHIFT;
            // SAFETY: `mio` is open and `trim` follows its callback contract.
            unsafe {
                (self.api.trim)(
                    self.mio,
                    lpn,
                    erase_size as u64,
                    erase_end_request,
                    self.context(),
                );
            }
        });
        0
    }

    fn wait_erase_finish_board(&self, board: &mut Board, segnum: usize, nr_segments: usize) {
        // SAFETY: the counters allocation lives for the backend's whole life.
        let Some(counters) = (unsafe { self.counters.as_ref() }) else {
            pr_err!("erase wait has no counters (segnum: {})", segnum);
            return;
        };
        let len = board.nr_segments().min(counters.erase.len());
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
        counters.report_dropped();
        let blocks_per_segment = board.blocks_per_segment();
        let mut segnum = segnum;
        while segnum < end_segment {
            if counters.badseg[segnum].load(Ordering::SeqCst) != 0 {
                board.mark_bad_segment(segnum);
                segnum += 1;
                continue;
            }
            if counters.erase[segnum].load(Ordering::SeqCst) as usize == blocks_per_segment {
                counters.erase[segnum].store(0, Ordering::SeqCst);
                segnum += 1;
                continue;
            }
            // SAFETY: `sleep` has no pointer preconditions.
            unsafe { libc::sleep(1) };
        }
        counters.report_dropped();
    }
}

impl DeviceBackend for Bluedbm {
    fn open(&mut self, board: &mut Board, _name: Option<&CStr>, flags: c_int) -> c_int {
        Self::set_geometry(board);
        // SAFETY: `self.api.open` is the libmemio entry point.
        let mio = unsafe { (self.api.open)() };
        if mio.is_null() {
            pr_err!("memio open failed");
            let _ = self.close(board);
            return -libc::EFAULT;
        }
        let ret = self.open_storage_board(board, mio, flags);
        if ret < 0 {
            let _ = self.close(board);
        }
        ret
    }

    fn write(&mut self, board: &Board, paddr: device_address, data: &[u8]) -> isize {
        if self.mio.is_null() {
            pr_err!("memio global structure doesn't exist");
            return -(libc::EFAULT as isize);
        }
        if paddr.lpn == PADDR_EMPTY {
            pr_err!("physical address is not specified");
            return -(libc::EINVAL as isize);
        }
        let page_size = board.page_size();
        if data.len() != page_size {
            pr_err!(
                "data write size is must be {} (current: {})",
                page_size,
                data.len()
            );
            return -(libc::EINVAL as isize);
        }
        let lpn = paddr.lpn;
        let completion = Arc::new(ThreadCompletion::new());
        let dma = Box::into_raw(Box::new(BluedbmDma {
            tag: 0,
            data: ptr::null_mut(),
            completion: Some(Arc::clone(&completion)),
            read_dst: ptr::null_mut(),
            read_len: 0,
            free_dma: self.api.free_dma,
        }));
        // SAFETY: `dma` is live and `alloc_dma` fills its out-parameter.
        unsafe {
            (*dma).tag = (self.api.alloc_dma)(DMA_WRITE_BUF, ptr::addr_of_mut!((*dma).data)) as u32;
        }
        // SAFETY: `dma` is live and was just filled by `alloc_dma`.
        if unsafe { (*dma).data.is_null() } {
            pr_err!("DMA allocation failed");
            // SAFETY: `dma` came from `Box::into_raw` above.
            unsafe { drop(Box::from_raw(dma)) };
            return -(libc::ENOMEM as isize);
        }
        // SAFETY: `dma.data` is a live page-sized buffer and `data` has the
        // same length.
        unsafe {
            ptr::copy_nonoverlapping(data.as_ptr(), (*dma).data.cast::<u8>(), page_size);
        }
        let write_rq = Box::into_raw(Box::new(AsyncBdbmReq {
            type_: REQTYPE_IO_WRITE,
            end_req: Some(end_rw_request),
            private_data: dma.cast::<c_void>(),
        }));
        // SAFETY: `dma` is live and the library receives the DMA buffer.
        let ret = unsafe {
            let tag = (*dma).tag;
            let data_ptr = (*dma).data.cast::<u8>();
            (self.api.write)(
                self.mio,
                lpn,
                page_size as u64,
                data_ptr,
                0,
                write_rq.cast::<c_void>(),
                tag as c_int,
            )
        };
        let ret = ret as isize;
        if ret == page_size as isize {
            completion.wait();
        }
        ret
    }

    fn read(&self, board: &Board, paddr: device_address, data: &mut [u8]) -> isize {
        if self.mio.is_null() {
            pr_err!("memio global structure doesn't exist");
            return -(libc::EFAULT as isize);
        }
        if paddr.lpn == PADDR_EMPTY {
            pr_err!("physical address is not specified");
            return -(libc::EINVAL as isize);
        }
        let page_size = board.page_size();
        if data.len() != page_size {
            pr_err!(
                "data read size is must be {} (current: {})",
                page_size,
                data.len()
            );
            return -(libc::EINVAL as isize);
        }
        let lpn = paddr.lpn;
        let completion = Arc::new(ThreadCompletion::new());
        let dma = Box::into_raw(Box::new(BluedbmDma {
            tag: 0,
            data: ptr::null_mut(),
            completion: Some(Arc::clone(&completion)),
            read_dst: data.as_mut_ptr(),
            read_len: page_size,
            free_dma: self.api.free_dma,
        }));
        // SAFETY: `dma` is live and `alloc_dma` fills its out-parameter.
        unsafe {
            (*dma).tag = (self.api.alloc_dma)(DMA_READ_BUF, ptr::addr_of_mut!((*dma).data)) as u32;
        }
        // SAFETY: `dma` is live and was just filled by `alloc_dma`.
        if unsafe { (*dma).data.is_null() } {
            pr_err!("DMA allocation failed");
            // SAFETY: `dma` came from `Box::into_raw` above.
            unsafe { drop(Box::from_raw(dma)) };
            return -(libc::ENOMEM as isize);
        }
        let read_rq = Box::into_raw(Box::new(AsyncBdbmReq {
            type_: REQTYPE_IO_READ,
            end_req: Some(end_rw_request),
            private_data: dma.cast::<c_void>(),
        }));
        // SAFETY: `dma` is live and the library receives the DMA buffer.
        let ret = unsafe {
            let tag = (*dma).tag;
            let data_ptr = (*dma).data.cast::<u8>();
            (self.api.read)(
                self.mio,
                lpn,
                page_size as u64,
                data_ptr,
                0,
                read_rq.cast::<c_void>(),
                tag as c_int,
            )
        };
        let ret = ret as isize;
        if ret >= 0 {
            completion.wait();
        }
        ret
    }

    fn erase(&mut self, board: &mut Board, paddr: device_address) -> c_int {
        if self.mio.is_null() {
            pr_err!("memio global structure doesn't exist");
            return -libc::EFAULT;
        }
        if paddr.lpn == PADDR_EMPTY {
            pr_err!("physical address is not specified");
            return -libc::EINVAL;
        }
        let page_size = board.page_size();
        let pages_per_segment = board.pages_per_segment() as u32;
        let segnum = paddr.lpn >> BLUEDBM_BLOCK_SHIFT;
        if segnum as usize >= board.nr_segments() {
            pr_err!(
                "invalid segment detected (segnum: {}, max: {})",
                segnum,
                board.nr_segments()
            );
            return -libc::EINVAL;
        }
        let erase_size = pages_per_segment as usize * page_size;
        let lpn = segnum << BLUEDBM_BLOCK_SHIFT;
        // SAFETY: `mio` is open and the callback context outlives the trim.
        unsafe {
            (self.api.trim)(
                self.mio,
                lpn,
                erase_size as u64,
                erase_end_request,
                self.context(),
            );
        }
        self.wait_erase_finish_board(board, segnum as usize, 1);
        0
    }

    fn close(&mut self, board: &mut Board) -> c_int {
        if !self.mio.is_null() {
            // SAFETY: `mio` is the open libmemio handle.
            unsafe { (self.api.close)(self.mio) };
            self.mio = ptr::null_mut();
        }
        board.release_badseg_bitmap();
        0
    }

    /// libmemio exposes no barrier call, so this backend cannot prove a write
    /// reached media before the journal continues. It reports success and stays
    /// outside the power-loss guarantee.
    fn flush(&mut self, _board: &Board) -> c_int {
        0
    }
}

/// `memio_trim` erase callback. Records one erase and, when `is_bad`, one bad
/// detection for the segment.
///
/// # Safety
/// `ctx` is `NULL` or a live `EraseCounters` allocation.
unsafe extern "C" fn erase_end_request(segnum: u64, is_bad: u8, ctx: *mut c_void) {
    // SAFETY: `ctx` is the live `EraseCounters` allocation or null.
    let Some(counters) = (unsafe { ctx.cast::<EraseCounters>().as_ref() }) else {
        return;
    };
    if segnum >= counters.erase.len() as u64 {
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

/// Libmemio read/write completion callback. Copies a read result into the
/// waiting caller's buffer, releases the DMA buffer and structures, then
/// signals completion.
///
/// # Safety
/// `rw_req` is `NULL` or a live `AsyncBdbmReq` allocated by read or write.
unsafe extern "C" fn end_rw_request(rw_req: *mut AsyncBdbmReq) {
    if rw_req.is_null() {
        pr_warn!("NULL rw_req detected");
        return;
    }
    // SAFETY: the callback receives the live request allocated by write/read.
    let rw_req = unsafe { Box::from_raw(rw_req) };
    let dma_ptr = rw_req.private_data.cast::<BluedbmDma>();
    if dma_ptr.is_null() {
        pr_warn!("NULL DMA request detected");
        return;
    }
    // SAFETY: `dma_ptr` came from `Box::into_raw` in write/read.
    let mut dma = unsafe { Box::from_raw(dma_ptr) };
    let completion = dma.completion.take();
    match rw_req.type_ {
        REQTYPE_IO_WRITE => (dma.free_dma)(DMA_WRITE_BUF, dma.tag as c_int),
        REQTYPE_IO_READ => {
            if !dma.read_dst.is_null() && !dma.data.is_null() {
                // SAFETY: the request allocated a page-sized DMA buffer and
                // the caller's destination stays valid until completion.
                let src = unsafe { slice::from_raw_parts(dma.data.cast::<u8>(), dma.read_len) };
                // SAFETY: `read_dst` was the caller slice handed to `read`.
                unsafe {
                    ptr::copy_nonoverlapping(src.as_ptr(), dma.read_dst, dma.read_len);
                }
            }
            (dma.free_dma)(DMA_READ_BUF, dma.tag as c_int);
        }
        _ => pr_warn!("unknown request type detected (flag: {})", rw_req.type_),
    }
    drop(dma);
    drop(rw_req);
    if let Some(completion) = completion {
        completion.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::Device;
    use core::cell::Cell;
    use core::ptr::NonNull;

    static DMA_FREED: AtomicUsize = AtomicUsize::new(0);

    thread_local! {
        static LOCAL_TRIMS: Cell<usize> = const { Cell::new(0) };
    }

    #[must_use]
    fn trims() -> usize {
        LOCAL_TRIMS.with(Cell::get)
    }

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

    unsafe extern "C" fn fake_alloc_dma(_type_: c_int, buf: *mut *mut c_char) -> c_int {
        let mut page = vec![0u8; DEVICE_PAGE_SIZE];
        *buf = page.as_mut_ptr().cast::<c_char>();
        core::mem::forget(page);
        1
    }

    unsafe extern "C" fn fake_free_dma(_type_: c_int, _tag: c_int) {
        DMA_FREED.fetch_add(1, Ordering::SeqCst);
    }

    unsafe extern "C" fn fake_fail(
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

    unsafe extern "C" fn fake_trim(
        _mio: *mut memio_t,
        lba: u32,
        _len: u64,
        end_req: EraseEndReqFn,
        ctx: *mut c_void,
    ) -> c_int {
        LOCAL_TRIMS.with(|count| count.set(count.get() + 1));
        let segnum = u64::from(lba >> BLUEDBM_BLOCK_SHIFT);
        for _ in 0..1usize << (DEVICE_NR_BUS_BITS + DEVICE_NR_CHIPS_BITS) {
            end_req(segnum, 0, ctx);
        }
        0
    }

    fn fake_api() -> MemioApi {
        MemioApi {
            read: fake_fail,
            write: fake_fail,
            trim: fake_trim,
            alloc_dma: fake_alloc_dma,
            free_dma: fake_free_dma,
            ..MemioApi::system()
        }
    }

    fn configured_backend() -> (Bluedbm, Device) {
        let backend = Bluedbm::with_api(fake_api());
        let mut dev = Device::new(Bluedbm::with_api(fake_api()));
        dev.open(None, libc::O_CREAT | libc::O_RDWR)
            .expect("bluedbm open");
        (backend, dev)
    }

    #[test]
    fn geometry_matches_the_bluedbm_build() {
        let mut dev = Device::new(Bluedbm::with_api(fake_api()));
        dev.open(None, 0).expect("open");
        assert_eq!(dev.nr_segments(), BLUEDBM_NR_BLOCKS);
        assert_eq!(
            dev.blocks_per_segment(),
            1 << (DEVICE_NR_BUS_BITS + DEVICE_NR_CHIPS_BITS)
        );
        assert_eq!(dev.page_size(), DEVICE_PAGE_SIZE);
        assert_eq!(dev.total_size(), 256usize << 30);
    }

    #[test]
    fn write_and_read_reject_wrong_sizes_or_addresses() {
        let mut backend = Bluedbm::with_api(fake_api());
        let mut board = Board::default();
        Bluedbm::set_geometry(&mut board);
        backend.mio = NonNull::<memio_t>::dangling().as_ptr();
        let mut data = vec![0u8; DEVICE_PAGE_SIZE];
        assert_eq!(
            DeviceBackend::write(
                &mut backend,
                &board,
                device_address::from(PADDR_EMPTY),
                &data
            ),
            -(libc::EINVAL as isize)
        );
        assert_eq!(
            DeviceBackend::write(&mut backend, &board, device_address::from(0u32), &data[..4]),
            -(libc::EINVAL as isize)
        );
        assert_eq!(
            DeviceBackend::read(
                &backend,
                &board,
                device_address::from(PADDR_EMPTY),
                &mut data
            ),
            -(libc::EINVAL as isize)
        );
    }

    #[test]
    fn erase_clears_the_counter_after_all_blocks_report() {
        let (_backend, mut dev) = configured_backend();
        let before = trims();
        dev.erase_segment(device_address::from(5u32 << BLUEDBM_BLOCK_SHIFT))
            .expect("erase");
        assert!(trims() > before);
    }

    #[test]
    fn open_with_create_installs_counters_and_trims_every_segment() {
        let mut dev = Device::new(Bluedbm::with_api(fake_api()));
        let before = trims();
        dev.open(None, libc::O_CREAT | libc::O_RDWR).expect("open");
        assert_eq!(trims() - before, BLUEDBM_NR_BLOCKS);
        assert!(!dev.board().is_bad_segment(0));
    }

    #[test]
    fn erase_end_request_records_bad_and_dropped_segments() {
        let counters = EraseCounters::allocate(2).expect("counters");
        // SAFETY: `counters` is a live allocation.
        unsafe {
            erase_end_request(0, 1, counters.cast::<c_void>());
            erase_end_request(9, 0, counters.cast::<c_void>());
        }
        // SAFETY: `counters` is a live allocation and the callback finished.
        let counters = unsafe { &*counters };
        assert_eq!(counters.erase[0].load(Ordering::SeqCst), 1);
        assert_eq!(counters.badseg[0].load(Ordering::SeqCst), 1);
        assert_eq!(counters.dropped.load(Ordering::SeqCst), 1);
        assert_eq!(counters.last_dropped.load(Ordering::SeqCst), 9);
        counters.report_dropped();
    }

    #[test]
    fn completion_callback_frees_dma_and_copies_reads() {
        let completion = Arc::new(ThreadCompletion::new());
        let mut dma_page = vec![0x5au8; DEVICE_PAGE_SIZE];
        let mut user_page = vec![0u8; DEVICE_PAGE_SIZE];
        let dma = Box::into_raw(Box::new(BluedbmDma {
            tag: 1,
            data: dma_page.as_mut_ptr().cast::<c_char>(),
            completion: Some(Arc::clone(&completion)),
            read_dst: user_page.as_mut_ptr(),
            read_len: user_page.len(),
            free_dma: fake_free_dma,
        }));
        let rw_req = Box::into_raw(Box::new(AsyncBdbmReq {
            type_: REQTYPE_IO_READ,
            end_req: Some(end_rw_request),
            private_data: dma.cast::<c_void>(),
        }));
        let before = DMA_FREED.load(Ordering::SeqCst);
        // SAFETY: `rw_req` is the live request allocated above.
        unsafe { end_rw_request(rw_req) };
        completion.wait();
        assert_eq!(DMA_FREED.load(Ordering::SeqCst) - before, 1);
        assert!(user_page.iter().all(|byte| *byte == 0x5a));
        dma_page.clear();
    }

    #[test]
    fn open_and_close_call_the_library_entry_points() {
        let mut dev = Device::new(Bluedbm::new());
        dev.open(None, 0).expect("open");
        assert_eq!(dev.close(), 0);
    }

    #[test]
    fn erase_wait_without_counters_is_a_noop() {
        let backend = Bluedbm::new();
        let mut board = Board::default();
        Bluedbm::set_geometry(&mut board);
        backend.wait_erase_finish_board(&mut board, 0, 1);
    }
}
