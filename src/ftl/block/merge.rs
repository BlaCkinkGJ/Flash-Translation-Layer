//! Synchronous log-block merges and the trim ioctl for the block FTL.

use std::io;

use super::device_io;
use crate::device::PADDR_EMPTY;
use crate::ftl::block::{map, BlockFtl, SegmentKind};
use crate::{pr_debug, pr_err};

/// Erase a merge target that never became live.
fn rollback_target(ftl: &mut BlockFtl, target: u32) {
    match device_io::erase_segment(ftl, target) {
        Ok(()) => map::release_segment(ftl, target),
        Err(err) => {
            pr_err!(
                "merge target segment {} cannot be erased after rollback ({})",
                target,
                err
            );
            map::quarantine_segment(ftl, target);
            map::warn_quarantined(target);
        }
    }
}

/// Merge `lbn`'s active log block and old data block into a fresh data block.
///
/// Pages are copied in increasing offset order into a reserved free segment.
/// The new `block_map` entry becomes visible only after every page is
/// programmed. A failed read or program erases the target and leaves the old
/// mapping and log slot intact. A failed erase of an old segment quarantines
/// that segment after the mapping has already switched.
pub(crate) fn merge_lbn(ftl: &mut BlockFtl, lbn: usize) -> io::Result<()> {
    if lbn >= ftl.logical_blocks {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let Some(slot_index) = map::active_slot_for(ftl, lbn) else {
        pr_err!("no active log block for lbn {}", lbn);
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    };

    let target = map::allocate_segment(ftl)?;
    debug_assert_eq!(ftl.segments[target as usize], SegmentKind::Free);
    let old_data = ftl.block_map[lbn];
    let old_log = ftl.log_blocks[slot_index].pbn;
    let pages = ftl.pages_per_segment();
    let page_size = ftl.page_size();
    debug_assert_ne!(old_data, target);
    debug_assert_ne!(old_log, target);

    let mut page = vec![0u8; page_size];
    for offset in 0..pages {
        if let Some((segment, source_page)) = map::lookup(ftl, lbn, offset) {
            if let Err(err) = device_io::read_page(ftl, segment, source_page, &mut page) {
                pr_err!(
                    "merge read failed (lbn: {}, offset: {}, segment: {}, page: {})",
                    lbn,
                    offset,
                    segment,
                    source_page
                );
                rollback_target(ftl, target);
                return Err(err);
            }
        } else {
            page.fill(0);
        }

        if let Err(err) = device_io::write_page_ptr(ftl, target, offset as u32, page.as_ptr()) {
            pr_err!(
                "merge program failed (lbn: {}, target: {}, page: {})",
                lbn,
                target,
                offset
            );
            rollback_target(ftl, target);
            return Err(err);
        }
    }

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

    let mut first_error = None;
    for segment in [old_data, old_log] {
        if segment == PADDR_EMPTY {
            continue;
        }
        match device_io::erase_segment(ftl, segment) {
            Ok(()) => map::release_segment(ftl, segment),
            Err(err) => {
                pr_err!(
                    "merge erase failed (lbn: {}, segment: {}, new data: {})",
                    lbn,
                    segment,
                    target
                );
                map::quarantine_segment(ftl, segment);
                map::warn_quarantined(segment);
                if first_error.is_none() {
                    first_error = Some(err);
                }
            }
        }
    }

    match first_error {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// Merge the oldest active log block.
pub(crate) fn merge_oldest(ftl: &mut BlockFtl) -> io::Result<()> {
    let Some(slot_index) = map::oldest_active_slot(ftl) else {
        pr_err!("no active log block can be selected as a merge victim");
        return Err(io::Error::from_raw_os_error(libc::EIO));
    };
    let lbn = ftl.log_blocks[slot_index].owner as usize;
    merge_lbn(ftl, lbn)
}

/// Merge every active log block in oldest-first order.
///
/// Each log block active when the trim starts is merged once. A failure on one
/// block is remembered and the remaining active blocks are still attempted;
/// the first error is returned after the pass.
///
/// # Errors
/// Returns the first device or capacity error from a merge, including `ENOSPC`
/// when quarantined segments leave no free target.
pub fn trim_all(ftl: &mut BlockFtl) -> io::Result<()> {
    let mut active: Vec<(u64, usize, usize)> = ftl
        .log_blocks
        .iter()
        .enumerate()
        .filter(|(_, slot)| slot.owner != PADDR_EMPTY)
        .map(|(index, slot)| (slot.age, index, slot.owner as usize))
        .collect();
    active.sort_unstable_by_key(|(age, index, _)| (*age, *index));

    let mut first_error = None;
    for (_, _, owner) in active {
        if let Err(err) = merge_lbn(ftl, owner) {
            if first_error.is_none() {
                first_error = Some(err);
            }
        }
    }
    match first_error {
        Some(err) => Err(err),
        None => Ok(()),
    }
}
