//! Page FTL garbage collection.
//!
//! [`do_gc`] picks the queued segment with the fewest valid pages, copies its
//! live pages elsewhere, erases it, reinitializes its metadata and clears its
//! GC bit. [`gc_from_list`] runs up to `gc_ratio * nr_segments` passes.

use core::sync::atomic::Ordering;
use std::io;
use std::ops::ControlFlow;

use crate::bits;
use crate::device::{device_address, DeviceDirection};
use crate::ftl::page;
use crate::ftl::page::journal;
use crate::ftl::page::{PageFtl, PageRequest};
use crate::{pr_debug, pr_err};

/// Sort the GC list, unlink its head and pin the victim's free page count to
/// zero so the copy cannot allocate back into it.
fn pick_gc_target(pgftl: &mut PageFtl) -> Option<usize> {
    if pgftl.gc_list.is_empty() {
        return None;
    }

    let segments = &pgftl.segments;
    pgftl
        .gc_list
        .sort_by_key(|&segnum| segments[segnum].nr_valid_pages.load(Ordering::SeqCst));
    let segnum = pgftl.gc_list.remove(0);

    pr_debug!(
        "gc target: {} (valid: {}) => {:p}",
        segnum,
        pgftl.segments[segnum].nr_valid_pages.load(Ordering::SeqCst),
        &pgftl.segments[segnum]
    );
    pgftl.segments[segnum]
        .nr_free_pages
        .store(0, Ordering::SeqCst);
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

/// Move every valid page of `segnum` to a free page elsewhere.
///
/// The copies use the batched write path, so a multi-page victim costs one
/// claim batch, one data flush and one commit batch per journal-sized chunk.
/// A failed copy leaves the moved prefix mapped and the rest on the victim.
fn valid_page_copy(pgftl: &mut PageFtl, segnum: usize) -> io::Result<()> {
    let lpns: Vec<usize> = pgftl.segments[segnum]
        .lpn_list
        .iter()
        .rev()
        .copied()
        .collect();
    if lpns.is_empty() {
        return Ok(());
    }
    let page_size = pgftl.dev().page_size();
    let mut buffer = vec![0u8; page_size];
    let copied = page::write::write_batch(pgftl, &lpns, |pgftl, _index, lpn, paddr| {
        read_valid_page(pgftl, lpn, &mut buffer)
            .and_then(|()| pgftl.dev_mut().write_page(paddr, &buffer))
    });
    if copied != lpns.len() {
        pr_err!("valid page copy failed");
        return Err(io::Error::from_raw_os_error(libc::EFAULT));
    }
    debug_assert!(lpns
        .iter()
        .all(|lpn| !pgftl.segments[segnum].lpn_list.contains(lpn)));
    Ok(())
}

/// Garbage collect one segment.
///
/// # Errors
/// The copy's error when a valid page cannot be relocated, then the erase's
/// error. Errors before the erase completes requeue the victim with its GC
/// bit set.
pub fn do_gc(pgftl: &mut PageFtl) -> io::Result<()> {
    let Some(segnum) = pick_gc_target(pgftl) else {
        pr_debug!("gc target segment doesn't exist");
        return Ok(());
    };
    pr_debug!("current segnum: {}", segnum);

    if let Err(err) = valid_page_copy(pgftl, segnum) {
        pr_err!("valid page copy failed");
        pgftl.gc_list.push(segnum);
        return Err(err);
    }

    if let Err(err) = journal::append_erase_begin(pgftl, segnum) {
        pgftl.gc_list.push(segnum);
        return Err(err);
    }

    let paddr = device_address::from_segment_page(segnum as u16, 0);
    if let Err(err) = segment_erase(pgftl, paddr) {
        pr_err!("do erase failed");
        pgftl.gc_list.push(segnum);
        return Err(err);
    }
    if let Err(err) = journal::flush_journal(pgftl) {
        pgftl.gc_list.push(segnum);
        return Err(err);
    }

    page::core::segment_data_init(pgftl, segnum);
    bits::reset_bit(&mut pgftl.gc_seg_bits, segnum as u64);
    journal::append_erase_done(pgftl, segnum)?;
    Ok(())
}

/// Garbage collect up to `gc_ratio * nr_segments` segments, stopping when the
/// list is empty.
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
        assert_eq!(f.gc_list_len(), 1);
        assert_eq!(f.gc_list_head(), f.segment_ptr(0));
        assert_eq!(f.free(0), 0);
        assert_eq!(f.valid(0), 2);
        assert_eq!(f.lpn_list_len(0), 2);
        assert!(f.gc_bit(0));
        for (lpn, entry) in f.pgftl.trans_map[..2].iter().enumerate() {
            assert_eq!(*entry, device_address::from_segment_page(0, lpn as u32).lpn);
        }
        // The batched copy claims both destination pages before the read
        // phase fails, so they stay allocated and unmapped.
        assert_eq!(f.free(1), PAGES_PER_SEGMENT as i32 - 2);
        assert_eq!(f.valid(1), 2);
        assert_eq!(f.lpn_list_len(1), 0);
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
        assert_eq!(f.gc_list_len(), 2);
        assert_eq!(f.gc_list_head(), f.segment_ptr(0));
        assert!(f.pgftl.gc_list.contains(&1));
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

        let mut replacement = vec![0x77u8; 8];
        assert_eq!(
            test_support::write_at(&mut f, 7 * DEVICE_PAGE_SIZE, &mut replacement).unwrap(),
            8
        );
        assert_eq!(f.lpn_list_len(1), 0);
        assert!(do_gc(&mut f.pgftl).is_ok());
        assert_eq!(f.free(1), PAGES_PER_SEGMENT as i32);
        assert_eq!(f.valid(1), 0);
        assert_eq!(f.lpn_list_len(1), 0);
        assert_eq!(f.use_bits_word(1), 0);
        assert!(!f.gc_bit(1));
        assert_eq!(f.gc_list_len(), 1);
        assert_eq!(f.gc_list_head(), f.segment_ptr(0));
        let mut reclaimed = vec![0u8; 8];
        assert_eq!(
            test_support::read_at(&mut f, 7 * DEVICE_PAGE_SIZE, &mut reclaimed).unwrap(),
            8
        );
        assert_eq!(reclaimed, vec![0x77u8; 8]);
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
        assert_eq!(f.gc_list_len(), 2);
        assert_eq!(f.gc_list_head(), f.segment_ptr(0));
        assert!(f.pgftl.gc_list.contains(&1));

        let mut still_there = vec![0u8; DEVICE_PAGE_SIZE];
        test_support::read_physical_page(
            &mut f,
            device_address::from_segment_page(1, 0).lpn,
            &mut still_there,
        );
        assert!(still_there[..LEN].iter().all(|byte| *byte == 0x40 + 4));
    }
}
