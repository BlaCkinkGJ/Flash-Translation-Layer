//! No-op journal entry points used by the `no-journal` feature.

use std::io;

use crate::device::device_address;
use crate::ftl::page::PageFtl;

/// State type kept for the shared [`crate::ftl::page::PageFtl`] layout.
pub(crate) struct JournalState {
    pub(crate) dirty: bool,
    pub(crate) broken: bool,
}

/// No journal means no reserved segments.
#[cfg(test)]
pub(crate) const RESERVED_SEGMENTS: usize = 0;

pub(crate) fn flush_journal(_pgftl: &mut PageFtl) -> io::Result<()> {
    Ok(())
}

pub(crate) fn reserved_segments(
    _total_segments: usize,
    _pages_per_segment: usize,
    _page_size: usize,
) -> Option<usize> {
    Some(0)
}

pub(crate) fn recover(_pgftl: &mut PageFtl) -> io::Result<Option<JournalState>> {
    Ok(None)
}

pub(crate) fn compact(_pgftl: &mut PageFtl) -> io::Result<()> {
    Ok(())
}

pub(crate) fn append_claim(_pgftl: &mut PageFtl, _paddr: device_address) -> io::Result<()> {
    Ok(())
}

pub(crate) fn append_commit(
    _pgftl: &mut PageFtl,
    _lpn: usize,
    _paddr: device_address,
) -> io::Result<()> {
    Ok(())
}

pub(crate) fn batch_capacity(page_size: usize) -> usize {
    page_size.saturating_sub(32) / 8
}

pub(crate) fn append_claim_batch(_pgftl: &mut PageFtl, _paddrs: &[u32]) -> io::Result<()> {
    Ok(())
}

pub(crate) fn append_commit_batch(
    _pgftl: &mut PageFtl,
    _lpns: &[usize],
    _paddrs: &[u32],
) -> io::Result<()> {
    Ok(())
}

pub(crate) fn append_erase_begin(_pgftl: &mut PageFtl, _segnum: usize) -> io::Result<()> {
    Ok(())
}

pub(crate) fn append_erase_done(_pgftl: &mut PageFtl, _segnum: usize) -> io::Result<()> {
    Ok(())
}
