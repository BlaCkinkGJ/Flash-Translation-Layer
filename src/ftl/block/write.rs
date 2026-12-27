//! Block FTL write path: full-page append and partial-page read-modify-write.

use ::core::cell::Cell;
use anyhow::Result;

use super::device_io;
use crate::ftl::block::{journal, map, merge, read, BlockFtl};
use crate::pr_err;

std::thread_local! {
    /// One page sized buffer per worker, reused by partial writes.
    static WORKER_PAGE_BUFFER: Cell<Option<Vec<u8>>> = const { Cell::new(None) };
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
pub fn write_range(ftl: &mut BlockFtl, offset: usize, data: &[u8]) -> Result<usize> {
    map::checked_range(ftl, offset, data.len())?;
    let total = data.len();
    if total == 0 {
        return Ok(0);
    }

    let page_size = ftl.page_size();
    let pages_per_segment = ftl.pages_per_segment();
    map::page_chunks(offset, total, page_size, pages_per_segment).try_for_each(|chunk| {
        let source = &data[chunk.start..chunk.start + chunk.len];
        if chunk.in_page == 0 && chunk.len == page_size {
            append_page(ftl, chunk.lbn, chunk.page_offset, source)
        } else {
            write_partial_page(ftl, chunk, source)
        }
    })?;
    Ok(total)
}

fn take_page_buffer(page_size: usize) -> Vec<u8> {
    WORKER_PAGE_BUFFER.with(|cell| {
        cell.take()
            .filter(|buffer| buffer.len() == page_size)
            .unwrap_or_else(|| vec![0u8; page_size])
    })
}

fn return_page_buffer(buffer: Vec<u8>) {
    WORKER_PAGE_BUFFER.with(|cell| cell.set(Some(buffer)));
}

/// Ensure `lbn` has an active log block with room for one more page.
fn ensure_log_block(ftl: &mut BlockFtl, lbn: usize) -> Result<usize> {
    let pages = ftl.pages_per_segment();
    match map::active_log_block(ftl, lbn) {
        Some(log_block_index) if (ftl.log_blocks[log_block_index].next_page as usize) < pages => {
            Ok(log_block_index)
        }
        Some(_) => merge::merge_lbn(ftl, lbn).and_then(|()| ensure_log_block(ftl, lbn)),
        None => match map::free_log_block(ftl) {
            Some(log_block_index) => {
                let pbn = map::allocate_segment(ftl)?;
                match journal::append_log_activate(ftl, lbn, log_block_index, pbn) {
                    Ok(()) => {
                        map::activate_log_block(ftl, log_block_index, lbn, pbn);
                        Ok(log_block_index)
                    }
                    Err(err) => {
                        map::restore_allocated(ftl, pbn);
                        Err(err)
                    }
                }
            }
            None => merge::merge_oldest(ftl).and_then(|()| ensure_log_block(ftl, lbn)),
        },
    }
}

/// Append one whole logical page to `lbn`'s log block.
fn append_page(ftl: &mut BlockFtl, lbn: usize, offset: usize, data: &[u8]) -> Result<()> {
    let log_block_index = ensure_log_block(ftl, lbn)?;
    let (pbn, log_page) = {
        let log_block = &ftl.log_blocks[log_block_index];
        (log_block.pbn, log_block.next_page)
    };

    journal::append_log_claim(ftl, lbn, offset, log_page)?;
    ftl.log_blocks[log_block_index].next_page = log_page + 1;
    device_io::write_page(ftl, pbn, log_page, data).inspect_err(|err| {
        pr_err!(
            "log page program failed (lbn: {}, segment: {}, page: {}, offset: {}): {:#}",
            lbn,
            pbn,
            log_page,
            offset,
            err
        );
    })?;
    journal::flush_device(ftl)?;
    journal::append_log_commit(ftl, lbn, offset, log_page)?;
    ftl.log_blocks[log_block_index].page_map[offset] = log_page;
    Ok(())
}

/// Read, splice and append one partial page through the worker buffer.
fn write_partial_page(ftl: &mut BlockFtl, chunk: map::PageChunk, source: &[u8]) -> Result<()> {
    let page_size = ftl.page_size();
    let mut buffer = take_page_buffer(page_size);
    let result =
        read::read_logical_page(ftl, chunk.lbn, chunk.page_offset, &mut buffer).and_then(|()| {
            buffer[chunk.in_page..chunk.in_page + chunk.len].copy_from_slice(source);
            append_page(ftl, chunk.lbn, chunk.page_offset, &buffer)
        });
    return_page_buffer(buffer);
    result
}
