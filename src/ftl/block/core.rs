//! Block FTL lifecycle: geometry derivation, open, close and state teardown.

use ::core::ffi::c_int;
use anyhow::{bail, Result};
use std::collections::VecDeque;
use std::ffi::CStr;

use crate::device::{DEVICE_NR_BLOCKS_BITS, PADDR_EMPTY};
use crate::ftl::block;
use crate::ftl::block::{journal, BlockFtl, LogBlock, SegmentKind};
use crate::{pr_debug, pr_err, pr_warn};

/// Open the block FTL on its device, initialize geometry, and recover the
/// on-device checkpoint and journal.
///
/// Returns `0` on success or a negated errno. A failing setup closes the
/// device again and leaves no mapping state. Corrupt durable state fails open
/// rather than starting empty.
pub(crate) fn open(ftl: &mut BlockFtl, name: Option<&CStr>, flags: c_int) -> c_int {
    open_impl(ftl, name, flags).map_or_else(|err| -block::errno(&err), |()| 0)
}

/// Close the block FTL: compact a dirty journal into a checkpoint, clear all
/// mapping state, and close the device.
///
/// Returns the device close result or `0` when there is no device. A checkpoint
/// save failure is logged and does not fail close.
pub(crate) fn close(ftl: &mut BlockFtl) -> c_int {
    let dirty = ftl
        .journal
        .as_ref()
        .is_some_and(|journal| journal.dirty && !journal.broken);
    if dirty {
        if let Err(err) = journal::compact(ftl) {
            pr_warn!("block checkpoint compaction failed ({:#})", err);
        }
    }
    clear_state(ftl);
    ftl.dev.get_mut().map_or(0, |dev| dev.close())
}

/// Flush pending writes to the device backend.
///
/// With an attached journal this flushes the journal's device writes and
/// marks the journal broken on failure. Without a journal, it calls the
/// backend flush directly.
pub(crate) fn flush(ftl: &mut BlockFtl) -> c_int {
    if ftl.dev.get().is_none() {
        return -libc::ENODEV;
    }
    let result = if ftl.journal.is_some() {
        journal::flush_device(ftl)
    } else {
        ftl.dev_mut().flush().map_err(anyhow::Error::from)
    };
    result.map_or_else(|err| -block::errno(&err), |()| 0)
}

/// Derived geometry for a block FTL over a device.
#[derive(Debug, PartialEq, Eq)]
struct Geometry {
    max_log_blocks: usize,
    logical_blocks: usize,
    segment_size: usize,
    capacity: usize,
}

fn open_impl(ftl: &mut BlockFtl, name: Option<&CStr>, flags: c_int) -> Result<()> {
    if ftl.dev.get().is_none() {
        pr_err!("block FTL has no device");
        bail!(block::os_error(libc::EINVAL));
    }
    if flags & libc::O_CREAT == 0 {
        pr_warn!("current version needs to O_CREAT flag");
    }

    if let Err(err) = ftl.dev_mut().open(name, flags) {
        pr_err!("device open failed (errno: {})", err);
        bail!(block::os_error(if err < 0 { -err } else { libc::EINVAL }));
    }

    let total_segments = ftl.dev().nr_segments();
    let pages_per_segment = ftl.dev().pages_per_segment();
    let page_size = ftl.dev().page_size();
    let Some(layout) = journal::layout_for(total_segments, pages_per_segment, page_size) else {
        pr_err!(
            "device geometry ({} segments, {} pages per segment, {} byte pages) cannot fit the block journal",
            total_segments,
            pages_per_segment,
            page_size
        );
        cleanup_open(ftl);
        bail!(block::os_error(libc::EINVAL));
    };
    if (layout.user_segments..total_segments).any(|segment| ftl.dev().is_bad_segment(segment)) {
        pr_err!("a reserved block journal segment is marked bad");
        cleanup_open(ftl);
        bail!(block::os_error(libc::EIO));
    }

    clear_state(ftl);
    ftl.o_flags = flags;
    ftl.reserved_segments = total_segments - layout.user_segments;
    init_empty(ftl, layout.user_segments).inspect_err(|err| {
        pr_err!("block FTL setup failed (errno: {})", block::errno(err));
        cleanup_open(ftl);
    })?;
    journal::recover(ftl).inspect_err(|err| {
        pr_err!(
            "block FTL recovery failed (errno: {}, err: {:#})",
            block::errno(err),
            err
        );
        cleanup_open(ftl);
    })?;
    pr_debug!(
        "block FTL recovered: user segments {}, reserved {}",
        layout.user_segments,
        ftl.reserved_segments
    );
    Ok(())
}

fn derive_geometry(
    nr_segments: usize,
    usable_segments: usize,
    pages_per_segment: usize,
    page_size: usize,
) -> Result<Geometry> {
    let max_segments = 1u64 << DEVICE_NR_BLOCKS_BITS;
    if nr_segments == 0 || nr_segments as u64 > max_segments {
        pr_err!(
            "invalid block FTL segment count (segments: {}, max: {})",
            nr_segments,
            max_segments
        );
        bail!(block::os_error(libc::EINVAL));
    }
    if pages_per_segment == 0 || pages_per_segment > u32::MAX as usize || page_size == 0 {
        pr_err!(
            "invalid block FTL geometry (pages per segment: {}, page size: {})",
            pages_per_segment,
            page_size
        );
        bail!(block::os_error(libc::EINVAL));
    }

    let max_log_blocks = (usable_segments / crate::ftl::block::LOG_BLOCKS_DIVISOR).max(1);
    if usable_segments <= max_log_blocks.saturating_add(crate::ftl::block::RESERVED_SEGMENTS) {
        pr_err!(
            "not enough usable segments for block FTL (usable: {}, log blocks: {})",
            usable_segments,
            max_log_blocks
        );
        bail!(block::os_error(libc::EINVAL));
    }
    let logical_blocks = usable_segments - max_log_blocks - crate::ftl::block::RESERVED_SEGMENTS;
    let segment_size = pages_per_segment.checked_mul(page_size).ok_or_else(|| {
        pr_err!("block FTL segment size overflows");
        block::os_error(libc::EINVAL)
    })?;
    let capacity = logical_blocks.checked_mul(segment_size).ok_or_else(|| {
        pr_err!("block FTL capacity overflows");
        block::os_error(libc::EINVAL)
    })?;
    Ok(Geometry {
        max_log_blocks,
        logical_blocks,
        segment_size,
        capacity,
    })
}

fn clear_state(ftl: &mut BlockFtl) {
    ftl.block_map = Vec::new();
    ftl.log_of = Vec::new();
    ftl.log_blocks = Vec::new();
    ftl.segments = Vec::new();
    ftl.free_segments = VecDeque::new();
    ftl.quarantine = Vec::new();
    ftl.logical_blocks = 0;
    ftl.max_log_blocks = 0;
    ftl.next_age = 0;
    ftl.capacity = 0;
    ftl.reserved_segments = 0;
    ftl.journal = None;
    ftl.o_flags = 0;
}

fn init_empty(ftl: &mut BlockFtl, user_segments: usize) -> Result<()> {
    let dev = ftl.dev();
    let nr_segments = dev.nr_segments();
    let pages_per_segment = dev.pages_per_segment();
    let page_size = dev.page_size();
    let usable_segments = (0..user_segments)
        .filter(|&segment| !dev.is_bad_segment(segment))
        .count();
    let geometry = derive_geometry(nr_segments, usable_segments, pages_per_segment, page_size)?;
    let max_log_blocks = geometry.max_log_blocks;
    let logical_blocks = geometry.logical_blocks;
    let capacity = geometry.capacity;

    let segments = block::try_collect(
        user_segments,
        (0..user_segments).map(|segment| {
            if dev.is_bad_segment(segment) {
                SegmentKind::Bad
            } else {
                SegmentKind::Free
            }
        }),
    )?;
    let free_segments = block::try_collect_deque(
        user_segments,
        segments
            .iter()
            .enumerate()
            .filter_map(|(segment, kind)| (*kind == SegmentKind::Free).then_some(segment as u32)),
    )?;
    let log_blocks = block::try_collect_results(
        max_log_blocks,
        (0..max_log_blocks).map(|_| -> Result<LogBlock> {
            Ok(LogBlock {
                pbn: PADDR_EMPTY,
                owner: PADDR_EMPTY,
                age: 0,
                next_page: 0,
                page_map: block::try_vec(pages_per_segment, PADDR_EMPTY)?,
            })
        }),
    )?;
    let quarantine = block::try_vec(user_segments.div_ceil(64), 0u64)?;
    let block_map = block::try_vec(logical_blocks, PADDR_EMPTY)?;
    let log_of = block::try_vec(logical_blocks, PADDR_EMPTY)?;

    ftl.block_map = block_map;
    ftl.log_of = log_of;
    ftl.log_blocks = log_blocks;
    ftl.segments = segments;
    ftl.free_segments = free_segments;
    ftl.quarantine = quarantine;
    ftl.logical_blocks = logical_blocks;
    ftl.max_log_blocks = max_log_blocks;
    ftl.next_age = 0;
    ftl.capacity = capacity;

    pr_debug!(
        "block FTL geometry: usable segments {}, log blocks {}, logical blocks {}, capacity {}",
        usable_segments,
        max_log_blocks,
        logical_blocks,
        capacity
    );
    debug_assert_eq!(geometry.segment_size, pages_per_segment * page_size);
    Ok(())
}

/// Close the device after a failed open, ignoring its result.
fn cleanup_open(ftl: &mut BlockFtl) {
    clear_state(ftl);
    let _ = ftl.dev.get_mut().map(|dev| dev.close());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geometry_splits_capacity_and_rejects_invalid_values() {
        assert_eq!(
            derive_geometry(4, 4, 2, 64).unwrap(),
            Geometry {
                max_log_blocks: 1,
                logical_blocks: 2,
                segment_size: 128,
                capacity: 256,
            }
        );
        assert_eq!(
            derive_geometry(64, 64, 2048, 8192).unwrap(),
            Geometry {
                max_log_blocks: 8,
                logical_blocks: 55,
                segment_size: 16 * 1024 * 1024,
                capacity: 55 * 16 * 1024 * 1024,
            }
        );

        let too_many = (1usize << DEVICE_NR_BLOCKS_BITS).saturating_add(1);
        assert_eq!(
            block::optional_errno(&derive_geometry(too_many, 3, 2, 64).unwrap_err()),
            Some(libc::EINVAL)
        );
        assert_eq!(
            block::optional_errno(&derive_geometry(4, 4, 0, 64).unwrap_err()),
            Some(libc::EINVAL)
        );
        assert_eq!(
            block::optional_errno(&derive_geometry(4, 4, 2, 0).unwrap_err()),
            Some(libc::EINVAL)
        );
        assert_eq!(
            block::optional_errno(&derive_geometry(4, 2, 2, 64).unwrap_err()),
            Some(libc::EINVAL)
        );
    }
}
