//! C ABI boundary for flash handles.
//!
//! [`flash_device`] and [`flash_operations`] are the public C layouts from
//! `include/flash.h`. The shims convert raw C arguments into slices and
//! `Option<&CStr>` before calling the safe [`FlashHandle`] interface in
//! [`crate::flash`]. This module is the only place in the flash layer that
//! creates or dereferences raw flash pointers.

use core::ffi::{c_char, c_int, c_uint, c_void};
use core::ptr;
use std::ffi::CStr;

use libc::{off_t, size_t, ssize_t};

use crate::flash::FlashHandle;
use crate::pr_err;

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
    /// Flush pending writes, C's `flush`.
    pub flush: Option<unsafe extern "C" fn(*mut flash_device) -> c_int>,
}

/// C-visible operations table installed on every live flash handle.
static FLASH_OPS: flash_operations = flash_operations {
    open: Some(shim_open),
    write: Some(shim_write),
    read: Some(shim_read),
    ioctl: Some(shim_ioctl),
    close: Some(shim_close),
    flush: Some(shim_flush),
};

/// Allocation handed to C: the C layout first, then the native handle.
#[repr(C)]
struct FfiFlash {
    flash: flash_device,
    handle: FlashHandle,
}

/// Wrap a native flash handle in its C layout.
pub(crate) fn wrap(handle: FlashHandle) -> *mut flash_device {
    let has_ftl = handle.has_ftl();
    let raw = Box::into_raw(Box::new(FfiFlash {
        flash: flash_device {
            f_op: if has_ftl { &FLASH_OPS } else { ptr::null() },
            f_private: ptr::null_mut(),
            f_submodule_exit: None,
        },
        handle,
    }));
    if has_ftl {
        // SAFETY: `raw` points to a fresh live `FfiFlash`, and `handle` stays
        // at a stable address inside the boxed wrapper.
        unsafe {
            (*raw).flash.f_private = ptr::addr_of_mut!((*raw).handle).cast::<c_void>();
        }
    }
    raw.cast::<flash_device>()
}

/// Borrow the native handle behind a live C wrapper.
///
/// # Safety
/// `flash` is a live pointer from [`wrap`], and no other method is using it.
pub(crate) unsafe fn handle_mut<'a>(flash: *mut flash_device) -> Option<&'a mut FlashHandle> {
    // SAFETY: the caller guarantees a live wrapper pointer and exclusive use.
    unsafe { raw_flash_mut(flash) }.map(|ffi| &mut ffi.handle)
}

/// Free a C wrapper after its handle is torn down.
///
/// # Safety
/// `flash` came from [`wrap`], is not owned elsewhere, and is valid.
pub(crate) unsafe fn release(flash: *mut flash_device) {
    // SAFETY: the caller guarantees a live pointer from `wrap` with unique
    // ownership.
    drop(unsafe { Box::from_raw(flash.cast::<FfiFlash>()) });
}

/// Borrow the wrapper behind a live flash pointer.
///
/// # Safety
/// `flash` is `NULL` or a live pointer from [`wrap`].
unsafe fn raw_flash<'a>(flash: *mut flash_device) -> Option<&'a FfiFlash> {
    if flash.is_null() {
        pr_err!("flash pointer doesn't exist");
        return None;
    }
    // SAFETY: the caller guarantees a live wrapper pointer.
    Some(unsafe { &*flash.cast::<FfiFlash>() })
}

/// Borrow the wrapper mutably for a lifecycle operation.
///
/// # Safety
/// `flash` is `NULL` or a live pointer from [`wrap`], and no other method is
/// using the handle.
unsafe fn raw_flash_mut<'a>(flash: *mut flash_device) -> Option<&'a mut FfiFlash> {
    if flash.is_null() {
        pr_err!("flash pointer doesn't exist");
        return None;
    }
    // SAFETY: the caller guarantees a live wrapper pointer and exclusive use.
    Some(unsafe { &mut *flash.cast::<FfiFlash>() })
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
    // operations.
    unsafe { raw_flash_mut(flash) }
        .map(|ffi| ffi.handle.open(name, flags))
        .unwrap_or(-libc::EINVAL)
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
    unsafe { raw_flash(flash) }
        .map(|ffi| ffi.handle.write(data, offset))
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
    unsafe { raw_flash(flash) }
        .map(|ffi| ffi.handle.read(data, offset))
        .unwrap_or(-(libc::EINVAL as isize)) as ssize_t
}

/// C's `ioctl` callback.
unsafe extern "C" fn shim_ioctl(flash: *mut flash_device, request: c_uint) -> c_int {
    // SAFETY: the callback receives a live flash pointer from C.
    unsafe { raw_flash(flash) }
        .map(|ffi| ffi.handle.ioctl(request))
        .unwrap_or(-libc::EINVAL)
}

/// C's `close` callback.
unsafe extern "C" fn shim_close(flash: *mut flash_device) -> c_int {
    // SAFETY: close is a lifecycle call, so C keeps it exclusive with other
    // operations.
    unsafe { raw_flash_mut(flash) }
        .map(|ffi| ffi.handle.close())
        .unwrap_or(-libc::EINVAL)
}

/// C's `flush` callback.
unsafe extern "C" fn shim_flush(flash: *mut flash_device) -> c_int {
    // SAFETY: the callback receives a live flash pointer from C.
    unsafe { raw_flash(flash) }
        .map(|ffi| ffi.handle.flush())
        .unwrap_or(-libc::EINVAL)
}

/// Query the backing device size of a live flash handle.
///
/// # Safety
/// `flash` is `NULL` or a live flash handle.
#[must_use]
pub unsafe fn flash_total_size(flash: *mut flash_device) -> Option<usize> {
    // SAFETY: the caller guarantees a live flash handle.
    unsafe { raw_flash(flash) }.and_then(|ffi| ffi.handle.total_size())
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
    let handle = FlashHandle::default();
    *flash = wrap(handle);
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
    unsafe { release(flash) };
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::ffi::c_int;
    use core::mem;

    struct EchoFtl;

    impl crate::ftl::Ftl for EchoFtl {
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

        fn flush(&mut self) -> c_int {
            0
        }

        fn total_size(&self) -> Option<usize> {
            Some(4096)
        }
    }

    #[test]
    fn layout_matches_c() {
        let ptr = mem::size_of::<*const c_void>();
        assert_eq!(mem::offset_of!(flash_device, f_op), 0);
        assert_eq!(mem::offset_of!(flash_device, f_private), ptr);
        assert_eq!(mem::offset_of!(flash_device, f_submodule_exit), 2 * ptr);
        assert_eq!(mem::size_of::<flash_device>(), 3 * ptr);
        assert_eq!(mem::offset_of!(flash_operations, open), 0);
        assert_eq!(mem::offset_of!(flash_operations, write), ptr);
        assert_eq!(mem::offset_of!(flash_operations, read), 2 * ptr);
        assert_eq!(mem::offset_of!(flash_operations, ioctl), 3 * ptr);
        assert_eq!(mem::offset_of!(flash_operations, close), 4 * ptr);
        assert_eq!(mem::offset_of!(flash_operations, flush), 5 * ptr);
        assert_eq!(mem::size_of::<flash_operations>(), 6 * ptr);
    }

    #[test]
    fn ffi_init_and_exit_handle_null_and_empty_handles() {
        let mut flash: *mut flash_device = ptr::null_mut();
        // SAFETY: `flash` is a writable out pointer and the flags are the
        // default build's flags.
        assert_eq!(
            unsafe { ffi_flash_module_init(&mut flash, crate::flash::FLASH_DEFAULT_FLAG) },
            0
        );
        assert!(!flash.is_null());
        // SAFETY: `flash` is the live handle just initialized.
        assert!(unsafe { (*flash).f_op.is_null() });
        // SAFETY: `flash` is the live handle just initialized.
        assert!(unsafe { (*flash).f_private.is_null() });
        // SAFETY: `flash` is the live handle just initialized.
        assert_eq!(unsafe { ffi_flash_module_exit(flash) }, 0);
        // SAFETY: the output pointer is NULL, which the function rejects.
        assert_eq!(
            unsafe { ffi_flash_module_init(ptr::null_mut(), crate::flash::FLASH_DEFAULT_FLAG) },
            -libc::EINVAL
        );
        // SAFETY: NULL is the documented no-op input.
        assert_eq!(unsafe { ffi_flash_module_exit(ptr::null_mut()) }, 0);
    }

    #[test]
    fn callback_shims_dispatch_to_the_installed_ftl() {
        let flash = wrap(FlashHandle::new(Box::new(EchoFtl)));
        // SAFETY: `flash` is a live handle from `wrap`.
        assert_eq!(unsafe { flash_total_size(flash) }, Some(4096));
        // SAFETY: `flash` is live and its `f_op` points to the static
        // `FLASH_OPS`.
        let ops = unsafe { &*(*flash).f_op };
        // SAFETY: `flash` is live, `open` is the installed shim, and a NULL
        // name is allowed.
        assert_eq!(unsafe { (ops.open.unwrap())(flash, ptr::null(), 0) }, 0);
        let mut buf = [1u8; 8];
        // SAFETY: `flash` is live, `write` is the installed shim, and `buf` is
        // eight writable bytes.
        assert_eq!(
            unsafe { (ops.write.unwrap())(flash, buf.as_mut_ptr().cast(), buf.len(), 0) },
            8
        );
        // SAFETY: `flash` is live, `read` is the installed shim, and `buf` is
        // eight writable bytes.
        assert_eq!(
            unsafe { (ops.read.unwrap())(flash, buf.as_mut_ptr().cast(), buf.len(), 0) },
            8
        );
        assert!(buf.iter().all(|byte| *byte == 0));
        // SAFETY: `flash` is live and `ioctl` is the installed shim.
        assert_eq!(unsafe { (ops.ioctl.unwrap())(flash, 0) }, 0);
        // SAFETY: `flash` is live and `close` is the installed shim.
        assert_eq!(unsafe { (ops.close.unwrap())(flash) }, 0);
        // SAFETY: `flash` is live and `flush` is the installed shim.
        assert_eq!(unsafe { (ops.flush.unwrap())(flash) }, 0);
        // SAFETY: `flash` is the live handle from `wrap`.
        assert_eq!(unsafe { ffi_flash_module_exit(flash) }, 0);
    }

    #[test]
    fn null_and_negative_arguments_are_rejected_at_the_boundary() {
        let flash = wrap(FlashHandle::new(Box::new(EchoFtl)));
        // SAFETY: `flash` is live and its `f_op` points to the static
        // `FLASH_OPS`.
        let ops = unsafe { &*(*flash).f_op };
        let mut buf = [0u8; 8];
        // SAFETY: a NULL handle is rejected before any dereference.
        assert_eq!(
            unsafe { (ops.read.unwrap())(ptr::null_mut(), buf.as_mut_ptr().cast(), 8, 0) },
            -(libc::EINVAL as isize)
        );
        // SAFETY: `flash` is live and `read` rejects a NULL buffer.
        assert_eq!(
            unsafe { (ops.read.unwrap())(flash, ptr::null_mut(), 8, 0) },
            -(libc::EINVAL as isize)
        );
        // SAFETY: `flash` is live and `write` rejects a negative offset.
        assert_eq!(
            unsafe { (ops.write.unwrap())(flash, buf.as_mut_ptr().cast(), 8, -1) },
            -(libc::EINVAL as isize)
        );
        // SAFETY: a NULL handle is rejected before any dereference.
        assert_eq!(
            unsafe { (ops.flush.unwrap())(ptr::null_mut()) },
            -libc::EINVAL
        );
        // SAFETY: `flash` is the live handle from `wrap`.
        assert_eq!(unsafe { ffi_flash_module_exit(flash) }, 0);
    }
}
