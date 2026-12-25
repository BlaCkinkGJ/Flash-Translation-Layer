//! Block FTL read path: log page, data page, or zero fill.

use anyhow::Result;

use super::device_io;
use crate::ftl::block::{map, BlockFtl};

/// Read bytes starting at logical byte `offset` into `buffer`.
///
/// The transfer is split at page boundaries. A whole-page chunk reads directly
/// into the caller's buffer and a partial chunk stages a page and copies its
/// subrange. Unmapped pieces are zero filled. Any offset or length outside the
/// logical capacity returns `EINVAL` before a device read starts.
///
/// # Errors
/// Returns `EINVAL` for a range outside capacity or a device error reported by
/// the backend.
pub fn read_range(ftl: &mut BlockFtl, offset: usize, buffer: &mut [u8]) -> Result<usize> {
    map::checked_range(ftl, offset, buffer.len())?;
    let total = buffer.len();
    if total == 0 {
        return Ok(0);
    }

    let page_size = ftl.page_size();
    let pages_per_segment = ftl.pages_per_segment();
    let ftl_ref = &*ftl;
    let mut scratch = Vec::new();
    map::page_chunks(offset, total, page_size, pages_per_segment).try_for_each(|chunk| {
        let destination = &mut buffer[chunk.start..chunk.start + chunk.len];
        match map::lookup(ftl_ref, chunk.lbn, chunk.page_offset) {
            None => {
                destination.fill(0);
                Ok(())
            }
            Some((segment, page)) if chunk.in_page == 0 && chunk.len == page_size => {
                device_io::read_page(ftl_ref, segment, page, destination)
            }
            Some((segment, page)) => {
                if scratch.len() != page_size {
                    scratch.resize(page_size, 0);
                }
                device_io::read_page(ftl_ref, segment, page, &mut scratch)?;
                destination.copy_from_slice(&scratch[chunk.in_page..chunk.in_page + chunk.len]);
                Ok(())
            }
        }
    })?;
    Ok(total)
}

/// Fill `buffer` with the current contents of logical page `(lbn, offset)`.
///
/// An unmapped logical page is zero filled. A mapped page is read from its
/// newest log page when one exists, otherwise from the data block.
pub(crate) fn read_logical_page(
    ftl: &BlockFtl,
    lbn: usize,
    offset: usize,
    buffer: &mut [u8],
) -> Result<()> {
    let Some((segment, page)) = map::lookup(ftl, lbn, offset) else {
        buffer.fill(0);
        return Ok(());
    };
    device_io::read_page(ftl, segment, page, buffer)
}
