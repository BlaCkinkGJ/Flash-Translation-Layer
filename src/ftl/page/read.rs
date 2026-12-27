//! Page FTL read path.
//!
//! [`read_page`] resolves the logical page and in-page offset, looks the
//! physical address up in the L2P table, serves an unmapped page with zeros and
//! rejects a read running past the page. A clean cached page is served without
//! a device read. A miss reads the whole page through the safe device layer
//! into the cache page buffer when `fill_cache` is true, or into the caller's
//! buffer or a per-worker scratch page when it is not.

use core::cell::Cell;
use std::io;

use crate::device::{device_address, PADDR_EMPTY};
use crate::ftl::page::{PageFtl, PageRequest};
use crate::{pr_err, pr_warn};

std::thread_local! {
    /// One page sized scratch buffer per worker for partial reads that do not
    /// fill the cache.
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

/// Read `request.data_len` bytes at `request.sector`.
///
/// An unmapped logical page is zero filled and never cached. A matched cache
/// entry serves the requested subrange without a device read. A miss reads the
/// whole page. When `fill_cache` is true and the cache is enabled, the device
/// read fills a cache page buffer that is committed only on success. The
/// overwrite preparation and GC copy pass false so a page about to lose its
/// mapping does not allocate a cache entry. An uncached whole-page miss lets
/// the backend fill the caller's buffer directly, and an uncached partial miss
/// reuses a per-worker scratch page.
///
/// # Errors
/// Returns `EINVAL` when the logical page is past the L2P table or the read
/// runs past the end of its page. A failed device read returns its negated
/// error code.
///
/// # Panics
/// When the FTL has no backing device.
pub fn read_page(
    pgftl: &PageFtl,
    request: &mut PageRequest,
    fill_cache: bool,
) -> io::Result<usize> {
    let page_size = pgftl.dev().page_size();
    let lpn = pgftl.lpn(request.sector());
    let offset = pgftl.page_offset(request.sector());

    let map_entries = pgftl.map_entries();
    if lpn >= map_entries {
        pr_err!("invalid lpn detected (lpn: {}, max: {})", lpn, map_entries);
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }

    let paddr_word = pgftl.trans_map[lpn];
    let paddr = device_address::from(paddr_word);
    if paddr.lpn == PADDR_EMPTY {
        pr_warn!("cannot find the mapping information (lpn: {})", lpn);
        let len = request.data_len();
        if let Some(buf) = request.data_mut() {
            buf.fill(0);
        }
        return Ok(len);
    }

    let data_len = request.data_len();
    if data_len > page_size - offset {
        pr_err!(
            "overflow the read data (offset: {}, length: {})",
            offset,
            data_len
        );
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }

    if let Some(page) = pgftl.cache.borrow_mut().get(lpn, paddr_word) {
        write_subrange(request, page, offset, data_len);
        return Ok(data_len);
    }

    if fill_cache {
        let mut cache = pgftl.cache.borrow_mut();
        if let Some(mut fill) = cache.begin_fill(lpn, paddr_word) {
            pgftl
                .dev()
                .read_page(paddr, fill.buffer())
                .inspect_err(|_| pr_err!("device read failed (ppn: {})", paddr))?;
            write_subrange(request, fill.buffer(), offset, data_len);
            fill.commit();
            return Ok(data_len);
        };
    }

    if offset == 0 && data_len == page_size && request.has_data() {
        let buffer = request.data_mut().expect("whole page has a payload");
        pgftl
            .dev()
            .read_page(paddr, buffer)
            .inspect_err(|_| pr_err!("device read failed (ppn: {})", paddr))?;
        return Ok(data_len);
    }

    let mut page_buffer = take_page_buffer(page_size);
    if let Err(err) = pgftl.dev().read_page(paddr, &mut page_buffer) {
        return_page_buffer(page_buffer);
        pr_err!("device read failed (ppn: {})", paddr);
        return Err(err);
    }
    write_subrange(request, &page_buffer, offset, data_len);
    return_page_buffer(page_buffer);
    Ok(data_len)
}

/// Copy the requested subrange of `page` into the request payload.
fn write_subrange(request: &mut PageRequest, page: &[u8], offset: usize, data_len: usize) {
    if let Some(dst) = request.data_mut().filter(|_| data_len > 0) {
        dst.copy_from_slice(&page[offset..offset + data_len]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::ramdisk::Ramdisk;
    use crate::device::{
        Board, Device, DeviceBackend, DeviceDirection, Geometry, DEVICE_PAGE_SIZE,
    };
    use crate::ftl::page;
    use crate::ftl::page::cache::PageCache;
    use crate::ftl::page::test_support;
    use core::ffi::c_int;
    use core::sync::atomic::Ordering;
    use std::ffi::CStr;

    struct Fixture {
        pgftl: PageFtl,
    }

    impl Fixture {
        fn new() -> Self {
            let mut dev = Device::new(Ramdisk::new());
            dev.open(None, libc::O_CREAT | libc::O_RDWR)
                .expect("ramdisk open");
            let entries = dev.total_pages() + 1;
            let mut pgftl = PageFtl::new();
            pgftl.install_device(dev);
            pgftl.trans_map = vec![PADDR_EMPTY; entries];
            Fixture { pgftl }
        }
    }

    struct FailingRead;

    impl DeviceBackend for FailingRead {
        fn open(&mut self, board: &mut Board, _name: Option<&CStr>, _flags: c_int) -> c_int {
            board.set_geometry(Geometry {
                nr_bus: 1,
                nr_chips: 1,
                nr_blocks: 1,
                pages_per_block: 1,
                page_size: DEVICE_PAGE_SIZE,
            });
            0
        }

        fn write(&mut self, _board: &Board, _paddr: device_address, _data: &[u8]) -> isize {
            -(libc::EIO as isize)
        }

        fn read(&self, _board: &Board, _paddr: device_address, _data: &mut [u8]) -> isize {
            -(libc::EIO as isize)
        }

        fn erase(&mut self, _board: &mut Board, _paddr: device_address) -> c_int {
            -libc::EIO
        }

        fn close(&mut self, _board: &mut Board) -> c_int {
            0
        }
    }

    fn pattern_byte(lpn: usize, offset: usize) -> u8 {
        ((lpn as u32).wrapping_mul(31).wrapping_add(offset as u32) & 0xff) as u8
    }

    fn expected_byte(sector: usize) -> u8 {
        pattern_byte(sector / DEVICE_PAGE_SIZE, sector % DEVICE_PAGE_SIZE)
    }

    fn program(f: &mut Fixture, lpn: usize) {
        let ppn = 1024 + lpn as u32;
        let page: Vec<u8> = (0..DEVICE_PAGE_SIZE)
            .map(|offset| pattern_byte(lpn, offset))
            .collect();
        f.pgftl
            .dev_mut()
            .write_page(device_address::from(ppn), &page)
            .expect("program physical page");
        page::map::update_map(&mut f.pgftl, lpn * DEVICE_PAGE_SIZE, ppn).unwrap();
    }

    fn read_at(f: &mut Fixture, sector: usize, buf: &mut [u8]) -> io::Result<usize> {
        let mut request = PageRequest::new(DeviceDirection::Read, sector, buf);
        read_page(&f.pgftl, &mut request, true)
    }

    fn assert_pattern(buf: &[u8], sector: usize) {
        for (index, byte) in buf.iter().enumerate() {
            assert_eq!(
                *byte,
                expected_byte(sector + index),
                "byte {index} of a read at sector {sector}"
            );
        }
    }

    #[test]
    fn unmapped_read_returns_zeros() {
        let mut f = Fixture::new();
        let mut buf = vec![0xffu8; 32];
        let n = read_at(&mut f, 5, &mut buf).unwrap();
        assert_eq!(n, 32);
        assert!(buf.iter().all(|byte| *byte == 0));
    }

    #[test]
    fn read_returns_programmed_data() {
        let mut f = Fixture::new();
        program(&mut f, 0);

        let mut whole = vec![0u8; 64];
        let n = read_at(&mut f, 0, &mut whole).unwrap();
        assert_eq!(n, 64);
        assert_pattern(&whole, 0);

        program(&mut f, 1);
        let start = DEVICE_PAGE_SIZE + 100;
        let mut mid = vec![0u8; 8];
        let n = read_at(&mut f, start, &mut mid).unwrap();
        assert_eq!(n, 8);
        assert_pattern(&mid, start);
    }

    #[test]
    fn read_starts_mid_page_and_ends_at_boundary() {
        let mut f = Fixture::new();
        program(&mut f, 0);
        let start = DEVICE_PAGE_SIZE - 4;
        let mut tail = vec![0u8; 4];
        let n = read_at(&mut f, start, &mut tail).unwrap();
        assert_eq!(n, 4);
        assert_pattern(&tail, start);

        let mut whole = vec![0u8; DEVICE_PAGE_SIZE];
        let n = read_at(&mut f, 0, &mut whole).unwrap();
        assert_eq!(n, DEVICE_PAGE_SIZE);
        assert_pattern(&whole, 0);
    }

    #[test]
    fn read_past_the_page_is_rejected() {
        let mut f = Fixture::new();
        program(&mut f, 0);
        let mut buf = vec![0u8; 8];
        let err = read_at(&mut f, DEVICE_PAGE_SIZE - 4, &mut buf).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
    }

    #[test]
    fn read_past_the_l2p_table_is_rejected() {
        let mut f = Fixture::new();
        let entries = f.pgftl.map_entries();
        assert!(entries > 1, "the fixture needs at least one table slot");
        let mut buf = vec![0u8; 8];
        for lpn in [entries, entries + 1] {
            let err = read_at(&mut f, lpn * DEVICE_PAGE_SIZE, &mut buf).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
        }
        let n = read_at(&mut f, (entries - 1) * DEVICE_PAGE_SIZE, &mut buf).unwrap();
        assert_eq!(n, 8);
        assert!(buf.iter().all(|byte| *byte == 0));
    }

    #[test]
    fn device_read_failure_returns_the_backend_error() {
        let mut dev = Device::new(FailingRead);
        dev.open(None, libc::O_CREAT | libc::O_RDWR)
            .expect("failing backend open");
        let mut pgftl = PageFtl::new();
        pgftl.install_device(dev);
        pgftl.trans_map = vec![7u32];

        let mut buf = vec![0u8; 16];
        let mut request = PageRequest::new(DeviceDirection::Read, 0, &mut buf);
        let err = read_page(&pgftl, &mut request, true).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));

        let mut whole = vec![0u8; DEVICE_PAGE_SIZE];
        let mut request = PageRequest::new(DeviceDirection::Read, 0, &mut whole);
        let err = read_page(&pgftl, &mut request, true).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
        assert!(whole.iter().all(|byte| *byte == 0));
    }

    #[test]
    fn read_miss_fills_cache_and_hit_skips_the_device() {
        let mut f = test_support::Fixture::new(1, 4);
        *f.pgftl.cache.borrow_mut() = PageCache::new(4, DEVICE_PAGE_SIZE);
        let mut page = vec![0x5au8; DEVICE_PAGE_SIZE];
        test_support::write_physical_page(&mut f, 10, &mut page);
        page::map::update_map(&mut f.pgftl, 0, 10).unwrap();

        let mut first = vec![0u8; 64];
        test_support::read_at(&mut f, 0, &mut first).unwrap();
        assert!(first.iter().all(|byte| *byte == 0x5a));
        assert_eq!(f.pgftl.cache.borrow().len(), 1);

        f.faults.fail_read.store(true, Ordering::SeqCst);
        let mut second = vec![0u8; 64];
        test_support::read_at(&mut f, 100, &mut second).unwrap();
        assert!(second.iter().all(|byte| *byte == 0x5a));
        f.faults.fail_read.store(false, Ordering::SeqCst);
    }

    #[test]
    fn partial_read_miss_caches_the_whole_page() {
        let mut f = test_support::Fixture::new(1, 4);
        *f.pgftl.cache.borrow_mut() = PageCache::new(4, DEVICE_PAGE_SIZE);
        let mut page: Vec<u8> = (0..DEVICE_PAGE_SIZE).map(|i| (i % 251) as u8).collect();
        test_support::write_physical_page(&mut f, 10, &mut page);
        page::map::update_map(&mut f.pgftl, 0, 10).unwrap();

        let mut part = vec![0u8; 16];
        test_support::read_at(&mut f, 32, &mut part).unwrap();
        assert_eq!(part, page[32..48]);
        assert_eq!(f.pgftl.cache.borrow().len(), 1);

        f.faults.fail_read.store(true, Ordering::SeqCst);
        let mut other = vec![0u8; 16];
        test_support::read_at(&mut f, 4000, &mut other).unwrap();
        assert_eq!(other, page[4000..4016]);
        f.faults.fail_read.store(false, Ordering::SeqCst);
    }

    #[test]
    fn unmapped_reads_and_uncached_misses_do_not_fill_the_cache() {
        let mut f = test_support::Fixture::new(1, 4);
        *f.pgftl.cache.borrow_mut() = PageCache::new(4, DEVICE_PAGE_SIZE);
        let mut buf = vec![0xffu8; 16];
        test_support::read_at(&mut f, 0, &mut buf).unwrap();
        assert!(buf.iter().all(|byte| *byte == 0));
        assert!(f.pgftl.cache.borrow().is_empty());

        let mut page = vec![0x33u8; DEVICE_PAGE_SIZE];
        test_support::write_physical_page(&mut f, 10, &mut page);
        page::map::update_map(&mut f.pgftl, 0, 10).unwrap();
        let mut request = PageRequest::new(DeviceDirection::Read, 0, &mut buf[..8]);
        read_page(&f.pgftl, &mut request, false).unwrap();
        assert!(f.pgftl.cache.borrow().is_empty());
    }

    #[test]
    fn cached_page_still_rejects_an_overflowing_read() {
        let mut f = test_support::Fixture::new(1, 4);
        *f.pgftl.cache.borrow_mut() = PageCache::new(4, DEVICE_PAGE_SIZE);
        let mut page = vec![0x44u8; DEVICE_PAGE_SIZE];
        test_support::write_physical_page(&mut f, 10, &mut page);
        page::map::update_map(&mut f.pgftl, 0, 10).unwrap();
        let mut whole = vec![0u8; DEVICE_PAGE_SIZE];
        test_support::read_at(&mut f, 0, &mut whole).unwrap();

        let mut tail = vec![0u8; 8];
        let err = test_support::read_at(&mut f, DEVICE_PAGE_SIZE - 4, &mut tail).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
        assert_eq!(f.pgftl.cache.borrow().len(), 1);
    }

    #[test]
    fn update_map_leaves_the_cached_entry_until_the_paddr_mismatch() {
        let mut f = test_support::Fixture::new(1, 4);
        *f.pgftl.cache.borrow_mut() = PageCache::new(4, DEVICE_PAGE_SIZE);
        let mut page = vec![0x66u8; DEVICE_PAGE_SIZE];
        test_support::write_physical_page(&mut f, 10, &mut page);
        page::map::update_map(&mut f.pgftl, 0, 10).unwrap();
        let mut whole = vec![0u8; DEVICE_PAGE_SIZE];
        test_support::read_at(&mut f, 0, &mut whole).unwrap();
        assert_eq!(f.pgftl.cache.borrow().len(), 1);

        page::map::update_map(&mut f.pgftl, 0, 11).unwrap();
        assert_eq!(f.pgftl.cache.borrow().len(), 1);

        let mut buf = vec![0u8; 8];
        let err = f
            .with_failing_read(|f| test_support::read_at(f, 0, &mut buf))
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
        assert!(f.pgftl.cache.borrow().is_empty());
    }

    #[test]
    fn partial_miss_reads_directly_into_the_cache_buffer() {
        let mut f = test_support::Fixture::new(1, 4);
        *f.pgftl.cache.borrow_mut() = PageCache::new(4, DEVICE_PAGE_SIZE);
        let mut page = vec![0x5au8; DEVICE_PAGE_SIZE];
        test_support::write_physical_page(&mut f, 10, &mut page);
        page::map::update_map(&mut f.pgftl, 0, 10).unwrap();

        let mut part = vec![0u8; 16];
        test_support::read_at(&mut f, 32, &mut part).unwrap();
        assert!(part.iter().all(|byte| *byte == 0x5a));
        let cached = f.pgftl.cache.borrow().buffer_ptr(0).expect("cached page");
        assert_eq!(
            f.faults.last_read_ptr.load(Ordering::SeqCst),
            cached as usize,
            "the device read fills the committed cache buffer"
        );
    }

    #[test]
    fn partial_miss_after_eviction_reuses_the_evicted_buffer() {
        let mut f = test_support::Fixture::new(1, 4);
        *f.pgftl.cache.borrow_mut() = PageCache::new(1, DEVICE_PAGE_SIZE);
        let mut first_page = vec![0x11u8; DEVICE_PAGE_SIZE];
        test_support::write_physical_page(&mut f, 10, &mut first_page);
        page::map::update_map(&mut f.pgftl, 0, 10).unwrap();
        let mut second_page = vec![0x22u8; DEVICE_PAGE_SIZE];
        test_support::write_physical_page(&mut f, 11, &mut second_page);
        page::map::update_map(&mut f.pgftl, DEVICE_PAGE_SIZE, 11).unwrap();

        let mut part = vec![0u8; 8];
        test_support::read_at(&mut f, 16, &mut part).unwrap();
        let first_ptr = f.pgftl.cache.borrow().buffer_ptr(0).expect("cached page");
        let mut other = vec![0u8; 8];
        test_support::read_at(&mut f, DEVICE_PAGE_SIZE + 16, &mut other).unwrap();
        let second_ptr = f.pgftl.cache.borrow().buffer_ptr(1).expect("cached page");
        assert_eq!(first_ptr, second_ptr);
        assert_eq!(part, vec![0x11u8; 8]);
        assert_eq!(other, vec![0x22u8; 8]);
    }

    #[test]
    fn partial_read_without_caching_reuses_a_worker_buffer() {
        let mut f = test_support::Fixture::new(1, 4);
        let mut page = vec![0x33u8; DEVICE_PAGE_SIZE];
        test_support::write_physical_page(&mut f, 10, &mut page);
        page::map::update_map(&mut f.pgftl, 0, 10).unwrap();

        let mut first = vec![0u8; 8];
        let mut request = PageRequest::new(DeviceDirection::Read, 16, &mut first);
        read_page(&f.pgftl, &mut request, false).unwrap();
        let first_ptr = f.faults.last_read_ptr.load(Ordering::SeqCst);
        let mut second = vec![0u8; 8];
        let mut request = PageRequest::new(DeviceDirection::Read, 64, &mut second);
        read_page(&f.pgftl, &mut request, false).unwrap();
        let second_ptr = f.faults.last_read_ptr.load(Ordering::SeqCst);
        assert_eq!(first_ptr, second_ptr);
        assert_eq!(first, vec![0x33u8; 8]);
        assert_eq!(second, vec![0x33u8; 8]);
    }

    #[test]
    fn failed_read_miss_leaves_no_cache_entry() {
        let mut f = test_support::Fixture::new(1, 4);
        *f.pgftl.cache.borrow_mut() = PageCache::new(4, DEVICE_PAGE_SIZE);
        let mut page = vec![0x44u8; DEVICE_PAGE_SIZE];
        test_support::write_physical_page(&mut f, 10, &mut page);
        page::map::update_map(&mut f.pgftl, 0, 10).unwrap();

        let mut part = vec![0u8; 8];
        let err = f
            .with_failing_read(|f| test_support::read_at(f, 0, &mut part))
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
        assert!(f.pgftl.cache.borrow().is_empty());
    }

    #[test]
    fn uncached_hit_is_still_served_from_cache() {
        let mut f = test_support::Fixture::new(1, 4);
        *f.pgftl.cache.borrow_mut() = PageCache::new(4, DEVICE_PAGE_SIZE);
        let mut page = vec![0x77u8; DEVICE_PAGE_SIZE];
        test_support::write_physical_page(&mut f, 10, &mut page);
        page::map::update_map(&mut f.pgftl, 0, 10).unwrap();
        let mut whole = vec![0u8; DEVICE_PAGE_SIZE];
        test_support::read_at(&mut f, 0, &mut whole).unwrap();
        assert_eq!(f.pgftl.cache.borrow().len(), 1);

        f.faults.fail_read.store(true, Ordering::SeqCst);
        let mut part = vec![0u8; 8];
        let mut request = PageRequest::new(DeviceDirection::Read, 16, &mut part);
        read_page(&f.pgftl, &mut request, false).unwrap();
        assert!(part.iter().all(|byte| *byte == 0x77));
        f.faults.fail_read.store(false, Ordering::SeqCst);
    }
}
