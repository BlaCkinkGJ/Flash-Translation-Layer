//! Flash control layer and the crate's public C ABI.
//!
//! [`flash_device`] and [`flash_operations`] are the C boundary. `module`
//! builds a `FlashHandle` around a boxed `Ftl` implementation and returns the
//! embedded `flash_device` pointer. C calls reach the FTL through the five
//! operations in `FLASH_OPS`; those shims convert raw C arguments into slices
//! and `Option<&CStr>` before calling the safe `Ftl` trait.
//!
//! # Safety
//! Only the `ffi_*` entry points and the C callback shims in this module create
//! or dereference raw flash pointers. Native code uses `FlashHandle`.

use core::ffi::{c_char, c_int, c_uint, c_void};
use core::ptr::{self, NonNull};
use std::ffi::CStr;
use std::sync::{Arc, Mutex};

use libc::{off_t, size_t, ssize_t};

use crate::pr_err;

/// C's `FLASH_DEFAULT_FLAG`, the only flag the header defines.
pub const FLASH_DEFAULT_FLAG: u64 = 0;

/// Mirrors `struct flash_device`. A `NULL` `f_op` means no submodule is
/// installed yet.
#[repr(C)]
pub struct flash_device {
    /// Installed operations table, C's `f_op`.
    pub f_op: *const flash_operations,
    /// Submodule private data, C's `f_private`.
    pub f_private: *mut c_void,
    /// Submodule teardown, C's `f_submodule_exit`.
    pub f_submodule_exit: Option<unsafe extern "C" fn(*mut flash_device) -> c_int>,
}

/// Mirrors `struct flash_operations`, the vtable a submodule installs.
///
/// C declares `ioctl` variadic (`include/flash.h:59-60`) but no call site in
/// this repository passes an extra argument. Stable Rust cannot define a
/// variadic function, so the slot is narrowed to the request alone, keeping
/// the pointer-sized field while C tables keep their variadic pointer.
#[repr(C)]
pub struct flash_operations {
    /// Open the submodule, C's `open`.
    pub open: Option<unsafe extern "C" fn(*mut flash_device, *const c_char, c_int) -> c_int>,
    /// Write bytes at an offset, C's `write`.
    pub write:
        Option<unsafe extern "C" fn(*mut flash_device, *mut c_void, size_t, off_t) -> ssize_t>,
    /// Read bytes at an offset, C's `read`.
    pub read:
        Option<unsafe extern "C" fn(*mut flash_device, *mut c_void, size_t, off_t) -> ssize_t>,
    /// Run a submodule command, C's narrowed `ioctl`.
    pub ioctl: Option<unsafe extern "C" fn(*mut flash_device, c_uint) -> c_int>,
    /// Close the submodule, C's `close`.
    pub close: Option<unsafe extern "C" fn(*mut flash_device) -> c_int>,
}

/// Native interface from the flash layer to an FTL implementation.
///
/// Read takes `&self` because it only reads the mapping and device pages.
/// Mutating methods take `&mut self`. The flash handle serializes every call
/// behind one lock, shared with any collector thread the FTL starts, so an
/// FTL does not need its own outer synchronization.
pub(crate) trait Ftl {
    /// Open the FTL.
    fn open(&mut self, name: Option<&CStr>, flags: c_int) -> c_int;

    /// Write `buffer` at byte `offset`.
    fn write(&mut self, buffer: &mut [u8], offset: usize) -> isize;

    /// Read into `buffer` at byte `offset`.
    fn read(&self, buffer: &mut [u8], offset: usize) -> isize;

    /// Run an FTL ioctl command.
    fn ioctl(&mut self, request: c_uint) -> c_int;

    /// Close the FTL.
    fn close(&mut self) -> c_int;

    /// Tear the FTL down when the module is released.
    fn teardown(&mut self) -> c_int {
        let _ = self.close();
        0
    }

    /// Share the flash handle's lock with background workers.
    fn attach_lock(&mut self, _lock: Arc<Mutex<()>>) {}

    /// Native callers can query the backing device size without the C ABI.
    fn total_size(&self) -> Option<usize> {
        None
    }
}

impl<T: Ftl + ?Sized> Ftl for Box<T> {
    fn open(&mut self, name: Option<&CStr>, flags: c_int) -> c_int {
        (**self).open(name, flags)
    }

    fn write(&mut self, buffer: &mut [u8], offset: usize) -> isize {
        (**self).write(buffer, offset)
    }

    fn read(&self, buffer: &mut [u8], offset: usize) -> isize {
        (**self).read(buffer, offset)
    }

    fn ioctl(&mut self, request: c_uint) -> c_int {
        (**self).ioctl(request)
    }

    fn close(&mut self) -> c_int {
        (**self).close()
    }

    fn teardown(&mut self) -> c_int {
        (**self).teardown()
    }

    fn attach_lock(&mut self, lock: Arc<Mutex<()>>) {
        (**self).attach_lock(lock)
    }

    fn total_size(&self) -> Option<usize> {
        (**self).total_size()
    }
}

/// C-visible operations table installed on every live flash handle.
static FLASH_OPS: flash_operations = flash_operations {
    open: Some(shim_open),
    write: Some(shim_write),
    read: Some(shim_read),
    ioctl: Some(shim_ioctl),
    close: Some(shim_close),
};

/// Heap allocation behind a flash handle. `flash` is first so the C
/// `flash_device *` converts to the allocation pointer without an offset.
#[repr(C)]
struct FlashAllocation {
    flash: flash_device,
    lock: Arc<Mutex<()>>,
    ftl: core::cell::UnsafeCell<Option<Box<dyn Ftl>>>,
}

impl FlashAllocation {
    fn with_ftl<R>(&self, body: impl FnOnce(&mut (dyn Ftl + 'static)) -> R) -> Option<R> {
        let _guard = crate::ftl::lock_recover(&self.lock);
        // SAFETY: the handle lock serializes the only access to this cell.
        let slot = unsafe { &mut *self.ftl.get() };
        slot.as_deref_mut().map(body)
    }

    fn with_ftl_ref<R>(&self, body: impl FnOnce(&(dyn Ftl + 'static)) -> R) -> Option<R> {
        let _guard = crate::ftl::lock_recover(&self.lock);
        // SAFETY: the handle lock serializes this shared borrow with every
        // other access to the cell.
        let slot = unsafe { &*self.ftl.get() };
        slot.as_deref().map(body)
    }

    /// Run a lifecycle operation without taking the handle lock.
    ///
    /// Lifecycle calls refuse concurrent data-path calls by the C ABI
    /// contract. `open` and `close` manage the collector's lock themselves,
    /// and `close` must be able to join a collector that is blocked on it.
    ///
    /// # Safety
    /// No other method may borrow the installed FTL at the same time.
    unsafe fn with_ftl_unlocked<R>(
        &self,
        body: impl FnOnce(&mut (dyn Ftl + 'static)) -> R,
    ) -> Option<R> {
        // SAFETY: the caller guarantees exclusive access to the FTL slot.
        let slot = unsafe { &mut *self.ftl.get() };
        slot.as_deref_mut().map(body)
    }
}

/// Owned native handle over the C-visible flash allocation.
///
/// Rust callers use this handle instead of the C `flash_device` pointers and
/// `ffi_*` shims. Data-path methods take `&self` and serialize through the
/// same lock as the C callbacks. Lifecycle methods take `&mut self` because
/// they run while no other call is active. Dropping the handle tears down an
/// FTL that was not torn down explicitly.
pub struct FlashHandle {
    alloc: NonNull<FlashAllocation>,
    torn_down: bool,
}

impl FlashHandle {
    /// Build a flash handle carrying `ftl` and install the C operations table.
    pub(crate) fn new(mut ftl: Box<dyn Ftl>) -> Self {
        let lock = Arc::new(Mutex::new(()));
        ftl.attach_lock(Arc::clone(&lock));
        let allocation = Box::new(FlashAllocation {
            flash: flash_device {
                f_op: ptr::null(),
                f_private: ptr::null_mut(),
                f_submodule_exit: None,
            },
            lock,
            ftl: core::cell::UnsafeCell::new(Some(ftl)),
        });
        let raw = Box::into_raw(allocation);
        // SAFETY: `raw` is a fresh live allocation.
        unsafe {
            (*raw).flash.f_op = &FLASH_OPS;
            (*raw).flash.f_private = core::ptr::addr_of_mut!((*raw).ftl).cast::<c_void>();
        }
        Self {
            // SAFETY: `Box::into_raw` never returns null.
            alloc: unsafe { NonNull::new_unchecked(raw) },
            torn_down: false,
        }
    }

    /// Build an empty flash handle with no FTL installed, as
    /// `ffi_flash_module_init` returns before a submodule attaches.
    pub(crate) fn empty() -> Self {
        let allocation = Box::new(FlashAllocation {
            flash: flash_device {
                f_op: ptr::null(),
                f_private: ptr::null_mut(),
                f_submodule_exit: None,
            },
            lock: Arc::new(Mutex::new(())),
            ftl: core::cell::UnsafeCell::new(None),
        });
        Self {
            alloc: NonNull::new(Box::into_raw(allocation)).expect("Box::into_raw is non-null"),
            torn_down: false,
        }
    }

    /// Take ownership of a raw flash handle.
    ///
    /// # Safety
    /// `ptr` came from [`Self::into_raw`] or [`ffi_flash_module_init`], is
    /// not owned elsewhere, and stays live until the returned handle drops.
    pub(crate) unsafe fn from_raw(ptr: *mut flash_device) -> Self {
        Self {
            // SAFETY: `flash_device` is the first field of `FlashAllocation`.
            alloc: NonNull::new_unchecked(ptr.cast::<FlashAllocation>()),
            torn_down: false,
        }
    }

    /// Release ownership and return the C pointer.
    pub(crate) fn into_raw(self) -> *mut flash_device {
        let ptr = self.alloc.as_ptr().cast::<flash_device>();
        core::mem::forget(self);
        ptr
    }

    /// The live C pointer.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn as_ptr(&self) -> *mut flash_device {
        self.alloc.as_ptr().cast::<flash_device>()
    }

    /// Run `body` on the installed FTL under the handle lock.
    fn with_ftl<R>(&self, body: impl FnOnce(&mut (dyn Ftl + 'static)) -> R) -> Option<R> {
        // SAFETY: the handle owns a live allocation.
        unsafe { self.alloc.as_ref() }.with_ftl(body)
    }

    /// Run `body` on a shared borrow of the installed FTL under the handle
    /// lock.
    fn with_ftl_ref<R>(&self, body: impl FnOnce(&(dyn Ftl + 'static)) -> R) -> Option<R> {
        // SAFETY: the handle owns a live allocation.
        unsafe { self.alloc.as_ref() }.with_ftl_ref(body)
    }

    /// Open the FTL with `name` and `flags`.
    #[must_use]
    pub fn open(&mut self, name: Option<&CStr>, flags: c_int) -> c_int {
        // SAFETY: `&mut self` excludes concurrent data-path calls, and the
        // FTL opens its collector itself.
        unsafe {
            self.alloc
                .as_ref()
                .with_ftl_unlocked(|ftl| ftl.open(name, flags))
        }
        .unwrap_or(-libc::ENODEV)
    }

    /// Write `buffer` at byte `offset` through the installed FTL.
    #[must_use]
    pub fn write(&self, buffer: &mut [u8], offset: usize) -> isize {
        self.with_ftl(|ftl| ftl.write(buffer, offset))
            .unwrap_or(-(libc::ENODEV as isize))
    }

    /// Read into `buffer` at byte `offset` through the installed FTL.
    #[must_use]
    pub fn read(&self, buffer: &mut [u8], offset: usize) -> isize {
        self.with_ftl_ref(|ftl| ftl.read(buffer, offset))
            .unwrap_or(-(libc::ENODEV as isize))
    }

    /// Run an FTL ioctl command.
    #[must_use]
    pub fn ioctl(&self, request: c_uint) -> c_int {
        self.with_ftl(|ftl| ftl.ioctl(request))
            .unwrap_or(-libc::ENODEV)
    }

    /// Close the installed FTL.
    #[must_use]
    pub fn close(&mut self) -> c_int {
        // SAFETY: `&mut self` excludes concurrent data-path calls, and close
        // joins the collector this FTL started.
        unsafe { self.alloc.as_ref().with_ftl_unlocked(|ftl| ftl.close()) }.unwrap_or(-libc::ENODEV)
    }

    /// Tear down the installed FTL. A missing FTL is a no-op.
    pub fn teardown(&mut self) -> c_int {
        // SAFETY: teardown runs at module exit when no data-path call is
        // active. The FTL's close joins its own collector.
        let ret =
            unsafe { self.alloc.as_ref().with_ftl_unlocked(|ftl| ftl.teardown()) }.unwrap_or(0);
        self.torn_down = true;
        ret
    }

    /// Total size of the backing device.
    #[must_use]
    pub fn total_size(&self) -> Option<usize> {
        self.with_ftl_ref(|ftl| ftl.total_size()).flatten()
    }
}

impl Drop for FlashHandle {
    fn drop(&mut self) {
        if !self.torn_down {
            let _ = self.teardown();
        }
        // SAFETY: the handle is the sole owner of the allocation.
        drop(unsafe { Box::from_raw(self.alloc.as_ptr()) });
    }
}

/// Run `body` on the FTL behind a raw flash pointer.
///
/// # Safety
/// `flash` is `NULL` or a live flash handle.
unsafe fn raw_with_ftl<R>(
    flash: *mut flash_device,
    body: impl FnOnce(&mut (dyn Ftl + 'static)) -> R,
) -> Option<R> {
    if flash.is_null() {
        pr_err!("flash pointer doesn't exist");
        return None;
    }
    // SAFETY: the caller guarantees the pointer is a live `FlashAllocation`
    // whose first field is `flash_device`.
    let alloc = unsafe { &*flash.cast::<FlashAllocation>() };
    alloc.with_ftl(body)
}

/// Run `body` on a shared borrow of the FTL behind a raw flash pointer.
///
/// # Safety
/// `flash` is `NULL` or a live flash handle.
unsafe fn raw_with_ftl_ref<R>(
    flash: *mut flash_device,
    body: impl FnOnce(&(dyn Ftl + 'static)) -> R,
) -> Option<R> {
    if flash.is_null() {
        pr_err!("flash pointer doesn't exist");
        return None;
    }
    // SAFETY: the caller guarantees the pointer is a live `FlashAllocation`
    // whose first field is `flash_device`.
    let alloc = unsafe { &*flash.cast::<FlashAllocation>() };
    alloc.with_ftl_ref(body)
}

/// Run a lifecycle operation on the FTL behind a raw flash pointer without
/// taking the handle lock.
///
/// # Safety
/// `flash` is `NULL` or a live flash handle, and no other method is borrowing
/// the installed FTL.
unsafe fn raw_with_ftl_unlocked<R>(
    flash: *mut flash_device,
    body: impl FnOnce(&mut (dyn Ftl + 'static)) -> R,
) -> Option<R> {
    if flash.is_null() {
        pr_err!("flash pointer doesn't exist");
        return None;
    }
    // SAFETY: the caller guarantees a live allocation and exclusive access.
    let alloc = unsafe { &*flash.cast::<FlashAllocation>() };
    // SAFETY: the caller guarantees no concurrent FTL borrow.
    unsafe { alloc.with_ftl_unlocked(body) }
}

/// C's `open` callback: hand the open to the installed FTL.
unsafe extern "C" fn shim_open(
    flash: *mut flash_device,
    name: *const c_char,
    flags: c_int,
) -> c_int {
    // SAFETY: C passes NULL or a NUL terminated string.
    let name = if name.is_null() {
        None
    } else {
        // SAFETY: C passes NULL or a NUL terminated string.
        Some(unsafe { CStr::from_ptr(name) })
    };
    // SAFETY: open is a lifecycle call, so C keeps it exclusive with other
    // operations and the callback receives a live flash pointer.
    unsafe { raw_with_ftl_unlocked(flash, |ftl| ftl.open(name, flags)) }.unwrap_or(-libc::EINVAL)
}

/// C's `write` callback: copy the raw buffer view into the safe FTL call.
unsafe extern "C" fn shim_write(
    flash: *mut flash_device,
    buffer: *mut c_void,
    count: size_t,
    offset: off_t,
) -> ssize_t {
    let Ok(offset) = usize::try_from(offset) else {
        pr_err!("negative offset detected ({})", offset);
        return -(libc::EINVAL as ssize_t);
    };
    if buffer.is_null() && count != 0 {
        pr_err!("write buffer pointer is NULL");
        return -(libc::EINVAL as ssize_t);
    }
    let data = if count == 0 {
        &mut []
    } else {
        // SAFETY: the caller passed `count` writable bytes at `buffer`.
        unsafe { core::slice::from_raw_parts_mut(buffer.cast::<u8>(), count) }
    };
    // SAFETY: the callback receives a live flash pointer from C.
    unsafe { raw_with_ftl(flash, |ftl| ftl.write(data, offset)) }
        .unwrap_or(-(libc::EINVAL as isize)) as ssize_t
}

/// C's `read` callback: copy the raw buffer view into the safe FTL call.
unsafe extern "C" fn shim_read(
    flash: *mut flash_device,
    buffer: *mut c_void,
    count: size_t,
    offset: off_t,
) -> ssize_t {
    if buffer.is_null() {
        pr_err!("read buffer pointer is NULL");
        return -(libc::EINVAL as ssize_t);
    }
    let Ok(offset) = usize::try_from(offset) else {
        pr_err!("negative offset detected ({})", offset);
        return -(libc::EINVAL as ssize_t);
    };
    // SAFETY: the caller passed `count` writable bytes at `buffer`.
    let data = unsafe { core::slice::from_raw_parts_mut(buffer.cast::<u8>(), count) };
    // SAFETY: the callback receives a live flash pointer from C.
    unsafe { raw_with_ftl_ref(flash, |ftl| ftl.read(data, offset)) }
        .unwrap_or(-(libc::EINVAL as isize)) as ssize_t
}

/// C's `ioctl` callback.
unsafe extern "C" fn shim_ioctl(flash: *mut flash_device, request: c_uint) -> c_int {
    // SAFETY: the callback receives a live flash pointer from C.
    unsafe { raw_with_ftl(flash, |ftl| ftl.ioctl(request)) }.unwrap_or(-libc::EINVAL)
}

/// C's `close` callback.
unsafe extern "C" fn shim_close(flash: *mut flash_device) -> c_int {
    // SAFETY: close is a lifecycle call, so C keeps it exclusive with other
    // operations and the callback receives a live flash pointer.
    unsafe { raw_with_ftl_unlocked(flash, |ftl| ftl.close()) }.unwrap_or(-libc::EINVAL)
}

/// Query the backing device size of a live flash handle.
///
/// # Safety
/// `flash` is `NULL` or a live flash handle.
#[must_use]
pub unsafe fn flash_total_size(flash: *mut flash_device) -> Option<usize> {
    // SAFETY: the caller guarantees a live flash handle.
    unsafe { raw_with_ftl_ref(flash, |ftl| ftl.total_size()) }.flatten()
}

/// Initialize the flash layer, mirroring C's `flash_module_init`.
///
/// Allocates an empty handle for a submodule to attach to. A `NULL` output
/// pointer returns `-EINVAL`.
///
/// # Safety
/// `flash` is `NULL` or points to a writable `*mut flash_device`.
#[no_mangle]
pub unsafe extern "C" fn ffi_flash_module_init(
    flash: *mut *mut flash_device,
    _flags: u64,
) -> c_int {
    if flash.is_null() {
        pr_err!("flash output pointer is NULL");
        return -libc::EINVAL;
    }
    let handle = FlashHandle::empty();
    *flash = handle.into_raw();
    0
}

/// Release the flash handle, mirroring C's `flash_module_exit`.
///
/// `NULL` is a logged no-op returning `0`. The submodule teardown is
/// `module_exit`'s job.
///
/// # Safety
/// `flash` is `NULL` or came from [`ffi_flash_module_init`].
#[no_mangle]
pub unsafe extern "C" fn ffi_flash_module_exit(flash: *mut flash_device) -> c_int {
    if flash.is_null() {
        pr_err!("flash pointer is null detected");
        return 0;
    }
    // SAFETY: the caller passes a live handle from this module.
    drop(unsafe { FlashHandle::from_raw(flash) });
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::{offset_of, size_of};

    struct EchoFtl;
    impl Ftl for EchoFtl {
        fn open(&mut self, _name: Option<&CStr>, _flags: c_int) -> c_int {
            0
        }
        fn write(&mut self, buffer: &mut [u8], _offset: usize) -> isize {
            buffer.len() as isize
        }
        fn read(&self, buffer: &mut [u8], _offset: usize) -> isize {
            buffer.fill(0);
            buffer.len() as isize
        }
        fn ioctl(&mut self, _request: c_uint) -> c_int {
            0
        }
        fn close(&mut self) -> c_int {
            0
        }
        fn total_size(&self) -> Option<usize> {
            Some(4096)
        }
    }

    #[test]
    fn flash_layout_matches_c() {
        let ptr = size_of::<*const c_void>();
        assert_eq!(offset_of!(flash_device, f_op), 0);
        assert_eq!(offset_of!(flash_device, f_private), ptr);
        assert_eq!(offset_of!(flash_device, f_submodule_exit), 2 * ptr);
        assert_eq!(size_of::<flash_device>(), 3 * ptr);
        assert_eq!(size_of::<flash_operations>(), 5 * ptr);
    }

    #[test]
    fn ffi_init_and_exit_handle_null_and_empty_handles() {
        let mut flash: *mut flash_device = ptr::null_mut();
        assert_eq!(
            unsafe { ffi_flash_module_init(&mut flash, FLASH_DEFAULT_FLAG) },
            0
        );
        assert!(!flash.is_null());
        assert!(unsafe { (*flash).f_op.is_null() });
        assert!(unsafe { (*flash).f_private.is_null() });
        assert_eq!(unsafe { ffi_flash_module_exit(flash) }, 0);
        assert_eq!(
            unsafe { ffi_flash_module_init(ptr::null_mut(), FLASH_DEFAULT_FLAG) },
            -libc::EINVAL
        );
        assert_eq!(unsafe { ffi_flash_module_exit(ptr::null_mut()) }, 0);
    }

    #[test]
    fn callback_shims_dispatch_to_the_installed_ftl() {
        let handle = FlashHandle::new(Box::new(EchoFtl));
        let flash = handle.as_ptr();
        assert_eq!(unsafe { flash_total_size(flash) }, Some(4096));
        let ops = unsafe { &*(*flash).f_op };
        assert_eq!(unsafe { (ops.open.unwrap())(flash, ptr::null(), 0) }, 0);
        let mut buf = [1u8; 8];
        assert_eq!(
            unsafe { (ops.write.unwrap())(flash, buf.as_mut_ptr().cast(), buf.len(), 0) },
            8
        );
        assert_eq!(
            unsafe { (ops.read.unwrap())(flash, buf.as_mut_ptr().cast(), buf.len(), 0) },
            8
        );
        assert!(buf.iter().all(|byte| *byte == 0));
        assert_eq!(unsafe { (ops.ioctl.unwrap())(flash, 0) }, 0);
        assert_eq!(unsafe { (ops.close.unwrap())(flash) }, 0);
        drop(handle);
    }

    #[test]
    fn null_and_negative_arguments_are_rejected_at_the_boundary() {
        let handle = FlashHandle::new(Box::new(EchoFtl));
        let flash = handle.as_ptr();
        let ops = unsafe { &*(*flash).f_op };
        let mut buf = [0u8; 8];
        assert_eq!(
            unsafe { (ops.read.unwrap())(ptr::null_mut(), buf.as_mut_ptr().cast(), 8, 0) },
            -(libc::EINVAL as isize)
        );
        assert_eq!(
            unsafe { (ops.read.unwrap())(flash, ptr::null_mut(), 8, 0) },
            -(libc::EINVAL as isize)
        );
        assert_eq!(
            unsafe { (ops.write.unwrap())(flash, buf.as_mut_ptr().cast(), 8, -1) },
            -(libc::EINVAL as isize)
        );
    }
}
