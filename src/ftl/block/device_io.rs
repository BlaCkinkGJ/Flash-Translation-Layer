//! Whole-page device I/O and segment erase for the block FTL.

use ::core::ffi::c_void;
use ::core::ptr;
use ::core::sync::atomic::{AtomicI32, Ordering};
use std::io;

use crate::completion::{self, RawCompletion};
use crate::device::{device_address, device_request, DeviceDirection, Request};
use crate::ftl::block::BlockFtl;
use crate::pr_err;

/// Signal the caller waiting for this request.
///
/// # Safety
/// `request` is a live request owned by [`submit_page`] or
/// [`erase_segment`] until its completion.
unsafe extern "C" fn io_end_rq(request: *mut device_request) {
    completion::finish(&RawCompletion(request));
}

fn request_error() -> io::Error {
    pr_err!("request allocation failed");
    io::Error::from_raw_os_error(libc::ENOMEM)
}

fn errno_from_negative(ret: isize) -> i32 {
    i32::try_from(ret.unsigned_abs()).unwrap_or(libc::EIO)
}

fn checked_physical_address(ftl: &BlockFtl, segment: u32, page: u32) -> io::Result<device_address> {
    if segment as usize >= ftl.segments.len() {
        pr_err!("physical segment {} is out of range", segment);
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    if page as usize >= ftl.pages_per_segment() {
        pr_err!("physical page {} is outside segment {}", page, segment);
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    Ok(device_address::from_segment(segment, page))
}

/// Program or read one whole page, waiting for the completion callback.
fn submit_page(
    ftl: &BlockFtl,
    direction: DeviceDirection,
    address: device_address,
    data: *mut u8,
) -> io::Result<()> {
    if ftl.dev.is_null() {
        pr_err!("block FTL has no backing device");
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let page_size = ftl.page_size();
    if data.is_null() {
        pr_err!("block FTL page request has NULL data");
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }

    let mut request = Request::new().map_err(|_| request_error())?;
    request.flag = direction.into();
    request.paddr = address;
    request.data_len = page_size;
    request.data = data.cast::<c_void>();
    request.end_rq = Some(io_end_rq);
    request.rq_private = ptr::null_mut();
    // SAFETY: `is_finish` lives in the fresh request and the callback shares
    // its atomic accesses.
    unsafe {
        AtomicI32::from_ptr(request.is_finish.get()).store(0, Ordering::SeqCst);
    }

    let dev = ftl.dev;
    // SAFETY: `dev` is non-null from the check above and points at a live
    // device whose backend installed its operations table.
    let operation = unsafe { (*dev).d_op.as_ref() }.and_then(|ops| match direction {
        DeviceDirection::Read => ops.read,
        DeviceDirection::Write => ops.write,
        DeviceDirection::Erase => None,
    });
    let Some(operation) = operation else {
        pr_err!("device backend has no {:?} operation", direction);
        return Err(io::Error::from_raw_os_error(libc::ENODEV));
    };

    // SAFETY: `dev` is live and `request` is the owned request built above.
    let ret = unsafe { operation(dev, request.as_ptr()) };
    if ret < 0 {
        let errno = errno_from_negative(ret);
        pr_err!("device {:?} failed (errno: {})", direction, errno);
        return Err(io::Error::from_raw_os_error(errno));
    }
    if ret != page_size as isize {
        pr_err!(
            "device {:?} returned {} bytes (expected: {})",
            direction,
            ret,
            page_size
        );
        return Err(io::Error::from_raw_os_error(libc::EIO));
    }

    completion::wait(&RawCompletion(request.as_ptr()));
    Ok(())
}

/// Read one whole physical page into `buffer`.
pub(crate) fn read_page(
    ftl: &BlockFtl,
    segment: u32,
    page: u32,
    buffer: &mut [u8],
) -> io::Result<()> {
    if buffer.len() != ftl.page_size() {
        pr_err!(
            "read page buffer length {} does not match page size {}",
            buffer.len(),
            ftl.page_size()
        );
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let address = checked_physical_address(ftl, segment, page)?;
    submit_page(ftl, DeviceDirection::Read, address, buffer.as_mut_ptr())
}

/// Program one whole physical page from `data`.
pub(crate) fn write_page_ptr(
    ftl: &BlockFtl,
    segment: u32,
    page: u32,
    data: *const u8,
) -> io::Result<()> {
    let address = checked_physical_address(ftl, segment, page)?;
    submit_page(ftl, DeviceDirection::Write, address, data as *mut u8)
}

/// Program one whole physical page from a slice.
#[allow(dead_code)]
pub(crate) fn write_page(ftl: &BlockFtl, segment: u32, page: u32, data: &[u8]) -> io::Result<()> {
    if data.len() != ftl.page_size() {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    write_page_ptr(ftl, segment, page, data.as_ptr())
}

/// Erase one physical segment and wait for its completion callback.
pub(crate) fn erase_segment(ftl: &BlockFtl, segment: u32) -> io::Result<()> {
    let address = checked_physical_address(ftl, segment, 0)?;
    if ftl.dev.is_null() {
        pr_err!("block FTL has no backing device");
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }

    let mut request = Request::new().map_err(|_| request_error())?;
    request.flag = DeviceDirection::Erase.into();
    request.paddr = address;
    request.end_rq = Some(io_end_rq);
    request.rq_private = ptr::null_mut();
    // SAFETY: `is_finish` lives in the fresh request and the callback shares
    // its atomic accesses.
    unsafe {
        AtomicI32::from_ptr(request.is_finish.get()).store(0, Ordering::SeqCst);
    }

    let dev = ftl.dev;
    // SAFETY: `dev` is live and its backend installed an operations table.
    let operation = unsafe { (*dev).d_op.as_ref() }.and_then(|ops| ops.erase);
    let Some(operation) = operation else {
        pr_err!("device backend has no erase operation");
        return Err(io::Error::from_raw_os_error(libc::ENODEV));
    };

    // SAFETY: `dev` is live and `request` is the owned erase request.
    let ret = unsafe { operation(dev, request.as_ptr()) };
    if ret != 0 {
        let errno = if ret < 0 { -ret } else { libc::EIO };
        pr_err!(
            "device erase failed (segment: {}, errno: {})",
            segment,
            errno
        );
        return Err(io::Error::from_raw_os_error(errno));
    }

    completion::wait(&RawCompletion(request.as_ptr()));
    Ok(())
}
