use core::ffi::c_void;
use std::io;

use crate::device::{device_address, Request};
use crate::ftl::page::PageFtl;

fn page_address(segment: usize, page: usize) -> device_address {
    device_address::from_segment_page(segment as u16, page as u32)
}

pub(super) fn read_page(
    pgftl: &PageFtl,
    segment: usize,
    page: usize,
    buf: &mut [u8],
) -> io::Result<()> {
    let page_size = pgftl.dev().page_size();
    if buf.len() != page_size {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let mut request = Request::new()?;
    request.flag = crate::device::DeviceDirection::Read.into();
    request.paddr = page_address(segment, page);
    request.sector = request.paddr.lpn as usize * page_size;
    request.data_len = page_size;
    request.data = buf.as_mut_ptr().cast::<c_void>();
    request.end_rq = None;

    let dev = pgftl.dev;
    // SAFETY: `dev` is the live backing device and `request` is owned here.
    let ret = unsafe {
        let ops = (*dev).d_op;
        let Some(read) = (*ops).read else {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        };
        read(dev, request.as_ptr())
    };
    if ret == page_size as isize {
        Ok(())
    } else {
        let errno = if ret < 0 { (-ret) as i32 } else { libc::EIO };
        Err(io::Error::from_raw_os_error(errno))
    }
}

pub(super) fn write_page(
    pgftl: &PageFtl,
    segment: usize,
    page: usize,
    data: &[u8],
) -> io::Result<()> {
    let page_size = pgftl.dev().page_size();
    if data.len() != page_size {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let mut request = Request::new()?;
    request.flag = crate::device::DeviceDirection::Write.into();
    request.paddr = page_address(segment, page);
    request.sector = request.paddr.lpn as usize * page_size;
    request.data_len = page_size;
    request.data = data.as_ptr() as *mut c_void;
    request.end_rq = None;

    let dev = pgftl.dev;
    // SAFETY: `dev` is the live backing device, `request` is owned here and
    // `data` stays alive for the call.
    let ret = unsafe {
        let ops = (*dev).d_op;
        let Some(write) = (*ops).write else {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        };
        write(dev, request.as_ptr())
    };
    if ret == page_size as isize {
        Ok(())
    } else {
        let errno = if ret < 0 { (-ret) as i32 } else { libc::EIO };
        Err(io::Error::from_raw_os_error(errno))
    }
}

pub(super) fn erase_segment(pgftl: &PageFtl, segment: usize) -> io::Result<()> {
    let mut request = Request::new()?;
    request.flag = crate::device::DeviceDirection::Erase.into();
    request.paddr = device_address::from_segment_page(segment as u16, 0);
    request.end_rq = None;

    let dev = pgftl.dev;
    // SAFETY: `dev` is the live backing device and `request` is owned here.
    let ret = unsafe {
        let ops = (*dev).d_op;
        let Some(erase) = (*ops).erase else {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        };
        erase(dev, request.as_ptr())
    };
    if ret == 0 {
        Ok(())
    } else {
        let errno = if ret < 0 { -ret } else { libc::EIO };
        Err(io::Error::from_raw_os_error(errno))
    }
}

/// Flush earlier device writes so the journal and data ordering holds.
///
/// # Errors
/// Returns the backend's flush error or `EIO` when the device is not open.
pub(super) fn flush_device(pgftl: &PageFtl) -> io::Result<()> {
    let dev = pgftl.dev;
    // SAFETY: `dev` is the live backing device of an opened FTL.
    let ret = unsafe {
        let Some(ops) = (*dev).d_op.as_ref() else {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        };
        match ops.flush {
            Some(flush) => flush(dev),
            None => 0,
        }
    };
    if ret == 0 {
        Ok(())
    } else {
        let errno = if ret < 0 { -ret } else { libc::EIO };
        Err(io::Error::from_raw_os_error(errno))
    }
}
