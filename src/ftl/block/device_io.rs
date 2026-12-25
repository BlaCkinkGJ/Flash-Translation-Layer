//! Whole-page device I/O and segment erase for the block FTL.

use ::core::ffi::c_void;
use ::core::ptr;
use ::core::sync::atomic::{AtomicI32, Ordering};
use anyhow::{bail, Result};

use crate::completion::{self, RawCompletion};
use crate::device::{device_address, device_request, DeviceDirection, Request};
use crate::ftl::block::{os_error, BlockFtl};
use crate::pr_err;

/// Signal the caller waiting for this request.
///
/// # Safety
/// `request` is a live request owned by [`submit_page`] or
/// [`erase_segment`] until its completion.
unsafe extern "C" fn io_end_rq(request: *mut device_request) {
    completion::finish(&RawCompletion(request));
}

fn errno_from_negative(ret: isize) -> i32 {
    i32::try_from(ret.unsigned_abs()).unwrap_or(libc::EIO)
}

fn checked_physical_address(ftl: &BlockFtl, segment: u32, page: u32) -> Result<device_address> {
    if segment as usize >= ftl.segments.len() {
        pr_err!("physical segment {} is out of range", segment);
        bail!(os_error(libc::EINVAL));
    }
    if page as usize >= ftl.pages_per_segment() {
        pr_err!("physical page {} is outside segment {}", page, segment);
        bail!(os_error(libc::EINVAL));
    }
    Ok(device_address::from_segment(segment, page))
}

/// Submit one whole-page or erase request and wait for its completion callback.
///
/// # Safety
/// For read and write, `data` points to `data_len` readable or writable bytes
/// for the duration of the call. For erase, `data` is ignored and may be null.
unsafe fn submit_request(
    ftl: &BlockFtl,
    direction: DeviceDirection,
    address: device_address,
    data: *mut u8,
    data_len: usize,
    expected: isize,
) -> Result<()> {
    if ftl.dev.is_null() {
        pr_err!("block FTL has no backing device");
        bail!(os_error(libc::EINVAL));
    }
    if direction != DeviceDirection::Erase && data.is_null() {
        pr_err!("block FTL page request has NULL data");
        bail!(os_error(libc::EINVAL));
    }

    let mut request = Request::new().map_err(|_| {
        pr_err!("request allocation failed");
        os_error(libc::ENOMEM)
    })?;
    request.flag = direction.into();
    request.paddr = address;
    request.data_len = data_len;
    request.data = data.cast::<c_void>();
    request.end_rq = Some(io_end_rq);
    request.rq_private = ptr::null_mut();
    // SAFETY: `is_finish` lives in the fresh request and the callback shares
    // its atomic accesses.
    unsafe {
        AtomicI32::from_ptr(request.is_finish.get()).store(0, Ordering::SeqCst);
    }

    let dev = ftl.dev;
    let missing = || {
        pr_err!("device backend has no {:?} operation", direction);
        os_error(libc::ENODEV)
    };
    // SAFETY: `dev` is non-null from the check above and points at the live
    // device the module installed.
    let ops = unsafe { (*dev).d_op.as_ref() };
    let ret = match direction {
        DeviceDirection::Read => {
            let operation = ops.and_then(|ops| ops.read).ok_or_else(missing)?;
            // SAFETY: `dev` and `request` are live for this call.
            unsafe { operation(dev, request.as_ptr()) }
        }
        DeviceDirection::Write => {
            let operation = ops.and_then(|ops| ops.write).ok_or_else(missing)?;
            // SAFETY: `dev` and `request` are live for this call.
            unsafe { operation(dev, request.as_ptr()) }
        }
        DeviceDirection::Erase => {
            let operation = ops.and_then(|ops| ops.erase).ok_or_else(missing)?;
            // SAFETY: `dev` and `request` are live for this call.
            unsafe { operation(dev, request.as_ptr()) as isize }
        }
    };
    let errno = (ret < 0)
        .then(|| errno_from_negative(ret))
        .or_else(|| (ret != expected).then_some(libc::EIO));
    if let Some(errno) = errno {
        pr_err!("device {:?} failed (errno: {})", direction, errno);
        bail!(os_error(errno));
    }

    completion::wait(&RawCompletion(request.as_ptr()));
    Ok(())
}

/// Read one whole physical page into `buffer`.
pub(crate) fn read_page(ftl: &BlockFtl, segment: u32, page: u32, buffer: &mut [u8]) -> Result<()> {
    let page_size = ftl.page_size();
    if buffer.len() != page_size {
        pr_err!(
            "read page buffer length {} does not match page size {}",
            buffer.len(),
            page_size
        );
        bail!(os_error(libc::EINVAL));
    }
    let address = checked_physical_address(ftl, segment, page)?;
    // SAFETY: `buffer` is a live writable page slice for this call.
    unsafe {
        submit_request(
            ftl,
            DeviceDirection::Read,
            address,
            buffer.as_mut_ptr(),
            page_size,
            page_size as isize,
        )
    }
}

/// Program one whole physical page from `data`.
pub(crate) fn write_page(ftl: &BlockFtl, segment: u32, page: u32, data: &[u8]) -> Result<()> {
    let page_size = ftl.page_size();
    if data.len() != page_size {
        pr_err!(
            "write page buffer length {} does not match page size {}",
            data.len(),
            page_size
        );
        bail!(os_error(libc::EINVAL));
    }
    let address = checked_physical_address(ftl, segment, page)?;
    // SAFETY: `data` is a live readable page slice for this call.
    unsafe {
        submit_request(
            ftl,
            DeviceDirection::Write,
            address,
            data.as_ptr().cast_mut(),
            page_size,
            page_size as isize,
        )
    }
}

/// Erase one physical segment and wait for its completion callback.
pub(crate) fn erase_segment(ftl: &BlockFtl, segment: u32) -> Result<()> {
    let address = checked_physical_address(ftl, segment, 0)?;
    // SAFETY: erase carries no data buffer.
    unsafe { submit_request(ftl, DeviceDirection::Erase, address, ptr::null_mut(), 0, 0) }
}
