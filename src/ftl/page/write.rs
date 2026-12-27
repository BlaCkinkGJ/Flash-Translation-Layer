//! Page FTL write path.
//!
//! [`write_page`] resolves the logical page and in-page offset, takes a free
//! physical page and hands a whole page to the device: the caller's bytes when
//! the request covers the page, or a page buffer filled from the previous
//! mapping and spliced with the caller's bytes for a partial write. It then
//! updates the L2P table and invalidates the old mapping.
//!
//! `write_pages` writes a multi-page transfer as one claim batch, one data
//! flush, one commit batch and one metadata update pass. `write_batch` uses the
//! same phase ordering for garbage collection's page copies.
//!
//! A partial write reuses one page buffer per worker thread. The write still
//! programs a whole physical page because NAND cannot rewrite part of a page.

use core::cell::Cell;
use core::ops::ControlFlow;
use core::sync::atomic::Ordering;
use std::io;

use crate::bits;
use crate::device::{device_address, DeviceDirection, PADDR_EMPTY};
use crate::ftl::page;
use crate::ftl::page::journal;
use crate::ftl::page::{PageFtl, PageRequest};
use crate::{pr_debug, pr_err};

std::thread_local! {
    /// One page sized buffer per worker, reused by partial writes.
    static WORKER_PAGE_BUFFER: Cell<Option<Vec<u8>>> = const { Cell::new(None) };
}

fn take_page_buffer(page_size: usize) -> Vec<u8> {
    WORKER_PAGE_BUFFER.with(|cell| match cell.take() {
        Some(buffer) if buffer.len() == page_size => buffer,
        _ => vec![0u8; page_size],
    })
}

fn return_page_buffer(buffer: Vec<u8>) {
    WORKER_PAGE_BUFFER.with(|cell| cell.set(Some(buffer)));
}

/// Queue `segnum` for GC when it has no free page left and is not queued.
fn queue_segment_if_full(pgftl: &mut PageFtl, segnum: usize) {
    if pgftl.segments[segnum].free_pages() == 0 && !bits::get_bit(&pgftl.gc_seg_bits, segnum as u64)
    {
        pgftl.gc_list.insert(0, segnum);
        bits::set_bit(&mut pgftl.gc_seg_bits, segnum as u64);
    }
}

/// Queue every full segment holding one of `paddrs` for GC.
fn queue_full_segments(pgftl: &mut PageFtl, paddrs: &[u32]) {
    paddrs.iter().for_each(|&paddr| {
        queue_segment_if_full(pgftl, device_address::from(paddr).block() as usize);
    });
}

/// Drop the mapping of `lpn`, unlink it from its segment and queue that
/// segment for GC once it has no free page left.
fn invalidate(pgftl: &mut PageFtl, lpn: usize) {
    let paddr = device_address::from(pgftl.trans_map[lpn]);
    let segnum = paddr.block() as usize;
    let segment = &mut pgftl.segments[segnum];

    if let Some(index) = segment.lpn_list.iter().position(|&entry| entry == lpn) {
        segment.lpn_list.remove(index);
    }
    segment.nr_valid_pages.fetch_sub(1, Ordering::SeqCst);
    pgftl.trans_map[lpn] = PADDR_EMPTY;
    queue_segment_if_full(pgftl, segnum);
}

/// Fill `buffer` with the page `lpn` is currently mapped to.
fn read_for_overwrite(pgftl: &mut PageFtl, lpn: usize, buffer: &mut [u8]) -> io::Result<()> {
    let page_size = pgftl.dev().page_size();
    let mut read_request = PageRequest::new(DeviceDirection::Read, lpn * page_size, buffer);
    if page::read::read_page(pgftl, &mut read_request, false).is_err() {
        pr_err!("previous buffer read failed");
        return Err(io::Error::from_raw_os_error(libc::EFAULT));
    }
    Ok(())
}

fn update_metadata(pgftl: &mut PageFtl, paddr: device_address, sector: usize) {
    let lpn = pgftl.lpn(sector);
    if pgftl.trans_map[lpn] != PADDR_EMPTY {
        invalidate(pgftl, lpn);
        pr_debug!("invalidate address: {} => {}", lpn, pgftl.trans_map[lpn]);
    }

    pgftl.segments[paddr.block() as usize].lpn_list.push(lpn);
    let _ = page::map::update_map(pgftl, sector, paddr.lpn);
    pr_debug!(
        "new address: {} => {} (seg: {})",
        lpn,
        pgftl.trans_map[lpn],
        paddr.block()
    );
}

/// Prepare the full page for `request` and program it at `paddr`.
fn write_request_page(
    pgftl: &mut PageFtl,
    request: &mut PageRequest,
    paddr: device_address,
) -> io::Result<()> {
    let page_size = pgftl.dev().page_size();
    let sector = request.sector();
    let lpn = pgftl.lpn(sector);
    let offset = pgftl.page_offset(sector);
    let write_size = request.data_len();
    let uses_page_buffer = !(offset == 0 && write_size == page_size && request.has_data());
    let mut buffer = if uses_page_buffer {
        take_page_buffer(page_size)
    } else {
        Vec::new()
    };
    if uses_page_buffer {
        if pgftl.trans_map[lpn] != PADDR_EMPTY {
            if let Err(err) = read_for_overwrite(pgftl, lpn, &mut buffer) {
                return_page_buffer(buffer);
                return Err(err);
            }
        } else {
            buffer.fill(0);
        }
    }

    let Some(src) = request.data_mut() else {
        if uses_page_buffer {
            return_page_buffer(buffer);
        }
        pr_err!("write data pointer is NULL");
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    };
    if uses_page_buffer {
        buffer[offset..offset + write_size].copy_from_slice(&src[..write_size]);
    }
    let payload: &[u8] = if uses_page_buffer { &buffer } else { src };
    let result = pgftl
        .dev_mut()
        .write_page(paddr, payload)
        .inspect_err(|_| pr_err!("device write failed (ppn: {})", paddr));
    if uses_page_buffer {
        return_page_buffer(buffer);
    }
    result
}

/// Validate the logical page and in-page bounds of one write request.
fn validate_request_range(
    pgftl: &PageFtl,
    request: &PageRequest,
    entries: usize,
    page_size: usize,
) -> Option<usize> {
    let lpn = pgftl.lpn(request.sector());
    let offset = pgftl.page_offset(request.sector());
    if lpn >= entries {
        pr_err!("invalid lpn detected (lpn: {}, max: {})", lpn, entries);
        return None;
    }
    if offset.saturating_add(request.data_len()) > page_size {
        pr_err!(
            "overflow the write data (offset: {}, length: {})",
            offset,
            request.data_len()
        );
        return None;
    }
    if u32::try_from(lpn).is_err() {
        pr_err!("invalid lpn detected (lpn: {}, max: {})", lpn, entries);
        return None;
    }
    Some(lpn)
}

/// Validate one request for a batched write and return its LPN.
fn validate_write_request(
    pgftl: &PageFtl,
    request: &PageRequest,
    entries: usize,
    page_size: usize,
) -> Option<usize> {
    let lpn = validate_request_range(pgftl, request, entries, page_size)?;
    if !request.has_data() {
        pr_err!("write data pointer is null");
        return None;
    }
    Some(lpn)
}

/// Apply the committed mapping updates for one batch.
fn commit_metadata(pgftl: &mut PageFtl, entries: &[journal::CommitEntry]) {
    let page_size = pgftl.dev().page_size();
    entries.iter().for_each(|entry| {
        update_metadata(
            pgftl,
            device_address::from(entry.paddr),
            entry.lpn * page_size,
        );
    });
}

/// Build paired entries for a batch commit from matching slices.
fn batch_commit_entries(lpns: &[usize], paddrs: &[u32]) -> Vec<journal::CommitEntry> {
    lpns.iter()
        .copied()
        .zip(paddrs.iter().copied())
        .map(|(lpn, paddr)| journal::CommitEntry::new(lpn, paddr))
        .collect()
}

/// Flush the data phase, append the commit batch and update metadata.
fn commit_batch(pgftl: &mut PageFtl, entries: &[journal::CommitEntry]) -> io::Result<()> {
    journal::flush_journal(pgftl)?;
    journal::append_commit_batch(pgftl, entries)
        .inspect_err(|_| pr_err!("journal commit failed"))?;
    commit_metadata(pgftl, entries);
    Ok(())
}

/// Write one batch chunk, returning the number of committed pages.
fn write_batch_chunk<F>(
    pgftl: &mut PageFtl,
    lpns: &[usize],
    base_index: usize,
    program: &mut F,
) -> usize
where
    F: FnMut(&mut PageFtl, usize, usize, device_address) -> io::Result<()>,
{
    let paddrs: Vec<u32> = lpns
        .iter()
        .map_while(|_| page::map::get_free_page(pgftl).map(|paddr| paddr.lpn))
        .collect();
    if paddrs.is_empty() {
        return 0;
    }
    let lpns = &lpns[..paddrs.len()];
    if journal::append_claim_batch(pgftl, &paddrs)
        .inspect_err(|_| pr_err!("journal claim failed"))
        .is_err()
    {
        queue_full_segments(pgftl, &paddrs);
        return 0;
    }
    let programmed = paddrs
        .iter()
        .enumerate()
        .position(|(index, &paddr)| {
            program(
                pgftl,
                base_index + index,
                lpns[index],
                device_address::from(paddr),
            )
            .is_err()
        })
        .unwrap_or(lpns.len());
    if programmed == lpns.len() {
        let entries = batch_commit_entries(lpns, &paddrs);
        return commit_batch(pgftl, &entries).map_or_else(
            |_| {
                queue_full_segments(pgftl, &paddrs);
                0
            },
            |()| lpns.len(),
        );
    }
    if programmed == 0 {
        queue_full_segments(pgftl, &paddrs);
        return 0;
    }
    let entries = batch_commit_entries(&lpns[..programmed], &paddrs[..programmed]);
    match commit_batch(pgftl, &entries) {
        Ok(()) => {
            queue_full_segments(pgftl, &paddrs[programmed..]);
            programmed
        }
        Err(_) => {
            queue_full_segments(pgftl, &paddrs);
            0
        }
    }
}

/// Write `request.data_len` bytes at `request.sector`.
///
/// A request without a payload is refused after the page claim, as in C,
/// leaving the claimed page allocated and unmapped.
///
/// # Errors
/// `EINVAL` for a logical page past the L2P table, a write running past the
/// end of its page, or a request without a payload. `EFAULT` when no free page
/// is left or the read for overwrite fails. A failed device write returns the
/// device's error code.
///
/// # Panics
/// When the FTL has no backing device.
pub fn write_page(pgftl: &mut PageFtl, request: &mut PageRequest) -> io::Result<usize> {
    let page_size = pgftl.dev().page_size();
    let write_size = request.data_len();
    let sector = request.sector();
    let nr_entries = pgftl.map_entries();
    let Some(lpn) = validate_request_range(pgftl, request, nr_entries, page_size) else {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    };

    let Some(paddr) = page::map::get_free_page(pgftl) else {
        pr_err!("cannot allocate the valid page from device");
        return Err(io::Error::from_raw_os_error(libc::EFAULT));
    };

    journal::append_claim(pgftl, paddr).inspect_err(|_| pr_err!("journal claim failed"))?;

    write_request_page(pgftl, request, paddr)?;
    journal::flush_journal(pgftl)?;
    journal::append_commit(pgftl, lpn, paddr).inspect_err(|_| pr_err!("journal commit failed"))?;

    update_metadata(pgftl, paddr, sector);
    Ok(write_size)
}

/// Write `requests` as one batched sequence and return the bytes committed.
///
/// An invalid request stops at the valid prefix. A failed allocation, journal
/// append or device write also returns only the committed prefix. Uncommitted
/// claimed pages stay allocated and unmapped, and full segments are queued for
/// GC.
///
/// # Panics
/// When the FTL has no backing device.
pub(crate) fn write_pages(pgftl: &mut PageFtl, requests: &mut [PageRequest<'_>]) -> usize {
    if requests.is_empty() {
        return 0;
    }
    let page_size = pgftl.dev().page_size();
    let entries = pgftl.map_entries();
    let lpns: Vec<usize> = requests
        .iter()
        .map_while(|request| validate_write_request(pgftl, request, entries, page_size))
        .collect();
    let committed = match lpns.len() {
        0 => 0,
        1 => usize::from(write_page(pgftl, &mut requests[0]).is_ok()),
        _ => write_batch(pgftl, &lpns, |pgftl, index, _lpn, paddr| {
            write_request_page(pgftl, &mut requests[index], paddr)
        }),
    };
    requests[..committed]
        .iter()
        .map(|request| request.data_len())
        .sum()
}

/// Write `lpns` in journal-sized chunks through `program`, returning the
/// number of committed pages.
///
/// Each chunk allocates its pages, appends one claim batch, programs the data
/// pages, flushes once, appends one commit batch and updates metadata. A data
/// failure commits the successfully programmed prefix.
///
/// # Panics
/// When the FTL has no backing device.
pub(crate) fn write_batch<F>(pgftl: &mut PageFtl, lpns: &[usize], mut program: F) -> usize
where
    F: FnMut(&mut PageFtl, usize, usize, device_address) -> io::Result<()>,
{
    let page_size = pgftl.dev().page_size();
    let limit = journal::batch_capacity(page_size);
    if limit == 0 {
        pr_err!("journal batch capacity is zero (page size: {})", page_size);
        return 0;
    }
    let outcome =
        lpns.chunks(limit)
            .enumerate()
            .try_fold(0usize, |committed, (chunk_index, chunk)| {
                let written = write_batch_chunk(pgftl, chunk, chunk_index * limit, &mut program);
                let total = committed + written;
                if written == chunk.len() {
                    ControlFlow::Continue(total)
                } else {
                    ControlFlow::Break(total)
                }
            });
    match outcome {
        ControlFlow::Break(total) | ControlFlow::Continue(total) => total,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::DEVICE_PAGE_SIZE;
    use crate::ftl::page::test_support::{self, Fixture};

    const NR_SEGMENTS: usize = 2;
    const PAGES_PER_SEGMENT: usize = 4;
    const TOTAL_PAGES: usize = NR_SEGMENTS * PAGES_PER_SEGMENT;

    fn new_fixture() -> Fixture {
        Fixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT)
    }

    #[test]
    fn reused_page_buffer_is_cleared_for_an_unmapped_lpn() {
        let mut f = new_fixture();
        let mut first = [0xaau8; 4];
        assert_eq!(test_support::write_at(&mut f, 4, &mut first).unwrap(), 4);
        let mut second = [0xbbu8; 4];
        assert_eq!(
            test_support::write_at(&mut f, DEVICE_PAGE_SIZE + 8, &mut second).unwrap(),
            4
        );
        let mut page = vec![0xffu8; DEVICE_PAGE_SIZE];
        assert_eq!(
            test_support::read_at(&mut f, DEVICE_PAGE_SIZE, &mut page).unwrap(),
            DEVICE_PAGE_SIZE
        );
        assert!(page[..8].iter().all(|byte| *byte == 0));
        assert_eq!(&page[8..12], &second[..]);
        assert!(page[12..].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn whole_page_write_needs_no_read_for_overwrite() {
        let mut f = new_fixture();
        let mut first: Vec<u8> = (0..DEVICE_PAGE_SIZE).map(|byte| byte as u8).collect();
        assert_eq!(
            test_support::write_at(&mut f, 0, &mut first).unwrap(),
            DEVICE_PAGE_SIZE
        );

        f.faults.fail_read.store(true, Ordering::SeqCst);
        let mut second = vec![0xa5u8; DEVICE_PAGE_SIZE];
        second[DEVICE_PAGE_SIZE - 1] = 0x5a;
        assert_eq!(
            test_support::write_at(&mut f, 0, &mut second).unwrap(),
            DEVICE_PAGE_SIZE
        );
        f.faults.fail_read.store(false, Ordering::SeqCst);

        let mut page = vec![0u8; DEVICE_PAGE_SIZE];
        assert_eq!(
            test_support::read_at(&mut f, 0, &mut page).unwrap(),
            DEVICE_PAGE_SIZE
        );
        assert_eq!(page, second);
        assert_eq!(f.valid(0), 1);
    }

    #[test]
    fn single_page_write_then_read_back() {
        let mut f = new_fixture();
        let data: Vec<u8> = (0..16u8).collect();
        let mut payload = data.clone();
        assert_eq!(test_support::write_at(&mut f, 0, &mut payload).unwrap(), 16);
        assert_eq!(f.pgftl.trans_map[0], 0);
        assert_eq!(f.pgftl.alloc_segnum, 0);
        assert_eq!(f.free(0), PAGES_PER_SEGMENT as i32 - 1);
        assert_eq!(f.valid(0), 1);
        assert_eq!(f.lpn_list_len(0), 1);
        assert_eq!(f.use_bits_word(0), 1);
        assert_eq!(f.gc_list_len(), 0);

        let mut page = vec![0xffu8; DEVICE_PAGE_SIZE];
        assert_eq!(
            test_support::read_at(&mut f, 0, &mut page).unwrap(),
            DEVICE_PAGE_SIZE
        );
        assert_eq!(&page[..16], &data[..]);
        assert!(page[16..].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn overwrite_invalidates_the_previous_mapping() {
        let mut f = new_fixture();
        let first: Vec<u8> = (0..16u8).map(|i| 0x10 + i).collect();
        let mut payload = first.clone();
        assert_eq!(
            test_support::write_at(&mut f, 100, &mut payload).unwrap(),
            16
        );
        assert_eq!(f.pgftl.trans_map[0], 0);

        let second = [0x11u8, 0x22, 0x33, 0x44];
        let mut payload = second;
        assert_eq!(
            test_support::write_at(&mut f, 102, &mut payload).unwrap(),
            4
        );
        let new_ppn = device_address::from_segment_page(0, 1).lpn;
        assert_eq!(f.pgftl.trans_map[0], new_ppn);
        assert_eq!(f.valid(0), 1);
        assert_eq!(f.free(0), PAGES_PER_SEGMENT as i32 - 2);
        assert_eq!(f.lpn_list_len(0), 1);
        assert_eq!(f.gc_list_len(), 0);
        assert!(!f.gc_bit(0));

        let mut page = vec![0u8; DEVICE_PAGE_SIZE];
        assert_eq!(
            test_support::read_at(&mut f, 0, &mut page).unwrap(),
            DEVICE_PAGE_SIZE
        );
        assert_eq!(&page[100..102], &first[..2]);
        assert_eq!(&page[102..106], &second[..]);
        assert_eq!(&page[106..116], &first[6..]);
        assert!(page[..100].iter().all(|byte| *byte == 0));
        assert!(page[116..].iter().all(|byte| *byte == 0));

        let mut old = vec![0u8; DEVICE_PAGE_SIZE];
        test_support::read_physical_page(&mut f, 0, &mut old);
        assert_eq!(&old[100..116], &first[..]);
        assert!(old[..100].iter().all(|byte| *byte == 0));
        assert!(old[116..].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn filling_a_segment_queues_it_for_gc_once() {
        let mut f = new_fixture();
        for lpn in 0..PAGES_PER_SEGMENT {
            let mut payload = vec![lpn as u8; 8];
            assert_eq!(
                test_support::write_at(&mut f, lpn * DEVICE_PAGE_SIZE, &mut payload).unwrap(),
                8
            );
            assert_eq!(f.pgftl.trans_map[lpn], lpn as u32);
        }
        assert_eq!(f.free(0), 0);
        assert_eq!(f.valid(0), PAGES_PER_SEGMENT as i32);
        assert_eq!(f.use_bits_word(0), 0b1111);
        assert_eq!(f.gc_list_len(), 0);

        let mut payload = vec![0xeeu8; 8];
        assert_eq!(test_support::write_at(&mut f, 0, &mut payload).unwrap(), 8);
        assert!(core::ptr::eq(f.gc_list_head(), f.segment_ptr(0)));
        assert_eq!(f.gc_list_len(), 1);
        assert!(f.gc_bit(0));
        assert!(!f.gc_bit(1));
        assert_eq!(
            f.pgftl.trans_map[0],
            device_address::from_segment_page(1, 0).lpn
        );
        assert_eq!(f.valid(0), PAGES_PER_SEGMENT as i32 - 1);
        assert_eq!(f.lpn_list_len(0), PAGES_PER_SEGMENT - 1);
        assert_eq!(f.free(1), PAGES_PER_SEGMENT as i32 - 1);
        assert_eq!(f.lpn_list_len(1), 1);

        let mut payload = vec![0xddu8; 8];
        assert_eq!(
            test_support::write_at(&mut f, DEVICE_PAGE_SIZE, &mut payload).unwrap(),
            8
        );
        assert_eq!(f.gc_list_len(), 1);
        assert_eq!(f.valid(0), PAGES_PER_SEGMENT as i32 - 2);
        assert_eq!(f.free(0), 0);
    }

    #[test]
    fn free_page_exhaustion_returns_efault() {
        let mut f = new_fixture();
        for lpn in 0..TOTAL_PAGES {
            let mut payload = vec![0x5au8; 8];
            assert_eq!(
                test_support::write_at(&mut f, lpn * DEVICE_PAGE_SIZE, &mut payload).unwrap(),
                8
            );
        }
        assert_eq!(f.free(0), 0);
        assert_eq!(f.free(1), 0);

        let mut payload = vec![0x99u8; 8];
        let err = test_support::write_at(&mut f, 0, &mut payload).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EFAULT));
        assert_eq!(f.pgftl.trans_map[0], 0);
        assert_eq!(f.valid(0), PAGES_PER_SEGMENT as i32);
        assert_eq!(f.gc_list_len(), 0);
    }

    #[test]
    fn out_of_range_and_overflowing_writes_are_rejected() {
        let mut f = new_fixture();
        let entries = f.pgftl.map_entries();
        assert_eq!(entries, TOTAL_PAGES + 1);

        let mut tail = [0u8; 8];
        let err = test_support::write_at(&mut f, DEVICE_PAGE_SIZE - 4, &mut tail).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));

        let mut data = [0u8; 8];
        for lpn in [entries, entries + 1] {
            let err =
                test_support::write_at(&mut f, lpn * DEVICE_PAGE_SIZE, &mut data).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
        }
        assert_eq!(f.free(0), PAGES_PER_SEGMENT as i32);
        assert_eq!(f.valid(0), 0);
        assert!(f.pgftl.trans_map.iter().all(|entry| *entry == PADDR_EMPTY));
        assert_eq!(f.gc_list_len(), 0);
    }

    #[test]
    fn zero_length_write_maps_the_page() {
        let mut f = new_fixture();
        let mut nothing = [0u8; 0];
        assert_eq!(test_support::write_at(&mut f, 0, &mut nothing).unwrap(), 0);
        assert_eq!(f.pgftl.trans_map[0], 0);
        assert_eq!(f.valid(0), 1);
        let mut page = vec![0xffu8; 16];
        assert_eq!(test_support::read_at(&mut f, 0, &mut page).unwrap(), 16);
        assert!(page.iter().all(|byte| *byte == 0));
    }

    #[test]
    fn null_write_buffer_is_rejected() {
        let mut f = new_fixture();
        let mut request = PageRequest::from_parts(Some(DeviceDirection::Write), 0, None, 8);
        let err = write_page(&mut f.pgftl, &mut request).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
        assert_eq!(f.pgftl.trans_map[0], PADDR_EMPTY);
        assert_eq!(f.free(0), PAGES_PER_SEGMENT as i32 - 1);
        assert_eq!(f.valid(0), 1);
        assert_eq!(f.lpn_list_len(0), 0);
        assert_eq!(f.gc_list_len(), 0);
    }

    #[test]
    fn failed_device_write_keeps_the_page_unmapped() {
        let mut f = new_fixture();
        let mut page = vec![0x5au8; DEVICE_PAGE_SIZE];
        test_support::write_physical_page(&mut f, 0, &mut page);
        let mut data = [0u8; 8];
        let err = test_support::write_at(&mut f, 0, &mut data).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
        assert_eq!(f.pgftl.trans_map[0], PADDR_EMPTY);
        assert_eq!(f.free(0), PAGES_PER_SEGMENT as i32 - 1);
        assert_eq!(f.valid(0), 1);
        assert_eq!(f.lpn_list_len(0), 0);
    }

    #[test]
    fn failed_whole_page_write_leaves_the_caller_buffer_alone() {
        let mut f = new_fixture();
        let mut page = vec![0x5au8; DEVICE_PAGE_SIZE];
        test_support::write_physical_page(&mut f, 0, &mut page);
        let mut data = vec![0x11u8; DEVICE_PAGE_SIZE];
        let err = test_support::write_at(&mut f, 0, &mut data).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
        assert!(data.iter().all(|byte| *byte == 0x11));
        assert_eq!(f.pgftl.trans_map[0], PADDR_EMPTY);
    }

    #[test]
    fn failed_read_for_overwrite_returns_efault() {
        let mut f = new_fixture();
        let mut first = vec![0xaau8; 8];
        assert_eq!(test_support::write_at(&mut f, 0, &mut first).unwrap(), 8);
        let mut second = vec![0x11u8, 0x22, 0x33, 0x44];
        let err = f
            .with_failing_read(|f| test_support::write_at(f, 0, &mut second))
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EFAULT));
        assert_eq!(f.pgftl.trans_map[0], 0);
        assert_eq!(f.free(0), PAGES_PER_SEGMENT as i32 - 2);
        assert_eq!(f.valid(0), 2);
        assert_eq!(f.lpn_list_len(0), 1);
        assert_eq!(f.gc_list_len(), 0);
    }

    #[test]
    fn short_device_write_is_reported_as_io_error() {
        let mut f = new_fixture();
        let mut data = [0u8; 8];
        let err = f
            .with_short_write(|f| test_support::write_at(f, 0, &mut data))
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
        assert_eq!(f.pgftl.trans_map[0], PADDR_EMPTY);
    }

    #[test]
    fn partial_batch_write_returns_committed_prefix_and_queues_full_segment() {
        let mut f = new_fixture();
        let page_size = DEVICE_PAGE_SIZE;
        let first_len = page_size - 100;
        let mut buffer = vec![0x5au8; 3 * page_size];
        let (page0, rest) = buffer.split_at_mut(first_len);
        let (page1, rest) = rest.split_at_mut(page_size);
        let (page2, page3) = rest.split_at_mut(page_size);
        let mut requests = [
            PageRequest::new(DeviceDirection::Write, 100, page0),
            PageRequest::new(DeviceDirection::Write, page_size, page1),
            PageRequest::new(DeviceDirection::Write, 2 * page_size, page2),
            PageRequest::new(DeviceDirection::Write, 3 * page_size, page3),
        ];
        let committed = f.with_failing_write_at(2, |f| write_pages(&mut f.pgftl, &mut requests));
        assert_eq!(
            committed, first_len,
            "only the first partial request commits"
        );
        assert_eq!(
            f.pgftl.trans_map[0],
            device_address::from_segment_page(0, 0).lpn
        );
        (1..4).for_each(|lpn| assert_eq!(f.pgftl.trans_map[lpn], PADDR_EMPTY));
        assert_eq!(f.free(0), 0);
        assert_eq!(f.use_bits_word(0), 0b1111);
        assert_eq!(f.lpn_list_len(0), 1);
        assert_eq!(f.gc_list_len(), 1);
        assert!(f.gc_bit(0));

        page::gc::do_gc(&mut f.pgftl).expect("gc reclaims the full segment");
        assert_eq!(f.free(0), PAGES_PER_SEGMENT as i32);
        assert_eq!(
            f.pgftl.trans_map[0],
            device_address::from_segment_page(1, 0).lpn
        );
        let mut readback = vec![0u8; first_len];
        assert_eq!(
            test_support::read_at(&mut f, 100, &mut readback).unwrap(),
            first_len
        );
        assert!(readback.iter().all(|&byte| byte == 0x5a));
    }
}
