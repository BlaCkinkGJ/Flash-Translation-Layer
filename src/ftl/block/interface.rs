//! Block FTL flash interface, module init/exit, and the C read/write hooks.

use ::core::ffi::{c_char, c_int, c_uint, c_void};
use ::core::ptr;
use ::core::slice;
use libc::{off_t, size_t, ssize_t};

use crate::device::device;
use crate::flash::{flash_device, flash_operations};
use crate::ftl::block::{
    core, map, merge, read, write, BlockFtl, BlockFtlLock, BLOCK_FTL_IOCTL_TRIM,
};
use crate::{pr_err, pr_info};

/// The block FTL a flash handle carries, or `-EINVAL` when the handle or its
/// private state is missing.
///
/// # Safety
/// `flash` is `NULL` or a live handle whose `f_private` is a block FTL owned
/// by [`ffi_block_ftl_module_init`].
unsafe fn block_ftl_of(flash: *mut flash_device) -> Result<*mut BlockFtl, c_int> {
    if flash.is_null() {
        pr_err!("flash pointer doesn't exist");
        return Err(-libc::EINVAL);
    }
    let ftl = (*flash).f_private as *mut BlockFtl;
    if ftl.is_null() {
        pr_err!("block FTL information doesn't exist");
        return Err(-libc::EINVAL);
    }
    Ok(ftl)
}

/// C's open hook: hand the open to the block FTL.
///
/// # Safety
/// `flash` is a live handle carrying a block FTL, and `name` is `NULL` or a
/// NUL-terminated string.
unsafe extern "C" fn block_ftl_open_interface(
    flash: *mut flash_device,
    name: *const c_char,
    flags: c_int,
) -> c_int {
    match block_ftl_of(flash) {
        Ok(ftl) => core::open(ftl, name, flags),
        Err(err) => err,
    }
}

/// C's read hook: read `count` bytes at `offset` into `buffer`.
///
/// The transfer is split at page boundaries and runs under the block FTL lock.
///
/// # Safety
/// `flash` is a live handle carrying an opened block FTL, and `buffer` points
/// at `count` writable bytes when `count` is nonzero.
unsafe extern "C" fn block_ftl_read_interface(
    flash: *mut flash_device,
    buffer: *mut c_void,
    count: size_t,
    offset: off_t,
) -> ssize_t {
    let ftl = match block_ftl_of(flash) {
        Ok(ftl) => ftl,
        Err(err) => return err as ssize_t,
    };
    if offset < 0 {
        pr_err!("block FTL read offset is negative");
        return -(libc::EINVAL as ssize_t);
    }
    // SAFETY: `ftl` came from `block_ftl_of` and the handle owns it while open.
    let mut lock = unsafe { BlockFtlLock::acquire(ftl) };
    let ftl = lock.get();
    if !matches!(ftl.o_flags & libc::O_ACCMODE, libc::O_RDONLY | libc::O_RDWR) {
        pr_err!("cannot read block FTL with flags 0x{:x}", ftl.o_flags);
        return -(libc::EINVAL as ssize_t);
    }
    if count != 0 && buffer.is_null() {
        pr_err!("block FTL read buffer is NULL");
        return -(libc::EINVAL as ssize_t);
    }
    let offset_usize = match usize::try_from(offset) {
        Ok(offset) => offset,
        Err(_) => return -(libc::EINVAL as ssize_t),
    };
    if let Err(err) = map::checked_range(ftl, offset_usize, count) {
        return -(err.raw_os_error().unwrap_or(libc::EINVAL) as ssize_t);
    }
    let mut empty = [0u8; 0];
    let data: &mut [u8] = if count == 0 {
        &mut empty
    } else {
        // SAFETY: the caller supplies `count` writable bytes and the range
        // check above proved the transfer fits logical capacity.
        unsafe { slice::from_raw_parts_mut(buffer as *mut u8, count) }
    };
    match read::read_range(ftl, offset_usize, data) {
        Ok(len) => len as ssize_t,
        Err(err) => -(err.raw_os_error().unwrap_or(libc::EIO) as ssize_t),
    }
}

/// C's write hook: write `count` bytes from `buffer` at `offset`.
///
/// The transfer is split at page boundaries and runs under the block FTL lock.
///
/// # Safety
/// `flash` is a live handle carrying an opened block FTL, and `buffer` points
/// at `count` readable bytes when `count` is nonzero.
unsafe extern "C" fn block_ftl_write_interface(
    flash: *mut flash_device,
    buffer: *mut c_void,
    count: size_t,
    offset: off_t,
) -> ssize_t {
    let ftl = match block_ftl_of(flash) {
        Ok(ftl) => ftl,
        Err(err) => return err as ssize_t,
    };
    if offset < 0 {
        pr_err!("block FTL write offset is negative");
        return -(libc::EINVAL as ssize_t);
    }
    // SAFETY: `ftl` came from `block_ftl_of` and the handle owns it while open.
    let mut lock = unsafe { BlockFtlLock::acquire(ftl) };
    let ftl = lock.get();
    if !matches!(ftl.o_flags & libc::O_ACCMODE, libc::O_WRONLY | libc::O_RDWR) {
        pr_err!("cannot write block FTL with flags 0x{:x}", ftl.o_flags);
        return -(libc::EINVAL as ssize_t);
    }
    if count != 0 && buffer.is_null() {
        pr_err!("block FTL write buffer is NULL");
        return -(libc::EINVAL as ssize_t);
    }
    let offset_usize = match usize::try_from(offset) {
        Ok(offset) => offset,
        Err(_) => return -(libc::EINVAL as ssize_t),
    };
    if let Err(err) = map::checked_range(ftl, offset_usize, count) {
        return -(err.raw_os_error().unwrap_or(libc::EINVAL) as ssize_t);
    }
    let data: &[u8] = if count == 0 {
        &[]
    } else {
        // SAFETY: the caller supplies `count` readable bytes.
        unsafe { slice::from_raw_parts(buffer as *const u8, count) }
    };
    match write::write_range(ftl, offset_usize, data) {
        Ok(len) => len as ssize_t,
        Err(err) => -(err.raw_os_error().unwrap_or(libc::EIO) as ssize_t),
    }
}

/// C's close hook: close the block FTL.
///
/// # Safety
/// `flash` is a live handle carrying a block FTL.
unsafe extern "C" fn block_ftl_close_interface(flash: *mut flash_device) -> c_int {
    match block_ftl_of(flash) {
        Ok(ftl) => core::close(ftl),
        Err(err) => err,
    }
}

/// The block FTL's trim ioctl: merge every active log block.
///
/// # Safety
/// `flash` is a live handle carrying an opened block FTL.
unsafe extern "C" fn block_ftl_ioctl_interface(flash: *mut flash_device, request: c_uint) -> c_int {
    let ftl = match block_ftl_of(flash) {
        Ok(ftl) => ftl,
        Err(err) => return err,
    };
    // SAFETY: `ftl` came from `block_ftl_of` and the handle owns it while open.
    let mut lock = unsafe { BlockFtlLock::acquire(ftl) };
    let ftl = lock.get();
    if request != BLOCK_FTL_IOCTL_TRIM as c_uint {
        pr_err!("invalid block FTL command (command: {})", request);
        return -libc::EINVAL;
    }
    match merge::trim_all(ftl) {
        Ok(()) => 0,
        Err(err) => -(err.raw_os_error().unwrap_or(libc::EIO)),
    }
}

/// The operations table the block FTL installs into `flash->f_op`.
pub static BLOCK_FOPS: flash_operations = flash_operations {
    open: Some(block_ftl_open_interface),
    write: Some(block_ftl_write_interface),
    read: Some(block_ftl_read_interface),
    ioctl: Some(block_ftl_ioctl_interface),
    close: Some(block_ftl_close_interface),
};

/// Initialize the block FTL module over the device module `flags` names.
///
/// # Safety
/// `flash` is `NULL` or a live handle from
/// [`crate::flash::ffi_flash_module_init`], and `flags` is a device module
/// number.
#[no_mangle]
pub unsafe extern "C" fn ffi_block_ftl_module_init(flash: *mut flash_device, flags: u64) -> c_int {
    if flash.is_null() {
        pr_err!("flash pointer doesn't exist");
        return -libc::EINVAL;
    }
    (*flash).f_op = &BLOCK_FOPS;

    let mut ftl = Box::new(BlockFtl::new());
    let mut dev: *mut device = ptr::null_mut();
    let err = crate::device::ffi_device_module_init(flags, &mut dev, 0);
    if err != 0 {
        pr_err!("initialize the device module failed");
        return err;
    }

    ftl.dev = dev;
    (*flash).f_private = Box::into_raw(ftl) as *mut c_void;
    (*flash).f_submodule_exit = Some(ffi_block_ftl_module_exit);
    0
}

/// Close and release the block FTL, then tear down the device module.
///
/// # Safety
/// `flash` is `NULL` or a live handle from [`ffi_block_ftl_module_init`].
#[no_mangle]
pub unsafe extern "C" fn ffi_block_ftl_module_exit(flash: *mut flash_device) -> c_int {
    if flash.is_null() {
        pr_info!("flash pointer is null detected");
        return 0;
    }
    let ftl = (*flash).f_private as *mut BlockFtl;
    if ftl.is_null() {
        pr_info!("block ftl doesn't exist");
        return 0;
    }

    let dev = (*ftl).dev;
    core::close(ftl);
    drop(Box::from_raw(ftl));
    (*flash).f_private = ptr::null_mut();

    if dev.is_null() {
        pr_info!("device module doesn't exist");
        return 0;
    }
    let ret = crate::device::ffi_device_module_exit(dev);
    if ret != 0 {
        pr_err!("device module exit failed");
        return ret;
    }
    0
}
