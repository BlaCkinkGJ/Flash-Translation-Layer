//! Block FTL read path: log page, data page, or zero fill.

use std::io;

use super::device_io;
use crate::ftl::block::{map, BlockFtl};

/// Fill `buffer` with the current contents of logical page `(lbn, offset)`.
///
/// An unmapped logical page is zero filled. A mapped page is read from its
/// newest log page when one exists, otherwise from the data block.
pub(crate) fn read_logical_page(
    ftl: &BlockFtl,
    lbn: usize,
    offset: usize,
    buffer: &mut [u8],
) -> io::Result<()> {
    let Some((segment, page)) = map::lookup(ftl, lbn, offset) else {
        buffer.fill(0);
        return Ok(());
    };
    device_io::read_page(ftl, segment, page, buffer)
}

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
pub fn read_range(ftl: &mut BlockFtl, offset: usize, buffer: &mut [u8]) -> io::Result<usize> {
    map::checked_range(ftl, offset, buffer.len())?;
    if buffer.is_empty() {
        return Ok(0);
    }

    let page_size = ftl.page_size();
    let pages_per_segment = ftl.pages_per_segment();
    let total = buffer.len();
    let mut done = 0usize;
    let mut scratch = Vec::new();

    while done < total {
        let sector = offset + done;
        let lpn = sector / page_size;
        let in_page = sector % page_size;
        let lbn = lpn / pages_per_segment;
        let page_offset = lpn % pages_per_segment;
        let chunk = (total - done).min(page_size - in_page);

        match map::lookup(ftl, lbn, page_offset) {
            None => buffer[done..done + chunk].fill(0),
            Some((segment, page)) if in_page == 0 && chunk == page_size => {
                device_io::read_page(ftl, segment, page, &mut buffer[done..done + chunk])?;
            }
            Some((segment, page)) => {
                if scratch.len() != page_size {
                    scratch.resize(page_size, 0);
                }
                device_io::read_page(ftl, segment, page, &mut scratch)?;
                buffer[done..done + chunk].copy_from_slice(&scratch[in_page..in_page + chunk]);
            }
        }
        done += chunk;
    }

    Ok(total)
}
