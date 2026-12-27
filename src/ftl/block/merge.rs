//! Synchronous log-block merges and the trim ioctl for the block FTL.

use anyhow::{bail, Result};

use super::{device_io, read};
use crate::device::PADDR_EMPTY;
use crate::ftl::block;
use crate::ftl::block::{journal, map, BlockFtl, SegmentKind};
use crate::{pr_debug, pr_err};

/// Merge every active log block in oldest-first order.
///
/// Each log block active when the trim starts is merged once. A failure on one
/// block is remembered and the remaining active blocks are still attempted.
/// The first error is returned after the pass.
///
/// # Errors
/// Returns the first device or capacity error from a merge, including `ENOSPC`
/// when quarantined segments leave no free target.
pub fn trim_all(ftl: &mut BlockFtl) -> Result<()> {
    oldest_first_active_owners(ftl)
        .into_iter()
        .fold(None, |first_error, owner| {
            let error = merge_lbn(ftl, owner).err();
            first_error.or(error)
        })
        .map_or(Ok(()), Err)
}

fn oldest_first_active_owners(ftl: &BlockFtl) -> Vec<usize> {
    let mut active: Vec<(u64, usize, usize)> = ftl
        .log_blocks
        .iter()
        .enumerate()
        .filter(|(_, log_block)| log_block.owner != PADDR_EMPTY)
        .map(|(index, log_block)| (log_block.age, index, log_block.owner as usize))
        .collect();
    active.sort_unstable_by_key(|(age, index, _)| (*age, *index));
    active.into_iter().map(|(_, _, owner)| owner).collect()
}

/// Merge `lbn`'s active log block and old data block into a fresh data block.
///
/// Pages are copied in increasing offset order into a reserved free segment.
/// The new `block_map` entry becomes visible only after every page is
/// programmed. A failed read or program erases the target and leaves the old
/// mapping and log block intact. A failed erase of an old segment quarantines
/// that segment after the mapping has already switched.
pub(crate) fn merge_lbn(ftl: &mut BlockFtl, lbn: usize) -> Result<()> {
    if lbn >= ftl.logical_blocks {
        bail!(block::os_error(libc::EINVAL));
    }
    let Some(log_block_index) = map::active_log_block(ftl, lbn) else {
        pr_err!("no active log block for lbn {}", lbn);
        bail!(block::os_error(libc::EINVAL));
    };

    let target = map::allocate_segment(ftl)?;
    debug_assert_eq!(ftl.segments[target as usize], SegmentKind::Free);
    if let Err(err) = journal::append_merge_begin(ftl, lbn, target) {
        map::restore_allocated(ftl, target);
        return Err(err);
    }
    map::mark_pending(ftl, target);
    let old_data = ftl.block_map[lbn];
    let old_log = ftl.log_blocks[log_block_index].pbn;
    let pages = ftl.pages_per_segment();
    let page_size = ftl.page_size();
    debug_assert_ne!(old_data, target);
    debug_assert_ne!(old_log, target);

    let copied = (0..pages).try_fold(vec![0u8; page_size], |page, offset| {
        copy_merge_page(ftl, lbn, target, offset, page)
    });
    if let Err(err) = copied {
        rollback_target(ftl, target);
        return Err(err);
    }
    if let Err(err) = journal::flush_device(ftl) {
        rollback_target(ftl, target);
        return Err(err);
    }
    if let Err(err) = journal::append_merge_commit(ftl, lbn, target) {
        rollback_target(ftl, target);
        return Err(err);
    }

    ftl.block_map[lbn] = target;
    ftl.segments[target as usize] = SegmentKind::Data;
    ftl.log_of[lbn] = PADDR_EMPTY;
    map::deactivate_log_block(ftl, log_block_index);
    if old_data != PADDR_EMPTY {
        ftl.segments[old_data as usize] = SegmentKind::Pending;
    }
    ftl.segments[old_log as usize] = SegmentKind::Pending;
    pr_debug!(
        "merged log block (lbn: {}, old data: {}, old log: {}, new data: {})",
        lbn,
        old_data,
        old_log,
        target
    );

    [old_data, old_log]
        .into_iter()
        .filter(|&segment| segment != PADDR_EMPTY)
        .fold(None, |first_error, segment| {
            let error = erase_old_segment(ftl, lbn, target, segment);
            first_error.or(error)
        })
        .map_or(Ok(()), Err)
}

/// Merge the oldest active log block.
pub(crate) fn merge_oldest(ftl: &mut BlockFtl) -> Result<()> {
    let Some(log_block_index) = map::oldest_active_log_block(ftl) else {
        pr_err!("no active log block can be selected as a merge victim");
        bail!(block::os_error(libc::EIO));
    };
    let lbn = ftl.log_blocks[log_block_index].owner as usize;
    merge_lbn(ftl, lbn)
}

/// Erase a merge target that never became live.
fn rollback_target(ftl: &mut BlockFtl, target: u32) {
    let erased = device_io::erase_segment(ftl, target).and_then(|()| journal::flush_device(ftl));
    match erased {
        Ok(()) => match journal::append_erase_done(ftl, target) {
            Ok(()) => map::release_segment(ftl, target),
            Err(err) => {
                pr_err!(
                    "merge rollback completion cannot be journaled (segment: {}, err: {:#})",
                    target,
                    err
                );
            }
        },
        Err(err) => {
            pr_err!(
                "merge target segment {} cannot be erased after rollback ({:#})",
                target,
                err
            );
            if let Err(record_err) = journal::append_quarantine(ftl, target) {
                pr_err!(
                    "merge rollback quarantine cannot be journaled (segment: {}, err: {:#})",
                    target,
                    record_err
                );
            }
            map::quarantine_segment(ftl, target);
            map::warn_quarantined(target);
        }
    }
}

/// Copy one logical page into the merge target, zero filling if unmapped.
fn copy_merge_page(
    ftl: &mut BlockFtl,
    lbn: usize,
    target: u32,
    offset: usize,
    mut page: Vec<u8>,
) -> Result<Vec<u8>> {
    read::read_logical_page(ftl, lbn, offset, &mut page).inspect_err(|err| {
        pr_err!(
            "merge read failed (lbn: {}, offset: {}, target: {}): {:#}",
            lbn,
            offset,
            target,
            err
        );
    })?;

    device_io::write_page(ftl, target, offset as u32, &page).inspect_err(|err| {
        pr_err!(
            "merge program failed (lbn: {}, target: {}, page: {}): {:#}",
            lbn,
            target,
            offset,
            err
        );
    })?;
    Ok(page)
}

/// Release an erased old segment or quarantine it and return the failure.
fn erase_old_segment(
    ftl: &mut BlockFtl,
    lbn: usize,
    target: u32,
    segment: u32,
) -> Option<anyhow::Error> {
    match device_io::erase_segment(ftl, segment) {
        Ok(()) => match journal::flush_device(ftl)
            .and_then(|()| journal::append_erase_done(ftl, segment))
        {
            Ok(()) => {
                map::release_segment(ftl, segment);
                None
            }
            Err(err) => {
                pr_err!(
                    "merge erase completion cannot be journaled (segment: {}, err: {:#})",
                    segment,
                    err
                );
                Some(err)
            }
        },
        Err(err) => {
            pr_err!(
                "merge erase failed (lbn: {}, segment: {}, new data: {}): {:#}",
                lbn,
                segment,
                target,
                err
            );
            if let Err(record_err) = journal::append_quarantine(ftl, segment) {
                pr_err!(
                    "merge quarantine cannot be journaled (segment: {}, err: {:#})",
                    segment,
                    record_err
                );
            }
            map::quarantine_segment(ftl, segment);
            map::warn_quarantined(segment);
            Some(err)
        }
    }
}
