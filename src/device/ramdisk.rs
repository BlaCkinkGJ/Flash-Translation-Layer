//! Ramdisk backend ported from `device/ramdisk/ramdisk.c` + `include/ramdisk.h`.
//!
//! [`Ramdisk`] is an in-memory flash store: a page is written at most once
//! between erases, and an erase zeroes a whole segment. This is the default
//! backend and the one the C tests exercise. `ramdisk.c` is gone (Task 16a),
//! so `DeviceBackend` holds the logic and the adapter's native init installs
//! it through the shared machinery in [`crate::device`].
//!
//! Deliberate deviations from the deleted C original:
//!
//! - C's `struct ramdisk` is not mirrored: `buffer` and `is_used` become owning
//!   `Vec`s, `size` is `buffer.len()`, and `o_flags` (dead in C) is dropped.
//! - The `is_used` bitmap is sized `total_pages.div_ceil(64)`. C's
//!   `BITS_TO_UINT64_ALIGN` over-allocates by one `u64` no accessor reaches.
//! - `open` cannot fail with `-ENOMEM` on the page buffer (`vec!` aborts). The
//!   `badseg_bitmap` `calloc` keeps its `-ENOMEM` path because C still reads
//!   that pointer (`ftl/page/page-map.c`).
//! - Re-opening releases the previous buffers instead of leaking them, as C
//!   does when it overwrites `ramdisk->buffer` and `dev->badseg_bitmap`.
//! - `ffi_ramdisk_close` dispatches through `dev->d_op` instead of
//!   reinterpreting `dev->d_private`, which is wrong for a device C built
//!   itself, it also accepts `NULL` (`-EINVAL`) where C dereferences it.
//! - The operation-level mirrors are not exported: `shim_*` is the vtable entry
//!   and [`Ramdisk`] the implementation, so an installed mirror would recurse
//!   through `d_op`. Callers reach them through `dev->d_op` (Issue #80).
//! - `read` drops C's `pr_debug` that dereferences `request->rq_private` just
//!   to print a mutex address.
//! - A `paddr.lpn` or block past the store panics on the `Vec` bounds checks.
//!   C reads or writes past the buffer, and the panic aborts across the
//!   `extern "C"` shim.
//! - C's ramdisk has no locking and neither does this port: the caller must not
//!   issue overlapping requests. The `unsafe impl Sync` records that contract.

use core::ffi::{c_int, c_uint};
use std::cell::UnsafeCell;
use std::ffi::CStr;

use crate::bits;
use crate::device::{
    device, device_address, DeviceBackend, DeviceDirection, DeviceMut, DeviceRef, Geometry,
    RequestToken, DEVICE_NR_BUS_BITS, DEVICE_NR_CHIPS_BITS, DEVICE_NR_PAGES_BITS, DEVICE_PAGE_SIZE,
    PADDR_EMPTY,
};
use crate::{pr_err, pr_info};

/// C's `package->nr_blocks = 64`, the "make 4GiB disk" comment in
/// `ramdisk_open`. With the default geometry it is a 1GiB disk.
const RAMDISK_NR_BLOCKS: usize = 64;

/// In-memory flash store, the Rust form of C's `struct ramdisk`.
///
/// The buffers are `UnsafeCell` because the backend trait hands out `&self`
/// and the state mutates in place. No lock, matching C.
pub struct Ramdisk {
    buffer: UnsafeCell<Vec<u8>>,
    is_used: UnsafeCell<Vec<u64>>,
}

// The backend trait methods take `&self` and use `UnsafeCell` for the two
// buffers. The device layer serializes requests on the backend, as C's
// contract does, so the marker records that caller contract.
// SAFETY: the device layer serializes requests and no lock is inside Ramdisk.
unsafe impl Sync for Ramdisk {}

impl Ramdisk {
    /// The backing store of `total_size` bytes, empty until `open`.
    fn new() -> Self {
        Self {
            buffer: UnsafeCell::new(Vec::new()),
            is_used: UnsafeCell::new(Vec::new()),
        }
    }
}

impl DeviceBackend for Ramdisk {
    fn open(&self, dev: &mut DeviceMut<'_>, _name: Option<&CStr>, _flags: c_int) -> c_int {
        dev.set_geometry(Geometry {
            nr_bus: 1usize << DEVICE_NR_BUS_BITS,
            nr_chips: 1usize << DEVICE_NR_CHIPS_BITS,
            nr_blocks: RAMDISK_NR_BLOCKS,
            pages_per_block: 1usize << DEVICE_NR_PAGES_BITS,
            page_size: DEVICE_PAGE_SIZE,
        });

        let size = dev.total_size();
        let total_pages = size / DEVICE_PAGE_SIZE;
        let buffer = vec![0u8; size];
        let is_used = vec![0u64; total_pages.div_ceil(bits::BITS_PER_UINT64)];

        if !dev.allocate_badseg_bitmap() {
            pr_err!("memory allocation failed");
            return -libc::ENOMEM;
        }

        // SAFETY: the backend call owns `&self` exclusively through the device
        // layer's request serialization contract.
        unsafe {
            *self.buffer.get() = buffer;
            *self.is_used.get() = is_used;
        }

        pr_info!("ramdisk generated (size: {} bytes)", size);
        0
    }

    fn write(&self, dev: &DeviceRef<'_>, request: RequestToken) -> isize {
        if request.data_is_null() {
            pr_err!("you do not pass the data pointer to NULL");
            return -(libc::ENODATA as isize);
        }
        if request.direction() != Some(DeviceDirection::Write) {
            pr_err!(
                "request type is not matched (expected: {}, current: {})",
                DeviceDirection::Write as c_uint,
                request.flag()
            );
            return -(libc::EINVAL as isize);
        }
        if request.paddr().lpn == PADDR_EMPTY {
            pr_err!("physical address is not specified...");
            return -(libc::EINVAL as isize);
        }
        let page_size = dev.page_size();
        let data_len = request.data_len();
        if data_len != page_size {
            pr_err!(
                "data write size is must be {} (current: {})",
                page_size,
                data_len
            );
            return -(libc::EINVAL as isize);
        }

        let lpn = request.paddr().lpn as usize;
        // SAFETY: the device layer serializes calls and the two cells are
        // distinct fields.
        let (is_used, buffer) = unsafe {
            let is_used = &mut *self.is_used.get();
            let buffer = &mut *self.buffer.get();
            (is_used, buffer)
        };
        if bits::get_bit(is_used, lpn as u64) {
            pr_err!("you overwrite the already written page");
            return -(libc::EINVAL as isize);
        }
        bits::set_bit(is_used, lpn as u64);

        let start = lpn * page_size;
        let src = request.data().expect("data pointer checked above");
        buffer[start..start + data_len].copy_from_slice(src);

        request.complete();
        data_len as isize
    }

    fn read(&self, dev: &DeviceRef<'_>, mut request: RequestToken) -> isize {
        if request.data_is_null() {
            pr_err!("you do not pass the data pointer to NULL");
            return -(libc::ENODATA as isize);
        }
        if request.direction() != Some(DeviceDirection::Read) {
            pr_err!(
                "request type is not matched (expected: {}, current: {})",
                DeviceDirection::Read as c_uint,
                request.flag()
            );
            return -(libc::EINVAL as isize);
        }
        let page_size = dev.page_size();
        let data_len = request.data_len();
        if data_len != page_size {
            pr_err!(
                "data read size is must be {} (current: {})",
                page_size,
                data_len
            );
            return -(libc::EINVAL as isize);
        }
        if request.paddr().lpn == PADDR_EMPTY {
            pr_err!("physical address is not specified...");
            return -(libc::EINVAL as isize);
        }

        let lpn = request.paddr().lpn as usize;
        let start = lpn * page_size;
        // SAFETY: the device layer serializes calls on the backend.
        let buffer = unsafe { &*self.buffer.get() };
        let dst = request.data_mut().expect("data pointer checked above");
        dst.copy_from_slice(&buffer[start..start + data_len]);

        request.complete();
        data_len as isize
    }

    fn erase(&self, dev: &DeviceRef<'_>, request: RequestToken) -> c_int {
        if request.direction() != Some(DeviceDirection::Erase) {
            pr_err!(
                "request type is not matched (expected: {}, current: {})",
                DeviceDirection::Erase as c_uint,
                request.flag()
            );
            return -libc::EINVAL;
        }

        // C reads `request->paddr.format.block` through a uint16_t.
        let segnum = request.paddr().block() & 0xffff;
        let page_size = dev.page_size();
        let nr_pages = dev.pages_per_segment();
        let start_lpn = device_address::new(0, 0, segnum, 0).lpn;

        // SAFETY: the device layer serializes calls and the two cells are
        // distinct fields.
        let (is_used, buffer) = unsafe {
            let is_used = &mut *self.is_used.get();
            let buffer = &mut *self.buffer.get();
            (is_used, buffer)
        };
        for lpn in start_lpn..start_lpn + nr_pages as u32 {
            let start = lpn as usize * page_size;
            buffer[start..start + page_size].fill(0);
            bits::reset_bit(is_used, lpn as u64);
        }

        request.complete();
        0
    }

    fn close(&self, dev: &mut DeviceMut<'_>) -> c_int {
        dev.release_badseg_bitmap();
        // SAFETY: the device layer serializes calls on the backend.
        unsafe {
            *self.buffer.get() = Vec::new();
            *self.is_used.get() = Vec::new();
        }
        0
    }
}

/// Native backend init, used by the device module table.
pub(crate) fn init_backend(dev: &mut DeviceMut<'_>, flags: u64) -> c_int {
    let _ = flags;
    dev.install_backend(Ramdisk::new());
    dev.set_submodule_exit(Some(ffi_ramdisk_device_exit));
    0
}

/// Close the ramdisk, mirroring C's `ramdisk_close`.
///
/// # Safety
/// `dev` is `NULL` or a live device.
#[no_mangle]
pub unsafe extern "C" fn ffi_ramdisk_close(dev: *mut device) -> c_int {
    if dev.is_null() {
        return -libc::EINVAL;
    }
    match (*dev).d_op.as_ref().and_then(|ops| ops.close) {
        Some(close) => close(dev),
        None => -libc::ENODEV,
    }
}

/// Initialize the ramdisk as the device backend, mirroring C's
/// `ramdisk_device_init`. C init only installs the backend and vtable. It
/// does not open the disk, and neither does this.
///
/// # Safety
/// `dev` is `NULL` or a live device with no backend installed yet.
#[no_mangle]
pub unsafe extern "C" fn ffi_ramdisk_device_init(dev: *mut device, flags: u64) -> c_int {
    if dev.is_null() {
        return -libc::EINVAL;
    }
    // SAFETY: `dev` is a live device with no backend installed yet.
    let mut board = DeviceMut::from_raw(dev);
    init_backend(&mut board, flags)
}

/// Deallocate the ramdisk backend, mirroring C's `ramdisk_device_exit`.
///
/// # Safety
/// `dev` is `NULL` or a device whose backend is a [`Ramdisk`] from
/// [`ffi_ramdisk_device_init`].
#[no_mangle]
pub unsafe extern "C" fn ffi_ramdisk_device_exit(dev: *mut device) -> c_int {
    if dev.is_null() {
        return 0;
    }
    // SAFETY: `dev` is a live device from the device module.
    let mut board = DeviceMut::from_raw(dev);
    if !board.has_backend() {
        return 0;
    }
    let _ = ffi_ramdisk_close(dev);
    board.uninstall_backend::<Ramdisk>();
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::{device_request, DeviceModule, Request};
    use core::ffi::c_void;
    use core::ptr;
    use core::sync::atomic::{AtomicUsize, Ordering};

    fn init_device() -> *mut device {
        let mut dev: *mut device = ptr::null_mut();
        let ret = unsafe {
            crate::device::ffi_device_module_init(DeviceModule::Ramdisk as u64, &mut dev, 0)
        };
        assert_eq!(ret, 0, "ramdisk module init");
        assert!(!dev.is_null());
        dev
    }

    fn zeroed_device() -> device {
        unsafe { core::mem::MaybeUninit::<device>::zeroed().assume_init() }
    }

    unsafe fn open(dev: *mut device) {
        let open = (*(*dev).d_op).open.expect("ramdisk vtable has open");
        assert_eq!(open(dev, ptr::null(), libc::O_CREAT | libc::O_RDWR), 0);
    }

    /// Drive the write operation the way C does, through `dev->d_op`.
    unsafe fn dev_write(dev: *mut device, request: *mut device_request) -> isize {
        ((*(*dev).d_op).write.expect("ramdisk vtable has write"))(dev, request)
    }

    /// Drive the read operation through `dev->d_op`.
    unsafe fn dev_read(dev: *mut device, request: *mut device_request) -> isize {
        ((*(*dev).d_op).read.expect("ramdisk vtable has read"))(dev, request)
    }

    /// Drive the erase operation through `dev->d_op`.
    unsafe fn dev_erase(dev: *mut device, request: *mut device_request) -> c_int {
        ((*(*dev).d_op).erase.expect("ramdisk vtable has erase"))(dev, request)
    }

    /// Write `lpn` with the page number stamped into its first four bytes.
    unsafe fn write_page(
        dev: *mut device,
        request: &mut Request,
        page: &mut [u8],
        lpn: u32,
    ) -> isize {
        page[..4].copy_from_slice(&lpn.to_ne_bytes());
        request.paddr = device_address::from(lpn);
        request.data_len = page.len();
        request.flag = DeviceDirection::Write.into();
        request.data = page.as_mut_ptr() as *mut c_void;
        request.end_rq = None;
        dev_write(dev, request.as_ptr())
    }

    unsafe fn read_page(
        dev: *mut device,
        request: &mut Request,
        page: &mut [u8],
        lpn: u32,
    ) -> isize {
        request.paddr = device_address::from(lpn);
        request.data_len = page.len();
        request.flag = DeviceDirection::Read.into();
        request.data = page.as_mut_ptr() as *mut c_void;
        request.end_rq = None;
        dev_read(dev, request.as_ptr())
    }

    #[test]
    fn init_open_close_round_trip() {
        unsafe {
            let dev = init_device();
            assert!(!(*dev).d_op.is_null());
            open(dev);

            // The geometry from `ftl.yaml`'s ramdisk section, with the
            // backend's own 64 segments.
            assert_eq!((*dev).page_size(), DEVICE_PAGE_SIZE);
            assert_eq!((*dev).nr_segments(), RAMDISK_NR_BLOCKS);
            assert_eq!(
                (*dev).pages_per_segment(),
                1 << (DEVICE_NR_BUS_BITS + DEVICE_NR_CHIPS_BITS + DEVICE_NR_PAGES_BITS)
            );
            assert_eq!(
                (*dev).total_size(),
                RAMDISK_NR_BLOCKS * (*dev).pages_per_segment() * DEVICE_PAGE_SIZE
            );
            assert!(!(*dev).badseg_bitmap.is_null());

            assert_eq!(ffi_ramdisk_close(dev), 0);
            assert!((*dev).badseg_bitmap.is_null());
            assert_eq!(crate::device::ffi_device_module_exit(dev), 0);
        }
    }

    #[test]
    fn full_write_then_read_back() {
        unsafe {
            let dev = init_device();
            open(dev);
            let page_size = (*dev).page_size();
            let total_pages = (*dev).total_pages();
            let mut request = Request::new().expect("allocate a request");
            let mut page = vec![0u8; page_size];

            for lpn in 0..total_pages as u32 {
                assert_eq!(
                    write_page(dev, &mut request, &mut page, lpn),
                    page_size as isize
                );
            }
            for lpn in 0..total_pages as u32 {
                assert_eq!(
                    read_page(dev, &mut request, &mut page, lpn),
                    page_size as isize
                );
                assert_eq!(u32::from_ne_bytes(page[..4].try_into().unwrap()), lpn);
            }

            assert_eq!(ffi_ramdisk_close(dev), 0);
            assert_eq!(crate::device::ffi_device_module_exit(dev), 0);
        }
    }

    #[test]
    fn overwrite_is_rejected_until_erased() {
        unsafe {
            let dev = init_device();
            open(dev);
            let page_size = (*dev).page_size();
            let mut request = Request::new().expect("allocate a request");
            let mut page = vec![0u8; page_size];

            for lpn in [0u32, 1, 5, 7] {
                assert_eq!(
                    write_page(dev, &mut request, &mut page, lpn),
                    page_size as isize
                );
            }
            for lpn in [0u32, 1, 5, 7] {
                assert_eq!(
                    write_page(dev, &mut request, &mut page, lpn),
                    -(libc::EINVAL as isize)
                );
            }
            // A page never written is still writable.
            assert_eq!(
                write_page(dev, &mut request, &mut page, 2),
                page_size as isize
            );

            assert_eq!(ffi_ramdisk_close(dev), 0);
            assert_eq!(crate::device::ffi_device_module_exit(dev), 0);
        }
    }

    #[test]
    fn erase_clears_a_segment_then_rewrite_succeeds() {
        unsafe {
            let dev = init_device();
            open(dev);
            let page_size = (*dev).page_size();
            let pages_per_segment = (*dev).pages_per_segment();
            let mut request = Request::new().expect("allocate a request");
            let mut page = vec![0u8; page_size];

            // Fill segment 0 and segment 1.
            for lpn in 0..(2 * pages_per_segment) as u32 {
                assert_eq!(
                    write_page(dev, &mut request, &mut page, lpn),
                    page_size as isize
                );
            }

            request.paddr = device_address::new(0, 0, 0, 0);
            request.flag = DeviceDirection::Erase.into();
            assert_eq!(dev_erase(dev, request.as_ptr()), 0);

            // Erased pages read back as zero and are writable again.
            page.fill(0xff);
            assert_eq!(
                read_page(dev, &mut request, &mut page, 0),
                page_size as isize
            );
            assert!(page.iter().all(|byte| *byte == 0));
            for lpn in 0..pages_per_segment as u32 {
                assert_eq!(
                    write_page(dev, &mut request, &mut page, lpn),
                    page_size as isize
                );
            }

            // Segment 1 is untouched, so its pages still reject a rewrite.
            for lpn in pages_per_segment as u32..(2 * pages_per_segment) as u32 {
                assert_eq!(
                    write_page(dev, &mut request, &mut page, lpn),
                    -(libc::EINVAL as isize)
                );
            }

            // A non-erase request through the erase entry point is rejected.
            request.paddr = device_address::from(0u32);
            request.flag = DeviceDirection::Write.into();
            assert_eq!(dev_erase(dev, request.as_ptr()), -libc::EINVAL);

            assert_eq!(ffi_ramdisk_close(dev), 0);
            assert_eq!(crate::device::ffi_device_module_exit(dev), 0);
        }
    }

    #[test]
    fn write_rejects_bad_requests() {
        unsafe {
            let dev = init_device();
            open(dev);
            let page_size = (*dev).page_size();
            let mut request = Request::new().expect("allocate a request");
            let mut page = vec![0u8; page_size];

            // NULL data pointer.
            request.data = ptr::null_mut();
            request.data_len = page_size;
            request.flag = DeviceDirection::Write.into();
            request.paddr = device_address::from(0u32);
            assert_eq!(dev_write(dev, request.as_ptr()), -(libc::ENODATA as isize));

            // Wrong direction.
            request.data = page.as_mut_ptr() as *mut c_void;
            request.flag = DeviceDirection::Read.into();
            assert_eq!(dev_write(dev, request.as_ptr()), -(libc::EINVAL as isize));

            // Unassigned physical address.
            request.flag = DeviceDirection::Write.into();
            request.paddr = device_address::from(PADDR_EMPTY);
            assert_eq!(dev_write(dev, request.as_ptr()), -(libc::EINVAL as isize));

            // Short write.
            request.paddr = device_address::from(0u32);
            request.data_len = page_size - 1;
            assert_eq!(dev_write(dev, request.as_ptr()), -(libc::EINVAL as isize));

            assert_eq!(ffi_ramdisk_close(dev), 0);
            assert_eq!(crate::device::ffi_device_module_exit(dev), 0);
        }
    }

    static END_RQ_CALLS: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn count_end_rq(_request: *mut device_request) {
        END_RQ_CALLS.fetch_add(1, Ordering::SeqCst);
    }

    #[test]
    fn end_rq_runs_on_every_successful_operation() {
        unsafe {
            let dev = init_device();
            open(dev);
            let page_size = (*dev).page_size();
            let mut request = Request::new().expect("allocate a request");
            let mut page = vec![0u8; page_size];
            END_RQ_CALLS.store(0, Ordering::SeqCst);

            for lpn in 0u32..3 {
                page[..4].copy_from_slice(&lpn.to_ne_bytes());
                request.paddr = device_address::from(lpn);
                request.data_len = page_size;
                request.flag = DeviceDirection::Write.into();
                request.data = page.as_mut_ptr() as *mut c_void;
                request.end_rq = Some(count_end_rq);
                assert_eq!(dev_write(dev, request.as_ptr()), page_size as isize);
            }

            // A rejected write does not call the callback.
            request.paddr = device_address::from(0u32);
            assert_eq!(dev_write(dev, request.as_ptr()), -(libc::EINVAL as isize));
            assert_eq!(END_RQ_CALLS.load(Ordering::SeqCst), 3);

            for lpn in 0u32..3 {
                request.paddr = device_address::from(lpn);
                request.flag = DeviceDirection::Read.into();
                assert_eq!(dev_read(dev, request.as_ptr()), page_size as isize);
            }

            request.paddr = device_address::new(0, 0, 0, 0);
            request.flag = DeviceDirection::Erase.into();
            assert_eq!(dev_erase(dev, request.as_ptr()), 0);

            assert_eq!(END_RQ_CALLS.load(Ordering::SeqCst), 7);

            assert_eq!(ffi_ramdisk_close(dev), 0);
            assert_eq!(crate::device::ffi_device_module_exit(dev), 0);
        }
    }

    #[test]
    #[should_panic]
    fn out_of_range_lpn_panics_instead_of_corrupting() {
        // C's `memcpy` runs off the buffer. The Rust port bounds-checks. Call
        // the trait method directly so the panic unwinds into the harness, not
        // abort across the `extern "C"` shim.
        unsafe {
            let mut dev = zeroed_device();
            let ramdisk = Ramdisk::new();
            let mut board = DeviceMut::from_raw(&mut dev as *mut device);
            assert_eq!(ramdisk.open(&mut board, None, 0), 0);

            let mut request = Request::new().expect("allocate a request");
            let mut page = vec![0u8; dev.page_size()];
            request.paddr = device_address::from(dev.total_pages() as u32);
            request.data_len = page.len();
            request.flag = DeviceDirection::Write.into();
            request.data = page.as_mut_ptr() as *mut c_void;
            request.end_rq = None;
            let token = RequestToken::from_raw(request.as_ptr());
            ramdisk.write(&board.as_ref(), token);
        }
    }
}
