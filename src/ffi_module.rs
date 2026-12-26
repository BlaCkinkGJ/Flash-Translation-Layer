//! C ABI entry points for module initialization and teardown.
//!
//! These are the only module symbols declared in `include/module.h`. They
//! convert between C `flash_device` pointers and the native [`FlashHandle`].

use core::ffi::c_int;
use core::ptr;

use crate::ffi_flash::{self, flash_device};
use crate::flash::FlashHandle;
use crate::module;
use crate::{pr_err, pr_info};

/// Initialize a module.
///
/// Returns `0` on success and a negative value on failure. A failed init
/// leaves `*flash` set to `NULL`.
///
/// # Safety
/// `flash` is `NULL` or points to a writable `*mut flash_device`.
#[no_mangle]
pub unsafe extern "C" fn ffi_module_init(
    modnum: c_int,
    flash: *mut *mut flash_device,
    flags: u64,
) -> c_int {
    if flash.is_null() {
        pr_err!("flash output pointer is NULL");
        return -libc::EINVAL;
    }

    match module::init(modnum, flags) {
        Ok(handle) => {
            *flash = ffi_flash::wrap(handle);
            0
        }
        Err(err) => {
            *flash = ptr::null_mut();
            err
        }
    }
}

/// Free the module's resources.
///
/// Submodule teardown runs first. A teardown failure returns its status and
/// keeps the handle alive for a retry. A `NULL` handle is a logged no-op.
///
/// # Safety
/// `flash` is `NULL` or came from [`ffi_module_init`].
#[no_mangle]
pub unsafe extern "C" fn ffi_module_exit(flash: *mut flash_device) -> c_int {
    if flash.is_null() {
        pr_err!("flash pointer is NULL");
        return 0;
    }

    // SAFETY: the caller passes a live handle from this module and keeps it
    // exclusive during teardown.
    let ret = unsafe { ffi_flash::handle_mut(flash) }
        .map(FlashHandle::teardown)
        .unwrap_or(-libc::EINVAL);
    if ret != 0 {
        pr_err!("submodule resources free failed");
        return ret;
    }
    pr_info!("submodule deallocates success");
    pr_info!("flash deallocates success");
    // SAFETY: teardown succeeded, so the wrapper and its handle are released.
    unsafe { ffi_flash::release(flash) };
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffi_flash;
    use crate::ftl::Ftl;
    use crate::module::{self, MODULE_COUNT, PAGE_FTL_MODULE};
    use core::ffi::c_uint;
    use std::ffi::CStr;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockFtl<const SLOT: usize>;

    static CALLS: [AtomicUsize; 4] = [
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
    ];
    static TEARDOWNS: [AtomicUsize; 4] = [
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
    ];
    static INIT_ERRORS: [AtomicUsize; 4] = [
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
    ];
    static EXIT_ERRORS: [AtomicUsize; 4] = [
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
    ];

    impl<const SLOT: usize> Ftl for MockFtl<SLOT> {
        fn open(&mut self, _name: Option<&CStr>, _flags: c_int) -> c_int {
            0
        }

        fn write(&mut self, buffer: &mut [u8], _offset: usize) -> isize {
            buffer.len() as isize
        }

        fn read(&self, buffer: &mut [u8], _offset: usize) -> isize {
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

        fn teardown(&mut self) -> c_int {
            TEARDOWNS[SLOT].fetch_add(1, Ordering::SeqCst);
            let err = EXIT_ERRORS[SLOT].load(Ordering::SeqCst);
            if err == 0 {
                0
            } else {
                -(err as c_int)
            }
        }
    }

    fn mock_init<const SLOT: usize>(_flags: u64) -> Result<Box<dyn Ftl>, c_int> {
        CALLS[SLOT].fetch_add(1, Ordering::SeqCst);
        let err = INIT_ERRORS[SLOT].load(Ordering::SeqCst);
        if err == 0 {
            Ok(Box::new(MockFtl::<SLOT>))
        } else {
            Err(-(err as c_int))
        }
    }

    fn entry<const SLOT: usize>() -> Option<crate::module::SubmoduleInitFn> {
        Some(mock_init::<SLOT>)
    }

    const DISPATCH: usize = 0;
    const RANGE: usize = 1;
    const INIT_FAILURE: usize = 2;
    const EXIT_FAILURE: usize = 3;

    #[test]
    fn init_dispatches_and_exit_runs_teardown_once() {
        let table = [entry::<DISPATCH>()];
        let handle = module::module_init_with(&table, PAGE_FTL_MODULE, 0).expect("module init");
        assert_eq!(CALLS[DISPATCH].load(Ordering::SeqCst), 1);
        let flash = ffi_flash::wrap(handle);

        // SAFETY: `flash` is the live handle created above.
        assert_eq!(unsafe { ffi_module_exit(flash) }, 0);
        assert_eq!(TEARDOWNS[DISPATCH].load(Ordering::SeqCst), 1);
    }

    #[test]
    fn init_reports_missing_and_out_of_range_modules() {
        let missing = [None];
        assert_eq!(
            module::module_init_with(&missing, PAGE_FTL_MODULE, 0).err(),
            Some(-libc::ENODEV)
        );

        let table = [entry::<RANGE>()];
        assert_eq!(
            module::module_init_with(&table, MODULE_COUNT as c_int, 0).err(),
            Some(-libc::EINVAL)
        );
        assert_eq!(
            module::module_init_with(&table, -1, 0).err(),
            Some(-libc::EINVAL)
        );
        assert_eq!(CALLS[RANGE].load(Ordering::SeqCst), 0);
    }

    #[test]
    fn init_propagates_factory_failure_without_creating_a_handle() {
        let table = [entry::<INIT_FAILURE>()];
        INIT_ERRORS[INIT_FAILURE].store(libc::ENOMEM as usize, Ordering::SeqCst);
        assert_eq!(
            module::module_init_with(&table, PAGE_FTL_MODULE, 0).err(),
            Some(-libc::ENOMEM)
        );
    }

    #[test]
    fn exit_failure_keeps_the_handle_for_a_retry() {
        let table = [entry::<EXIT_FAILURE>()];
        let handle = module::module_init_with(&table, PAGE_FTL_MODULE, 0).expect("module init");
        let flash = ffi_flash::wrap(handle);
        EXIT_ERRORS[EXIT_FAILURE].store(libc::EIO as usize, Ordering::SeqCst);
        // SAFETY: `flash` is the live handle created above.
        assert_eq!(unsafe { ffi_module_exit(flash) }, -libc::EIO);

        EXIT_ERRORS[EXIT_FAILURE].store(0, Ordering::SeqCst);
        // SAFETY: a failed teardown kept the handle live for this retry.
        assert_eq!(unsafe { ffi_module_exit(flash) }, 0);
        assert_eq!(TEARDOWNS[EXIT_FAILURE].load(Ordering::SeqCst), 2);
    }

    #[test]
    fn ffi_entry_points_handle_null_and_bad_module_numbers() {
        // SAFETY: a NULL output pointer is rejected before any write.
        assert_eq!(
            unsafe { ffi_module_init(PAGE_FTL_MODULE, ptr::null_mut(), 0) },
            -libc::EINVAL
        );
        let mut flash: *mut flash_device = ptr::null_mut();
        // SAFETY: `flash` is writable storage and the module number is out of range.
        assert_eq!(
            unsafe { ffi_module_init(MODULE_COUNT as c_int, &mut flash, 0) },
            -libc::EINVAL
        );
        assert!(flash.is_null());
        // SAFETY: NULL is the documented no-op input.
        assert_eq!(unsafe { ffi_module_exit(ptr::null_mut()) }, 0);
    }
}
