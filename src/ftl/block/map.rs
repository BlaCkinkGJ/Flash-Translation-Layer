//! Block FTL segment allocation, log slot lookup and range checks.

use ::core::slice;
use std::io;

use crate::bits;
use crate::device::{device, PADDR_EMPTY};
use crate::ftl::block::{BlockFtl, LogSlot, SegmentKind};
use crate::{pr_debug, pr_err, pr_warn};

/// Whether `segment` is marked bad in the backing device's bitmap.
pub(crate) fn device_segment_is_bad(dev: &device, segment: u32) -> bool {
    let nr_segments = dev.nr_segments();
    if segment as usize >= nr_segments {
        return true;
    }
    let bitmap = dev.badseg_bitmap;
    if bitmap.is_null() {
        return false;
    }
    let words = nr_segments.div_ceil(bits::BITS_PER_UINT64);
    // SAFETY: the backend owns the bad segment bitmap with one `u64` per
    // `bits::BITS_PER_UINT64` segments, and `segment < nr_segments` above.
    let bits = unsafe { slice::from_raw_parts(bitmap, words) };
    bits::get_bit(bits, segment as u64)
}

/// Take one erased segment from the free list.
///
/// The caller sets [`SegmentKind::Log`] or [`SegmentKind::Data`] when it
/// commits the segment to a role.
pub(crate) fn allocate_segment(ftl: &mut BlockFtl) -> io::Result<u32> {
    ftl.free_segments.pop_front().ok_or_else(|| {
        pr_err!("block FTL has no free segment");
        io::Error::from_raw_os_error(libc::ENOSPC)
    })
}

/// Return an erased segment to the free list.
pub(crate) fn release_segment(ftl: &mut BlockFtl, segment: u32) {
    if segment as usize >= ftl.segments.len() {
        pr_err!("cannot release out-of-range segment {}", segment);
        return;
    }
    ftl.segments[segment as usize] = SegmentKind::Free;
    ftl.free_segments.push_back(segment);
}

/// Retire a segment after an erase failure. It stays out of the free list and
/// is recorded in the checkpoint's quarantine bitmap.
pub(crate) fn quarantine_segment(ftl: &mut BlockFtl, segment: u32) {
    if segment as usize >= ftl.segments.len() {
        pr_err!("cannot quarantine out-of-range segment {}", segment);
        return;
    }
    ftl.segments[segment as usize] = SegmentKind::Quarantined;
    let word = segment as usize / bits::BITS_PER_UINT64;
    if word < ftl.quarantine.len() {
        bits::set_bit(&mut ftl.quarantine, segment as u64);
    } else {
        pr_err!("quarantine bitmap is missing segment {}", segment);
    }
}

/// Find the active log slot owned by `lbn`.
pub(crate) fn active_slot_for(ftl: &BlockFtl, lbn: usize) -> Option<usize> {
    let slot = *ftl.log_of.get(lbn)?;
    if slot == PADDR_EMPTY {
        return None;
    }
    let index = slot as usize;
    let block = ftl.log_blocks.get(index)?;
    (block.owner == lbn as u32 && block.pbn != PADDR_EMPTY).then_some(index)
}

/// Find an inactive log slot.
pub(crate) fn free_log_slot(ftl: &BlockFtl) -> Option<usize> {
    ftl.log_blocks
        .iter()
        .position(|slot| slot.owner == PADDR_EMPTY && slot.pbn == PADDR_EMPTY)
}

/// Find the oldest active log slot, breaking age ties by slot index.
pub(crate) fn oldest_active_slot(ftl: &BlockFtl) -> Option<usize> {
    ftl.log_blocks
        .iter()
        .enumerate()
        .filter(|(_, slot)| slot.owner != PADDR_EMPTY)
        .min_by_key(|(index, slot)| (slot.age, *index))
        .map(|(index, _)| index)
}

/// Resolve `(lbn, page offset)` to the newest physical page holding it.
///
/// A log page entry overrides the data block page for that offset. `None`
/// means the logical page is not mapped and reads as zeros.
pub(crate) fn lookup(ftl: &BlockFtl, lbn: usize, offset: usize) -> Option<(u32, u32)> {
    if lbn >= ftl.logical_blocks || offset >= ftl.pages_per_segment() {
        return None;
    }
    if let Some(index) = active_slot_for(ftl, lbn) {
        let slot = &ftl.log_blocks[index];
        if let Some(&log_page) = slot.page_map.get(offset) {
            if log_page != PADDR_EMPTY {
                return Some((slot.pbn, log_page));
            }
        }
    }
    let data = *ftl.block_map.get(lbn)?;
    (data != PADDR_EMPTY).then_some((data, offset as u32))
}

/// Validate `offset` and `len` against the FTL's logical capacity.
pub(crate) fn checked_range(ftl: &BlockFtl, offset: usize, len: usize) -> io::Result<()> {
    if ftl.logical_blocks == 0 || ftl.block_map.len() != ftl.logical_blocks || ftl.capacity == 0 {
        pr_err!("block FTL is not open");
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    if offset > ftl.capacity || len > ftl.capacity - offset {
        pr_err!(
            "block FTL range is outside capacity (offset: {}, len: {}, capacity: {})",
            offset,
            len,
            ftl.capacity
        );
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    Ok(())
}

/// Mark a slot active and initialize its owner, age, cursor and page map.
pub(crate) fn activate_log_slot(ftl: &mut BlockFtl, slot_index: usize, lbn: usize, pbn: u32) {
    let slot: &mut LogSlot = &mut ftl.log_blocks[slot_index];
    slot.pbn = pbn;
    slot.owner = lbn as u32;
    slot.age = ftl.next_age;
    ftl.next_age = ftl.next_age.wrapping_add(1);
    slot.next_page = 0;
    slot.page_map.fill(PADDR_EMPTY);
    ftl.log_of[lbn] = slot_index as u32;
    ftl.segments[pbn as usize] = SegmentKind::Log;
    pr_debug!("allocated log block (lbn: {}, segment: {})", lbn, pbn);
}

/// Mark a slot inactive after its log block has been merged.
pub(crate) fn deactivate_log_slot(ftl: &mut BlockFtl, slot_index: usize) {
    ftl.log_blocks[slot_index].reset();
}

/// Print a short warning when a merge leaves a quarantined segment behind.
pub(crate) fn warn_quarantined(segment: u32) {
    pr_warn!("segment {} quarantined after erase failure", segment);
}
