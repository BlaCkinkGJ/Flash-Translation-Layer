//! Page FTL write path, ported from `ftl/page/page-write.c`.
//!
//! [`write_page`] mirrors C's `page_ftl_write` and `write_end_rq` its static
//! `page_ftl_write_end_rq` completion callback. `invalidate`,
//! `read_for_overwrite` and `update_metadata` mirror C's file-static helpers.
//! The C-ABI entry point is [`ffi_page_ftl_write`].
//!
//! The flow matches C's: resolve the logical page and in-page offset, reject a
//! logical page past the L2P table or a write running past its page, take a
//! free physical page and hand a whole page to the device, either the caller's
//! own bytes when the request covers the page or a page buffer zeroed or filled
//! with the previous contents when the LPN is mapped, with the caller's bytes
//! spliced in. Then update the L2P table: the old mapping drops and its segment
//! joins the GC queue once it has no free page left. The return value is the
//! caller's byte count, not the page written.
//!
//! A partial write prepares its page in a reusable per-worker buffer instead of
//! allocating one per call, and the completion callback returns it to that
//! worker. The device still programs a whole physical page per partial write,
//! because NAND cannot rewrite part of a page: a 4K write to an 8K page writes
//! 8K and doubles the physical bytes per logical byte. That amplification is
//! inherent to the page geometry, not a buffer allocation cost.
//!
//! Deviations from C are in the [`crate::ftl`] module docs.

use core::cell::Cell;
use core::ffi::c_void;
use core::mem;
use core::sync::atomic::Ordering;
use std::io;

use crate::bits;
use crate::device::{
    device_address, device_request, DeviceDirection, Request, DEVICE_DEFAULT_REQUEST, PADDR_EMPTY,
};
use crate::ftl::journal;
use crate::ftl::page_map;
use crate::ftl::page_read;
use crate::ftl::{PageFtl, PageFtlLock};
use crate::{pr_debug, pr_err};

std::thread_local! {
    /// One page sized buffer per worker, reused by partial writes.
    static WORKER_PAGE_BUFFER: Cell<Option<Vec<u8>>> = const { Cell::new(None) };
}

/// Take this worker's page buffer, or a fresh zeroed one when there is none of
/// `page_size` bytes.
fn take_page_buffer(page_size: usize) -> Vec<u8> {
    WORKER_PAGE_BUFFER.with(|cell| match cell.take() {
        Some(buffer) if buffer.len() == page_size => buffer,
        _ => vec![0u8; page_size],
    })
}

/// Return a page buffer to this worker for the next partial write.
fn return_page_buffer(buffer: Vec<u8>) {
    WORKER_PAGE_BUFFER.with(|cell| cell.set(Some(buffer)));
}

/// C's `page_ftl_write_end_rq`: return the page buffer, when this write owned
/// one, to the worker for reuse, and release the request that carried it.
///
/// # Safety
/// `request` is a live request produced by [`write_page`], not used afterwards.
/// Its `data` points at a `data_len` byte page buffer, a forgotten `Vec` the
/// callback returns to the worker when `rq_private` is not null, and the
/// caller's own buffer, which it must not touch, when `rq_private` is null.
unsafe extern "C" fn write_end_rq(request: *mut device_request) {
    // C's `free(request->data)` (`ftl/page/page-write.c:61`). A page buffer
    // came from the worker, so its length equals its capacity and it goes back
    // for reuse. A whole-page write left `rq_private` null, so `data` is the
    // caller's buffer, which must not be freed here.
    if !(*request).rq_private.is_null() {
        let buffer = Vec::from_raw_parts(
            (*request).data as *mut u8,
            (*request).data_len,
            (*request).data_len,
        );
        return_page_buffer(buffer);
    }
    crate::device::ffi_device_free_request(request);
}

/// C's `page_ftl_invalidate`: drop the mapping of `lpn`, unlink it from its
/// segment and queue that segment for GC once it has no free page left.
///
/// The free page count deliberately does not move here. C only reloads
/// `nr_free_pages` (`ftl/page/page-write.c:44`), so the counter keeps its
/// meaning: a page written once is still "used", and an erase reclaims it, not
/// an invalidation.
fn invalidate(pgftl: &mut PageFtl, lpn: usize) {
    let paddr = device_address::from(pgftl.trans_map[lpn]);
    let segnum = paddr.block() as usize;
    let segment = &mut pgftl.segments[segnum];

    // C's `list_remove(segment->lpn_list, (void *)lpn)`, a no-op when the LPN
    // is not on the list.
    if let Some(index) = segment.lpn_list.iter().position(|&entry| entry == lpn) {
        segment.lpn_list.remove(index);
    }
    segment.nr_valid_pages.fetch_sub(1, Ordering::SeqCst);
    let nr_free_pages = segment.free_pages();

    pgftl.trans_map[lpn] = PADDR_EMPTY;

    if nr_free_pages == 0 && !bits::get_bit(&pgftl.gc_seg_bits, segnum as u64) {
        pgftl.gc_list.insert(0, segnum);
        bits::set_bit(&mut pgftl.gc_seg_bits, segnum as u64);
    }
}

/// C's `page_ftl_read_for_overwrite`: fill `buffer` with the page `lpn` is
/// currently mapped to.
///
/// NAND cannot be overwritten in place, so the write path reads the previous
/// page, splices the new bytes into it and writes the result to a fresh page.
///
/// # Errors
/// `ENOMEM` when the read request cannot be allocated, and `EFAULT` for any
/// read failure, the error code C reports.
fn read_for_overwrite(pgftl: &mut PageFtl, lpn: usize, buffer: &mut [u8]) -> io::Result<()> {
    let page_size = pgftl.dev().page_size();

    let mut read_rq = match Request::new() {
        Ok(request) => request,
        Err(_) => {
            pr_err!("crete read request failed");
            return Err(io::Error::from_raw_os_error(libc::ENOMEM));
        }
    };

    // C reads from the start of the page holding `lpn`, not from the sector the
    // caller wrote at (`ftl/page/page-write.c:95-98`).
    read_rq.flag = DeviceDirection::Read.into();
    read_rq.sector = lpn * page_size;
    read_rq.data_len = page_size;
    read_rq.data = buffer.as_mut_ptr() as *mut c_void;
    read_rq.end_rq = None;

    if page_read::read_page(pgftl, &mut read_rq).is_err() {
        pr_err!("previous buffer read failed");
        return Err(io::Error::from_raw_os_error(libc::EFAULT));
    }

    Ok(())
}

/// C's `page_ftl_write_update_metadata`: point `sector`'s logical page at
/// `paddr`, dropping and queueing the mapping it replaces.
fn update_metadata(pgftl: &mut PageFtl, paddr: device_address, sector: usize) {
    let lpn = pgftl.lpn(sector);
    if pgftl.trans_map[lpn] != PADDR_EMPTY {
        invalidate(pgftl, lpn);
        pr_debug!("invalidate address: {} => {}", lpn, pgftl.trans_map[lpn]);
    }

    pgftl.segments[paddr.block() as usize].lpn_list.push(lpn);

    // C discards `page_ftl_update_map`'s result here
    // (`ftl/page/page-write.c:133`), so an out of range mapping is not
    // reported and the write still counts as done.
    let _ = page_map::update_map(pgftl, sector, paddr.lpn);

    pr_debug!(
        "new address: {} => {} (seg: {})",
        lpn,
        pgftl.trans_map[lpn],
        paddr.block()
    );
}

/// Write `request.data_len` bytes at `request.sector`, C's `page_ftl_write`.
///
/// The bytes go into a freshly allocated physical page, zeroed for an unmapped
/// logical page and otherwise filled with the page that LPN currently maps to
/// before the new bytes are spliced in. The previous mapping is invalidated
/// afterwards, so an overwrite leaves the old page untouched on the device.
///
/// A whole-page request replaces every byte, so it skips the page buffer and
/// the read for overwrite and hands the caller's bytes to the device. A
/// partial request uses this worker's reusable page buffer, returned for reuse
/// by the completion callback. The device still programs the whole page, so a
/// partial write consumes physical page granularity bytes.
///
/// Returns the number of bytes written, `request.data_len`, not the page size.
///
/// # Errors
/// `EINVAL` for a logical page past the L2P table, or a write running past the
/// end of its page. `EFAULT` when no free page is left on the device, or the
/// read for overwrite fails. `ENOMEM` when the page request cannot be
/// allocated. A failed device write returns the device's negated error code.
/// The request is borrowed, not consumed.
///
/// # Panics
/// When the FTL has no backing device or the backend exposes no write
/// operation.
pub fn write_page(pgftl: &mut PageFtl, request: &mut device_request) -> io::Result<usize> {
    let page_size = pgftl.dev().page_size();
    let write_size = request.data_len;
    let sector = request.sector;
    let lpn = pgftl.lpn(sector);
    let offset = pgftl.page_offset(sector);

    // C checks `lpn > nr_entries` (`ftl/page/page-write.c:175-179`), letting
    // the slot one past the table through and reading `trans_map` out of
    // bounds. `update_map` already refuses that slot with `lpn >= map_size`
    // (`src/ftl/page_map.rs`), and this guard matches it. See `crate::ftl`.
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

    let Some(paddr) = page_map::get_free_page(pgftl) else {
        pr_err!("cannot allocate the valid page from device");
        return Err(io::Error::from_raw_os_error(libc::EFAULT));
    };

    if pgftl.journal.is_some() {
        if let Err(err) = journal::append_reserve(pgftl, paddr) {
            pr_err!("journal reserve failed");
            return Err(err);
        }
    }

    // A whole-page write replaces every byte, so it needs neither a page buffer
    // nor the read for overwrite: the device takes the caller's bytes and the
    // completion callback has nothing to return. A partial write still needs a
    // whole page buffer, because NAND cannot be written in place.
    let uses_page_buffer = !(offset == 0 && write_size == page_size && !request.data.is_null());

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
            // A reused page holds the previous write's bytes, and NAND reads
            // back zero for bytes a partial write does not cover.
            buffer.fill(0);
        }
    }

    // C's `memcpy(&buffer[offset], request->data, write_size)`
    // (`ftl/page/page-write.c:211`). Only the page buffer path copies: a
    // whole-page write hands `request->data` to the device.
    // SAFETY: the request contract ties `data` to `data_len` writable bytes for
    // the duration of this call.
    let src = match unsafe { request.buffer_mut() } {
        Some(src) => src,
        None => {
            if uses_page_buffer {
                return_page_buffer(buffer);
            }
            pr_err!("write data pointer is NULL");
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
    };

    // SAFETY: the allocator takes only a flag and returns an owned request or
    // null.
    let page_rq = unsafe { crate::device::ffi_device_alloc_request(DEVICE_DEFAULT_REQUEST) };
    if page_rq.is_null() {
        if uses_page_buffer {
            return_page_buffer(buffer);
        }
        pr_err!("memory allocation failed");
        return Err(io::Error::from_raw_os_error(libc::ENOMEM));
    }

    let buffer_ptr = if uses_page_buffer {
        buffer[offset..offset + write_size].copy_from_slice(src);
        let buffer_ptr = buffer.as_mut_ptr();
        mem::forget(buffer);
        buffer_ptr
    } else {
        src.as_mut_ptr()
    };

    // SAFETY: `page_rq` is a non-null request owned by this function.
    unsafe {
        (*page_rq).flag = DeviceDirection::Write.into();
        (*page_rq).data = buffer_ptr as *mut c_void;
        (*page_rq).paddr = paddr;
        // A null `rq_private` tells `write_end_rq` that `data` is the caller's
        // buffer, not a page buffer it owns.
        (*page_rq).rq_private = if uses_page_buffer {
            pgftl as *mut PageFtl as *mut c_void
        } else {
            core::ptr::null_mut()
        };
        (*page_rq).data_len = page_size;
        (*page_rq).end_rq = Some(write_end_rq);
    }

    let dev_ptr = pgftl.dev;
    // SAFETY: `dev_ptr` is the live backing device and `page_rq` is the owned
    // request built above.
    let ret = unsafe {
        let ops = (*dev_ptr).d_op;
        let write = (*ops).write.expect("device backend has no write operation");
        write(dev_ptr, page_rq)
    };
    if ret != page_size as isize {
        pr_err!("device write failed (ppn: {})", paddr);
        // A backend that fails does not run the completion callback, so a
        // page buffer and the request are still ours.
        // SAFETY: on this error path `page_rq` has not been handed to a
        // callback, and `buffer_ptr` is our forgotten page allocation when
        // `uses_page_buffer` is set.
        unsafe {
            if uses_page_buffer {
                let buffer = Vec::from_raw_parts(buffer_ptr, page_size, page_size);
                return_page_buffer(buffer);
            }
            crate::device::ffi_device_free_request(page_rq);
        }
        let errno = if ret < 0 { -ret as i32 } else { libc::EIO };
        return Err(io::Error::from_raw_os_error(errno));
    }

    if pgftl.journal.is_some() {
        if let Err(err) = journal::flush_device(pgftl) {
            journal::mark_broken(pgftl);
            pr_err!("device flush after program failed");
            return Err(err);
        }
        if let Err(err) = journal::append_commit(pgftl, lpn, paddr) {
            pr_err!("journal commit failed");
            return Err(err);
        }
    }

    update_metadata(pgftl, paddr, sector);

    Ok(write_size)
}

/// The C-ABI entry point for [`write_page`], the mirror of C's
/// `page_ftl_write`.
///
/// Frees the caller's request on the success path, as C's
/// `page_ftl_write_end_rq` does, and leaves it to the caller on every error
/// path.
///
/// # Safety
/// `pgftl` is `NULL` or a live page FTL with its `trans_map`, `segments` and
/// `dev` initialized, and `request` is `NULL` or a live request whose `data`
/// points at `data_len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn ffi_page_ftl_write(
    pgftl: *mut PageFtl,
    request: *mut device_request,
) -> isize {
    if pgftl.is_null() || request.is_null() {
        pr_err!("page FTL or request is NULL");
        return -(libc::EINVAL as isize);
    }

    // SAFETY: the null checks above keep `pgftl` live and the FFI contract
    // holds its mutex for this call.
    let mut lock = unsafe { PageFtlLock::acquire(pgftl) };
    match write_page(lock.get(), &mut *request) {
        Ok(len) => {
            crate::device::ffi_device_free_request(request);
            len as isize
        }
        Err(err) => -(err.raw_os_error().unwrap_or(libc::EIO) as isize),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::{device, device_operations, DEVICE_PAGE_SIZE};
    use crate::ftl::test_support::{self, Fixture};
    use core::ptr;

    /// Two segments of four pages each, over a real ramdisk.
    const NR_SEGMENTS: usize = 2;
    const PAGES_PER_SEGMENT: usize = 4;
    const TOTAL_PAGES: usize = NR_SEGMENTS * PAGES_PER_SEGMENT;

    /// The geometry this module's tests run on. The fixture itself lives in
    /// [`crate::ftl::test_support`], shared with the garbage collection tests.
    fn new_fixture() -> Fixture {
        Fixture::new(NR_SEGMENTS, PAGES_PER_SEGMENT)
    }

    #[test]
    fn completion_returns_the_page_buffer_to_the_worker() {
        WORKER_PAGE_BUFFER.with(|cell| cell.set(None));

        let mut buffer = vec![0x5au8; DEVICE_PAGE_SIZE];
        let page_ptr = buffer.as_ptr();
        let request = unsafe { crate::device::ffi_device_alloc_request(DEVICE_DEFAULT_REQUEST) };
        assert!(!request.is_null());
        // SAFETY: the fresh request is fields the test fills before the
        // callback consumes it, and `buffer` is its forgotten page buffer.
        unsafe {
            (*request).data = buffer.as_mut_ptr() as *mut c_void;
            (*request).data_len = DEVICE_PAGE_SIZE;
            (*request).rq_private = ptr::dangling_mut::<c_void>();
            mem::forget(buffer);
            write_end_rq(request);
        }

        let returned = take_page_buffer(DEVICE_PAGE_SIZE);
        assert_eq!(returned.as_ptr(), page_ptr);
        assert_eq!(returned[0], 0x5a);
    }

    #[test]
    fn reused_page_buffer_is_cleared_for_an_unmapped_lpn() {
        let mut f = new_fixture();

        // First partial write leaves its byte in the reused worker page.
        let mut first = [0xaau8; 4];
        assert_eq!(test_support::write_at(&mut f, 4, &mut first).unwrap(), 4);

        // A second unmapped partial write at another offset must not expose
        // that stale byte outside its own range.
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

        // Every device read fails from here, with the real write still in place,
        // so a partial write to this LPN fails with `EFAULT`. A whole-page write
        // replaces every byte, so it must not read at all.
        let saved = unsafe { (*f.dev).d_op };
        let failing = device_operations {
            open: unsafe { (*saved).open },
            write: unsafe { (*saved).write },
            read: Some(failing_read),
            erase: unsafe { (*saved).erase },
            close: unsafe { (*saved).close },
            flush: unsafe { (*saved).flush },
        };
        unsafe { (*f.dev).d_op = &failing };

        // Returning the page buffer would also abort here if the completion
        // callback released the caller's buffer.
        let mut second = vec![0xa5u8; DEVICE_PAGE_SIZE];
        second[DEVICE_PAGE_SIZE - 1] = 0x5a;
        assert_eq!(
            test_support::write_at(&mut f, 0, &mut second).unwrap(),
            DEVICE_PAGE_SIZE
        );

        unsafe { (*f.dev).d_op = saved };

        let mut page = vec![0u8; DEVICE_PAGE_SIZE];
        assert_eq!(
            test_support::read_at(&mut f, 0, &mut page).unwrap(),
            DEVICE_PAGE_SIZE
        );
        assert_eq!(page, second);

        // The old page was invalidated rather than rewritten, so segment 0 still
        // holds exactly one valid page.
        assert_eq!(f.valid(0), 1);
    }

    #[test]
    fn single_page_write_then_read_back() {
        let mut f = new_fixture();
        let data: Vec<u8> = (0..16u8).collect();

        let mut payload = data.clone();
        assert_eq!(test_support::write_at(&mut f, 0, &mut payload).unwrap(), 16);

        // The LPN maps to the first page of segment 0, which counted the page
        // valid and put the LPN on its list.
        assert_eq!(f.pgftl.trans_map[0], 0);
        assert_eq!(f.pgftl.alloc_segnum, 0);
        assert_eq!(f.free(0), PAGES_PER_SEGMENT as i32 - 1);
        assert_eq!(f.valid(0), 1);
        assert_eq!(f.lpn_list_len(0), 1);
        assert_eq!(f.use_bits_word(0), 1);
        assert_eq!(f.gc_list_len(), 0);

        // The whole page reached the device: the payload at offset 0 and zeros
        // after it, which is the zeroed scratch buffer of a fresh LPN.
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

        // A position dependent pattern: a mis-computed read offset or a short
        // read would show up as a mismatched byte.
        let first: Vec<u8> = (0..16u8).map(|i| 0x10 + i).collect();
        let mut payload = first.clone();
        assert_eq!(
            test_support::write_at(&mut f, 100, &mut payload).unwrap(),
            16
        );
        assert_eq!(f.pgftl.trans_map[0], 0);

        // Overwriting four bytes in the middle of the page must keep the rest
        // of the previous page, so the write path reads it first.
        let second = [0x11u8, 0x22, 0x33, 0x44];
        let mut payload = second;
        assert_eq!(
            test_support::write_at(&mut f, 102, &mut payload).unwrap(),
            4
        );

        // The LPN moved to a new page, the old one was invalidated, and its
        // segment still has free pages, so nothing is queued for GC.
        let new_ppn = device_address::from_segment_page(0, 1).lpn;
        assert_eq!(f.pgftl.trans_map[0], new_ppn);
        assert_eq!(f.valid(0), 1);
        assert_eq!(f.free(0), PAGES_PER_SEGMENT as i32 - 2);
        assert_eq!(f.lpn_list_len(0), 1);
        assert_eq!(f.gc_list_len(), 0);
        assert!(!f.gc_bit(0));

        // Out of place update: the bytes around the splice survived at their
        // own offsets, and the page the LPN used to point at is unchanged.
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

        // Segment 0 has no free page left, and a write never queues a segment:
        // only an invalidation does that.
        assert_eq!(f.free(0), 0);
        assert_eq!(f.valid(0), PAGES_PER_SEGMENT as i32);
        assert_eq!(f.use_bits_word(0), 0b1111);
        assert_eq!(f.gc_list_len(), 0);

        // Overwriting a page of the full segment invalidates it, and the
        // invalidation queues the segment once (`page-write.c:48-50`).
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

        // A second invalidation in the same segment does not queue it twice.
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

        // No free page is left, so the write fails before it touches the map.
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

        // A write that runs past the end of its page.
        let mut tail = [0u8; 8];
        let err = test_support::write_at(&mut f, DEVICE_PAGE_SIZE - 4, &mut tail).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));

        // The last valid slot is `entries - 1`, so `entries` and anything past
        // it are rejected. C's `lpn > nr_entries` check (`page-write.c:175-179`)
        // lets the first of the two through, and the out of range `trans_map`
        // read that follows is what this guard prevents.
        let mut data = [0u8; 8];
        for lpn in [entries, entries + 1] {
            let err =
                test_support::write_at(&mut f, lpn * DEVICE_PAGE_SIZE, &mut data).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
        }

        // Neither rejection allocated a page or touched the table, so the guard
        // runs before the free page lookup.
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

        let mut request = Request::new().expect("allocate a request");
        request.flag = DeviceDirection::Write.into();
        request.sector = 0;
        request.data_len = 8;
        request.data = ptr::null_mut();
        request.end_rq = None;

        let err = write_page(&mut f.pgftl, &mut request).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));

        // The guard sits where C splices, so the free page was already taken
        // and stays taken. The map and the segment's LPN list are untouched.
        assert_eq!(f.pgftl.trans_map[0], PADDR_EMPTY);
        assert_eq!(f.free(0), PAGES_PER_SEGMENT as i32 - 1);
        assert_eq!(f.valid(0), 1);
        assert_eq!(f.lpn_list_len(0), 0);
        assert_eq!(f.gc_list_len(), 0);
    }

    #[test]
    fn failed_device_write_keeps_the_page_unmapped() {
        let mut f = new_fixture();

        // Program device page 0 behind the FTL's back. The ramdisk refuses to
        // write a page twice, so the FTL's first allocation fails on the
        // device.
        let mut page = vec![0x5au8; DEVICE_PAGE_SIZE];
        test_support::write_physical_page(&mut f, 0, &mut page);

        let mut data = [0u8; 8];
        let err = test_support::write_at(&mut f, 0, &mut data).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));

        // The mapping is untouched. The page the allocator handed out stays
        // taken, which is what C does when the device write fails
        // (`page-write.c:220-225`).
        assert_eq!(f.pgftl.trans_map[0], PADDR_EMPTY);
        assert_eq!(f.free(0), PAGES_PER_SEGMENT as i32 - 1);
        assert_eq!(f.valid(0), 1);
        assert_eq!(f.lpn_list_len(0), 0);
    }

    #[test]
    fn failed_whole_page_write_leaves_the_caller_buffer_alone() {
        let mut f = new_fixture();

        // Program device page 0 behind the FTL's back, so the whole-page write
        // the allocator hands that page fails on the device.
        let mut page = vec![0x5au8; DEVICE_PAGE_SIZE];
        test_support::write_physical_page(&mut f, 0, &mut page);

        let mut data = vec![0x11u8; DEVICE_PAGE_SIZE];
        let err = test_support::write_at(&mut f, 0, &mut data).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));

        // No page buffer existed to free, and the caller's buffer is still the
        // caller's, which a second free would have aborted.
        assert!(data.iter().all(|byte| *byte == 0x11));
        assert_eq!(f.pgftl.trans_map[0], PADDR_EMPTY);
    }

    /// Reports one byte less than the page the FTL asked for and never runs the
    /// completion callback.
    unsafe extern "C" fn short_write(_dev: *mut device, request: *mut device_request) -> isize {
        (*request).data_len as isize - 1
    }

    static SHORT_WRITE_OPS: device_operations = device_operations {
        open: None,
        write: Some(short_write),
        read: None,
        erase: None,
        close: None,
        flush: None,
    };

    /// Fails every device read with `EIO`.
    unsafe extern "C" fn failing_read(_dev: *mut device, _request: *mut device_request) -> isize {
        -(libc::EIO as isize)
    }

    static FAILING_READ_OPS: device_operations = device_operations {
        open: None,
        write: None,
        read: Some(failing_read),
        erase: None,
        close: None,
        flush: None,
    };

    #[test]
    fn failed_read_for_overwrite_returns_efault() {
        let mut f = new_fixture();

        let mut first = vec![0xaau8; 8];
        assert_eq!(test_support::write_at(&mut f, 0, &mut first).unwrap(), 8);

        // An overwrite reads the previous page first. Make that read fail: C
        // collapses it to -EFAULT (`page-write.c:99-103`).
        let saved = unsafe { (*f.dev).d_op };
        unsafe { (*f.dev).d_op = &FAILING_READ_OPS };

        let mut second = vec![0x11u8, 0x22, 0x33, 0x44];
        let err = test_support::write_at(&mut f, 0, &mut second).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EFAULT));

        unsafe { (*f.dev).d_op = saved };

        // The LPN still points at the first page. The page the allocator took
        // is gone, which is what C does when the read for overwrite fails.
        assert_eq!(f.pgftl.trans_map[0], 0);
        assert_eq!(f.free(0), PAGES_PER_SEGMENT as i32 - 2);
        assert_eq!(f.valid(0), 2);
        assert_eq!(f.lpn_list_len(0), 1);
        assert_eq!(f.gc_list_len(), 0);
    }

    #[test]
    fn short_device_write_is_reported_as_io_error() {
        let mut f = new_fixture();
        let saved = unsafe { (*f.dev).d_op };
        unsafe { (*f.dev).d_op = &SHORT_WRITE_OPS };

        let mut data = [0u8; 8];
        let err = test_support::write_at(&mut f, 0, &mut data).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));

        unsafe { (*f.dev).d_op = saved };
        assert_eq!(f.pgftl.trans_map[0], PADDR_EMPTY);
    }

    #[test]
    fn ffi_write_matches_c_contract() {
        unsafe {
            let mut f = new_fixture();

            assert_eq!(
                ffi_page_ftl_write(ptr::null_mut(), ptr::null_mut()),
                -(libc::EINVAL as isize)
            );
            assert_eq!(
                ffi_page_ftl_write(f.pgftl.as_mut() as *mut PageFtl, ptr::null_mut()),
                -(libc::EINVAL as isize)
            );

            // A successful write frees the caller's request, like C's
            // `page_ftl_write_end_rq` (`page-write.c:59-63`).
            let mut payload: Vec<u8> = (0..8u8).map(|i| 0x30 + i).collect();
            let request = crate::device::ffi_device_alloc_request(DEVICE_DEFAULT_REQUEST);
            assert!(!request.is_null());
            (*request).flag = DeviceDirection::Write.into();
            (*request).sector = 0;
            (*request).data_len = payload.len();
            (*request).data = payload.as_mut_ptr() as *mut c_void;
            assert_eq!(ffi_page_ftl_write(f.pgftl.as_mut(), request), 8);
            assert_eq!(f.pgftl.trans_map[0], 0);
            // `request` was freed by `ffi_page_ftl_write`, so it is not
            // touched.

            // The bytes the splice copied are where the caller put them.
            let mut read_back = vec![0u8; payload.len()];
            assert_eq!(
                test_support::read_at(&mut f, 0, &mut read_back).unwrap(),
                payload.len()
            );
            assert_eq!(read_back, payload);

            // An error path leaves the request to the caller, also like C.
            let request = crate::device::ffi_device_alloc_request(DEVICE_DEFAULT_REQUEST);
            (*request).flag = DeviceDirection::Write.into();
            (*request).sector = DEVICE_PAGE_SIZE - 4;
            (*request).data_len = 8;
            (*request).data = payload.as_mut_ptr() as *mut c_void;
            assert_eq!(
                ffi_page_ftl_write(f.pgftl.as_mut(), request),
                -(libc::EINVAL as isize)
            );
            crate::device::ffi_device_free_request(request);

            // Free page exhaustion crosses the ABI as `-EFAULT`.
            for lpn in 1..TOTAL_PAGES {
                let mut chunk = [0u8; 8];
                let request = crate::device::ffi_device_alloc_request(DEVICE_DEFAULT_REQUEST);
                (*request).flag = DeviceDirection::Write.into();
                (*request).sector = lpn * DEVICE_PAGE_SIZE;
                (*request).data_len = chunk.len();
                (*request).data = chunk.as_mut_ptr() as *mut c_void;
                assert_eq!(ffi_page_ftl_write(f.pgftl.as_mut(), request), 8);
            }
            let request = crate::device::ffi_device_alloc_request(DEVICE_DEFAULT_REQUEST);
            (*request).flag = DeviceDirection::Write.into();
            (*request).sector = 0;
            (*request).data_len = 8;
            (*request).data = payload.as_mut_ptr() as *mut c_void;
            assert_eq!(
                ffi_page_ftl_write(f.pgftl.as_mut(), request),
                -(libc::EFAULT as isize)
            );
            crate::device::ffi_device_free_request(request);
        }
    }
}
