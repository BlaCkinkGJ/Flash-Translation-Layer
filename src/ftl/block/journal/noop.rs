//! No-op block journal entry points for the `no-journal` feature.

use anyhow::Result;

use super::Layout;
use crate::ftl::block::BlockFtl;

pub(crate) fn layout_for(
    total_segments: usize,
    _pages_per_segment: usize,
    _page_size: usize,
) -> Option<Layout> {
    (total_segments != 0).then_some(Layout {
        user_segments: total_segments,
        checkpoint_slots: [0; 2],
        slot_segments: 0,
        journal_segment: 0,
    })
}

#[cfg(test)]
pub(crate) fn total_segments_for_user(
    user_segments: usize,
    _pages_per_segment: usize,
    _page_size: usize,
) -> Option<usize> {
    Some(user_segments)
}

pub(crate) fn recover(_ftl: &mut BlockFtl) -> Result<()> {
    Ok(())
}

pub(crate) fn compact(_ftl: &mut BlockFtl) -> Result<()> {
    Ok(())
}

pub(crate) fn flush_device(_ftl: &mut BlockFtl) -> Result<()> {
    Ok(())
}

pub(crate) fn append_log_activate(
    _ftl: &mut BlockFtl,
    _lbn: usize,
    _slot: usize,
    _pbn: u32,
) -> Result<()> {
    Ok(())
}

pub(crate) fn append_log_claim(
    _ftl: &mut BlockFtl,
    _lbn: usize,
    _offset: usize,
    _page: u32,
) -> Result<()> {
    Ok(())
}

pub(crate) fn append_log_commit(
    _ftl: &mut BlockFtl,
    _lbn: usize,
    _offset: usize,
    _page: u32,
) -> Result<()> {
    Ok(())
}

pub(crate) fn append_merge_begin(_ftl: &mut BlockFtl, _lbn: usize, _target: u32) -> Result<()> {
    Ok(())
}

pub(crate) fn append_merge_commit(_ftl: &mut BlockFtl, _lbn: usize, _target: u32) -> Result<()> {
    Ok(())
}

pub(crate) fn append_erase_done(_ftl: &mut BlockFtl, _segment: u32) -> Result<()> {
    Ok(())
}

pub(crate) fn append_quarantine(_ftl: &mut BlockFtl, _segment: u32) -> Result<()> {
    Ok(())
}
