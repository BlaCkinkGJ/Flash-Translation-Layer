//! Page FTL read path, ported from `ftl/page/page-read.c`.
//!
//! [`read_page`] mirrors C's `page_ftl_read`; the adapter's completion wait
//! replaces C's static `page_ftl_read_end_rq` callback. The C-ABI entry point
//! is [`ffi_page_ftl_read`].
//!
//! The flow matches C's: resolve the logical page and in-page offset, look the
//! physical address up in the L2P table, serve an unmapped page with zeros and
//! reject a read running past the page. A mapped read reads the whole page
//! through `DeviceHandle` into the caller's buffer, or into a scratch buffer
//! for a partial page and then copies the requested subrange out.
//!
//! Deviations from C are in the [`crate::ftl`] module docs.

use std::io;

use crate::device::{device_address, device_request, page_request_from_raw, PADDR_EMPTY};
use crate::ftl::{PageFtl, PageFtlLock, PageRequest};
use crate::{pr_err, pr_warn};

/// Read `request.data_len` bytes at `request.sector`, C's `page_ftl_read`.
///
/// An unmapped logical page is served by zero filling the payload, as C does
/// at `ftl/page/page-read.c:80-86`.
///
/// A request covering the whole page lets the device fill the caller's buffer
/// directly, so no staging page is allocated and nothing is copied afterwards.
///
/// # Errors
/// Returns `EINVAL` when the logical page is past the L2P table or the read
/// runs past the end of its page. `ENOMEM` when the internal request cannot be
/// allocated. A failed device read returns its negated error code.
///
/// # Panics
/// When the FTL has no backing device or the backend exposes no read operation.
pub fn read_page(pgftl: &mut PageFtl, request: &mut PageRequest) -> io::Result<usize> {
    let page_size = pgftl.dev().page_size();
    let lpn = pgftl.lpn(request.sector());
    let offset = pgftl.page_offset(request.sector());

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

    let paddr = device_address::from(pgftl.trans_map[lpn]);

    if paddr.lpn == PADDR_EMPTY {
        pr_warn!("cannot find the mapping information (lpn: {})", lpn);
        let len = request.data_len();
        if let Some(buf) = request.data_mut() {
            buf.fill(0);
        }
        return Ok(len);
    }

    if offset + request.data_len() > page_size {
        pr_err!(
            "overflow the read data (offset: {}, length: {})",
            offset,
            request.data_len()
        );
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }

    let data_len = request.data_len();
    let whole_page = offset == 0 && data_len == page_size && request.has_data();
    let result = if whole_page {
        let buffer = request.data_mut().expect("whole page has a payload");
        pgftl.dev().read_page(paddr, buffer)
    } else {
        // A partial read stages the whole physical page, then copies the
        // requested subrange into the caller's payload.
        let mut scratch = vec![0u8; page_size];
        pgftl.dev().read_page(paddr, &mut scratch).map(|()| {
            if data_len > 0 {
                if let Some(dst) = request.data_mut() {
                    dst.copy_from_slice(&scratch[offset..offset + data_len]);
                }
            }
        })
    };
    if let Err(err) = result {
        pr_err!("device read failed (ppn: {})", paddr);
        return Err(err);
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
/// `pgftl` is `NULL` or a live page FTL with its `trans_map` and device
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

    let mut page_request = page_request_from_raw(request);
    // SAFETY: the null checks above keep `pgftl` live and the FFI contract
    // holds its mutex for this call.
    let mut lock = unsafe { PageFtlLock::acquire(pgftl) };
    match read_page(lock.get(), &mut page_request) {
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
    use crate::device::{
        device, DeviceBackend, DeviceDirection, DeviceHandle, DeviceModule, DeviceMut, DeviceRef,
        Request, RequestToken, DEVICE_DEFAULT_REQUEST, DEVICE_PAGE_SIZE,
    };
    use crate::ftl::page_map;
    use core::ffi::{c_int, c_void};
    use core::mem::MaybeUninit;
    use core::ptr;
    use std::ffi::CStr;

    /// A real ramdisk device plus a page FTL L2P table over it.
    struct Fixture {
        pgftl: Box<PageFtl>,
    }

    impl Fixture {
        fn new() -> Self {
            let mut dev =
                DeviceHandle::init_module(DeviceModule::Ramdisk as u64, 0).expect("module init");
            assert_eq!(
                dev.open(None, libc::O_CREAT | libc::O_RDWR),
                Ok(()),
                "ramdisk open"
            );
            let entries = dev.total_pages() + 1;
            let mut pgftl = Box::new(PageFtl::new());
            pgftl.install_device(dev);
            pgftl.trans_map = vec![PADDR_EMPTY; entries];

            Fixture { pgftl }
        }
    }

    /// A backend whose every operation fails, so the read path's device error
    /// branch can be exercised without a broken ramdisk.
    struct FailingRead;

    impl DeviceBackend for FailingRead {
        fn open(&self, _dev: &mut DeviceMut<'_>, _name: Option<&CStr>, _flags: c_int) -> c_int {
            0
        }

        fn write(&self, _dev: &DeviceRef<'_>, _request: RequestToken) -> isize {
            -(libc::EIO as isize)
        }

        fn read(&self, _dev: &DeviceRef<'_>, _request: RequestToken) -> isize {
            -(libc::EIO as isize)
        }

        fn erase(&self, _dev: &DeviceRef<'_>, _request: RequestToken) -> c_int {
            -libc::EIO
        }

        fn close(&self, _dev: &mut DeviceMut<'_>) -> c_int {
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
        let ppn = 1024 + lpn as u32;
        let page: Vec<u8> = (0..DEVICE_PAGE_SIZE)
            .map(|offset| pattern_byte(lpn, offset))
            .collect();
        f.pgftl
            .dev()
            .write_page(device_address::from(ppn), &page)
            .expect("program physical page");
        page_map::update_map(&mut f.pgftl, lpn * DEVICE_PAGE_SIZE, ppn).unwrap();
    }

    /// Read `buf.len()` bytes at absolute byte `sector` through [`read_page`].
    fn read_at(f: &mut Fixture, sector: usize, buf: &mut [u8]) -> io::Result<usize> {
        let mut request = PageRequest::new(DeviceDirection::Read, sector, buf);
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
        // SAFETY: every field of `device` accepts an all-zero bit pattern.
        let mut dev = Box::new(unsafe { MaybeUninit::<device>::zeroed().assume_init() });
        dev.info.package.block.page.size = DEVICE_PAGE_SIZE;
        let mut handle = DeviceHandle::adopt_unmanaged(dev);
        handle.install_backend(FailingRead);

        let mut pgftl = Box::new(PageFtl::new());
        pgftl.install_device(handle);
        pgftl.trans_map = vec![7u32];

        let mut buf = vec![0u8; 16];
        let mut request = PageRequest::new(DeviceDirection::Read, 0, &mut buf);
        let err = read_page(&mut pgftl, &mut request).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));

        // A whole-page read has no scratch page to reclaim, and the caller's
        // buffer must survive the failure.
        let mut whole = vec![0u8; DEVICE_PAGE_SIZE];
        let mut request = PageRequest::new(DeviceDirection::Read, 0, &mut whole);
        let err = read_page(&mut pgftl, &mut request).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
        assert!(whole.iter().all(|byte| *byte == 0));

        // The scratch page and internal read request are reclaimed on the
        // error path, so the allocator and request pool stay usable.
        let probe = Request::new().expect("allocator still healthy");
        drop(probe);

        pgftl.dev_mut().uninstall_backend::<FailingRead>();
    }
}
