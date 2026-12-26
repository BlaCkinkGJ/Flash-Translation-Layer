//! Safe crate-private adapter over the C device ABI.
//!
//! `src/device/mod.rs` mirrors `include/device.h`. The `device`,
//! `device_request` and `device_operations` layouts and the `ffi_*` symbols
//! stay the outer C boundary. Everything between the page FTL and the device
//! backends goes through the types in this module:
//!
//! - [`DeviceHandle`] owns the device allocation and exposes safe page read,
//!   page write, segment erase, flush and close operations.
//! - [`DeviceRef`] and [`DeviceMut`] are what a backend sees instead of a raw
//!   `struct device *`.
//! - [`RequestToken`] is what a backend sees instead of a raw
//!   `struct device_request *`.
//! - [`DeviceBackend`] is the safe backend trait. The C vtable shims below it
//!   are the only `unsafe extern "C"` bridge into backend code.
//!
//! Ownership: [`DeviceHandle`] owns the allocation the device module created
//! and destroys it on drop. `PageFtl` owns it, and the flash handle owns
//! `PageFtl` through its `f_private`, so the adapter cannot outlive the
//! device. An internal request allocation stays alive until its completion
//! callback has run or the backend has returned an error.

use core::ffi::{c_char, c_int, c_uint, c_void};
use core::marker::PhantomData;
use core::mem::size_of;
use core::ptr::{self, NonNull};
use core::slice;
use std::ffi::CStr;
use std::io;

use crate::bits;
use crate::completion::{self, RawCompletion};
use crate::device::{
    device, device_address, device_operations, device_request, DeviceDirection, Request,
};
use crate::pr_err;

/// Geometry a backend writes into `device.info` on open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Geometry {
    /// Buses (channels).
    pub nr_bus: usize,
    /// Chips (ways) per bus.
    pub nr_chips: usize,
    /// Blocks (segments) in the package.
    pub nr_blocks: usize,
    /// Pages in one block.
    pub pages_per_block: usize,
    /// Bytes in one page.
    pub page_size: usize,
}

/// Safe backend interface, the native form of `device_operations`.
///
/// The C ABI shims in this module convert the raw C arguments into
/// [`DeviceRef`], [`DeviceMut`] and [`RequestToken`] before calling a
/// backend. Implementations may keep `unsafe` for external hardware libraries,
/// but their trait methods are safe Rust.
pub(crate) trait DeviceBackend {
    /// Open the backend.
    fn open(&self, dev: &mut DeviceMut<'_>, name: Option<&CStr>, flags: c_int) -> c_int;

    /// Write one page request.
    fn write(&self, dev: &DeviceRef<'_>, request: RequestToken) -> isize;

    /// Read one page request.
    fn read(&self, dev: &DeviceRef<'_>, request: RequestToken) -> isize;

    /// Erase one segment request.
    fn erase(&self, dev: &DeviceRef<'_>, request: RequestToken) -> c_int;

    /// Close the backend.
    fn close(&self, dev: &mut DeviceMut<'_>) -> c_int;

    /// Make earlier writes durable. A backend without a flush primitive keeps
    /// this default and returns success.
    fn flush(&self, _dev: &DeviceRef<'_>) -> c_int {
        0
    }
}

/// C-visible vtable plus the native flush entry point, at the front of every
/// [`BackendSlot`].
///
/// `ops` is first so `d_op` still points at a `struct device_operations *`
/// with the exact layout `include/device.h` pins.
#[repr(C)]
pub(crate) struct BackendHeader {
    pub(crate) ops: device_operations,
    flush: unsafe fn(*mut device) -> c_int,
}

/// A backend together with the table the C ABI sees. `#[repr(C)]` keeps the
/// header at offset zero so `d_private` can reach both the vtable and the
/// native flush entry point without knowing `B`.
#[repr(C)]
pub(crate) struct BackendSlot<B: DeviceBackend> {
    pub(crate) header: BackendHeader,
    pub(crate) backend: B,
}

/// Build the C vtable for `B`.
fn operations_for<B: DeviceBackend>() -> device_operations {
    device_operations {
        open: Some(shim_open::<B>),
        write: Some(shim_write::<B>),
        read: Some(shim_read::<B>),
        erase: Some(shim_erase::<B>),
        close: Some(shim_close::<B>),
    }
}

unsafe extern "C" fn shim_open<B: DeviceBackend>(
    dev: *mut device,
    name: *const c_char,
    flags: c_int,
) -> c_int {
    // SAFETY: the slot was installed by `DeviceMut::install_backend` and
    // `d_private` still points at it.
    let slot = &*((*dev).d_private as *const BackendSlot<B>);
    let mut board = DeviceMut::from_raw(dev);
    let name = if name.is_null() {
        None
    } else {
        // SAFETY: the C open contract passes NULL or a NUL terminated string.
        Some(CStr::from_ptr(name))
    };
    slot.backend.open(&mut board, name, flags)
}

unsafe extern "C" fn shim_write<B: DeviceBackend>(
    dev: *mut device,
    request: *mut device_request,
) -> isize {
    // SAFETY: the slot is the one installed on this device.
    let slot = &*((*dev).d_private as *const BackendSlot<B>);
    let board = DeviceRef::from_raw(dev);
    slot.backend.write(&board, RequestToken::from_raw(request))
}

unsafe extern "C" fn shim_read<B: DeviceBackend>(
    dev: *mut device,
    request: *mut device_request,
) -> isize {
    // SAFETY: the slot is the one installed on this device.
    let slot = &*((*dev).d_private as *const BackendSlot<B>);
    let board = DeviceRef::from_raw(dev);
    slot.backend.read(&board, RequestToken::from_raw(request))
}

unsafe extern "C" fn shim_erase<B: DeviceBackend>(
    dev: *mut device,
    request: *mut device_request,
) -> c_int {
    // SAFETY: the slot is the one installed on this device.
    let slot = &*((*dev).d_private as *const BackendSlot<B>);
    let board = DeviceRef::from_raw(dev);
    slot.backend.erase(&board, RequestToken::from_raw(request))
}

unsafe extern "C" fn shim_close<B: DeviceBackend>(dev: *mut device) -> c_int {
    // SAFETY: the slot is the one installed on this device.
    let slot = &*((*dev).d_private as *const BackendSlot<B>);
    let mut board = DeviceMut::from_raw(dev);
    slot.backend.close(&mut board)
}

/// Native flush dispatcher stored in [`BackendHeader`].
///
/// # Safety
/// `dev` is a live device with `install_backend` called on it.
unsafe fn native_flush<B: DeviceBackend>(dev: *mut device) -> c_int {
    // SAFETY: the slot is the one installed on this device.
    let slot = &*((*dev).d_private as *const BackendSlot<B>);
    let board = DeviceRef::from_raw(dev);
    slot.backend.flush(&board)
}

/// Shared view of a device handed to backend read, write, erase and flush.
///
/// The wrapper carries no Rust reference to the device allocation, so a raw
/// pointer a test holds stays valid while a backend call runs.
#[derive(Clone, Copy)]
pub(crate) struct DeviceRef<'a> {
    raw: *mut device,
    _marker: PhantomData<&'a device>,
}

impl<'a> DeviceRef<'a> {
    /// Wrap a live device pointer.
    ///
    /// # Safety
    /// `raw` points at a live device that stays alive for `'a`.
    pub(crate) unsafe fn from_raw(raw: *mut device) -> Self {
        Self {
            raw,
            _marker: PhantomData,
        }
    }

    fn device(&self) -> &device {
        // SAFETY: the constructor requires a live device for `'a`.
        unsafe { &*self.raw }
    }

    /// Bytes in one page.
    #[must_use]
    pub(crate) fn page_size(&self) -> usize {
        self.device().page_size()
    }

    /// Number of segments on the board.
    #[must_use]
    pub(crate) fn nr_segments(&self) -> usize {
        self.device().nr_segments()
    }

    /// Blocks (buses times chips) in a segment.
    #[cfg(feature = "bluedbm")]
    #[must_use]
    pub(crate) fn blocks_per_segment(&self) -> usize {
        self.device().blocks_per_segment()
    }

    /// Pages in a segment.
    #[must_use]
    pub(crate) fn pages_per_segment(&self) -> usize {
        self.device().pages_per_segment()
    }

    /// Bytes in the whole board.
    #[must_use]
    pub(crate) fn total_size(&self) -> usize {
        self.device().total_size()
    }

    /// Mark `segnum` bad in the bitmap. A missing bitmap is a no-op, matching
    /// the raspberry backend's original helper.
    #[cfg(any(feature = "bluedbm", feature = "raspberry"))]
    pub(crate) fn mark_bad_segment(&self, segnum: usize) {
        let bitmap = self.device().badseg_bitmap;
        if bitmap.is_null() {
            return;
        }
        let words = self.nr_segments().div_ceil(bits::BITS_PER_UINT64);
        // SAFETY: the bitmap allocation is `nr_segments.div_ceil(64)` words.
        let bitmap = unsafe { slice::from_raw_parts_mut(bitmap, words) };
        bits::set_bit(bitmap, segnum as u64);
    }
}

/// Mutable view of a device handed to backend open and close.
pub(crate) struct DeviceMut<'a> {
    raw: *mut device,
    _marker: PhantomData<&'a mut device>,
}

impl<'a> DeviceMut<'a> {
    /// Wrap a live device pointer with exclusive access.
    ///
    /// # Safety
    /// `raw` points at a live device and no other reference is used during
    /// the borrow.
    pub(crate) unsafe fn from_raw(raw: *mut device) -> Self {
        Self {
            raw,
            _marker: PhantomData,
        }
    }

    /// Shared view of the same device.
    #[must_use]
    pub(crate) fn as_ref(&self) -> DeviceRef<'_> {
        DeviceRef {
            raw: self.raw,
            _marker: PhantomData,
        }
    }

    /// Bytes in one page.
    #[cfg(feature = "zone")]
    #[must_use]
    pub(crate) fn page_size(&self) -> usize {
        self.as_ref().page_size()
    }

    /// Number of segments on the board.
    #[must_use]
    pub(crate) fn nr_segments(&self) -> usize {
        self.as_ref().nr_segments()
    }

    /// Bytes in the whole board.
    #[must_use]
    pub(crate) fn total_size(&self) -> usize {
        self.as_ref().total_size()
    }

    /// Mark `segnum` bad.
    #[cfg(feature = "raspberry")]
    pub(crate) fn mark_bad_segment(&self, segnum: usize) {
        self.as_ref().mark_bad_segment(segnum);
    }

    /// Overwrite the geometry fields a backend open fills in.
    pub(crate) fn set_geometry(&mut self, geometry: Geometry) {
        // SAFETY: the constructor requires a live device for `'a`.
        let dev = unsafe { &mut *self.raw };
        dev.info.nr_bus = geometry.nr_bus;
        dev.info.nr_chips = geometry.nr_chips;
        dev.info.package.nr_blocks = geometry.nr_blocks;
        dev.info.package.block.nr_pages = geometry.pages_per_block;
        dev.info.package.block.page.size = geometry.page_size;
    }

    /// Overwrite the block count once the zone backend has discovered it.
    #[cfg(feature = "zone")]
    pub(crate) fn set_nr_blocks(&mut self, nr_blocks: usize) {
        // SAFETY: the constructor requires a live device for `'a`.
        let dev = unsafe { &mut *self.raw };
        dev.info.package.nr_blocks = nr_blocks;
    }

    /// Replace `badseg_bitmap` with a fresh zeroed allocation sized from the
    /// current segment count. Returns `false` when `calloc` fails.
    pub(crate) fn allocate_badseg_bitmap(&mut self) -> bool {
        self.release_badseg_bitmap();
        let words = self.nr_segments().div_ceil(bits::BITS_PER_UINT64);
        // SAFETY: `calloc` has no preconditions and returns NULL on failure.
        let bitmap = unsafe { libc::calloc(words, size_of::<u64>()) } as *mut u64;
        if bitmap.is_null() {
            return false;
        }
        // SAFETY: the constructor requires a live device for `'a`.
        unsafe { (*self.raw).badseg_bitmap = bitmap };
        true
    }

    /// Release `badseg_bitmap` when it is non-null and clear the field.
    pub(crate) fn release_badseg_bitmap(&mut self) {
        // SAFETY: the constructor requires a live device for `'a`.
        let bitmap = unsafe { (*self.raw).badseg_bitmap };
        if !bitmap.is_null() {
            // SAFETY: the field came from `allocate_badseg_bitmap` or C's
            // `malloc`/`calloc` and this releases it once.
            unsafe {
                libc::free(bitmap.cast::<c_void>());
                (*self.raw).badseg_bitmap = ptr::null_mut();
            }
        }
    }

    /// Install a safe backend and point `d_op` / `d_private` at its slot.
    pub(crate) fn install_backend<B: DeviceBackend>(&mut self, backend: B) {
        let slot = Box::into_raw(Box::new(BackendSlot {
            header: BackendHeader {
                ops: operations_for::<B>(),
                flush: native_flush::<B>,
            },
            backend,
        }));
        // SAFETY: the slot allocation outlives this call and is released by
        // `uninstall_backend`.
        unsafe {
            (*self.raw).d_op = ptr::addr_of!((*slot).header.ops);
            (*self.raw).d_private = slot.cast::<c_void>();
        }
    }

    /// Release the backend installed by [`Self::install_backend`] and clear
    /// `d_private` / `d_op`. A `NULL` `d_private` is a no-op.
    pub(crate) fn uninstall_backend<B: DeviceBackend>(&mut self) {
        // SAFETY: the constructor requires a live device for `'a`.
        let slot = unsafe { (*self.raw).d_private };
        if slot.is_null() {
            return;
        }
        // SAFETY: `slot` came from `Box::into_raw` in `install_backend::<B>`.
        unsafe {
            drop(Box::from_raw(slot.cast::<BackendSlot<B>>()));
            (*self.raw).d_private = ptr::null_mut();
            (*self.raw).d_op = ptr::null();
        }
    }

    /// Install or clear the C ABI teardown hook stored in `d_submodule_exit`.
    pub(crate) fn set_submodule_exit(
        &mut self,
        exit: Option<unsafe extern "C" fn(*mut device) -> c_int>,
    ) {
        // SAFETY: the constructor requires a live device for `'a`.
        unsafe { (*self.raw).d_submodule_exit = exit };
    }

    /// Whether a backend slot is installed.
    #[must_use]
    pub(crate) fn has_backend(&self) -> bool {
        // SAFETY: the constructor requires a live device for `'a`.
        unsafe { !(*self.raw).d_private.is_null() }
    }
}

/// Safe view of a live `device_request` handed to a backend.
///
/// A backend consumes the token by calling [`Self::complete`] after changing
/// the data buffer. The token is not `Copy`: the async `BlueDBM` backend stores
/// it until its library callback runs.
pub(crate) struct RequestToken {
    raw: NonNull<device_request>,
}

impl RequestToken {
    /// Wrap a live request pointer.
    ///
    /// # Safety
    /// `raw` points at a live request that stays alive until the token is
    /// completed or the backend returns an error.
    pub(crate) unsafe fn from_raw(raw: *mut device_request) -> Self {
        Self {
            // SAFETY: the caller guarantees `raw` is non-null and live.
            raw: NonNull::new_unchecked(raw),
        }
    }

    /// The raw direction word.
    #[must_use]
    pub(crate) fn flag(&self) -> c_uint {
        // SAFETY: the constructor requires a live request.
        unsafe { (*self.raw.as_ptr()).flag }
    }

    /// The request direction, or `None` for an undefined flag.
    #[must_use]
    pub(crate) fn direction(&self) -> Option<DeviceDirection> {
        DeviceDirection::from_flag(self.flag())
    }

    /// Physical page address.
    #[must_use]
    pub(crate) fn paddr(&self) -> device_address {
        // SAFETY: the constructor requires a live request.
        unsafe { (*self.raw.as_ptr()).paddr }
    }

    /// Payload length in bytes.
    #[must_use]
    pub(crate) fn data_len(&self) -> usize {
        // SAFETY: the constructor requires a live request.
        unsafe { (*self.raw.as_ptr()).data_len }
    }

    /// Whether the payload pointer is `NULL`.
    #[must_use]
    pub(crate) fn data_is_null(&self) -> bool {
        // SAFETY: the constructor requires a live request.
        unsafe { (*self.raw.as_ptr()).data.is_null() }
    }

    /// Read the payload buffer, or `None` when the pointer is `NULL`.
    #[must_use]
    pub(crate) fn data(&self) -> Option<&[u8]> {
        // SAFETY: the constructor requires a live request and the C request
        // contract ties `data` to `data_len` readable bytes for this call.
        let raw = self.raw.as_ptr();
        // SAFETY: the constructor requires a live request.
        if unsafe { (*raw).data.is_null() } {
            return None;
        }
        // SAFETY: the pointer is non-null and the request contract guarantees
        // `data_len` readable bytes.
        Some(unsafe { slice::from_raw_parts((*raw).data as *const u8, (*raw).data_len) })
    }

    /// Mutably borrow the payload buffer, or `None` when the pointer is
    /// `NULL`.
    pub(crate) fn data_mut(&mut self) -> Option<&mut [u8]> {
        // SAFETY: the constructor requires a live request and the C request
        // contract ties `data` to `data_len` writable bytes for this call.
        let raw = self.raw.as_ptr();
        // SAFETY: the constructor requires a live request.
        if unsafe { (*raw).data.is_null() } {
            return None;
        }
        // SAFETY: the pointer is non-null and the request contract guarantees
        // `data_len` writable bytes.
        Some(unsafe { slice::from_raw_parts_mut((*raw).data as *mut u8, (*raw).data_len) })
    }

    /// Run the request's C completion callback, when one is installed.
    pub(crate) fn complete(self) {
        let raw = self.raw.as_ptr();
        // SAFETY: the constructor requires a live request and this consumes
        // the token, so the callback runs once.
        let end_rq = unsafe { (*raw).end_rq };
        if let Some(end_rq) = end_rq {
            // SAFETY: the C completion callback takes the live request it was
            // installed on.
            unsafe { end_rq(raw) };
        }
    }
}

/// Internal completion callback for a request the adapter owns.
///
/// # Safety
/// `request` is the live internal request that installed this callback.
unsafe extern "C" fn complete_request(request: *mut device_request) {
    completion::finish(&RawCompletion(request));
}

/// Allocate an internal request and fill its C layout fields.
fn new_io_request(
    direction: DeviceDirection,
    paddr: device_address,
    data: *mut c_void,
    data_len: usize,
) -> io::Result<Request> {
    let request = Request::new().map_err(|_| {
        pr_err!("request allocation failed");
        io::Error::from_raw_os_error(libc::ENOMEM)
    })?;
    let raw = request.as_ptr();
    // SAFETY: `raw` is the live owned request just allocated.
    unsafe {
        (*raw).flag = direction.into();
        (*raw).data_len = data_len;
        (*raw).paddr = paddr;
        (*raw).data = data;
        (*raw).rq_private = ptr::null_mut();
        (*raw).end_rq = Some(complete_request);
    }
    Ok(request)
}

/// Decode a C `device_request` at the FFI boundary into a native
/// [`crate::ftl::PageRequest`].
///
/// # Safety
/// `request` points at a live request whose `data` buffer, when non-null, is
/// valid for `data_len` bytes for the returned borrow.
pub(crate) unsafe fn page_request_from_raw<'a>(
    request: *mut device_request,
) -> crate::ftl::PageRequest<'a> {
    let direction = (*request).direction();
    let sector = (*request).sector;
    let data_len = (*request).data_len;
    let data = if (*request).data.is_null() {
        None
    } else {
        Some(slice::from_raw_parts_mut(
            (*request).data as *mut u8,
            data_len,
        ))
    };
    crate::ftl::PageRequest::from_parts(direction, sector, data, data_len)
}

/// Owned device allocation with safe I/O operations.
pub(crate) struct DeviceHandle {
    ptr: NonNull<device>,
    /// Whether the allocation came from the device module and owns the
    /// backend, mutex and teardown. Test fixtures may wrap an unmanaged
    /// device.
    managed: bool,
}

impl DeviceHandle {
    /// Create a device module through the native backend table.
    ///
    /// # Errors
    /// Returns the device module's negative error code when the module number
    /// is invalid, the backend is absent, or backend initialization fails.
    pub(crate) fn init_module(modnum: u64, flags: u64) -> Result<Self, c_int> {
        let dev = crate::device::create_device(modnum, flags)?;
        let ptr = Box::into_raw(dev);
        // SAFETY: `Box::into_raw` never returns null.
        let ptr = unsafe { NonNull::new_unchecked(ptr) };
        Ok(Self { ptr, managed: true })
    }

    /// Wrap a test device allocation without module teardown.
    #[cfg(test)]
    pub(crate) fn adopt_unmanaged(dev: Box<device>) -> Self {
        let ptr = Box::into_raw(dev);
        // SAFETY: `Box::into_raw` never returns null.
        let ptr = unsafe { NonNull::new_unchecked(ptr) };
        Self {
            ptr,
            managed: false,
        }
    }

    /// The live device pointer for tests that still drive the C ABI directly.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn raw_ptr(&self) -> *mut device {
        self.ptr.as_ptr()
    }

    /// Install a test backend through the safe adapter.
    #[cfg(test)]
    pub(crate) fn install_backend<B: DeviceBackend>(&mut self, backend: B) {
        // SAFETY: the handle owns a live device allocation.
        let mut board = unsafe { DeviceMut::from_raw(self.ptr.as_ptr()) };
        board.install_backend(backend);
    }

    /// Uninstall the test backend installed by [`Self::install_backend`].
    #[cfg(test)]
    pub(crate) fn uninstall_backend<B: DeviceBackend>(&mut self) {
        // SAFETY: the handle owns a live device allocation.
        let mut board = unsafe { DeviceMut::from_raw(self.ptr.as_ptr()) };
        board.uninstall_backend::<B>();
    }

    fn raw(&self) -> *mut device {
        self.ptr.as_ptr()
    }

    fn device(&self) -> &device {
        // SAFETY: the handle owns a live device allocation.
        unsafe { &*self.ptr.as_ptr() }
    }

    /// Bytes in one page.
    #[must_use]
    pub(crate) fn page_size(&self) -> usize {
        self.device().page_size()
    }

    /// Number of segments on the board.
    #[must_use]
    pub(crate) fn nr_segments(&self) -> usize {
        self.device().nr_segments()
    }

    /// Pages in one segment.
    #[must_use]
    pub(crate) fn pages_per_segment(&self) -> usize {
        self.device().pages_per_segment()
    }

    /// Bytes in the whole board.
    #[must_use]
    pub(crate) fn total_size(&self) -> usize {
        self.device().total_size()
    }

    /// Pages in the whole board.
    #[must_use]
    pub(crate) fn total_pages(&self) -> usize {
        self.device().total_pages()
    }

    /// Whether `segnum` is marked bad on the device.
    #[must_use]
    pub(crate) fn is_bad_segment(&self, segnum: usize) -> bool {
        let dev = self.device();
        if dev.badseg_bitmap.is_null() {
            return false;
        }
        let words = dev.nr_segments().div_ceil(bits::BITS_PER_UINT64);
        // SAFETY: the backend sized the allocation from `nr_segments`.
        let bitmap = unsafe { slice::from_raw_parts(dev.badseg_bitmap, words) };
        bits::get_bit(bitmap, segnum as u64)
    }

    /// Open the backend with C's open contract.
    ///
    /// # Errors
    /// Returns the backend's non-zero status or `-EINVAL` when no open
    /// operation is installed.
    pub(crate) fn open(&mut self, name: Option<&CStr>, flags: c_int) -> Result<(), c_int> {
        let raw = self.raw();
        // SAFETY: `raw` is live and `d_op` is either NULL or a live table.
        let open = unsafe { (*raw).d_op.as_ref() }.and_then(|ops| ops.open);
        let Some(open) = open else {
            pr_err!("device open failed");
            return Err(-libc::EINVAL);
        };
        let name = name.map_or(ptr::null(), CStr::as_ptr);
        // SAFETY: the backend's open contract accepts a live device and a NULL
        // or NUL terminated name.
        let ret = unsafe { open(raw, name, flags) };
        if ret == 0 {
            Ok(())
        } else {
            Err(ret)
        }
    }

    /// Close the backend, mirroring the page FTL's device-close dispatch.
    ///
    /// Returns 0 when no table is installed, `-ENODEV` when the table has no
    /// close operation, and otherwise the backend's result.
    pub(crate) fn close(&mut self) -> c_int {
        let raw = self.raw();
        // SAFETY: `raw` is live and `d_op` is either NULL or a live table.
        let Some(ops) = (unsafe { (*raw).d_op.as_ref() }) else {
            return 0;
        };
        match ops.close {
            // SAFETY: the table was installed for this live device.
            Some(close) => unsafe { close(raw) },
            None => -libc::ENODEV,
        }
    }

    /// Read one physical page into `buffer`, which must be `page_size` bytes.
    ///
    /// # Errors
    /// Returns the negated backend error when the device read reports one, or
    /// `ENOMEM` when the internal request cannot be allocated.
    pub(crate) fn read_page(&self, paddr: device_address, buffer: &mut [u8]) -> io::Result<()> {
        let page_size = self.page_size();
        debug_assert_eq!(buffer.len(), page_size);
        let request = new_io_request(
            DeviceDirection::Read,
            paddr,
            buffer.as_mut_ptr().cast::<c_void>(),
            page_size,
        )?;
        let raw = self.raw();
        // SAFETY: `raw` is live and `d_op` is either NULL or a live table.
        let read = unsafe { (*raw).d_op.as_ref() }
            .and_then(|ops| ops.read)
            .expect("device backend has no read operation");
        // SAFETY: `read` was installed for this live device and the request is
        // owned by this call until the backend completes or fails.
        let ret = unsafe { read(raw, request.as_ptr()) };
        if ret < 0 {
            return Err(io::Error::from_raw_os_error((-ret) as i32));
        }
        completion::wait(&RawCompletion(request.as_ptr()));
        Ok(())
    }

    /// Write one physical page from `buffer`, which must be `page_size` bytes.
    ///
    /// # Errors
    /// Returns `ENOMEM` when the internal request cannot be allocated, the
    /// backend's negated error when it reports one, and `EIO` when the backend
    /// reports a short write.
    pub(crate) fn write_page(&self, paddr: device_address, buffer: &[u8]) -> io::Result<()> {
        let page_size = self.page_size();
        debug_assert_eq!(buffer.len(), page_size);
        let request = new_io_request(
            DeviceDirection::Write,
            paddr,
            buffer.as_ptr().cast_mut().cast::<c_void>(),
            page_size,
        )?;
        let raw = self.raw();
        // SAFETY: `raw` is live and `d_op` is either NULL or a live table.
        let write = unsafe { (*raw).d_op.as_ref() }
            .and_then(|ops| ops.write)
            .expect("device backend has no write operation");
        // SAFETY: `write` was installed for this live device and the request is
        // owned by this call until the backend completes or fails.
        let ret = unsafe { write(raw, request.as_ptr()) };
        if ret != page_size as isize {
            let errno = if ret < 0 { -ret as i32 } else { libc::EIO };
            return Err(io::Error::from_raw_os_error(errno));
        }
        completion::wait(&RawCompletion(request.as_ptr()));
        Ok(())
    }

    /// Erase the segment at `paddr`.
    ///
    /// # Errors
    /// Returns `ENOMEM` when the internal request cannot be allocated, the
    /// backend's negated error when it reports one, and `EIO` when it reports
    /// a non-negative failure.
    pub(crate) fn erase_segment(&self, paddr: device_address) -> io::Result<()> {
        let request = new_io_request(DeviceDirection::Erase, paddr, ptr::null_mut(), 0)?;
        let raw = self.raw();
        // SAFETY: `raw` is live and `d_op` is either NULL or a live table.
        let erase = unsafe { (*raw).d_op.as_ref() }
            .and_then(|ops| ops.erase)
            .expect("device backend has no erase operation");
        // SAFETY: `erase` was installed for this live device and the request is
        // owned by this call until the backend completes or fails.
        let ret = unsafe { erase(raw, request.as_ptr()) };
        if ret != 0 {
            let errno = if ret < 0 { -ret } else { libc::EIO };
            return Err(io::Error::from_raw_os_error(errno));
        }
        completion::wait(&RawCompletion(request.as_ptr()));
        Ok(())
    }

    /// Flush earlier writes through the native backend table.
    ///
    /// # Errors
    /// Returns the backend's negated error when its flush reports one, and
    /// `EIO` when it reports a non-negative failure.
    // The journal recovery path is the caller, and it lands behind the same
    // adapter boundary.
    #[allow(dead_code)]
    pub(crate) fn flush(&self) -> io::Result<()> {
        let raw = self.raw();
        // SAFETY: `raw` is live and `d_op` is either NULL or a live table.
        let installed = unsafe { !(*raw).d_op.is_null() && !(*raw).d_private.is_null() };
        if !installed {
            return Ok(());
        }
        // SAFETY: a non-null `d_private` from `install_backend` starts with a
        // live `BackendHeader`.
        let header = unsafe { &*((*raw).d_private as *const BackendHeader) };
        // SAFETY: `header.flush` is the native dispatcher built with the slot.
        let ret = unsafe { (header.flush)(raw) };
        if ret == 0 {
            Ok(())
        } else {
            let errno = if ret < 0 { -ret } else { libc::EIO };
            Err(io::Error::from_raw_os_error(errno))
        }
    }
}

impl Drop for DeviceHandle {
    fn drop(&mut self) {
        if self.managed {
            // SAFETY: a managed handle owns the allocation the device module
            // created and no other owner exists.
            unsafe { crate::device::destroy_raw(self.ptr.as_ptr()) };
        } else {
            // SAFETY: an unmanaged handle owns the `Box` it wrapped.
            unsafe { drop(Box::from_raw(self.ptr.as_ptr())) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::DeviceModule;

    #[test]
    fn handle_owns_the_device_and_reaches_the_native_flush() {
        let dev = DeviceHandle::init_module(DeviceModule::Ramdisk as u64, 0).expect("module init");
        assert!(!dev.raw().is_null());
        dev.flush().expect("ramdisk has no flush primitive to fail");
    }
}
