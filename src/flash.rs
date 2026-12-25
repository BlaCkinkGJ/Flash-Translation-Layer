//! Flash control layer ported from `include/flash.h` + `interface/flash.c`.
//!
//! [`flash_device`] is the handle `module_init` hands out: the submodule vtable
//! (`f_op`), private data (`f_private`) and teardown (`f_submodule_exit`). It is
//! a `#[repr(C)]` mirror, so field offsets are the contract, pinned by
//! `layout_matches_c` and the `FLASH_STATIC_ASSERT`s in `include/flash.h`. The
//! page FTL installs its vtable through `f_op` (C's `__page_fops`).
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
use core::ptr;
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

impl flash_device {
    /// Install a submodule's vtable (C's `flash->f_op = &__page_fops`).
    ///
    /// # Safety
    /// `ops` outlives this flash device, which is how C's `static const`
    /// tables behave.
    pub unsafe fn set_operations(&mut self, ops: *const flash_operations) {
        self.f_op = ops;
    }

    /// Hand the submodule's own state to the flash handle (C's `f_private`).
    ///
    /// # Safety
    /// `private` is the pointer the submodule will hand back to its own
    /// operations.
    pub unsafe fn set_private(&mut self, private: *mut c_void) {
        self.f_private = private;
    }

    /// Install the submodule's teardown, run by [`crate::module::ffi_module_exit`]
    /// and by C's `module_exit`.
    ///
    /// # Safety
    /// `exit` accepts this flash device and releases only what the submodule
    /// allocated.
    pub unsafe fn set_submodule_exit(
        &mut self,
        exit: Option<unsafe extern "C" fn(*mut flash_device) -> c_int>,
    ) {
        self.f_submodule_exit = exit;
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

    let handle: Box<flash_device> = Box::new(flash_device {
        f_op: ptr::null(),
        f_private: ptr::null_mut(),
        f_submodule_exit: None,
    });
    *flash = Box::into_raw(handle);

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

    drop(Box::from_raw(flash));
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::{offset_of, size_of};
    use core::ptr;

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
        let marker = 0x5a5a_usize as *mut c_void;

        unsafe {
            (*flash).set_operations(&OPS);
            (*flash).set_private(marker);
            (*flash).set_submodule_exit(Some(mark_exit));

            assert_eq!((*flash).f_op, &OPS as *const flash_operations);
            assert_eq!((*flash).f_private, marker);

            let exit = (*flash).f_submodule_exit.expect("submodule exit installed");
            assert_eq!(exit(flash), 42);

            assert_eq!(ffi_flash_module_exit(flash), 0);
        }
    }
}
