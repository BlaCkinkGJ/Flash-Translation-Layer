//! Page FTL read path, ported from `ftl/page/page-read.c`.
//!
//! [`read_page`] mirrors C's `page_ftl_read` and `read_end_rq` its static
//! `page_ftl_read_end_rq` completion callback. The C-ABI entry point is
//! [`ffi_page_ftl_read`].
//!
//! The flow matches C's: resolve the logical page and in-page offset, look the
//! physical address up in the L2P table, serve an unmapped page with zeros and
//! reject a read running past the page. A mapped read reads the whole page
//! through the device layer into the caller's buffer, or into a scratch buffer
//! for a partial page, then waits on the request's condition variable. The
//! completion callback copies the subrange out only in the scratch case.
//!
//! Deviations from C are in the [`crate::ftl`] module docs.

use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{AtomicI32, Ordering};
use std::io;

use crate::completion::{self, RawCompletion};
use crate::device::{
    device_address, device_request, DeviceDirection, DEVICE_DEFAULT_REQUEST, PADDR_EMPTY,
};
use crate::ftl::{PageFtl, PageFtlLock};
use crate::{pr_err, pr_warn};

/// Release the staging page, when the read owned one, and the internal read
/// request, both handed to the device but never completed.
///
/// C nulls both locals before its cleanup label on a negative `d_op->read`
/// (`ftl/page/page-read.c:121-127`) and leaks them. Keeping the reclaim here
/// keeps the `(page_ptr, page_size, page_size)` invariant in one place. A
/// `NULL` request is a no-op in [`crate::device::ffi_device_free_request`], so the request
/// allocation failure path can use this too.
///
/// # Safety
/// `page_ptr` came from a forgotten `Vec<u8>` of `page_size` bytes unless
/// `staged` is false, when it is the caller's own buffer, `read_rq` is `NULL`
/// or came from [`crate::device::ffi_device_alloc_request`].
unsafe fn reclaim_scratch(
    page_ptr: *mut u8,
    page_size: usize,
    read_rq: *mut device_request,
    staged: bool,
) {
    if staged {
        drop(Vec::from_raw_parts(page_ptr, page_size, page_size));
    }
    crate::device::ffi_device_free_request(read_rq);
}

/// C's `page_ftl_read_end_rq`: copy the subrange out of a finished staged page
/// read, release the internal request, then signal the caller's request
/// finished. A whole-page read already filled the caller's buffer, so it copies
/// nothing.
///
/// The staging page stays owned by [`read_page`], which inserts it into the
/// cache or drops it after the wait. The device's completion path runs this
/// while [`read_page`] still holds its borrows, so it works entirely through
/// raw pointers and never forms a second reference to the page FTL or the
/// caller's request.
///
/// # Safety
/// `read_rq` is a live request produced by [`read_page`]. Its `data` is either
/// the caller's buffer, when the request covered the whole page, or a forgotten
/// `Vec<u8>` of `data_len` bytes that stays valid until [`read_page`] reclaims
/// it. `rq_private` holds the live caller request, whose `data` points at its
/// own `data_len` writable bytes and stays valid until this returns.
unsafe extern "C" fn read_end_rq(read_rq: *mut device_request) {
    let request = (*read_rq).rq_private as *mut device_request;

    // `read_rq.data_len` is the whole page size, so the in-page offset is the
    // sector remainder against it.
    let page_size = (*read_rq).data_len;
    let offset = (*request).sector % page_size;
    let len = (*request).data_len;

    // A whole-page request had the device write into the caller's own buffer, so
    // there is nothing to move and nothing to free.
    let borrowed = (*read_rq).data as *const u8 == (*request).data as *const u8;
    if len > 0 && !borrowed {
        let src = core::slice::from_raw_parts((*read_rq).data as *const u8, offset + len);
        let dst = core::slice::from_raw_parts_mut((*request).data as *mut u8, len);
        dst.copy_from_slice(&src[offset..offset + len]);
    }

    crate::device::ffi_device_free_request(read_rq);

    // C signals `request->cond` under `request->mutex` and stores `is_finish`
    // (`ftl/page/page-read.c:36-41`). [`completion::finish`] is that handshake,
    // shared with the Loom model.
    completion::finish(&RawCompletion(request));
}

/// Read `request.data_len` bytes at `request.sector`, C's `page_ftl_read`.
///
/// A clean cached copy of the mapped LPN is served from memory. A miss goes to
/// the device and fills the cache with the whole page. An unmapped logical page
/// is served by zero filling `request.data`, as C does at
/// `ftl/page/page-read.c:80-86`, and is not cached.
///
/// A request covering the whole page lets the device fill `request.data`
/// directly, so no staging page is allocated and nothing is copied afterwards.
///
/// The request is borrowed, not consumed. Its `data` must point at
/// `data_len` writable bytes that stay valid for the duration of the call.
///
/// # Errors
/// Returns `EINVAL` when the logical page is past the L2P table or the read
/// runs past the end of its page. `ENOMEM` when the request cannot be
/// allocated. A failed device read returns the device's negated error code.
///
/// # Panics
/// When the FTL has no backing device or the backend exposes no read operation.
pub fn read_page(pgftl: &mut PageFtl, request: &mut device_request) -> io::Result<usize> {
    read_page_impl(pgftl, request, true)
}

/// Read like [`read_page`] but do not fill the cache on a miss. A clean cached
/// copy still serves the read. The overwrite preparation and the GC copy use
/// this so a page that is about to be invalidated does not allocate a slot.
///
/// # Errors
/// Same as [`read_page`].
///
/// # Panics
/// Same as [`read_page`].
pub(crate) fn read_page_no_fill(
    pgftl: &mut PageFtl,
    request: &mut device_request,
) -> io::Result<usize> {
    read_page_impl(pgftl, request, false)
}

fn read_page_impl(
    pgftl: &mut PageFtl,
    request: &mut device_request,
    fill_cache: bool,
) -> io::Result<usize> {
    let page_size = pgftl.dev().page_size();
    let lpn = pgftl.lpn(request.sector);
    let offset = pgftl.page_offset(request.sector);

    // C reads `trans_map[lpn]` with no bound at all
    // (`ftl/page/page-read.c:71-78`), so a sector past the L2P table reads one
    // entry past its end. The port refuses it with the bound `update_map`
    // already applies, and the C ABI mirror reports the same `-EINVAL`. See
    // `crate::ftl`.
    let map_entries = pgftl.map_entries();
    if lpn >= map_entries {
        pr_err!("invalid lpn detected (lpn: {}, max: {})", lpn, map_entries);
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }

    if request.data_len > 0 && request.data.is_null() {
        pr_err!(
            "read buffer is NULL (lpn: {}, length: {})",
            lpn,
            request.data_len
        );
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }

    let paddr_word = pgftl.trans_map[lpn];
    let paddr = device_address::from(paddr_word);

    if paddr.lpn == PADDR_EMPTY {
        pr_warn!("cannot find the mapping information (lpn: {})", lpn);
        let len = request.data_len;
        // SAFETY: the request contract ties `data` to `data_len` writable
        // bytes for the duration of this call.
        if let Some(buf) = unsafe { request.buffer_mut() } {
            buf.fill(0);
        }
        return Ok(len);
    }

    if request.data_len > page_size - offset {
        pr_err!(
            "overflow the read data (offset: {}, length: {})",
            offset,
            request.data_len
        );
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }

    let data_len = request.data_len;
    if let Some(page) = pgftl.cache.get(lpn, paddr_word) {
        if data_len > 0 {
            // SAFETY: the request contract ties `data` to `data_len` writable
            // bytes for the duration of this call.
            if let Some(buf) = unsafe { request.buffer_mut() } {
                buf.copy_from_slice(&page[offset..offset + data_len]);
            }
        }
        return Ok(data_len);
    }

    request.rq_private = ptr::from_mut(pgftl).cast::<c_void>();

    // A whole-page request needs no staging buffer: the device moves whole
    // pages only, so the caller's bytes can be its target and the completion
    // callback has nothing to copy. A partial read still stages a page.
    let staged = !(offset == 0 && request.data_len == page_size && !request.data.is_null());
    let page_ptr = if staged {
        let mut page = vec![0u8; page_size];
        let page_ptr = page.as_mut_ptr();
        core::mem::forget(page);
        page_ptr
    } else {
        request.data as *mut u8
    };

    // The native API borrows the request, so a reused request can still carry
    // the previous completion. C frees it on the zero fill and success paths
    // and never sets the flag on error paths, so it can never observe a stale
    // one.
    // SAFETY: `is_finish` lives in the live request and C touches it
    // atomically.
    unsafe {
        AtomicI32::from_ptr(request.is_finish.get()).store(0, Ordering::SeqCst);
    }

    // SAFETY: the allocator takes only a flag and returns an owned request or
    // null.
    let read_rq = unsafe { crate::device::ffi_device_alloc_request(DEVICE_DEFAULT_REQUEST) };
    if read_rq.is_null() {
        pr_err!("request allocation failed");
        // SAFETY: `page_ptr` is the staging allocation or caller buffer and
        // `read_rq` is null, which the reclaim path accepts as a no-op.
        unsafe { reclaim_scratch(page_ptr, page_size, read_rq, staged) };
        return Err(io::Error::from_raw_os_error(libc::ENOMEM));
    }

    // SAFETY: `read_rq` is a non-null request owned by this function.
    unsafe {
        (*read_rq).flag = DeviceDirection::Read.into();
        (*read_rq).data = page_ptr as *mut c_void;
        (*read_rq).data_len = page_size;
        (*read_rq).paddr = paddr;
        (*read_rq).rq_private = request as *mut device_request as *mut c_void;
        (*read_rq).end_rq = Some(read_end_rq);
    }

    let dev_ptr = pgftl.dev;
    // SAFETY: `dev_ptr` is the live backing device and `read_rq` is the owned
    // request built above.
    let ret = unsafe {
        let ops = (*dev_ptr).d_op;
        let read = (*ops).read.expect("device backend has no read operation");
        read(dev_ptr, read_rq)
    };
    if ret < 0 {
        pr_err!("device read failed (ppn: {})", paddr);
        // SAFETY: the backend did not run the completion callback on failure,
        // so the staging page and request are still owned here.
        unsafe { reclaim_scratch(page_ptr, page_size, read_rq, staged) };
        return Err(io::Error::from_raw_os_error((-ret) as i32));
    }

    // C waits on the request's condition variable (`page-read.c:129-133`).
    completion::wait(&RawCompletion(request));

    if fill_cache {
        if staged {
            // SAFETY: the staging page came from `vec![0u8; page_size]` and
            // `read_end_rq` left it for this function to reclaim after the
            // successful wait.
            let page = unsafe { Vec::from_raw_parts(page_ptr, page_size, page_size) };
            pgftl.cache.insert(lpn, paddr_word, &page);
        } else {
            // SAFETY: the request contract ties `data` to `data_len` readable
            // bytes, and the device read filled the whole page.
            if let Some(page) = unsafe { request.buffer_mut() } {
                pgftl.cache.insert(lpn, paddr_word, page);
            }
        }
    } else if staged {
        // SAFETY: the staging page is still owned here after the successful
        // wait, and nothing will cache it.
        drop(unsafe { Vec::from_raw_parts(page_ptr, page_size, page_size) });
    }

    Ok(data_len)
}

/// The C-ABI entry point for [`read_page`], and the mirror of C's
/// `page_ftl_read`.
///
/// Frees the caller's request on success and on the zero-fill path, exactly
/// like C, and leaves it to the caller on the error paths.
///
/// # Safety
/// `pgftl` is `NULL` or a live page FTL with its `trans_map` and `dev`
/// initialized, and `request` is `NULL` or a live request whose `data` points
/// at `data_len` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn ffi_page_ftl_read(
    pgftl: *mut PageFtl,
    request: *mut device_request,
) -> isize {
    if pgftl.is_null() || request.is_null() {
        pr_err!("page FTL or request is NULL");
        return -(libc::EINVAL as isize);
    }

    // SAFETY: the null checks above keep `pgftl` live and the FFI contract
    // holds its mutex for this call.
    let mut lock = unsafe { PageFtlLock::acquire(pgftl) };
    match read_page(lock.get(), &mut *request) {
        Ok(len) => {
            crate::device::ffi_device_free_request(request);
            len as isize
        }
        Err(err) => -(err.raw_os_error().unwrap_or(libc::EIO) as isize),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::ramdisk;
    use crate::device::{device, DeviceModule, DeviceOperations, Request, DEVICE_PAGE_SIZE};
    use crate::ftl::page_cache::PageCache;
    use crate::ftl::page_map;
    use crate::ftl::test_support;
    use core::ffi::{c_char, c_int};
    use core::mem::MaybeUninit;

    /// A real ramdisk device plus a page FTL L2P table over it.
    struct Fixture {
        dev: *mut device,
        pgftl: Box<PageFtl>,
    }

    impl Fixture {
        fn new() -> Self {
            let mut dev: *mut device = ptr::null_mut();
            unsafe {
                assert_eq!(
                    crate::device::ffi_device_module_init(
                        DeviceModule::Ramdisk as u64,
                        &mut dev,
                        0
                    ),
                    0
                );
                let open = (*(*dev).d_op).open.expect("ramdisk vtable has open");
                assert_eq!(open(dev, ptr::null(), libc::O_CREAT | libc::O_RDWR), 0);
            }

            let entries = unsafe { (*dev).total_pages() + 1 };
            let mut pgftl = Box::new(PageFtl::new());
            pgftl.dev = dev;
            pgftl.trans_map = vec![PADDR_EMPTY; entries];

            Fixture { dev, pgftl }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            unsafe {
                assert_eq!(ramdisk::ffi_ramdisk_close(self.dev), 0);
                assert_eq!(crate::device::ffi_device_module_exit(self.dev), 0);
            }
        }
    }

    /// A backend whose every operation fails, so the read path's device error
    /// branch can be exercised without a broken ramdisk.
    struct FailingRead;

    impl DeviceOperations for FailingRead {
        unsafe fn open(&self, _dev: *mut device, _name: *const c_char, _flags: c_int) -> c_int {
            0
        }

        unsafe fn write(&self, _dev: *mut device, _request: *mut device_request) -> isize {
            -(libc::EIO as isize)
        }

        unsafe fn read(&self, _dev: *mut device, _request: *mut device_request) -> isize {
            -(libc::EIO as isize)
        }

        unsafe fn erase(&self, _dev: *mut device, _request: *mut device_request) -> c_int {
            -libc::EIO
        }

        unsafe fn close(&self, _dev: *mut device) -> c_int {
            0
        }
    }

    /// A position dependent byte, so a copy from the wrong page or the wrong
    /// in-page offset cannot pass.
    fn pattern_byte(lpn: usize, offset: usize) -> u8 {
        ((lpn as u32).wrapping_mul(31).wrapping_add(offset as u32) & 0xff) as u8
    }

    /// The byte expected at absolute device byte `sector`.
    fn expected_byte(sector: usize) -> u8 {
        pattern_byte(sector / DEVICE_PAGE_SIZE, sector % DEVICE_PAGE_SIZE)
    }

    /// Program logical page `lpn` through the device layer, then record its
    /// physical page in the L2P table through `page_map`.
    fn program(f: &mut Fixture, lpn: usize) {
        unsafe {
            let ppn = 1024 + lpn as u32;
            let mut page: Vec<u8> = (0..DEVICE_PAGE_SIZE)
                .map(|offset| pattern_byte(lpn, offset))
                .collect();
            let mut request = Request::new().expect("allocate a request");
            request.paddr = device_address::from(ppn);
            request.data_len = DEVICE_PAGE_SIZE;
            request.flag = DeviceDirection::Write.into();
            request.data = page.as_mut_ptr() as *mut c_void;
            request.end_rq = None;
            let write = (*(*f.dev).d_op).write.expect("ramdisk vtable has write");
            assert_eq!(write(f.dev, request.as_ptr()), DEVICE_PAGE_SIZE as isize);
            page_map::update_map(&mut f.pgftl, lpn * DEVICE_PAGE_SIZE, ppn).unwrap();
        }
    }

    /// Read `buf.len()` bytes at absolute byte `sector` through [`read_page`].
    fn read_at(f: &mut Fixture, sector: usize, buf: &mut [u8]) -> io::Result<usize> {
        let mut request = Request::new().expect("allocate a request");
        request.flag = DeviceDirection::Read.into();
        request.sector = sector;
        request.data_len = buf.len();
        request.data = buf.as_mut_ptr() as *mut c_void;
        request.end_rq = None;
        read_page(&mut f.pgftl, &mut request)
    }

    /// Assert `buf` holds exactly `page[offset..offset + len]` for the page
    /// holding absolute byte `sector`.
    fn assert_pattern(buf: &[u8], sector: usize) {
        for (index, byte) in buf.iter().enumerate() {
            assert_eq!(
                *byte,
                expected_byte(sector + index),
                "byte {index} of a read at sector {sector}"
            );
        }
    }

    #[test]
    fn unmapped_read_returns_zeros() {
        let mut f = Fixture::new();
        let mut buf = vec![0xffu8; 32];
        let n = read_at(&mut f, 5, &mut buf).unwrap();
        assert_eq!(n, 32);
        assert!(buf.iter().all(|byte| *byte == 0));
    }

    #[test]
    fn read_returns_programmed_data() {
        let mut f = Fixture::new();
        program(&mut f, 0);

        let mut whole = vec![0u8; 64];
        let n = read_at(&mut f, 0, &mut whole).unwrap();
        assert_eq!(n, 64);
        assert_pattern(&whole, 0);

        // A read that starts mid page copies the matching subrange.
        program(&mut f, 1);
        let start = DEVICE_PAGE_SIZE + 100;
        let mut mid = vec![0u8; 8];
        let n = read_at(&mut f, start, &mut mid).unwrap();
        assert_eq!(n, 8);
        assert_pattern(&mid, start);
    }

    #[test]
    fn read_starts_mid_page_and_ends_at_boundary() {
        let mut f = Fixture::new();
        program(&mut f, 0);

        // Starts four bytes before the end of page 0 and ends exactly on the
        // page boundary.
        let start = DEVICE_PAGE_SIZE - 4;
        let mut tail = vec![0u8; 4];
        let n = read_at(&mut f, start, &mut tail).unwrap();
        assert_eq!(n, 4);
        assert_pattern(&tail, start);

        // A whole page read from a page-aligned sector.
        let mut whole = vec![0u8; DEVICE_PAGE_SIZE];
        let n = read_at(&mut f, 0, &mut whole).unwrap();
        assert_eq!(n, DEVICE_PAGE_SIZE);
        assert_pattern(&whole, 0);
    }

    #[test]
    fn read_past_the_page_is_rejected() {
        let mut f = Fixture::new();
        program(&mut f, 0);

        let mut buf = vec![0u8; 8];
        let err = read_at(&mut f, DEVICE_PAGE_SIZE - 4, &mut buf).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
    }

    #[test]
    fn read_past_the_l2p_table_is_rejected() {
        let mut f = Fixture::new();
        let entries = f.pgftl.map_entries();
        assert!(entries > 1, "the fixture needs at least one table slot");

        // The last valid table slot is `entries - 1`. The first slot past the
        // table, `entries`, and anything beyond it must fail before `trans_map`
        // is read. C has no bound here at all.
        let mut buf = vec![0u8; 8];
        for lpn in [entries, entries + 1] {
            let err = read_at(&mut f, lpn * DEVICE_PAGE_SIZE, &mut buf).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
        }

        // The last in bounds slot is the unused terminator, so it reads zeros
        // like every unmapped page.
        let n = read_at(&mut f, (entries - 1) * DEVICE_PAGE_SIZE, &mut buf).unwrap();
        assert_eq!(n, 8);
        assert!(buf.iter().all(|byte| *byte == 0));
    }

    #[test]
    fn ffi_read_matches_c_contract() {
        unsafe {
            let mut f = Fixture::new();

            assert_eq!(
                ffi_page_ftl_read(ptr::null_mut(), ptr::null_mut()),
                -(libc::EINVAL as isize)
            );
            assert_eq!(
                ffi_page_ftl_read(f.pgftl.as_mut() as *mut PageFtl, ptr::null_mut()),
                -(libc::EINVAL as isize)
            );

            // An unmapped LPN zero fills and frees the request, like C.
            let mut buf = vec![0xffu8; 16];
            let request = crate::device::ffi_device_alloc_request(DEVICE_DEFAULT_REQUEST);
            assert!(!request.is_null());
            (*request).flag = DeviceDirection::Read.into();
            (*request).sector = 0;
            (*request).data_len = buf.len();
            (*request).data = buf.as_mut_ptr() as *mut c_void;

            assert_eq!(ffi_page_ftl_read(f.pgftl.as_mut(), request), 16);
            assert!(buf.iter().all(|byte| *byte == 0));
            // `request` was freed by `ffi_page_ftl_read`, so it is not touched.
        }
    }

    #[test]
    fn ffi_mapped_read_returns_data_and_frees_the_request() {
        unsafe {
            let mut f = Fixture::new();
            program(&mut f, 0);

            let sector = 100;
            let mut buf = vec![0u8; 24];
            let request = crate::device::ffi_device_alloc_request(DEVICE_DEFAULT_REQUEST);
            assert!(!request.is_null());
            (*request).flag = DeviceDirection::Read.into();
            (*request).sector = sector;
            (*request).data_len = buf.len();
            (*request).data = buf.as_mut_ptr() as *mut c_void;

            // C frees the caller's request once on the success path
            // (`ftl/page/page-read.c:135`), so the wrapper owns it from here.
            assert_eq!(ffi_page_ftl_read(f.pgftl.as_mut(), request), 24);
            assert_pattern(&buf, sector);
            // `request` is not freed a second time, so the process stays
            // consistent.
            let probe = crate::device::ffi_device_alloc_request(DEVICE_DEFAULT_REQUEST);
            assert!(!probe.is_null());
            crate::device::ffi_device_free_request(probe);
        }
    }

    #[test]
    fn device_read_failure_releases_the_scratch_and_internal_request() {
        unsafe {
            let mut dev = Box::new(MaybeUninit::<device>::zeroed().assume_init());
            dev.info.package.block.page.size = DEVICE_PAGE_SIZE;
            dev.install_backend(FailingRead);

            let mut pgftl = Box::new(PageFtl::new());
            pgftl.dev = &mut *dev;
            pgftl.trans_map = vec![7u32];

            let mut buf = vec![0u8; 16];
            let mut request = Request::new().expect("allocate a request");
            request.flag = DeviceDirection::Read.into();
            request.sector = 0;
            request.data_len = buf.len();
            request.data = buf.as_mut_ptr() as *mut c_void;
            request.end_rq = None;

            let err = read_page(&mut pgftl, &mut request).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::EIO));

            // A whole-page read has no scratch page to reclaim, and the
            // caller's buffer must survive the failure.
            let mut whole = vec![0u8; DEVICE_PAGE_SIZE];
            let mut request = Request::new().expect("allocate a request");
            request.flag = DeviceDirection::Read.into();
            request.sector = 0;
            request.data_len = whole.len();
            request.data = whole.as_mut_ptr() as *mut c_void;
            request.end_rq = None;

            let err = read_page(&mut pgftl, &mut request).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::EIO));
            assert!(whole.iter().all(|byte| *byte == 0));

            // The scratch page and internal read request are reclaimed at the
            // single `reclaim_scratch` site before the error returns, so the
            // allocator and request pool stay usable.
            let probe = Request::new().expect("allocator still healthy");
            drop(probe);

            (*pgftl.dev).uninstall_backend::<FailingRead>();
        }
    }

    #[test]
    fn read_miss_fills_the_cache_and_hit_skips_the_device() {
        let mut f = test_support::Fixture::new(1, 8);
        f.pgftl.cache = PageCache::try_new(4, DEVICE_PAGE_SIZE).expect("allocate the test cache");

        let mut data: Vec<u8> = (0..DEVICE_PAGE_SIZE)
            .map(|offset| (offset as u8) ^ 0x5a)
            .collect();
        test_support::write_at(&mut f, 0, &mut data).unwrap();
        assert!(f.pgftl.cache.is_empty(), "a write does not fill the cache");

        let mut whole = vec![0u8; DEVICE_PAGE_SIZE];
        assert_eq!(
            test_support::read_at(&mut f, 0, &mut whole).unwrap(),
            DEVICE_PAGE_SIZE
        );
        assert_eq!(whole, data);
        assert_eq!(f.pgftl.cache.len(), 1);

        // A subrange at another offset is served from the cached page even
        // while every device read fails.
        unsafe {
            f.with_failing_read(|f| {
                let mut part = vec![0u8; 32];
                assert_eq!(test_support::read_at(f, 4096 + 7, &mut part).unwrap(), 32);
                assert_eq!(&part[..], &data[4103..4135]);
            });
        }
        assert_eq!(f.pgftl.cache.len(), 1);
    }

    #[test]
    fn partial_read_miss_caches_the_staged_page() {
        let mut f = test_support::Fixture::new(1, 8);
        f.pgftl.cache = PageCache::try_new(4, DEVICE_PAGE_SIZE).expect("allocate the test cache");
        let data: Vec<u8> = (0..DEVICE_PAGE_SIZE)
            .map(|offset| (offset as u8).wrapping_mul(7))
            .collect();
        let mut copy = data.clone();
        test_support::write_at(&mut f, 0, &mut copy).unwrap();

        let mut part = vec![0u8; 64];
        assert_eq!(test_support::read_at(&mut f, 100, &mut part).unwrap(), 64);
        assert_eq!(&part[..], &data[100..164]);
        assert_eq!(f.pgftl.cache.len(), 1);

        unsafe {
            f.with_failing_read(|f| {
                let mut other = vec![0u8; 16];
                assert_eq!(test_support::read_at(f, 4096 + 32, &mut other).unwrap(), 16);
                assert_eq!(&other[..], &data[4128..4144]);
            });
        }
    }

    #[test]
    fn unmapped_reads_do_not_fill_the_cache() {
        let mut f = test_support::Fixture::new(1, 8);
        f.pgftl.cache = PageCache::try_new(4, DEVICE_PAGE_SIZE).expect("allocate the test cache");
        let mut buf = vec![0xffu8; 16];
        test_support::read_at(&mut f, 0, &mut buf).unwrap();
        assert!(buf.iter().all(|byte| *byte == 0));
        assert!(f.pgftl.cache.is_empty());
    }

    #[test]
    fn cached_page_still_rejects_an_overflowing_read() {
        let mut f = test_support::Fixture::new(1, 8);
        f.pgftl.cache = PageCache::try_new(4, DEVICE_PAGE_SIZE).expect("allocate the test cache");
        let mut data = vec![1u8; DEVICE_PAGE_SIZE];
        test_support::write_at(&mut f, 0, &mut data).unwrap();
        let mut whole = vec![0u8; DEVICE_PAGE_SIZE];
        test_support::read_at(&mut f, 0, &mut whole).unwrap();
        assert_eq!(f.pgftl.cache.len(), 1);

        let mut buf = vec![0u8; 8];
        let err = test_support::read_at(&mut f, DEVICE_PAGE_SIZE - 4, &mut buf).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
    }

    #[test]
    fn mapped_read_rejects_a_wrapping_length() {
        let mut f = test_support::Fixture::new(1, 8);
        f.pgftl.cache = PageCache::try_new(4, DEVICE_PAGE_SIZE).expect("allocate the test cache");
        let mut data = vec![0x7au8; DEVICE_PAGE_SIZE];
        test_support::write_at(&mut f, 0, &mut data).unwrap();

        let mut scratch = [0u8; 1];
        let mut request = Request::new().expect("allocate a request");
        request.flag = DeviceDirection::Read.into();
        request.sector = 0;
        request.data_len = usize::MAX;
        request.data = scratch.as_mut_ptr() as *mut core::ffi::c_void;
        request.end_rq = None;
        let err = read_page(&mut f.pgftl, &mut request).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
    }

    #[test]
    fn write_invalidates_the_cached_page() {
        let mut f = test_support::Fixture::new(2, 8);
        f.pgftl.cache = PageCache::try_new(4, DEVICE_PAGE_SIZE).expect("allocate the test cache");
        let mut first = vec![0x11u8; DEVICE_PAGE_SIZE];
        test_support::write_at(&mut f, 0, &mut first).unwrap();
        let mut whole = vec![0u8; DEVICE_PAGE_SIZE];
        test_support::read_at(&mut f, 0, &mut whole).unwrap();
        assert_eq!(f.pgftl.cache.len(), 1);

        let mut second = vec![0x22u8; DEVICE_PAGE_SIZE];
        test_support::write_at(&mut f, 0, &mut second).unwrap();
        assert!(f.pgftl.cache.is_empty());
        test_support::read_at(&mut f, 0, &mut whole).unwrap();
        assert_eq!(whole, second);
        assert_eq!(f.pgftl.cache.len(), 1);

        let mut patch = [0x33u8; 64];
        test_support::write_at(&mut f, 100, &mut patch).unwrap();
        assert!(f.pgftl.cache.is_empty());
        test_support::read_at(&mut f, 0, &mut whole).unwrap();
        assert_eq!(&whole[100..164], &patch[..]);
        assert_eq!(&whole[..100], &second[..100]);
        assert_eq!(&whole[164..], &second[164..]);
    }

    #[test]
    fn partial_write_does_not_fill_the_cache() {
        let mut f = test_support::Fixture::new(1, 8);
        f.pgftl.cache = PageCache::try_new(4, DEVICE_PAGE_SIZE).expect("allocate the test cache");
        let mut data = vec![0x44u8; DEVICE_PAGE_SIZE];
        test_support::write_at(&mut f, 0, &mut data).unwrap();
        assert!(f.pgftl.cache.is_empty());

        let mut patch = [0x55u8; 32];
        test_support::write_at(&mut f, 64, &mut patch).unwrap();
        assert!(
            f.pgftl.cache.is_empty(),
            "overwrite preparation does not cache"
        );
    }
}
