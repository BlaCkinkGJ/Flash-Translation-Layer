//! No-op journal entry points used by the `no-journal` feature.

use std::io;

use crate::device::{device_address, DeviceBackend};
use crate::ftl::PageFtl;

/// State type kept for the shared [`crate::ftl::PageFtl`] layout.
pub(crate) struct JournalState {
    pub(crate) dirty: bool,
    pub(crate) broken: bool,
}

/// No journal means no reserved segments.
#[cfg(test)]
pub(crate) const RESERVED_SEGMENTS: usize = 0;

pub(crate) fn flush_journal<B: DeviceBackend>(_pgftl: &mut PageFtl<B>) -> io::Result<()> {
    Ok(())
}

pub(crate) fn reserved_segments(
    _total_segments: usize,
    _pages_per_segment: usize,
    _page_size: usize,
) -> Option<usize> {
    Some(0)
}

pub(crate) fn recover<B: DeviceBackend>(
    _pgftl: &mut PageFtl<B>,
) -> io::Result<Option<JournalState>> {
    Ok(None)
}

pub(crate) fn compact<B: DeviceBackend>(_pgftl: &mut PageFtl<B>) -> io::Result<()> {
    Ok(())
}

pub(crate) fn append_claim<B: DeviceBackend>(
    _pgftl: &mut PageFtl<B>,
    _paddr: device_address,
) -> io::Result<()> {
    Ok(())
}

pub(crate) fn append_commit<B: DeviceBackend>(
    _pgftl: &mut PageFtl<B>,
    _lpn: usize,
    _paddr: device_address,
) -> io::Result<()> {
    Ok(())
}

pub(crate) fn append_erase_begin<B: DeviceBackend>(
    _pgftl: &mut PageFtl<B>,
    _segnum: usize,
) -> io::Result<()> {
    Ok(())
}

pub(crate) fn append_erase_done<B: DeviceBackend>(
    _pgftl: &mut PageFtl<B>,
    _segnum: usize,
) -> io::Result<()> {
    Ok(())
}
