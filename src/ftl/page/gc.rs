//! Page FTL garbage collection.
//!
//! [`do_gc`] picks the queued segment with the fewest valid pages, copies its
//! live pages elsewhere, erases it, reinitializes its metadata and clears its
//! GC bit. [`gc_from_list`] runs up to `gc_ratio * nr_segments` passes.
//!
//! `GcScratch` holds the reusable page buffer and victim LPN snapshot on the
//! collector for the FTL's lifetime. Each relocated page still journals through
//! `write_page`, and batching those claim and commit records belongs to issue
//! #188.

use std::io;
use std::ops::ControlFlow;

use crate::bits;
use crate::device::{device_address, DeviceDirection};
use crate::ftl::page;
use crate::ftl::page::journal;
use crate::ftl::page::{
    PageFtl, PageRequest, PAGE_FTL_GC_RATIO, PAGE_FTL_GC_RESERVE_SEGMENTS, PAGE_FTL_GC_THRESHOLD,
};
use crate::{pr_debug, pr_err};

/// Reusable GC copy storage held on [`PageFtl`].
///
/// `page` holds one device page and `lpns` holds the victim's live logical
/// pages while a copy invalidates entries in the victim's `lpn_list`. Both
/// stay allocated across collector passes and are released when the FTL
/// closes.
#[derive(Debug, Default)]
pub(crate) struct GcScratch {
    /// One page-sized read and write buffer reused per relocated page.
    pub(crate) page: Vec<u8>,
    /// Victim LPN snapshot kept apart from the mutated `lpn_list`.
    pub(crate) lpns: Vec<usize>,
}

/// Free pages kept for relocation when no other segment can donate space.
///
/// [`PAGE_FTL_GC_RESERVE_SEGMENTS`] segments hold the largest live-page copy:
/// a victim has at most one segment of live pages. Collection starts before
/// this reserve is crossed so the copy always has somewhere to write.
///
/// # Panics
/// When the FTL has no backing device.
#[must_use]
pub(crate) fn relocation_reserve_pages(pgftl: &PageFtl) -> usize {
    PAGE_FTL_GC_RESERVE_SEGMENTS * pgftl.dev().pages_per_segment()
}

/// Whether `free_pages` is at or below the GC trigger watermark.
///
/// # Panics
/// When the FTL has no backing device.
#[must_use]
pub(crate) fn threshold_reached(pgftl: &PageFtl, free_pages: usize) -> bool {
    let total_pages = pgftl.user_segments() * pgftl.dev().pages_per_segment();
    free_pages as f64 <= total_pages as f64 * PAGE_FTL_GC_THRESHOLD
}

/// Segments one bounded collection pass may erase.
///
/// A small geometry still makes progress: a positive ratio always collects at
/// least one segment, so the collector cannot spin on a non-empty list.
///
/// # Panics
/// When the FTL has no backing device.
#[must_use]
pub(crate) fn pass_ratio(pgftl: &PageFtl) -> f64 {
    let nr_segments = pgftl.user_segments().max(1);
    PAGE_FTL_GC_RATIO.max(1.0 / nr_segments as f64)
}

/// Whether the least valid queued victim has enough free pages elsewhere for
/// its live pages to be relocated before the erase.
///
/// # Panics
/// When the FTL has no backing device.
#[must_use]
pub(crate) fn can_collect(pgftl: &PageFtl) -> bool {
    let Some(segnum) = pgftl
        .gc_list
        .iter()
        .copied()
        .min_by_key(|&segnum| pgftl.segments[segnum].nr_valid_pages)
    else {
        return true;
    };
    let valid_pages = pgftl.segments[segnum].nr_valid_pages.max(0) as usize;
    let victim_free_pages = pgftl.segments[segnum].free_pages().max(0) as usize;
    pgftl.free_pages().saturating_sub(victim_free_pages) >= valid_pages
}

/// Run one bounded collection pass under the caller's state lock.
///
/// # Errors
/// The dispatch error, unchanged.
///
/// # Panics
/// When the FTL has no backing device.
pub(crate) fn run_gc_pass(pgftl: &mut PageFtl) -> io::Result<isize> {
    let mut request = PageRequest::erase();
    gc_from_list(pgftl, &mut request, pass_ratio(pgftl))
}

/// Sort the GC list, unlink its head and pin the victim's free page count to
/// zero so the copy cannot allocate back into it.
fn pick_gc_target(pgftl: &mut PageFtl) -> Option<usize> {
    if pgftl.gc_list.is_empty() {
        return None;
    }

    let segments = &pgftl.segments;
    pgftl
        .gc_list
        .sort_by_key(|&segnum| segments[segnum].nr_valid_pages);
    let segnum = pgftl.gc_list.remove(0);

    pr_debug!(
        "gc target: {} (valid: {}) => {:p}",
        segnum,
        pgftl.segments[segnum].nr_valid_pages,
        &pgftl.segments[segnum]
    );
    pgftl.segments[segnum].nr_free_pages = 0;
    Some(segnum)
}

/// Erase the segment holding `paddr`.
fn segment_erase(pgftl: &mut PageFtl, paddr: device_address) -> io::Result<()> {
    pgftl.dev_mut().erase_segment(paddr).inspect_err(|err| {
        pr_err!(
            "erase error detected(errno: {})",
            -(err.raw_os_error().unwrap_or(libc::EIO))
        );
    })
}

/// Read the whole page `lpn` is mapped to into `buffer`.
fn read_valid_page(pgftl: &mut PageFtl, lpn: usize, buffer: &mut [u8]) -> io::Result<()> {
    let page_size = pgftl.dev().page_size();
    let mut request = PageRequest::new(DeviceDirection::Read, lpn * page_size, buffer);
    let ret = match page::read::read_page(pgftl, &mut request, false) {
        Ok(len) => len as isize,
        Err(err) => -(err.raw_os_error().unwrap_or(libc::EIO) as isize),
    };
    if ret != page_size as isize {
        pr_err!(
            "invalid read size detected (expected: {}, actual: {})",
            page_size,
            ret
        );
        return Err(io::Error::from_raw_os_error(libc::EFAULT));
    }
    Ok(())
}

/// Write `buffer` to a fresh page as `lpn`.
fn write_valid_page(pgftl: &mut PageFtl, lpn: usize, buffer: &mut [u8]) -> io::Result<()> {
    let page_size = pgftl.dev().page_size();
    let data = &mut buffer[..page_size];
    let mut request = PageRequest::new(DeviceDirection::Write, lpn * page_size, data);
    let ret = match page::write::write_page_no_collect(pgftl, &mut request) {
        Ok(len) => len as isize,
        Err(err) => -(err.raw_os_error().unwrap_or(libc::EIO) as isize),
    };
    if ret != page_size as isize {
        pr_err!(
            "invalid write size detected (expected: {}, actual: {})",
            page_size,
            ret
        );
        return Err(io::Error::from_raw_os_error(libc::EFAULT));
    }
    Ok(())
}

/// Move every valid page of `segnum` to a free page elsewhere.
fn valid_page_copy(pgftl: &mut PageFtl, segnum: usize, scratch: &mut GcScratch) -> io::Result<()> {
    let page_size = pgftl.dev().page_size();
    scratch.page.resize(page_size, 0);
    scratch.lpns.clear();
    scratch
        .lpns
        .extend(pgftl.segments[segnum].lpn_list.iter().copied());
    let GcScratch { page, lpns } = scratch;
    lpns.iter().copied().try_for_each(|lpn| {
        read_valid_page(pgftl, lpn, page.as_mut_slice()).inspect_err(|_| {
            pr_err!("read valid page failed");
        })?;
        write_valid_page(pgftl, lpn, page.as_mut_slice()).inspect_err(|_| {
            pr_err!("write valid page failed");
        })?;
        debug_assert!(!pgftl.segments[segnum].lpn_list.contains(&lpn));
        Ok(())
    })
}

/// Garbage collect one segment.
///
/// # Errors
/// `EFAULT` when free pages outside the victim cannot hold its live pages, the
/// copy's error when a valid page cannot be relocated, then the erase's error.
/// Copy and erase errors leave the victim unlinked and its GC bit set.
pub fn do_gc(pgftl: &mut PageFtl) -> io::Result<()> {
    if pgftl.gc_list.is_empty() {
        pr_debug!("gc target segment doesn't exist");
        return Ok(());
    }
    if !can_collect(pgftl) {
        pr_err!("gc relocation reserve is exhausted");
        return Err(io::Error::from_raw_os_error(libc::EFAULT));
    }
    let Some(segnum) = pick_gc_target(pgftl) else {
        return Ok(());
    };
    pr_debug!("current segnum: {}", segnum);

    let mut scratch = core::mem::take(&mut pgftl.gc_scratch);
    let copy_result = valid_page_copy(pgftl, segnum, &mut scratch);
    pgftl.gc_scratch = scratch;
    if let Err(err) = copy_result {
        pr_err!("valid page copy failed");
        return Err(err);
    }

    journal::append_erase_begin(pgftl, segnum)?;

    let paddr = device_address::from_segment_page(segnum as u16, 0);
    if let Err(err) = segment_erase(pgftl, paddr) {
        pr_err!("do erase failed");
        return Err(err);
    }
    journal::flush_journal(pgftl)?;

    page::core::segment_data_init(pgftl, segnum);
    bits::reset_bit(&mut pgftl.gc_seg_bits, segnum as u64);
    journal::append_erase_done(pgftl, segnum)?;
    Ok(())
}

/// Garbage collect up to `gc_ratio * nr_segments` segments, stopping when the
/// list is empty or the relocation reserve runs out.
///
/// # Errors
/// The dispatch error, unchanged.
pub fn gc_from_list(
    pgftl: &mut PageFtl,
    request: &mut PageRequest,
    gc_ratio: f64,
) -> io::Result<isize> {
    let nr_segments = pgftl.user_segments();
    let nr_gc_segments = (nr_segments as f64 * gc_ratio) as usize;

    let outcome = (0..nr_gc_segments).try_fold(
        ControlFlow::<isize, usize>::Continue(0),
        |state, _| -> io::Result<ControlFlow<isize, usize>> {
            let ControlFlow::Continue(idx) = state else {
                return Ok(state);
            };
            if !can_collect(pgftl) {
                pr_err!("garbage collection stopped at the relocation reserve");
                return Ok(ControlFlow::Break(idx as isize));
            }
            let ret = page::core::submit_request(pgftl, request)?;
            if ret != 0 {
                pr_err!("garbage collection from list failed");
                return Ok(ControlFlow::Break(ret));
            }
            if pgftl.gc_list.is_empty() {
                return Ok(ControlFlow::Break(idx as isize));
            }
            Ok(ControlFlow::Continue(idx + 1))
        },
    )?;
    Ok(match outcome {
        ControlFlow::Break(value) => value,
        ControlFlow::Continue(idx) => idx as isize,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bits;
    use crate::device::DEVICE_PAGE_SIZE;
    use crate::ftl::page::test_support::{self, Fixture};

    const NR_SEGMENTS: usize = 4;
    const PAGES_PER_SEGMENT: usize = 4;
    const OVERWRITTEN: [usize; 4] = [0, 4, 5, 6];
    const LEN: usize = 16;

    fn untouched_page(lpn: usize) -> Vec<u8> {
        vec![0x40 + lpn as u8; LEN]
    }

    fn overwrite_bytes(lpn: usize) -> Vec<u8> {
        vec![0xa0 + lpn as u8; 8]
    }

    fn expected_page(lpn: usize) -> Vec<u8> {
        let mut page = untouched_page(lpn);
        if OVERWRITTEN.contains(&lpn) {
            page[..8].copy_from_slice(&overwrite_bytes(lpn));
        }
        page
    }

    fn assert_page_payload(f: &mut Fixture, lpn: usize) {
        let mut buf = vec![0u8; LEN];
        assert_eq!(
            test_support::read_at(f, lpn * DEVICE_PAGE_SIZE, &mut buf).unwrap(),
            LEN
        );
        assert_eq!(buf, expected_page(lpn), "payload of lpn {lpn}");
    }

    fn two_queued_victims() -> Fixture {
        let mut f = Fixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);
        for lpn in 0..2 * PAGES_PER_SEGMENT {
            let mut payload = untouched_page(lpn);
            assert_eq!(
                test_support::write_at(&mut f, lpn * DEVICE_PAGE_SIZE, &mut payload).unwrap(),
                LEN
            );
        }
        for lpn in &OVERWRITTEN[1..] {
            let mut payload = overwrite_bytes(*lpn);
            assert_eq!(
                test_support::write_at(&mut f, lpn * DEVICE_PAGE_SIZE, &mut payload).unwrap(),
                8
            );
        }
        let mut payload = overwrite_bytes(OVERWRITTEN[0]);
        assert_eq!(test_support::write_at(&mut f, 0, &mut payload).unwrap(), 8);
        assert_eq!(f.free(0), 0);
        assert_eq!(f.valid(0), 3);
        assert_eq!(f.lpn_list_len(0), 3);
        assert_eq!(f.free(1), 0);
        assert_eq!(f.valid(1), 1);
        assert_eq!(f.lpn_list_len(1), 1);
        assert_eq!(f.gc_list_len(), 2);
        assert_eq!(f.gc_list_head(), f.segment_ptr(0));
        assert!(f.gc_bit(0) && f.gc_bit(1));
        f
    }

    fn queue_segment(f: &mut Fixture, segnum: usize) {
        f.pgftl.gc_list.insert(0, segnum);
        bits::set_bit(&mut f.pgftl.gc_seg_bits, segnum as u64);
    }

    fn erase_request() -> PageRequest<'static> {
        PageRequest::erase()
    }

    #[test]
    fn gc_relocates_the_valid_pages_and_erases_the_victim() {
        let mut f = Fixture::new(3, PAGES_PER_SEGMENT);
        for lpn in 0..PAGES_PER_SEGMENT {
            let mut payload = untouched_page(lpn);
            assert_eq!(
                test_support::write_at(&mut f, lpn * DEVICE_PAGE_SIZE, &mut payload).unwrap(),
                LEN
            );
        }
        let mut payload = overwrite_bytes(0);
        assert_eq!(test_support::write_at(&mut f, 0, &mut payload).unwrap(), 8);
        assert_eq!(f.free(0), 0);
        assert_eq!(f.valid(0), 3);
        assert_eq!(f.lpn_list_len(0), 3);
        assert_eq!(f.gc_list_len(), 1);
        assert_eq!(f.gc_list_head(), f.segment_ptr(0));
        assert!(f.gc_bit(0));
        assert_eq!(f.free(1), PAGES_PER_SEGMENT as i32 - 1);

        assert!(do_gc(&mut f.pgftl).is_ok());
        assert_eq!(f.free(0), PAGES_PER_SEGMENT as i32);
        assert_eq!(f.valid(0), 0);
        assert_eq!(f.lpn_list_len(0), 0);
        assert_eq!(f.use_bits_word(0), 0);
        assert!(!f.gc_bit(0));
        assert_eq!(f.gc_list_len(), 0);
        assert_eq!(f.free(1), 0);
        assert_eq!(f.valid(1), PAGES_PER_SEGMENT as i32);
        assert_eq!(f.lpn_list_len(1), PAGES_PER_SEGMENT);
        for lpn in 0..PAGES_PER_SEGMENT {
            assert_eq!(device_address::from(f.pgftl.trans_map[lpn]).block(), 1);
            assert_page_payload(&mut f, lpn);
        }
        test_support::assert_lpn_reverse_index_consistent(&f.pgftl);

        let mut erased = vec![0xffu8; DEVICE_PAGE_SIZE];
        test_support::read_physical_page(
            &mut f,
            device_address::from_segment_page(0, 0).lpn,
            &mut erased,
        );
        assert!(erased.iter().all(|byte| *byte == 0));

        assert!(do_gc(&mut f.pgftl).is_ok());
        assert_eq!(f.free(0), PAGES_PER_SEGMENT as i32);
        assert_eq!(f.valid(1), PAGES_PER_SEGMENT as i32);
    }

    #[test]
    fn greedy_victim_choice_prefers_the_least_valid_segment() {
        let mut f = two_queued_victims();
        assert!(do_gc(&mut f.pgftl).is_ok());
        assert_eq!(f.free(1), PAGES_PER_SEGMENT as i32);
        assert_eq!(f.valid(1), 0);
        assert_eq!(f.lpn_list_len(1), 0);
        assert_eq!(f.use_bits_word(1), 0);
        assert!(!f.gc_bit(1));
        assert_eq!(f.free(3), PAGES_PER_SEGMENT as i32 - 1);
        assert_eq!(f.valid(3), 1);
        assert_eq!(
            f.pgftl.trans_map[7],
            device_address::from_segment_page(3, 0).lpn
        );
        assert_page_payload(&mut f, 7);
        assert_eq!(f.gc_list_len(), 1);
        assert_eq!(f.gc_list_head(), f.segment_ptr(0));
        assert!(f.gc_bit(0));
        assert_eq!(f.valid(0), 3);
        assert_eq!(f.free(0), 0);

        assert!(do_gc(&mut f.pgftl).is_ok());
        assert_eq!(f.free(0), PAGES_PER_SEGMENT as i32);
        assert_eq!(f.valid(0), 0);
        assert_eq!(f.lpn_list_len(0), 0);
        assert_eq!(f.use_bits_word(0), 0);
        assert!(!f.gc_bit(0));
        assert_eq!(f.gc_list_len(), 0);
        assert_eq!(f.free(3), 0);
        assert_eq!(f.valid(3), PAGES_PER_SEGMENT as i32);
        for lpn in 1..PAGES_PER_SEGMENT {
            assert_page_payload(&mut f, lpn);
        }
        test_support::assert_lpn_reverse_index_consistent(&f.pgftl);
    }

    #[test]
    fn gc_ratio_caps_the_segments_one_call_processes() {
        let mut f = two_queued_victims();
        let mut request = erase_request();
        assert_eq!(gc_from_list(&mut f.pgftl, &mut request, 0.0).unwrap(), 0);
        assert_eq!(f.gc_list_len(), 2);
        assert_eq!(f.valid(0), 3);
        assert_eq!(f.valid(1), 1);

        assert_eq!(gc_from_list(&mut f.pgftl, &mut request, 0.25).unwrap(), 1);
        assert_eq!(f.valid(1), 0);
        assert_eq!(f.free(1), PAGES_PER_SEGMENT as i32);
        assert_eq!(f.gc_list_len(), 1);
        assert_eq!(f.gc_list_head(), f.segment_ptr(0));
        assert_eq!(f.valid(0), 3);
        assert!(f.gc_bit(0));

        assert_eq!(gc_from_list(&mut f.pgftl, &mut request, 1.0).unwrap(), 0);
        assert_eq!(f.valid(0), 0);
        assert_eq!(f.free(0), PAGES_PER_SEGMENT as i32);
        assert!(!f.gc_bit(0));
        assert_eq!(f.gc_list_len(), 0);
        assert_eq!(gc_from_list(&mut f.pgftl, &mut request, 1.0).unwrap(), 0);
        test_support::assert_lpn_reverse_index_consistent(&f.pgftl);
    }

    #[test]
    fn gc_from_list_reports_the_dispatch_result() {
        let mut f = Fixture::new(2, PAGES_PER_SEGMENT);
        let mut payload = untouched_page(0);
        let mut request = PageRequest::new(DeviceDirection::Write, 0, &mut payload);
        assert_eq!(gc_from_list(&mut f.pgftl, &mut request, 1.0).unwrap(), 16);
        assert_eq!(f.pgftl.trans_map[0], 0);
        assert_eq!(f.valid(0), 1);

        let mut buf = vec![0u8; LEN];
        let mut request = PageRequest::new(DeviceDirection::Read, 0, &mut buf);
        assert_eq!(gc_from_list(&mut f.pgftl, &mut request, 1.0).unwrap(), 16);
        assert_eq!(buf, untouched_page(0));

        let mut invalid = PageRequest::from_parts(None, 0, None, 0);
        assert_eq!(
            gc_from_list(&mut f.pgftl, &mut invalid, 1.0)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EINVAL)
        );
    }

    #[test]
    fn pick_gc_target_zeroes_the_victim_free_pages() {
        let mut f = Fixture::new(2, PAGES_PER_SEGMENT);
        for lpn in 0..2 {
            let mut payload = untouched_page(lpn);
            assert_eq!(
                test_support::write_at(&mut f, lpn * DEVICE_PAGE_SIZE, &mut payload).unwrap(),
                LEN
            );
        }
        assert_eq!(f.free(0), 2);
        queue_segment(&mut f, 0);

        let err = f.with_failing_read(|f| do_gc(&mut f.pgftl)).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EFAULT));
        assert_eq!(f.gc_list_len(), 0);
        assert_eq!(f.free(0), 0);
        assert_eq!(f.valid(0), 2);
        assert_eq!(f.lpn_list_len(0), 2);
        assert!(f.gc_bit(0));
        for (lpn, entry) in f.pgftl.trans_map[..2].iter().enumerate() {
            assert_eq!(*entry, device_address::from_segment_page(0, lpn as u32).lpn);
        }
        assert_eq!(f.free(1), PAGES_PER_SEGMENT as i32);
    }

    #[test]
    fn device_write_failure_during_the_copy_aborts_before_the_erase() {
        let mut f = two_queued_victims();
        let mut page = vec![0x5au8; DEVICE_PAGE_SIZE];
        test_support::write_physical_page(
            &mut f,
            device_address::from_segment_page(3, 0).lpn,
            &mut page,
        );
        let err = do_gc(&mut f.pgftl).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EFAULT));
        assert_eq!(f.gc_list_len(), 1);
        assert_eq!(f.gc_list_head(), f.segment_ptr(0));
        assert!(f.gc_bit(1));
        assert_eq!(f.valid(1), 1);
        assert_eq!(f.lpn_list_len(1), 1);
        assert_eq!(f.free(1), 0);
        assert_eq!(f.use_bits_word(1), 0b1111);
        assert_eq!(
            f.pgftl.trans_map[7],
            device_address::from_segment_page(1, 3).lpn
        );
        assert_eq!(f.free(3), PAGES_PER_SEGMENT as i32 - 1);
        assert_eq!(f.valid(3), 1);

        let mut still_there = vec![0u8; DEVICE_PAGE_SIZE];
        test_support::read_physical_page(
            &mut f,
            device_address::from_segment_page(1, 3).lpn,
            &mut still_there,
        );
        assert!(still_there[..LEN].iter().all(|byte| *byte == 0x47));
    }

    #[test]
    fn gc_copy_reuses_one_page_buffer_and_snapshot() {
        let mut f = Fixture::new(3, PAGES_PER_SEGMENT);
        for lpn in 0..PAGES_PER_SEGMENT {
            let mut payload = untouched_page(lpn);
            assert_eq!(
                test_support::write_at(&mut f, lpn * DEVICE_PAGE_SIZE, &mut payload).unwrap(),
                LEN
            );
        }
        let mut payload = overwrite_bytes(0);
        assert_eq!(test_support::write_at(&mut f, 0, &mut payload).unwrap(), 8);
        assert_eq!(f.valid(0), 3);
        assert_eq!(f.gc_list_len(), 1);

        f.faults.write_data_ptrs.lock().unwrap().clear();
        f.faults.read_data_ptrs.lock().unwrap().clear();
        assert!(do_gc(&mut f.pgftl).is_ok());

        let buffer_ptr = f.pgftl.gc_scratch.page.as_ptr() as usize;
        let written: Vec<usize> = f.faults.write_data_ptrs.lock().unwrap().clone();
        assert_eq!(written.len(), 3, "one backend write per relocated page");
        assert!(
            written.iter().all(|&ptr| ptr == buffer_ptr),
            "every relocated page used the collector's page buffer"
        );
        let read: Vec<usize> = f.faults.read_data_ptrs.lock().unwrap().clone();
        assert_eq!(read.len(), 3, "one backend read per relocated page");
        assert!(
            read.iter().all(|&ptr| ptr == buffer_ptr),
            "every relocated page read into the collector's page buffer"
        );
        assert_eq!(f.pgftl.gc_scratch.page.len(), DEVICE_PAGE_SIZE);
        assert_eq!(f.pgftl.gc_scratch.lpns.len(), 3);
        let snapshot_ptr = f.pgftl.gc_scratch.lpns.as_ptr();

        let mut payload = overwrite_bytes(1);
        assert_eq!(
            test_support::write_at(&mut f, DEVICE_PAGE_SIZE, &mut payload).unwrap(),
            8
        );
        assert_eq!(f.gc_list_len(), 1);
        f.faults.write_data_ptrs.lock().unwrap().clear();
        f.faults.read_data_ptrs.lock().unwrap().clear();
        assert!(do_gc(&mut f.pgftl).is_ok());
        assert_eq!(f.pgftl.gc_scratch.lpns.as_ptr(), snapshot_ptr);
        let written: Vec<usize> = f.faults.write_data_ptrs.lock().unwrap().clone();
        assert_eq!(written.len(), 3);
        assert!(written.iter().all(|&ptr| ptr == buffer_ptr));
        let read: Vec<usize> = f.faults.read_data_ptrs.lock().unwrap().clone();
        assert_eq!(read.len(), 3);
        assert!(read.iter().all(|&ptr| ptr == buffer_ptr));
    }

    #[test]
    fn gc_refuses_to_copy_without_relocation_space() {
        let mut f = Fixture::new(2, PAGES_PER_SEGMENT);
        f.pgftl.segments[0].nr_free_pages = 0;
        f.pgftl.segments[0].nr_valid_pages = 1;
        f.pgftl.segments[0].lpn_list.push(0);
        f.pgftl.segments[1].nr_free_pages = 0;
        queue_segment(&mut f, 0);

        let err = do_gc(&mut f.pgftl).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EFAULT));
        assert_eq!(f.gc_list_len(), 1);
        assert_eq!(f.gc_list_head(), f.segment_ptr(0));
        assert_eq!(f.valid(0), 1);
        assert_eq!(f.lpn_list_len(0), 1);
        assert_eq!(f.free(0), 0);
        assert_eq!(f.free(1), 0);
        assert!(f.gc_bit(0));
    }

    #[test]
    fn device_erase_failure_keeps_the_segment_queued() {
        let mut f = two_queued_victims();
        let err = f.with_failing_erase(|f| do_gc(&mut f.pgftl)).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
        assert_eq!(
            f.pgftl.trans_map[7],
            device_address::from_segment_page(3, 0).lpn
        );
        assert_page_payload(&mut f, 7);
        assert_eq!(f.valid(1), 0);
        assert_eq!(f.lpn_list_len(1), 0);
        assert_eq!(f.free(1), 0);
        assert_eq!(f.use_bits_word(1), 0b1111);
        assert!(f.gc_bit(1));
        assert_eq!(f.gc_list_len(), 1);
        assert_eq!(f.gc_list_head(), f.segment_ptr(0));

        let mut still_there = vec![0u8; DEVICE_PAGE_SIZE];
        test_support::read_physical_page(
            &mut f,
            device_address::from_segment_page(1, 0).lpn,
            &mut still_there,
        );
        assert!(still_there[..LEN].iter().all(|byte| *byte == 0x40 + 4));
    }
}
