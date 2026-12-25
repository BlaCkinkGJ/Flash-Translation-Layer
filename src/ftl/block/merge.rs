//! Synchronous log-block merges and the trim ioctl for the block FTL.

use anyhow::{bail, Result};

use super::device_io;
use crate::device::PADDR_EMPTY;
use crate::ftl::block::{map, os_error, BlockFtl, SegmentKind};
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
        .filter(|(_, slot)| slot.owner != PADDR_EMPTY)
        .map(|(index, slot)| (slot.age, index, slot.owner as usize))
        .collect();
    active.sort_unstable_by_key(|(age, index, _)| (*age, *index));
    active.into_iter().map(|(_, _, owner)| owner).collect()
}

/// Merge `lbn`'s active log block and old data block into a fresh data block.
///
/// Pages are copied in increasing offset order into a reserved free segment.
/// The new `block_map` entry becomes visible only after every page is
/// programmed. A failed read or program erases the target and leaves the old
/// mapping and log slot intact. A failed erase of an old segment quarantines
/// that segment after the mapping has already switched.
pub(crate) fn merge_lbn(ftl: &mut BlockFtl, lbn: usize) -> Result<()> {
    if lbn >= ftl.logical_blocks {
        bail!(os_error(libc::EINVAL));
    }
    let Some(slot_index) = map::active_slot_for(ftl, lbn) else {
        pr_err!("no active log block for lbn {}", lbn);
        bail!(os_error(libc::EINVAL));
    };

    let target = map::allocate_segment(ftl)?;
    debug_assert_eq!(ftl.segments[target as usize], SegmentKind::Free);
    let old_data = ftl.block_map[lbn];
    let old_log = ftl.log_blocks[slot_index].pbn;
    let pages = ftl.pages_per_segment();
    let page_size = ftl.page_size();
    debug_assert_ne!(old_data, target);
    debug_assert_ne!(old_log, target);

    (0..pages)
        .try_fold(vec![0u8; page_size], |page, offset| {
            copy_merge_page(ftl, lbn, target, offset, page)
        })
        .inspect_err(|_| rollback_target(ftl, target))?;

    ftl.block_map[lbn] = target;
    ftl.segments[target as usize] = SegmentKind::Data;
    ftl.log_of[lbn] = PADDR_EMPTY;
    map::deactivate_log_slot(ftl, slot_index);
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
    let Some(slot_index) = map::oldest_active_slot(ftl) else {
        pr_err!("no active log block can be selected as a merge victim");
        bail!(os_error(libc::EIO));
    };
    let lbn = ftl.log_blocks[slot_index].owner as usize;
    merge_lbn(ftl, lbn)
}

/// Erase a merge target that never became live.
fn rollback_target(ftl: &mut BlockFtl, target: u32) {
    match device_io::erase_segment(ftl, target) {
        Ok(()) => map::release_segment(ftl, target),
        Err(err) => {
            pr_err!(
                "merge target segment {} cannot be erased after rollback ({:#})",
                target,
                err
            );
            map::quarantine_segment(ftl, target);
            map::warn_quarantined(target);
        }
    }
}

/// Copy one logical page into the merge target, zero filling if unmapped.
fn copy_merge_page(
    ftl: &BlockFtl,
    lbn: usize,
    target: u32,
    offset: usize,
    mut page: Vec<u8>,
) -> Result<Vec<u8>> {
    match map::lookup(ftl, lbn, offset) {
        Some((segment, source_page)) => {
            device_io::read_page(ftl, segment, source_page, &mut page).inspect_err(|err| {
                pr_err!(
                    "merge read failed (lbn: {}, offset: {}, segment: {}, page: {}): {:#}",
                    lbn,
                    offset,
                    segment,
                    source_page,
                    err
                );
            })?;
        }
        None => page.fill(0),
    }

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
        Ok(()) => {
            map::release_segment(ftl, segment);
            None
        }
        Err(err) => {
            pr_err!(
                "merge erase failed (lbn: {}, segment: {}, new data: {}): {:#}",
                lbn,
                segment,
                target,
                err
            );
            map::quarantine_segment(ftl, segment);
            map::warn_quarantined(segment);
            Some(err)
        }
    }
}
