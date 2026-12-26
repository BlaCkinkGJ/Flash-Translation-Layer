//! Flash control layer ported from `include/flash.h` + `interface/flash.c`.
//!
//! [`flash_device`] is the handle `module_init` hands out: the submodule vtable
//! (`f_op`), private data (`f_private`) and teardown (`f_submodule_exit`). It is
//! a `#[repr(C)]` mirror, so field offsets are the contract, pinned by
//! `layout_matches_c` and the `FLASH_STATIC_ASSERT`s in `include/flash.h`. The
//! page FTL installs its vtable through `f_op` (C's `__page_fops`).
//!
//! `FlashHandle` owns that allocation inside the crate. `module` and
//! `page_interface` pass the handle as a native type, and only the `ffi_*`
//! entry points at the bottom of this module convert to and from a raw
//! `*mut flash_device`.
//!
//! `interface/flash.c` is gone (Task 16), so this module is the only place a
//! handle is allocated and freed. The `ffi_` prefix marks the crate's C ABI.
//!
//! Deviations from C:
//! - `ffi_flash_module_init` rejects a `NULL` output with `-EINVAL` (C
//!   dereferences it) and cannot fail with `-ENOMEM` (`Box` aborts).
//! - `flags` is ignored, as C's `(void)flags` documents. The submodule consumes
//!   the flag word.

use core::ffi::{c_char, c_int, c_uint, c_void};
use core::ptr::{self, NonNull};
use libc::{off_t, size_t, ssize_t};

use crate::pr_err;

/// C's `FLASH_DEFAULT_FLAG`, the only flag the header defines.
pub const FLASH_DEFAULT_FLAG: u64 = 0;

/// Mirrors `struct flash_device`. A `NULL` `f_op` means no submodule is
/// installed yet, the state `flash_module_init` leaves behind.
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
/// this repo passes an extra argument (`integration-test.rs:322`,
/// `example/rw_example.rs:97`). Stable Rust cannot define a variadic function,
/// so the slot is narrowed to the request alone, keeping C's pointer-sized
/// field (`layout_matches_c`) while C tables keep their variadic pointer.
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

/// Heap allocation behind a [`FlashHandle`]. The C-visible `flash_device` is
/// the first field at offset zero, so the C pointer converts back with one
/// cast, and the native teardown lives beside it instead of in the C layout.
#[repr(C)]
struct FlashAllocation {
    flash: flash_device,
    native_exit: Option<fn(&mut FlashHandle) -> c_int>,
}

/// Owned native flash handle over the C ABI `flash_device` allocation.
pub(crate) struct FlashHandle {
    alloc: NonNull<FlashAllocation>,
}

impl FlashHandle {
    /// Allocate an empty flash handle with all three fields unset.
    pub(crate) fn new() -> Self {
        let handle = Box::new(FlashAllocation {
            flash: flash_device {
                f_op: ptr::null(),
                f_private: ptr::null_mut(),
                f_submodule_exit: None,
            },
            native_exit: None,
        });
        let ptr = Box::into_raw(handle);
        Self {
            // SAFETY: `Box::into_raw` never returns null.
            alloc: unsafe { NonNull::new_unchecked(ptr) },
        }
    }

    /// Take ownership of a raw handle at an FFI boundary.
    ///
    /// # Safety
    /// `ptr` came from [`Self::into_raw`], [`ffi_flash_module_init`] or a
    /// `module_init` handle, so it points at the first field of a
    /// `FlashAllocation`, and is not owned elsewhere.
    pub(crate) unsafe fn from_raw(ptr: *mut flash_device) -> Self {
        Self {
            // SAFETY: the caller guarantees `ptr` is non-null and comes from
            // this allocation shape.
            alloc: NonNull::new_unchecked(ptr.cast::<FlashAllocation>()),
        }
    }

    /// Give up ownership and return the raw C pointer.
    pub(crate) fn into_raw(self) -> *mut flash_device {
        // SAFETY: the handle owns a live allocation whose first field is
        // `flash`.
        let ptr = unsafe { core::ptr::addr_of_mut!((*self.alloc.as_ptr()).flash) };
        core::mem::forget(self);
        ptr
    }

    /// The live C handle pointer.
    #[must_use]
    pub(crate) fn as_ptr(&self) -> *mut flash_device {
        // SAFETY: the handle owns a live allocation whose first field is
        // `flash`.
        unsafe { core::ptr::addr_of_mut!((*self.alloc.as_ptr()).flash) }
    }

    /// Install the submodule's operations table.
    pub(crate) fn install_operations(&mut self, ops: &'static flash_operations) {
        // SAFETY: the handle owns a live allocation.
        unsafe { (*self.as_ptr()).f_op = ops as *const flash_operations };
    }

    /// Store the submodule's private state and return the C-visible pointer.
    pub(crate) fn install_state<T>(&mut self, state: Box<T>) {
        // SAFETY: the handle owns a live allocation.
        unsafe {
            (*self.as_ptr()).f_private = Box::into_raw(state).cast::<c_void>();
        }
    }

    /// Take the submodule's private state back at teardown.
    ///
    /// # Safety
    /// The installed state is a `Box<T>` of the same `T`.
    pub(crate) unsafe fn take_state<T>(&mut self) -> Option<Box<T>> {
        let flash = self.as_ptr();
        let ptr = (*flash).f_private;
        if ptr.is_null() {
            return None;
        }
        (*flash).f_private = ptr::null_mut();
        Some(Box::from_raw(ptr.cast::<T>()))
    }

    /// Install the C ABI `f_submodule_exit` hook for C consumers.
    pub(crate) fn set_submodule_exit(
        &mut self,
        exit: Option<unsafe extern "C" fn(*mut flash_device) -> c_int>,
    ) {
        // SAFETY: the handle owns a live allocation.
        unsafe { (*self.as_ptr()).f_submodule_exit = exit };
    }

    /// Store the native teardown used by `module_exit`.
    pub(crate) fn set_native_exit(&mut self, exit: fn(&mut FlashHandle) -> c_int) {
        // SAFETY: the handle owns a live allocation.
        unsafe { (*self.alloc.as_ptr()).native_exit = Some(exit) };
    }

    /// The native teardown stored by `module` for this handle.
    #[must_use]
    pub(crate) fn native_exit(&self) -> Option<fn(&mut FlashHandle) -> c_int> {
        // SAFETY: the handle owns a live allocation.
        unsafe { (*self.alloc.as_ptr()).native_exit }
    }
}

impl Drop for FlashHandle {
    fn drop(&mut self) {
        // SAFETY: the handle owns the allocation from `FlashHandle::new`.
        drop(unsafe { Box::from_raw(self.alloc.as_ptr()) });
    }
}

/// Initialize the flash layer, mirroring C's `flash_module_init`.
///
/// Allocates the handle and leaves its three fields empty for the submodule.
/// Returns `0` on success, or a negative value with `*flash` untouched.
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

    let handle = FlashHandle::new();
    *flash = handle.into_raw();

    0
}

/// Release the flash handle, mirroring C's `flash_module_exit`.
///
/// A `NULL` handle is a logged no-op returning `0`. The submodule's own
/// teardown is `module_exit`'s job.
///
/// # Safety
/// `flash` came from [`ffi_flash_module_init`] and no submodule is using it.
#[no_mangle]
pub unsafe extern "C" fn ffi_flash_module_exit(flash: *mut flash_device) -> c_int {
    if flash.is_null() {
        pr_err!("flash pointer is null detected");
        return 0;
    }

    drop(FlashHandle::from_raw(flash));
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::{offset_of, size_of};

    const PTR: usize = size_of::<*const c_void>();

    fn init_flash() -> *mut flash_device {
        let mut flash: *mut flash_device = ptr::null_mut();
        let ret = unsafe { ffi_flash_module_init(&mut flash, FLASH_DEFAULT_FLAG) };
        assert_eq!(ret, 0, "flash module init");
        assert!(!flash.is_null());
        flash
    }

    #[test]
    fn layout_matches_c() {
        assert_eq!(offset_of!(flash_device, f_op), 0);
        assert_eq!(offset_of!(flash_device, f_private), PTR);
        assert_eq!(offset_of!(flash_device, f_submodule_exit), 2 * PTR);
        assert_eq!(size_of::<flash_device>(), 3 * PTR);

        assert_eq!(offset_of!(flash_operations, open), 0);
        assert_eq!(offset_of!(flash_operations, write), PTR);
        assert_eq!(offset_of!(flash_operations, read), 2 * PTR);
        assert_eq!(offset_of!(flash_operations, ioctl), 3 * PTR);
        assert_eq!(offset_of!(flash_operations, close), 4 * PTR);
        assert_eq!(size_of::<flash_operations>(), 5 * PTR);
    }

    #[test]
    fn init_hands_back_an_empty_handle_and_exit_releases_it() {
        let flash = init_flash();

        unsafe {
            assert!((*flash).f_op.is_null());
            assert!((*flash).f_private.is_null());
            assert!((*flash).f_submodule_exit.is_none());
            assert_eq!(ffi_flash_module_exit(flash), 0);
        }
    }

    #[test]
    fn init_rejects_a_null_output_pointer() {
        assert_eq!(
            unsafe { ffi_flash_module_init(ptr::null_mut(), FLASH_DEFAULT_FLAG) },
            -libc::EINVAL
        );
    }

    #[test]
    fn exit_tolerates_a_null_device() {
        assert_eq!(unsafe { ffi_flash_module_exit(ptr::null_mut()) }, 0);
    }

    unsafe extern "C" fn mark_exit(flash: *mut flash_device) -> c_int {
        assert!(!flash.is_null());
        42
    }

    #[test]
    fn accessors_carry_the_submodule_state() {
        static OPS: flash_operations = flash_operations {
            open: None,
            write: None,
            read: None,
            ioctl: None,
            close: None,
        };
        let flash = init_flash();

        unsafe {
            let mut handle = FlashHandle::from_raw(flash);
            handle.install_operations(&OPS);
            handle.install_state(Box::new(17usize));
            handle.set_submodule_exit(Some(mark_exit));

            assert_eq!((*flash).f_op, &OPS as *const flash_operations);
            assert!(!(*flash).f_private.is_null());

            let exit = (*flash).f_submodule_exit.expect("submodule exit installed");
            assert_eq!(exit(flash), 42);

            let state = handle.take_state::<usize>().expect("installed state");
            assert_eq!(*state, 17);
            assert!((*flash).f_private.is_null());

            let flash = handle.into_raw();
            assert_eq!(ffi_flash_module_exit(flash), 0);
        }
    }
}
