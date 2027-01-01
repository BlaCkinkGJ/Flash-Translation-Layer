//! Page FTL write path.
//!
//! [`write_page`] resolves the logical page and in-page offset, takes a free
//! physical page and hands a whole page to the device: the caller's bytes when
//! the request covers the page, or a page buffer filled from the previous
//! mapping and spliced with the caller's bytes for a partial write. It then
//! updates the L2P table and invalidates the old mapping.
//!
//! A partial write reuses one page buffer per worker thread. The write still
//! programs a whole physical page because NAND cannot rewrite part of a page.

use core::cell::Cell;
use std::io;

use crate::bits;
use crate::device::{device_address, DeviceDirection, PADDR_EMPTY};
use crate::ftl::page;
use crate::ftl::page::journal;
use crate::ftl::page::{segment_of_lpn, PageFtl, PageRequest};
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

/// Keep user allocation out of the relocation reserve, running one bounded
/// collection pass when the free count reaches it.
fn prepare_allocation(pgftl: &mut PageFtl, free_before: usize) -> io::Result<()> {
    let reserve = page::gc::relocation_reserve_pages(pgftl);
    if free_before > reserve {
        return Ok(());
    }
    if !pgftl.gc_list.is_empty() && page::gc::can_collect(pgftl) {
        let _ = page::gc::run_gc_pass(pgftl)?;
        if !pgftl.gc_list.is_empty() {
            page::core::wake_collector(pgftl);
        }
    }
    if pgftl.free_pages() > reserve {
        Ok(())
    } else {
        pr_err!("the gc relocation reserve is exhausted");
        Err(io::Error::from_raw_os_error(libc::EFAULT))
    }
}

/// Allocate one free page or report `EFAULT`.
fn allocate_page(pgftl: &mut PageFtl) -> io::Result<device_address> {
    page::map::get_free_page(pgftl).ok_or_else(|| {
        pr_err!("cannot allocate the valid page from device");
        io::Error::from_raw_os_error(libc::EFAULT)
    })
}

/// Signal the collector when an allocation crosses the GC threshold.
fn wake_after_allocation(pgftl: &PageFtl, free_before: usize) {
    if !page::gc::threshold_reached(pgftl, free_before)
        && page::gc::threshold_reached(pgftl, pgftl.free_pages())
    {
        page::core::wake_collector(pgftl);
    }
}

/// Drop the mapping of `lpn`, unlink it from its segment and queue that
/// segment for GC once it has no free page left.
fn invalidate(pgftl: &mut PageFtl, lpn: usize) {
    let segnum = segment_of_lpn(&pgftl.trans_map, lpn).expect("mapped LPN has no segment");
    let entry = pgftl.lpn_reverse_index.remove(lpn);
    let lpn_list_index = usize::from(entry.lpn_list_index);
    let segment = &mut pgftl.segments[segnum];
    debug_assert_eq!(segment.lpn_list.get(lpn_list_index), Some(&lpn));
    let removed = segment.lpn_list.swap_remove(lpn_list_index);
    debug_assert_eq!(removed, lpn);

    if lpn_list_index < segment.lpn_list.len() {
        let moved_lpn = segment.lpn_list[lpn_list_index];
        pgftl
            .lpn_reverse_index
            .update_lpn_list_index(moved_lpn, lpn_list_index as u16);
    }
    segment.nr_valid_pages -= 1;
    let nr_free_pages = segment.free_pages();
    pgftl.trans_map[lpn] = PADDR_EMPTY;

    if nr_free_pages == 0 && !bits::get_bit(&pgftl.gc_seg_bits, segnum as u64) {
        pgftl.gc_list.insert(0, segnum);
        bits::set_bit(&mut pgftl.gc_seg_bits, segnum as u64);
        page::core::wake_collector(pgftl);
    }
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

    let pages_per_segment = pgftl.dev().pages_per_segment();
    let segment = &mut pgftl.segments[paddr.block() as usize];
    let lpn_list_index = segment.push_lpn(lpn, pages_per_segment);
    pgftl.lpn_reverse_index.insert(lpn, lpn_list_index);
    let _ = page::map::update_map(pgftl, sector, paddr.lpn);
    pr_debug!(
        "new address: {} => {} (seg: {})",
        lpn,
        pgftl.trans_map[lpn],
        paddr.block()
    );
}

/// Write `request.data_len` bytes at `request.sector`.
///
/// # Errors
/// `EINVAL` for a logical page past the L2P table, a write running past the
/// end of its page, or a request without a payload. `EFAULT` when no free page
/// is left, the relocation reserve cannot be reclaimed, or the read for
/// overwrite fails. A failed device write returns the device's error code.
///
/// # Panics
/// When the FTL has no backing device.
pub fn write_page(pgftl: &mut PageFtl, request: &mut PageRequest) -> io::Result<usize> {
    write_page_with(pgftl, request, true)
}

/// Write one page for the GC copy path without running nested collection.
///
/// # Errors
/// The same errors as [`write_page`], minus the collection guard.
///
/// # Panics
/// When the FTL has no backing device.
pub(crate) fn write_page_no_collect(
    pgftl: &mut PageFtl,
    request: &mut PageRequest,
) -> io::Result<usize> {
    write_page_with(pgftl, request, false)
}

fn write_page_with(
    pgftl: &mut PageFtl,
    request: &mut PageRequest,
    allow_collect: bool,
) -> io::Result<usize> {
    let page_size = pgftl.dev().page_size();
    let write_size = request.data_len();
    let sector = request.sector();
    let lpn = pgftl.lpn(sector);
    let offset = pgftl.page_offset(sector);

    let nr_entries = pgftl.map_entries();
    if lpn >= nr_entries {
        pr_err!("invalid lpn detected (lpn: {}, max: {})", lpn, nr_entries);
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    if offset + write_size > page_size {
        pr_err!(
            "overflow the write data (offset: {}, length: {})",
            offset,
            write_size
        );
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }

    let free_before = if allow_collect { pgftl.free_pages() } else { 0 };
    if allow_collect {
        prepare_allocation(pgftl, free_before)?;
    }
    let paddr = allocate_page(pgftl)?;
    if allow_collect {
        wake_after_allocation(pgftl, free_before);
    }

    journal::append_claim(pgftl, paddr).inspect_err(|_| pr_err!("journal claim failed"))?;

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

    let result = pgftl.dev_mut().write_page(paddr, payload);
    if uses_page_buffer {
        return_page_buffer(buffer);
    }
    if let Err(err) = result {
        pr_err!("device write failed (ppn: {})", paddr);
        return Err(err);
    }

    journal::flush_journal(pgftl)?;
    journal::append_commit(pgftl, lpn, paddr).inspect_err(|_| pr_err!("journal commit failed"))?;

    update_metadata(pgftl, paddr, sector);
    Ok(write_size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::DEVICE_PAGE_SIZE;
    use crate::ftl::page::test_support::{self, Fixture};
    use core::sync::atomic::Ordering;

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
        // Leave one extra segment so the relocation reserve stays clear while
        // the first two segments fill.
        let mut f = Fixture::new(NR_SEGMENTS + 1, PAGES_PER_SEGMENT);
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
    fn relocation_reserve_stops_user_allocation() {
        let mut f = new_fixture();
        let reserve_pages = page::gc::relocation_reserve_pages(&f.pgftl);
        let writable = TOTAL_PAGES - reserve_pages;
        for lpn in 0..writable {
            let mut payload = vec![0x5au8; 8];
            assert_eq!(
                test_support::write_at(&mut f, lpn * DEVICE_PAGE_SIZE, &mut payload).unwrap(),
                8
            );
        }
        assert_eq!(f.free(0), 0);
        assert_eq!(f.free(1), PAGES_PER_SEGMENT as i32);
        assert_eq!(f.pgftl.free_pages(), reserve_pages);

        let mut payload = vec![0x99u8; 8];
        let err =
            test_support::write_at(&mut f, writable * DEVICE_PAGE_SIZE, &mut payload).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EFAULT));
        assert_eq!(f.pgftl.trans_map[writable], PADDR_EMPTY);
        assert_eq!(f.pgftl.free_pages(), reserve_pages);
        assert_eq!(f.valid(0), PAGES_PER_SEGMENT as i32);
        assert_eq!(f.gc_list_len(), 0);
    }

    #[test]
    fn lpn_list_reserves_segment_capacity_on_first_push() {
        let mut f = new_fixture();
        let mut payload = [0u8; 8];
        assert_eq!(test_support::write_at(&mut f, 0, &mut payload).unwrap(), 8);
        let capacity = f.pgftl.segments[0].lpn_list.capacity();
        let first_ptr = f.pgftl.segments[0].lpn_list.as_ptr();
        assert!(
            capacity >= PAGES_PER_SEGMENT,
            "the first push reserves room for the whole segment"
        );

        for lpn in 1..PAGES_PER_SEGMENT {
            let mut payload = [0u8; 8];
            assert_eq!(
                test_support::write_at(&mut f, lpn * DEVICE_PAGE_SIZE, &mut payload).unwrap(),
                8
            );
        }
        assert_eq!(f.lpn_list_len(0), PAGES_PER_SEGMENT);
        assert_eq!(f.pgftl.segments[0].lpn_list.capacity(), capacity);
        assert_eq!(f.pgftl.segments[0].lpn_list.as_ptr(), first_ptr);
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
    fn write_path_collects_before_free_pages_reach_zero() {
        const SEGMENTS: usize = 4;
        const PAGES: usize = 8;
        const WORKING_SET: usize = 2 * PAGES;

        let mut f = Fixture::new(SEGMENTS, PAGES);
        for lpn in 0..WORKING_SET {
            let mut payload = [0x11u8; 16];
            assert_eq!(
                test_support::write_at(&mut f, lpn * DEVICE_PAGE_SIZE, &mut payload).unwrap(),
                16
            );
        }
        for cycle in 0..4 {
            for lpn in 0..WORKING_SET {
                let mut payload = [0x22u8; 16];
                assert_eq!(
                    test_support::write_at(&mut f, lpn * DEVICE_PAGE_SIZE, &mut payload).unwrap(),
                    16,
                    "cycle {cycle} lpn {lpn}"
                );
                assert!(
                    f.pgftl.free_pages() >= page::gc::relocation_reserve_pages(&f.pgftl),
                    "cycle {cycle} lpn {lpn} crossed the relocation reserve"
                );
            }
        }
    }

    #[test]
    fn write_collects_on_demand_at_the_relocation_reserve() {
        let mut f = new_fixture();
        f.pgftl.segments[0].nr_free_pages = 0;
        f.pgftl.gc_list.insert(0, 0);
        bits::set_bit(&mut f.pgftl.gc_seg_bits, 0);
        assert_eq!(
            f.pgftl.free_pages(),
            page::gc::relocation_reserve_pages(&f.pgftl)
        );

        let mut payload = [0x5au8; 16];
        assert_eq!(test_support::write_at(&mut f, 0, &mut payload).unwrap(), 16);

        assert_eq!(f.pgftl.trans_map[0], 0);
        assert_eq!(f.free(0), PAGES_PER_SEGMENT as i32 - 1);
        assert_eq!(f.free(1), PAGES_PER_SEGMENT as i32);
        assert_eq!(f.gc_list_len(), 0);
        assert!(!f.gc_bit(0));
    }

    #[test]
    fn write_fails_at_the_relocation_reserve_without_touching_the_victim() {
        let mut f = new_fixture();
        f.pgftl.segments[0].nr_free_pages = 0;
        f.pgftl.segments[0].nr_valid_pages = 1;
        f.pgftl.segments[0].lpn_list.push(0);
        f.pgftl.segments[1].nr_free_pages = 0;
        f.pgftl.gc_list.insert(0, 0);
        bits::set_bit(&mut f.pgftl.gc_seg_bits, 0);

        let mut payload = [0x5au8; 16];
        let err = test_support::write_at(&mut f, 0, &mut payload).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EFAULT));
        assert_eq!(f.gc_list_len(), 1);
        assert_eq!(f.valid(0), 1);
        assert_eq!(f.lpn_list_len(0), 1);
        assert_eq!(f.free(0), 0);
        assert_eq!(f.free(1), 0);
        assert!(f.gc_bit(0));
        assert_eq!(f.pgftl.trans_map[0], PADDR_EMPTY);
    }

    #[test]
    fn invalidate_updates_lpn_list_indices_for_head_middle_and_tail() {
        let mut f = new_fixture();
        for lpn in 0..PAGES_PER_SEGMENT {
            let mut payload = vec![lpn as u8; 8];
            assert_eq!(
                test_support::write_at(&mut f, lpn * DEVICE_PAGE_SIZE, &mut payload).unwrap(),
                8
            );
        }
        assert_eq!(f.pgftl.segments[0].lpn_list, vec![0, 1, 2, 3]);
        assert_eq!(
            (0..4)
                .map(|lpn| {
                    f.pgftl
                        .lpn_reverse_index
                        .locate(lpn)
                        .map(|entry| entry.lpn_list_index)
                })
                .collect::<Vec<_>>(),
            vec![Some(0), Some(1), Some(2), Some(3)]
        );

        invalidate(&mut f.pgftl, 0);
        assert_eq!(f.pgftl.segments[0].lpn_list, vec![3, 1, 2]);
        assert!(f.pgftl.lpn_reverse_index.locate(0).is_none());
        assert_eq!(
            f.pgftl
                .lpn_reverse_index
                .locate(3)
                .map(|entry| entry.lpn_list_index),
            Some(0)
        );

        invalidate(&mut f.pgftl, 1);
        assert_eq!(f.pgftl.segments[0].lpn_list, vec![3, 2]);
        assert!(f.pgftl.lpn_reverse_index.locate(1).is_none());
        assert_eq!(
            f.pgftl
                .lpn_reverse_index
                .locate(2)
                .map(|entry| entry.lpn_list_index),
            Some(1)
        );

        invalidate(&mut f.pgftl, 2);
        assert_eq!(f.pgftl.segments[0].lpn_list, vec![3]);
        assert!(f.pgftl.lpn_reverse_index.locate(2).is_none());
        assert_eq!(
            f.pgftl
                .lpn_reverse_index
                .locate(3)
                .map(|entry| entry.lpn_list_index),
            Some(0)
        );

        test_support::assert_lpn_reverse_index_consistent(&f.pgftl);
    }

    #[test]
    fn repeated_overwrites_keep_reverse_index_and_counts_consistent() {
        const SEGMENTS: usize = 4;
        const PAGES: usize = 8;
        let mut f = Fixture::new(SEGMENTS, PAGES);
        let mut payload = [0u8; 8];
        for round in 0..SEGMENTS * PAGES {
            payload[0] = round as u8;
            assert_eq!(test_support::write_at(&mut f, 0, &mut payload).unwrap(), 8);
            test_support::assert_lpn_reverse_index_consistent(&f.pgftl);
        }

        for segnum in 0..SEGMENTS {
            let segment = &f.pgftl.segments[segnum];
            assert_eq!(segment.lpn_list.len(), f.valid(segnum) as usize);
            let mapped = f
                .pgftl
                .trans_map
                .iter()
                .filter(|&&paddr| {
                    paddr != PADDR_EMPTY && device_address::from(paddr).block() as usize == segnum
                })
                .count();
            assert_eq!(segment.lpn_list.len(), mapped);
            assert_eq!(segment.nr_valid_pages as usize, mapped);
        }
    }
}
