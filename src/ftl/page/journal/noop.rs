//! No-op journal entry points used by the `no-journal` feature.

use std::io;

use crate::device::device_address;
use crate::ftl::page::PageFtl;

const RECORD_HEADER_BYTES: usize = 28;
const BATCH_COUNT_BYTES: usize = 4;
const COMMIT_BATCH_ENTRY_BYTES: usize = 8;

/// One commit batch entry pairing an LPN with its physical address.
#[derive(Clone, Copy)]
pub(crate) struct CommitEntry {
    pub(super) lpn: usize,
    pub(super) paddr: u32,
}

impl CommitEntry {
    pub(super) const fn new(lpn: usize, paddr: u32) -> Self {
        Self { lpn, paddr }
    }
}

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

#[must_use]
pub(crate) fn batch_capacity(page_size: usize) -> usize {
    page_size.saturating_sub(RECORD_HEADER_BYTES + BATCH_COUNT_BYTES) / COMMIT_BATCH_ENTRY_BYTES
}

pub(crate) fn append_claim_batch(_pgftl: &mut PageFtl, _paddrs: &[u32]) -> io::Result<()> {
    Ok(())
}

pub(crate) fn append_commit_batch(
    _pgftl: &mut PageFtl,
    _entries: &[CommitEntry],
) -> io::Result<()> {
    Ok(())
}

pub(crate) fn append_erase_begin(_pgftl: &mut PageFtl, _segnum: usize) -> io::Result<()> {
    Ok(())
}

pub(crate) fn append_erase_done(_pgftl: &mut PageFtl, _segnum: usize) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::DEVICE_PAGE_SIZE;

    #[test]
    fn batch_capacity_matches_the_commit_entry_layout() {
        assert_eq!(batch_capacity(DEVICE_PAGE_SIZE), 1020);
        assert_eq!(batch_capacity(2048), 252);
        assert_eq!(batch_capacity(32), 0);
    }
}
