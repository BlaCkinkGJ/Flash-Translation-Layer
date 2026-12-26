//! Module dispatch ported from `interface/module.c` (deleted in Task 16), plus
//! the `include/module.h` that still declares the C surface.
//!
//! [`ffi_module_init`] builds a `FlashHandle` and hands it to the native
//! submodule `modnum` selects. The flag word doubles as the device module
//! number, because the page FTL module reads the backend out of `flags`
//! (`RAMDISK_MODULE` in `integration-test.c`). The flash layer ignores it.
//!
//! The submodule table holds native init and exit functions. The page FTL
//! module installs its operations table and state through `FlashHandle`
//! methods, so module code passes no raw `flash_device` pointers and calls no
//! `ffi_*` entry point internally. The `ffi_` prefix on the two public
//! functions below marks the crate's C ABI surface.
//!
//! Deviations from C:
//! - An out of range `modnum` returns `-EINVAL` (C indexes `submodule_init[]`
//!   unchecked and reads off the table). A missing submodule returns `-ENODEV`
//!   (C calls the `NULL` entry).
//! - A `NULL` flash output returns `-EINVAL` (C dereferences it). A `NULL`
//!   handle to [`ffi_module_exit`] is a logged no-op returning `0`. C's
//!   `module_exit` dereferences it.
//! - A failing submodule init releases the handle and clears the output (C
//!   returns the error and leaks it).
//! - The `modnum` range check runs before allocation, so a bad module number
//!   costs nothing.

use core::ffi::c_int;
use core::ptr;

use crate::flash::{flash_device, FlashHandle};
use crate::{pr_err, pr_info};

/// C's `PAGE_FTL_MODULE`, the only module number the header defines.
pub const PAGE_FTL_MODULE: c_int = 0;

/// Number of entries in C's `submodule_init[]`.
pub const MODULE_COUNT: usize = 1;

/// Native init function of one submodule.
pub(crate) type SubmoduleInitFn = fn(&mut FlashHandle, u64) -> c_int;

/// Native exit function of one submodule.
pub(crate) type SubmoduleExitFn = fn(&mut FlashHandle) -> c_int;

/// One native submodule table entry.
pub(crate) struct SubmoduleEntry {
    init: SubmoduleInitFn,
    exit: SubmoduleExitFn,
}

/// C's `submodule_init[]`, indexed by the `modnum` argument of
/// [`ffi_module_init`].
static SUBMODULE_INIT: [Option<SubmoduleEntry>; MODULE_COUNT] = [Some(SubmoduleEntry {
    init: crate::ftl::page_interface::init_module,
    exit: crate::ftl::page_interface::exit_module,
})];

/// Dispatch through `table`, the native body of [`ffi_module_init`]. The table
/// is a parameter so tests can inject a mock submodule.
fn module_init_with(
    table: &[Option<SubmoduleEntry>],
    modnum: c_int,
    flags: u64,
) -> Result<FlashHandle, c_int> {
    if modnum < 0 || modnum.unsigned_abs() as usize >= table.len() {
        // C indexes submodule_init[modnum] unchecked.
        pr_err!("unknown module (modnum: {})", modnum);
        return Err(-libc::EINVAL);
    }

    let Some(entry) = table[modnum as usize].as_ref() else {
        pr_err!("no submodule for this module (modnum: {})", modnum);
        return Err(-libc::ENODEV);
    };

    let mut flash = FlashHandle::new();
    let ret = (entry.init)(&mut flash, flags);
    if ret != 0 {
        pr_err!("submodule initialize failed");
        return Err(ret);
    }
    flash.set_native_exit(entry.exit);
    Ok(flash)
}

/// Initialize a module, mirroring C's `module_init`.
///
/// Returns `0` on success and a negative value on failure, in which case the
/// flash handle is released and `*flash` is `NULL`.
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

    match module_init_with(&SUBMODULE_INIT, modnum, flags) {
        Ok(handle) => {
            pr_info!("flash initialize success");
            pr_info!("submodule initialize success");
            *flash = handle.into_raw();
            0
        }
        Err(err) => {
            *flash = ptr::null_mut();
            err
        }
    }
}

/// Free the module's resources, mirroring C's `module_exit`.
///
/// Submodule teardown runs first and a failure stops there, keeping the handle
/// usable for a retry, exactly as in C. A `NULL` handle is a logged no-op
/// returning `0` (C dereferences it).
///
/// # Safety
/// `flash` is `NULL` or came from [`ffi_module_init`].
#[no_mangle]
pub unsafe extern "C" fn ffi_module_exit(flash: *mut flash_device) -> c_int {
    if flash.is_null() {
        pr_err!("flash pointer is NULL");
        return 0;
    }

    let mut handle = FlashHandle::from_raw(flash);
    if let Some(exit) = handle.native_exit() {
        let ret = exit(&mut handle);
        if ret != 0 {
            pr_err!("submodule resources free failed");
            core::mem::forget(handle);
            return ret;
        }
        pr_info!("submodule deallocates success");
    }
    pr_info!("flash deallocates success");
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicUsize, Ordering};

    const MARKER: usize = 0x5a5a;

    /// Per-test mock state, one slot each, so parallel tests cannot observe
    /// each other.
    struct Mock {
        calls: AtomicUsize,
        exits: AtomicUsize,
        init_error: AtomicUsize,
        exit_error: AtomicUsize,
    }

    impl Mock {
        const fn new() -> Self {
            Self {
                calls: AtomicUsize::new(0),
                exits: AtomicUsize::new(0),
                init_error: AtomicUsize::new(0),
                exit_error: AtomicUsize::new(0),
            }
        }
    }

    const DISPATCH: usize = 0;
    const RANGE: usize = 1;
    const INIT_FAILURE: usize = 2;
    const EXIT_FAILURE: usize = 3;

    static MOCKS: [Mock; 4] = [Mock::new(), Mock::new(), Mock::new(), Mock::new()];

    fn mock_init<const SLOT: usize>(flash: &mut FlashHandle, _flags: u64) -> c_int {
        MOCKS[SLOT].calls.fetch_add(1, Ordering::SeqCst);

        let error = MOCKS[SLOT].init_error.load(Ordering::SeqCst);
        if error != 0 {
            return -(error as c_int);
        }

        flash.install_state(Box::new(MARKER));
        0
    }

    fn mock_exit<const SLOT: usize>(flash: &mut FlashHandle) -> c_int {
        MOCKS[SLOT].exits.fetch_add(1, Ordering::SeqCst);

        let error = MOCKS[SLOT].exit_error.load(Ordering::SeqCst);
        if error != 0 {
            return -(error as c_int);
        }
        // SAFETY: the matching init installed a `Box<usize>`.
        let state = unsafe { flash.take_state::<usize>() };
        assert_eq!(state.as_deref(), Some(&MARKER));
        0
    }

    fn entry<const SLOT: usize>() -> Option<SubmoduleEntry> {
        Some(SubmoduleEntry {
            init: mock_init::<SLOT>,
            exit: mock_exit::<SLOT>,
        })
    }

    #[test]
    fn init_dispatches_the_submodule_and_exit_runs_its_teardown() {
        let table: [Option<SubmoduleEntry>; MODULE_COUNT] = [entry::<DISPATCH>()];
        let handle = module_init_with(&table, PAGE_FTL_MODULE, 0).expect("module init");
        assert_eq!(MOCKS[DISPATCH].calls.load(Ordering::SeqCst), 1);
        assert!(!handle.as_ptr().is_null());

        let flash = handle.into_raw();
        assert_eq!(unsafe { ffi_module_exit(flash) }, 0);
        assert_eq!(MOCKS[DISPATCH].exits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn init_reports_a_missing_submodule_without_leaking_the_flash() {
        let table = [None];
        let ret = module_init_with(&table, PAGE_FTL_MODULE, 0);
        assert_eq!(ret.err(), Some(-libc::ENODEV));
    }

    #[test]
    fn init_rejects_an_out_of_range_module_number() {
        let table: [Option<SubmoduleEntry>; MODULE_COUNT] = [entry::<RANGE>()];
        assert_eq!(
            module_init_with(&table, MODULE_COUNT as c_int, 0).err(),
            Some(-libc::EINVAL)
        );
        assert_eq!(module_init_with(&table, -1, 0).err(), Some(-libc::EINVAL));
        assert_eq!(MOCKS[RANGE].calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn init_rejects_a_null_output_pointer() {
        assert_eq!(
            unsafe { ffi_module_init(PAGE_FTL_MODULE, ptr::null_mut(), 0) },
            -libc::EINVAL
        );
    }

    #[test]
    fn a_failing_submodule_init_is_propagated_and_the_flash_is_released() {
        let table: [Option<SubmoduleEntry>; MODULE_COUNT] = [entry::<INIT_FAILURE>()];
        MOCKS[INIT_FAILURE]
            .init_error
            .store(libc::ENOMEM as usize, Ordering::SeqCst);
        assert_eq!(
            module_init_with(&table, PAGE_FTL_MODULE, 0).err(),
            Some(-libc::ENOMEM)
        );
        assert_eq!(MOCKS[INIT_FAILURE].calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_failing_submodule_exit_stops_before_the_flash_is_freed() {
        let table: [Option<SubmoduleEntry>; MODULE_COUNT] = [entry::<EXIT_FAILURE>()];
        let handle = module_init_with(&table, PAGE_FTL_MODULE, 0).expect("module init");
        let flash = handle.into_raw();

        MOCKS[EXIT_FAILURE]
            .exit_error
            .store(libc::EIO as usize, Ordering::SeqCst);
        assert_eq!(unsafe { ffi_module_exit(flash) }, -libc::EIO);
        assert_eq!(MOCKS[EXIT_FAILURE].exits.load(Ordering::SeqCst), 1);

        // C keeps the handle for a retry, so release it the same way here.
        MOCKS[EXIT_FAILURE].exit_error.store(0, Ordering::SeqCst);
        assert_eq!(unsafe { ffi_module_exit(flash) }, 0);
        assert_eq!(MOCKS[EXIT_FAILURE].exits.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn exit_tolerates_a_null_flash_handle() {
        assert_eq!(unsafe { ffi_module_exit(ptr::null_mut()) }, 0);
    }

    /// Pins the shipped table's wiring: `PAGE_FTL_MODULE` dispatches the page
    /// FTL module, and the handle it hands back carries that bridge's state.
    #[test]
    fn the_shipped_table_dispatches_the_page_ftl() {
        use crate::device::DeviceModule;
        use crate::ftl::page_interface::PAGE_FOPS;

        let mut flash: *mut flash_device = ptr::null_mut();
        let ret =
            unsafe { ffi_module_init(PAGE_FTL_MODULE, &mut flash, DeviceModule::Ramdisk as u64) };
        assert_eq!(ret, 0);
        unsafe {
            assert_eq!(
                (*flash).f_op,
                &PAGE_FOPS as *const crate::flash::flash_operations
            );
            assert!(!(*flash).f_private.is_null());
            assert!((*flash).f_submodule_exit.is_some());
        }
        assert_eq!(unsafe { ffi_module_exit(flash) }, 0);

        let mut flash: *mut flash_device = ptr::null_mut();
        assert_eq!(
            unsafe { ffi_module_init(MODULE_COUNT as c_int, &mut flash, 0) },
            -libc::EINVAL
        );
    }
}
