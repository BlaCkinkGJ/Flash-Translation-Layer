//! Block FTL write path: full-page append and partial-page read-modify-write.

use ::core::cell::Cell;
use std::io;

use super::device_io;
use crate::ftl::block::{map, merge, read, BlockFtl};
use crate::pr_err;

std::thread_local! {
    /// One page sized buffer per worker, reused by partial writes.
    static WORKER_PAGE_BUFFER: Cell<Option<Vec<u8>>> = const { Cell::new(None) };
}

fn take_page_buffer(page_size: usize) -> Vec<u8> {
    WORKER_PAGE_BUFFER.with(|cell| match cell.take() {
        Some(buffer) if buffer.len() == page_size => buffer,
        _ => vec![0u8; page_size],
    })
}

fn return_page_buffer(buffer: Vec<u8>) {
    WORKER_PAGE_BUFFER.with(|cell| cell.set(Some(buffer)));
}

/// Ensure `lbn` has an active log slot with room for one more page.
fn ensure_log_slot(ftl: &mut BlockFtl, lbn: usize) -> io::Result<usize> {
    let pages = ftl.pages_per_segment();
    loop {
        if let Some(slot_index) = map::active_slot_for(ftl, lbn) {
            if (ftl.log_blocks[slot_index].next_page as usize) < pages {
                return Ok(slot_index);
            }
            merge::merge_lbn(ftl, lbn)?;
            continue;
        }

        if let Some(slot_index) = map::free_log_slot(ftl) {
            let pbn = map::allocate_segment(ftl)?;
            map::activate_log_slot(ftl, slot_index, lbn, pbn);
            return Ok(slot_index);
        }

        merge::merge_oldest(ftl)?;
    }
}

/// Append one whole logical page to `lbn`'s log slot.
fn append_page(ftl: &mut BlockFtl, lbn: usize, offset: usize, data: *const u8) -> io::Result<()> {
    let slot_index = ensure_log_slot(ftl, lbn)?;
    let (pbn, log_page) = {
        let slot = &ftl.log_blocks[slot_index];
        (slot.pbn, slot.next_page)
    };

    let result = device_io::write_page_ptr(ftl, pbn, log_page, data);
    let slot = &mut ftl.log_blocks[slot_index];
    slot.next_page = log_page + 1;
    match result {
        Ok(()) => {
            slot.page_map[offset] = log_page;
            Ok(())
        }
        Err(err) => {
            pr_err!(
                "log page program failed (lbn: {}, segment: {}, page: {}, offset: {})",
                lbn,
                pbn,
                log_page,
                offset
            );
            Err(err)
        }
    }
}

/// Write bytes at logical byte `offset`.
///
/// A whole-page chunk programs the caller's page straight into a log block. A
/// partial chunk reads the current logical page into a reusable worker buffer,
/// zero filling an unmapped page, splices the new bytes in, and programs the
/// whole page. The transfer is split at page boundaries.
///
/// # Errors
/// Returns `EINVAL` for a range outside capacity, `ENOSPC` when no segment is
/// available for a log block or merge target, and the backend's device error
/// for a failed read, program, or erase.
pub fn write_range(ftl: &mut BlockFtl, offset: usize, data: &[u8]) -> io::Result<usize> {
    map::checked_range(ftl, offset, data.len())?;
    if data.is_empty() {
        return Ok(0);
    }

    let page_size = ftl.page_size();
    let pages_per_segment = ftl.pages_per_segment();
    let total = data.len();
    let mut done = 0usize;

    while done < total {
        let sector = offset + done;
        let lpn = sector / page_size;
        let in_page = sector % page_size;
        let lbn = lpn / pages_per_segment;
        let page_offset = lpn % pages_per_segment;
        let chunk = (total - done).min(page_size - in_page);

        if in_page == 0 && chunk == page_size {
            append_page(ftl, lbn, page_offset, data[done..].as_ptr())?;
        } else {
            let mut buffer = take_page_buffer(page_size);
            let result = (|| -> io::Result<()> {
                read::read_logical_page(ftl, lbn, page_offset, &mut buffer)?;
                buffer[in_page..in_page + chunk].copy_from_slice(&data[done..done + chunk]);
                append_page(ftl, lbn, page_offset, buffer.as_ptr())
            })();
            return_page_buffer(buffer);
            result?;
        }
        done += chunk;
    }

    Ok(total)
}
