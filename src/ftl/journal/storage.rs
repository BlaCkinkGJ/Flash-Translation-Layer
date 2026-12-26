use std::io;

use crate::device::{device_address, DeviceBackend};
use crate::ftl::PageFtl;

fn page_address(segment: usize, page: usize) -> device_address {
    device_address::from_segment_page(segment as u16, page as u32)
}

pub(super) fn read_page<B: DeviceBackend>(
    pgftl: &mut PageFtl<B>,
    segment: usize,
    page: usize,
    buf: &mut [u8],
) -> io::Result<()> {
    let page_size = pgftl.dev().page_size();
    if buf.len() != page_size {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    pgftl.dev_mut().read_page(page_address(segment, page), buf)
}

pub(super) fn write_page<B: DeviceBackend>(
    pgftl: &mut PageFtl<B>,
    segment: usize,
    page: usize,
    data: &[u8],
) -> io::Result<()> {
    let page_size = pgftl.dev().page_size();
    if data.len() != page_size {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    pgftl
        .dev_mut()
        .write_page(page_address(segment, page), data)
}

pub(super) fn erase_segment<B: DeviceBackend>(
    pgftl: &mut PageFtl<B>,
    segment: usize,
) -> io::Result<()> {
    pgftl
        .dev_mut()
        .erase_segment(device_address::from_segment_page(segment as u16, 0))
}

/// Flush earlier device writes so the journal and data ordering holds.
///
/// # Errors
/// Returns the backend's flush error or `EIO` when the device is not open.
pub(super) fn flush_device<B: DeviceBackend>(pgftl: &mut PageFtl<B>) -> io::Result<()> {
    pgftl.dev_mut().flush()
}
