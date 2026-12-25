//! Page FTL garbage collection, ported from `ftl/page/page-gc.c`.
//!
//! [`do_gc`] is C's `page_ftl_do_gc`, [`gc_from_list`] its
//! `page_ftl_gc_from_list`, and the statics are `erase_end_rq`,
//! `pick_gc_target`, `segment_erase`, `read_valid_page`, `write_valid_page` and
//! `valid_page_copy`. The entry points are [`ffi_page_ftl_do_gc`] and
//! [`ffi_page_ftl_gc_from_list`]. C's `page_ftl_gc_list_cmp` is the sort key
//! `pick_gc_target` uses, the request dispatch is
//! [`crate::ftl::page_core::submit_request`], and the segment reset is
//! [`crate::ftl::page_core::segment_data_init`].
//!
//! Flow matches C: sort the GC list by valid page count, take its head, pin
//! the victim's free page count to 0 so the copy cannot allocate back into it,
//! rewrite every LPN (the write invalidates the old mapping, draining the
//! list), erase through `d_op->erase`, then reset segment metadata and the
//! `gc_seg_bits` bit.
//!
//! Deviations from C are in the [`crate::ftl`] module docs.

use core::ffi::c_void;
use core::sync::atomic::Ordering;
use std::io;

use crate::bits;
use crate::device::{
    self, device_address, device_request, DeviceDirection, Request, DEVICE_DEFAULT_REQUEST,
};
use crate::ftl::journal;
use crate::ftl::page_core;
use crate::ftl::page_read;
use crate::ftl::page_write;
use crate::ftl::{PageFtl, PageFtlLock};
use crate::{pr_debug, pr_err};

/// C's `page_ftl_erase_end_rq`: free the erase request. Runs on the device's
/// completion path, so it touches only the request pointer it is handed.
///
/// # Safety
/// `request` came from [`device::ffi_device_alloc_request`] and is not used afterwards.
unsafe extern "C" fn erase_end_rq(request: *mut device_request) {
    device::ffi_device_free_request(request);
}

/// C's `page_ftl_pick_gc_target`: sort the GC list, unlink its head and pin the
/// victim's free page count to 0 so the copy cannot allocate back into it.
///
/// Returns the victim index, or `None` when the list is empty. C orders the
/// list by `page_ftl_gc_list_cmp`, a stable ascending sort over the valid page
/// count. `sort_by_key` is that sort, so the head is the best victim.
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

/// C's `page_ftl_segment_erase`: hand an erase request for `paddr` to the
/// device.
///
/// On accept, the completion callback `erase_end_rq` owns it. A backend that
/// fails without running the callback leaves it here, so the failure path
/// releases it. C leaks it there.
fn segment_erase(pgftl: &PageFtl, paddr: device_address) -> io::Result<()> {
    let dev = pgftl.dev;

    // SAFETY: `ffi_device_alloc_request` has no pointer preconditions and
    // returns an owned request or null.
    let request = unsafe { device::ffi_device_alloc_request(DEVICE_DEFAULT_REQUEST) };
    if request.is_null() {
        pr_err!("request allocation failed");
        return Err(io::Error::from_raw_os_error(libc::ENOMEM));
    }

    // SAFETY: `request` is a non-null request owned by this function.
    unsafe {
        (*request).flag = DeviceDirection::Erase.into();
        (*request).paddr = paddr;
        (*request).end_rq = Some(erase_end_rq);
    }

    // SAFETY: `dev` came from the live FTL and `request` is the owned erase
    // request built above.
    let ret = unsafe {
        let ops = (*dev).d_op;
        let erase = (*ops).erase.expect("device backend has no erase operation");
        erase(dev, request)
    };
    if ret != 0 {
        pr_err!("erase error detected(errno: {})", ret);
        // SAFETY: the backend did not run the completion callback on failure,
        // so `request` is still owned here.
        unsafe { device::ffi_device_free_request(request) };
        let errno = if ret < 0 { -ret } else { libc::EIO };
        return Err(io::Error::from_raw_os_error(errno));
    }
    Ok(())
}

/// Read the whole page `lpn` is mapped to, C's `page_ftl_read_valid_page`.
///
/// The buffer is zeroed first, because the read path fills the whole page only
/// when the LPN is mapped. The copy writes back whatever it got.
///
/// # Errors
/// `ENOMEM` when the read request cannot be allocated. `EFAULT` for any read
/// failure and for a short read, the collapse C makes.
fn read_valid_page(pgftl: &mut PageFtl, lpn: usize) -> io::Result<Vec<u8>> {
    let page_size = pgftl.dev().page_size();
    let mut buffer = vec![0u8; page_size];

    let mut request = Request::new().map_err(|_| {
        pr_err!("request allocation failed");
        io::Error::from_raw_os_error(libc::ENOMEM)
    })?;
    request.flag = DeviceDirection::Read.into();
    request.data_len = page_size;
    request.sector = lpn * page_size;
    request.data = buffer.as_mut_ptr() as *mut c_void;
    request.end_rq = None;

    let ret = match page_read::read_page(pgftl, &mut request) {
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

    Ok(buffer)
}

/// C's `page_ftl_write_valid_page`: write `buffer` to a fresh page as `lpn`.
///
/// The write path allocates the page, remaps `lpn` to it and invalidates the
/// old mapping, so this both moves the payload and unlinks `lpn` from the
/// victim's list.
///
/// # Errors
/// `ENOMEM` when the write request cannot be allocated. `EFAULT` for any write
/// failure and for a short write, the collapse C makes.
fn write_valid_page(pgftl: &mut PageFtl, lpn: usize, buffer: &mut [u8]) -> io::Result<()> {
    let page_size = pgftl.dev().page_size();
    let data = &mut buffer[..page_size];

    let mut request = Request::new().map_err(|_| {
        pr_err!("request allocation failed");
        io::Error::from_raw_os_error(libc::ENOMEM)
    })?;
    request.flag = DeviceDirection::Write.into();
    request.data_len = page_size;
    request.sector = lpn * page_size;
    request.data = data.as_mut_ptr() as *mut c_void;
    request.end_rq = None;

    let ret = match page_write::write_page(pgftl, &mut request) {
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

/// C's `page_ftl_valid_page_copy`: move every valid page of `segment` to a free
/// page elsewhere.
///
/// The walk reads the head of the LPN list each turn. The copy's write
/// invalidates the mapping it replaces, unlinking the LPN the walk sits on
/// (`ftl/page/page-write.c:40-41`), so the next entry becomes the head. C
/// captures the next node first, to the same effect. The entry stays only when
/// the write failed, and that path returns below.
///
/// # Errors
/// Propagates the first read or write failure, stopping the walk where it is.
fn valid_page_copy(pgftl: &mut PageFtl, segnum: usize) -> io::Result<()> {
    while let Some(&lpn) = pgftl.segments[segnum].lpn_list.last() {
        let mut buffer = match read_valid_page(pgftl, lpn) {
            Ok(buffer) => buffer,
            Err(err) => {
                pr_err!("read valid page failed");
                return Err(err);
            }
        };
        if let Err(err) = write_valid_page(pgftl, lpn, &mut buffer) {
            pr_err!("write valid page failed");
            return Err(err);
        }
        // The copy unlinked `lpn` from the victim. If a later change stops
        // that, the walk would spin on the same LPN, worth a test failure
        // rather than a hang.
        debug_assert!(!pgftl.segments[segnum].lpn_list.contains(&lpn));
    }
    Ok(())
}

/// C's `page_ftl_do_gc`: garbage collect one segment.
///
/// Picks the queued segment with the fewest valid pages, copies its valid pages
/// elsewhere, erases it, reinitializes its metadata and clears its
/// `gc_seg_bits` bit. An empty GC list is not an error: C logs and returns 0.
///
/// # Errors
/// The copy's error when a valid page cannot be relocated, then the erase's
/// error, C's order. Both leave the victim unlinked and its `gc_seg_bits` bit
/// set, as C does, because the bit clears only after the erase.
pub fn do_gc(pgftl: &mut PageFtl) -> io::Result<()> {
    let Some(segnum) = pick_gc_target(pgftl) else {
        pr_debug!("gc target segment doesn't exist");
        return Ok(());
    };
    pr_debug!("current segnum: {}", segnum);

    if let Err(err) = valid_page_copy(pgftl, segnum) {
        pr_err!("valid page copy failed");
        return Err(err);
    }

    let journaled = pgftl.journal.is_some();
    if journaled {
        journal::append_erase_begin(pgftl, segnum)?;
    }

    // C: `paddr.lpn = 0; paddr.format.block = (uint16_t)segnum;`.
    let paddr = device_address::from_segment_page(segnum as u16, 0);
    if let Err(err) = segment_erase(pgftl, paddr) {
        pr_err!("do erase failed");
        return Err(err);
    }
    if journaled {
        if let Err(err) = journal::flush_device(pgftl) {
            journal::mark_broken(pgftl);
            return Err(err);
        }
    }

    page_core::segment_data_init(pgftl, segnum);
    bits::reset_bit(&mut pgftl.gc_seg_bits, segnum as u64);
    if journaled {
        journal::append_erase_done(pgftl, segnum)?;
    }

    Ok(())
}

/// C's `page_ftl_gc_from_list`: garbage collect up to `gc_ratio * nr_segments`
/// segments, stopping once the GC list is empty.
///
/// The return value is C's, with two quirks the tests pin:
///
/// - The loop `break`s as soon as the list empties, *before* the counter
///   increments (`ftl/page/page-gc.c:317-321`), so a call that drains the list
///   reports one fewer segment than it erased. The count is right when the
///   ratio bound stops the loop instead.
/// - A request the dispatch hands to the read or write path reports that
///   path's byte count, returned as if it were the segment count
///   (`ftl/page/page-gc.c:312-316`). Every caller passes `DEVICE_ERASE`.
///
/// # Errors
/// The failing dispatch's error, unchanged.
pub fn gc_from_list(
    pgftl: &mut PageFtl,
    request: &mut device_request,
    gc_ratio: f64,
) -> io::Result<isize> {
    let nr_segments = pgftl.user_segments();
    let nr_gc_segments = (nr_segments as f64 * gc_ratio) as usize;

    let mut idx = 0usize;
    while idx < nr_gc_segments {
        let ret = page_core::submit_request(pgftl, request)?;
        if ret != 0 {
            pr_err!("garbage collection from list failed");
            return Ok(ret);
        }
        if pgftl.gc_list.is_empty() {
            break;
        }
        idx += 1;
    }

    Ok(idx as isize)
}

/// The C-ABI entry point for [`do_gc`], and the mirror of C's `page_ftl_do_gc`.
///
/// # Safety
/// `pgftl` is `NULL` or a live page FTL with its `segments`, `gc_list` and
/// `gc_seg_bits` initialized.
#[no_mangle]
pub unsafe extern "C" fn ffi_page_ftl_do_gc(pgftl: *mut PageFtl) -> isize {
    if pgftl.is_null() {
        pr_err!("page FTL is NULL");
        return -(libc::EINVAL as isize);
    }

    // SAFETY: `pgftl` passed the null check and the FFI contract keeps it live.
    let mut lock = unsafe { PageFtlLock::acquire(pgftl) };
    match do_gc(lock.get()) {
        Ok(()) => 0,
        Err(err) => -(err.raw_os_error().unwrap_or(libc::EIO) as isize),
    }
}

/// The C-ABI entry point for [`gc_from_list`], and the mirror of C's
/// `page_ftl_gc_from_list`.
///
/// # Safety
/// `pgftl` is `NULL` or a live page FTL with its `segments`, `gc_list` and
/// `gc_seg_bits` initialized, and `request` is `NULL` or a live request whose
/// flag selects the dispatch.
#[no_mangle]
pub unsafe extern "C" fn ffi_page_ftl_gc_from_list(
    pgftl: *mut PageFtl,
    request: *mut device_request,
    gc_ratio: f64,
) -> isize {
    if pgftl.is_null() || request.is_null() {
        pr_err!("page FTL or request is NULL");
        return -(libc::EINVAL as isize);
    }

    // SAFETY: `pgftl` passed the null check and the FFI contract keeps it live.
    let mut lock = unsafe { PageFtlLock::acquire(pgftl) };
    match gc_from_list(lock.get(), &mut *request, gc_ratio) {
        Ok(count) => count,
        Err(err) => -(err.raw_os_error().unwrap_or(libc::EIO) as isize),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bits;
    use crate::device::DEVICE_PAGE_SIZE;
    use crate::ftl::test_support::{self, Fixture};
    use core::ptr;

    /// Four segments of four pages each: enough for two full victim segments, a
    /// destination segment and one segment left free.
    const NR_SEGMENTS: usize = 4;
    const PAGES_PER_SEGMENT: usize = 4;
    /// The LPNs [`two_queued_victims`] overwrites, and with them the pages
    /// whose first eight bytes differ from the tag the fill step wrote.
    const OVERWRITTEN: [usize; 4] = [0, 4, 5, 6];
    /// Payload length every write uses. Position dependent tags make a copy
    /// that reads or writes the wrong page show up as a mismatched byte.
    const LEN: usize = 16;

    /// The 16 bytes the fill step writes into `lpn`'s page.
    fn untouched_page(lpn: usize) -> Vec<u8> {
        vec![0x40 + lpn as u8; LEN]
    }

    /// The 8 bytes [`two_queued_victims`] splices over the head of `lpn`'s
    /// page.
    fn overwrite_bytes(lpn: usize) -> Vec<u8> {
        vec![0xa0 + lpn as u8; 8]
    }

    /// What `lpn`'s page must read back as once it has been relocated.
    fn expected_page(lpn: usize) -> Vec<u8> {
        let mut page = untouched_page(lpn);
        if OVERWRITTEN.contains(&lpn) {
            page[..8].copy_from_slice(&overwrite_bytes(lpn));
        }
        page
    }

    /// Read `lpn`'s page back through the FTL and compare it against
    /// [`expected_page`]. This is what proves the copy carried the payload.
    fn assert_page_payload(f: &mut Fixture, lpn: usize) {
        let mut buf = vec![0u8; LEN];
        assert_eq!(
            test_support::read_at(f, lpn * DEVICE_PAGE_SIZE, &mut buf).unwrap(),
            LEN
        );
        assert_eq!(buf, expected_page(lpn), "payload of lpn {lpn}");
    }

    /// A fixture with segments 0 and 1 full, both on the GC list.
    ///
    /// Segment 1 ends with one valid page, segment 0 with three, and the list
    /// head is segment 0, so the greedy sort must reorder before picking.
    fn two_queued_victims() -> Fixture {
        let mut f = Fixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT);

        // Two full segments: writes 0-3 land in segment 0, writes 4-7 in
        // segment 1, because the allocator skips the full segment 0.
        for lpn in 0..2 * PAGES_PER_SEGMENT {
            let mut payload = untouched_page(lpn);
            assert_eq!(
                test_support::write_at(&mut f, lpn * DEVICE_PAGE_SIZE, &mut payload).unwrap(),
                LEN
            );
        }

        // Three overwrites inside segment 1 drain it to one valid page and
        // queue it on the first invalidation.
        for lpn in &OVERWRITTEN[1..] {
            let mut payload = overwrite_bytes(*lpn);
            assert_eq!(
                test_support::write_at(&mut f, lpn * DEVICE_PAGE_SIZE, &mut payload).unwrap(),
                8
            );
        }
        // One overwrite inside segment 0 queues it after segment 1, so the list
        // head holds the *most* valid pages.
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

    /// Queue `segnum` even though it still has free pages. `invalidate` queues
    /// only a segment with no free page left, so this is the state any other
    /// list producer reaches.
    fn queue_segment(f: &mut Fixture, segnum: usize) {
        f.pgftl.gc_list.insert(0, segnum);
        bits::set_bit(&mut f.pgftl.gc_seg_bits, segnum as u64);
    }

    /// An erase request, the flag C's callers set before
    /// `page_ftl_gc_from_list`.
    fn erase_request() -> Request {
        let mut request = Request::new().expect("allocate a request");
        request.flag = DeviceDirection::Erase.into();
        request.end_rq = None;
        request
    }

    /// Call the [`do_gc`] C ABI entry point on the fixture, so a test that
    /// swaps a device operation can hand a plain function to the fixture.
    fn do_gc_abi(f: &mut Fixture) -> isize {
        unsafe { ffi_page_ftl_do_gc(f.pgftl.as_mut()) }
    }

    #[test]
    fn gc_relocates_the_valid_pages_and_erases_the_victim() {
        let mut f = Fixture::new(3, PAGES_PER_SEGMENT);

        // Fill segment 0, then overwrite its first page: the new page goes to
        // segment 1 and the invalidation queues segment 0.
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

        // Relocate the three remaining pages, erase segment 0, reinitialize it.
        assert!(do_gc(&mut f.pgftl).is_ok());

        assert_eq!(f.free(0), PAGES_PER_SEGMENT as i32);
        assert_eq!(f.valid(0), 0);
        assert_eq!(f.lpn_list_len(0), 0);
        assert_eq!(f.use_bits_word(0), 0);
        assert!(!f.gc_bit(0));
        assert_eq!(f.gc_list_len(), 0);

        // The copies landed in segment 1, which is now full, and every LPN
        // still resolves to its payload.
        assert_eq!(f.free(1), 0);
        assert_eq!(f.valid(1), PAGES_PER_SEGMENT as i32);
        assert_eq!(f.lpn_list_len(1), PAGES_PER_SEGMENT);
        for lpn in 0..PAGES_PER_SEGMENT {
            assert_eq!(device_address::from(f.pgftl.trans_map[lpn]).block(), 1);
            assert_page_payload(&mut f, lpn);
        }

        // The erased pages are gone from the device, which is what the
        // `DEVICE_ERASE` reached.
        let mut erased = vec![0xffu8; DEVICE_PAGE_SIZE];
        test_support::read_physical_page(
            &mut f,
            device_address::from_segment_page(0, 0).lpn,
            &mut erased,
        );
        assert!(erased.iter().all(|byte| *byte == 0));

        // An empty GC list is not an error, and it changes nothing. C returns 0
        // there (`page-gc.c:262-265`).
        assert!(do_gc(&mut f.pgftl).is_ok());
        assert_eq!(f.free(0), PAGES_PER_SEGMENT as i32);
        assert_eq!(f.valid(1), PAGES_PER_SEGMENT as i32);
        assert_eq!(
            unsafe { ffi_page_ftl_do_gc(f.pgftl.as_mut()) },
            0,
            "an empty list crosses the ABI as 0"
        );
    }

    #[test]
    fn greedy_victim_choice_prefers_the_least_valid_segment() {
        let mut f = two_queued_victims();

        assert!(do_gc(&mut f.pgftl).is_ok());

        // Segment 1, the least valid one, was drained and reinitialized even
        // though segment 0 was the list head.
        assert_eq!(f.free(1), PAGES_PER_SEGMENT as i32);
        assert_eq!(f.valid(1), 0);
        assert_eq!(f.lpn_list_len(1), 0);
        assert_eq!(f.use_bits_word(1), 0);
        assert!(!f.gc_bit(1));

        // Its single valid page moved into the only segment with free pages,
        // and segment 0 is untouched and still queued.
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

        // A second pass takes segment 0, the last queued victim.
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

        // A zero ratio collects nothing, without even looking at the list.
        let mut request = erase_request();
        assert_eq!(gc_from_list(&mut f.pgftl, &mut request, 0.0).unwrap(), 0);
        assert_eq!(f.gc_list_len(), 2);
        assert_eq!(f.valid(0), 3);
        assert_eq!(f.valid(1), 1);

        // A quarter of four segments is one segment, so the call collects
        // exactly one victim and leaves the other queued. The count is right
        // because the ratio bound stopped the loop, not the empty list.
        assert_eq!(gc_from_list(&mut f.pgftl, &mut request, 0.25).unwrap(), 1);
        assert_eq!(f.valid(1), 0);
        assert_eq!(f.free(1), PAGES_PER_SEGMENT as i32);
        assert_eq!(f.gc_list_len(), 1);
        assert_eq!(f.gc_list_head(), f.segment_ptr(0));
        assert_eq!(f.valid(0), 3);
        assert!(f.gc_bit(0));

        // A full ratio reaches the second victim, which empties the list. C
        // reports one fewer than it erased there (`page-gc.c:317-321`), and the
        // port keeps that: the loop breaks before the counter increments.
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
        let mut request = erase_request();

        // C's dispatch returns the read or write byte count, and the loop hands
        // it straight back instead of the segment count (`page-gc.c:312-316`).
        let mut payload = untouched_page(0);
        request.flag = DeviceDirection::Write.into();
        request.sector = 0;
        request.data_len = LEN;
        request.data = payload.as_mut_ptr() as *mut c_void;
        assert_eq!(gc_from_list(&mut f.pgftl, &mut request, 1.0).unwrap(), 16);
        assert_eq!(f.pgftl.trans_map[0], 0);
        assert_eq!(f.valid(0), 1);

        let mut buf = vec![0u8; LEN];
        request.flag = DeviceDirection::Read.into();
        request.sector = 0;
        request.data_len = LEN;
        request.data = buf.as_mut_ptr() as *mut c_void;
        assert_eq!(gc_from_list(&mut f.pgftl, &mut request, 1.0).unwrap(), 16);
        assert_eq!(buf, untouched_page(0));

        // An undefined flag is C's `-EINVAL` (`page-core.c:372-374`), and it
        // crosses the ABI the same way.
        request.flag = 3;
        assert_eq!(
            gc_from_list(&mut f.pgftl, &mut request, 1.0)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EINVAL)
        );
        unsafe {
            assert_eq!(
                ffi_page_ftl_gc_from_list(f.pgftl.as_mut(), request.as_ptr(), 1.0),
                -(libc::EINVAL as isize)
            );
        }
    }

    #[test]
    fn pick_gc_target_zeroes_the_victim_free_pages() {
        let mut f = Fixture::new(2, PAGES_PER_SEGMENT);

        // Two pages in segment 0 leaves it with free pages, so only a manually
        // queued segment reaches `pick_gc_target` in that state.
        for lpn in 0..2 {
            let mut payload = untouched_page(lpn);
            assert_eq!(
                test_support::write_at(&mut f, lpn * DEVICE_PAGE_SIZE, &mut payload).unwrap(),
                LEN
            );
        }
        assert_eq!(f.free(0), 2);
        queue_segment(&mut f, 0);

        // The copy's first read fails, so `do_gc` stops after the pick.
        assert_eq!(
            unsafe { f.with_failing_read(do_gc_abi) },
            -(libc::EFAULT as isize)
        );

        // The victim was unlinked from the list, its free page count was pinned
        // to 0 (`page-gc.c:67`) and its `gc_seg_bits` bit stays set because the
        // erase never ran (`page-gc.c:289`).
        assert_eq!(f.gc_list_len(), 0);
        assert_eq!(f.free(0), 0);
        assert_eq!(f.valid(0), 2);
        assert_eq!(f.lpn_list_len(0), 2);
        assert!(f.gc_bit(0));

        // Nothing was relocated: both LPNs still point into segment 0.
        for (lpn, entry) in f.pgftl.trans_map[..2].iter().enumerate() {
            assert_eq!(*entry, device_address::from_segment_page(0, lpn as u32).lpn);
        }
        assert_eq!(f.free(1), PAGES_PER_SEGMENT as i32);
    }

    #[test]
    fn device_write_failure_during_the_copy_aborts_before_the_erase() {
        let mut f = two_queued_victims();

        // The copy's first write targets segment 3 page 0 (both other segments
        // are full). Program that page behind the FTL's back: the ramdisk
        // refuses to write a page twice, so the copy's write fails on the
        // device.
        let mut page = vec![0x5au8; DEVICE_PAGE_SIZE];
        test_support::write_physical_page(
            &mut f,
            device_address::from_segment_page(3, 0).lpn,
            &mut page,
        );

        // The write path's device error collapses to `-EFAULT`
        // (`page-gc.c:198-202`).
        assert_eq!(
            unsafe { ffi_page_ftl_do_gc(f.pgftl.as_mut()) },
            -(libc::EFAULT as isize)
        );

        // Segment 1, the chosen victim, was unlinked but not erased: its one
        // valid page still resolves into it and its bit is still set, while
        // segment 0 stays queued behind it.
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

        // The page the allocator handed out stays taken, which is what the
        // write path does when the device write fails.
        assert_eq!(f.free(3), PAGES_PER_SEGMENT as i32 - 1);
        assert_eq!(f.valid(3), 1);

        // The segment's pages are still programmed, so the erase did not run.
        let mut still_there = vec![0u8; DEVICE_PAGE_SIZE];
        test_support::read_physical_page(
            &mut f,
            device_address::from_segment_page(1, 3).lpn,
            &mut still_there,
        );
        assert!(still_there[..LEN].iter().all(|byte| *byte == 0x47));
    }

    #[test]
    fn device_erase_failure_keeps_the_segment_queued() {
        let mut f = two_queued_victims();

        // The copy succeeds, then the erase fails: the erase's own errno is
        // what crosses the ABI (`page-gc.c:277-281`).
        assert_eq!(
            unsafe { f.with_failing_erase(do_gc_abi) },
            -(libc::EIO as isize)
        );

        // The victim's valid page moved to segment 3, its list and counter
        // drained by the copy.
        assert_eq!(
            f.pgftl.trans_map[7],
            device_address::from_segment_page(3, 0).lpn
        );
        assert_page_payload(&mut f, 7);
        assert_eq!(f.valid(1), 0);
        assert_eq!(f.lpn_list_len(1), 0);

        // The segment is not reinitialized: no free pages, `use_bits` still
        // set, and its `gc_seg_bits` bit still raised for the next pass.
        assert_eq!(f.free(1), 0);
        assert_eq!(f.use_bits_word(1), 0b1111);
        assert!(f.gc_bit(1));
        assert_eq!(f.gc_list_len(), 1);
        assert_eq!(f.gc_list_head(), f.segment_ptr(0));

        // The device was not erased: segment 1's first page still holds the
        // bytes lpn 4 was written with.
        let mut still_there = vec![0u8; DEVICE_PAGE_SIZE];
        test_support::read_physical_page(
            &mut f,
            device_address::from_segment_page(1, 0).lpn,
            &mut still_there,
        );
        assert!(still_there[..LEN].iter().all(|byte| *byte == 0x40 + 4));
    }

    #[test]
    fn null_ftl_or_request_is_rejected_on_the_abi() {
        let mut f = Fixture::new(2, PAGES_PER_SEGMENT);
        let request = erase_request();

        unsafe {
            assert_eq!(
                ffi_page_ftl_do_gc(ptr::null_mut()),
                -(libc::EINVAL as isize)
            );
            assert_eq!(
                ffi_page_ftl_gc_from_list(ptr::null_mut(), request.as_ptr(), 0.1),
                -(libc::EINVAL as isize)
            );
            assert_eq!(
                ffi_page_ftl_gc_from_list(f.pgftl.as_mut(), ptr::null_mut(), 0.1),
                -(libc::EINVAL as isize)
            );
        }

        // The guard runs before anything is touched.
        assert_eq!(f.gc_list_len(), 0);
        assert_eq!(f.free(0), PAGES_PER_SEGMENT as i32);
        assert_eq!(f.valid(0), 0);
    }
}
