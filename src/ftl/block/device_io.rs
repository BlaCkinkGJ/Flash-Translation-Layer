//! Whole-page block FTL device wrappers.
//!
//! The block paths always program or read one whole page and erase one
//! segment. These helpers turn a segment and page index into a device address
//! and keep the block paths on the safe [`crate::device::Device`] interface.

use anyhow::{ensure, Result};

use super::BlockFtl;
use crate::device::device_address;
use crate::pr_debug;

/// Read one physical page into `buffer`.
pub(crate) fn read_page(ftl: &BlockFtl, segment: u32, page: u32, buffer: &mut [u8]) -> Result<()> {
    ensure!(
        buffer.len() == ftl.page_size(),
        "read buffer length {} does not match page size {}",
        buffer.len(),
        ftl.page_size()
    );
    ftl.dev()
        .read_page(device_address::from_segment(segment, page), buffer)?;
    Ok(())
}

/// Program one whole physical page from `data`.
pub(crate) fn write_page(ftl: &mut BlockFtl, segment: u32, page: u32, data: &[u8]) -> Result<()> {
    ensure!(
        data.len() == ftl.page_size(),
        "write page buffer length {} does not match page size {}",
        data.len(),
        ftl.page_size()
    );
    let address = device_address::from_segment(segment, page);
    ftl.dev_mut().write_page(address, data)?;
    Ok(())
}

/// Erase the physical segment holding `segment`.
pub(crate) fn erase_segment(ftl: &mut BlockFtl, segment: u32) -> Result<()> {
    let address = device_address::from_segment(segment, 0);
    ftl.dev_mut().erase_segment(address)?;
    pr_debug!("erased segment {}", segment);
    Ok(())
}
