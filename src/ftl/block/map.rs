//! Block FTL segment allocation, log slot lookup and range checks.

use ::core::slice;
use anyhow::{bail, Result};

use crate::bits;
use crate::device::{device, PADDR_EMPTY};
use crate::ftl::block::{os_error, BlockFtl, LogSlot, SegmentKind};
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
pub(crate) fn allocate_segment(ftl: &mut BlockFtl) -> Result<u32> {
    ftl.free_segments.pop_front().ok_or_else(|| {
        pr_err!("block FTL has no free segment");
        os_error(libc::ENOSPC)
    })
}

/// Return an erased segment to the free list.
pub(crate) fn release_segment(ftl: &mut BlockFtl, segment: u32) {
    let Some(kind) = ftl.segments.get_mut(segment as usize) else {
        pr_err!("cannot release out-of-range segment {}", segment);
        return;
    };
    *kind = SegmentKind::Free;
    ftl.free_segments.push_back(segment);
}

/// Retire a segment after an erase failure. It stays out of the free list and
/// is recorded in the checkpoint's quarantine bitmap.
pub(crate) fn quarantine_segment(ftl: &mut BlockFtl, segment: u32) {
    let Some(kind) = ftl.segments.get_mut(segment as usize) else {
        pr_err!("cannot quarantine out-of-range segment {}", segment);
        return;
    };
    *kind = SegmentKind::Quarantined;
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
    ftl.log_blocks
        .get(index)
        .filter(|block| block.owner == lbn as u32 && block.pbn != PADDR_EMPTY)
        .map(|_| index)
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
    active_slot_for(ftl, lbn)
        .and_then(|index| {
            let slot = &ftl.log_blocks[index];
            slot.page_map
                .get(offset)
                .copied()
                .filter(|&page| page != PADDR_EMPTY)
                .map(|page| (slot.pbn, page))
        })
        .or_else(|| {
            ftl.block_map
                .get(lbn)
                .copied()
                .filter(|&data| data != PADDR_EMPTY)
                .map(|data| (data, offset as u32))
        })
}

/// Validate `offset` and `len` against the FTL's logical capacity.
pub(crate) fn checked_range(ftl: &BlockFtl, offset: usize, len: usize) -> Result<()> {
    if ftl.logical_blocks == 0 || ftl.block_map.len() != ftl.logical_blocks || ftl.capacity == 0 {
        pr_err!("block FTL is not open");
        bail!(os_error(libc::EINVAL));
    }
    if offset > ftl.capacity || len > ftl.capacity - offset {
        pr_err!(
            "block FTL range is outside capacity (offset: {}, len: {}, capacity: {})",
            offset,
            len,
            ftl.capacity
        );
        bail!(os_error(libc::EINVAL));
    }
    Ok(())
}

/// One contiguous transfer slice that lies inside a single logical page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PageChunk {
    /// Byte offset within the caller's transfer buffer.
    pub(crate) start: usize,
    /// Byte offset within the page that holds this slice.
    pub(crate) in_page: usize,
    /// Number of bytes in this slice.
    pub(crate) len: usize,
    /// Logical block number that owns the page.
    pub(crate) lbn: usize,
    /// Page offset inside the logical block.
    pub(crate) page_offset: usize,
}

/// Split a logical byte range into page-bounded transfer slices.
pub(crate) fn page_chunks(
    offset: usize,
    len: usize,
    page_size: usize,
    pages_per_segment: usize,
) -> impl Iterator<Item = PageChunk> {
    let last_lpn = (len != 0 && page_size != 0 && pages_per_segment != 0)
        .then(|| (offset + len - 1) / page_size);
    last_lpn.into_iter().flat_map(move |last_lpn| {
        let first_lpn = offset / page_size;
        let end = offset + len;
        (first_lpn..=last_lpn).map(move |lpn| {
            let page_start = lpn * page_size;
            let start = offset.max(page_start);
            let end_in_page = end.min(page_start.saturating_add(page_size));
            PageChunk {
                start: start - offset,
                in_page: start - page_start,
                len: end_in_page - start,
                lbn: lpn / pages_per_segment,
                page_offset: lpn % pages_per_segment,
            }
        })
    })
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
