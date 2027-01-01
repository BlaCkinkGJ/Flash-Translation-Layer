//! Shared ramdisk fixture for the page FTL test modules.
//!
//! [`TestBackend`] wraps a real [`Ramdisk`] and exposes injected failures
//! through [`TestFaults`]. The fixture narrows the board geometry so a handful
//! of writes fills a segment while the allocated backing store stays large
//! enough for every narrowed address.

use core::ffi::c_int;
use core::sync::atomic::{AtomicBool, Ordering};
use std::ffi::CStr;
use std::io;
use std::sync::{Arc, Mutex};

use crate::bits;
use crate::device::ramdisk::Ramdisk;
use crate::device::{
    device_address, Board, Device, DeviceBackend, DeviceDirection, Geometry, DEVICE_PAGE_SIZE,
    PADDR_EMPTY,
};
use crate::ftl::page;
use crate::ftl::page::{segment_of_lpn, LpnReverseIndex, PageFtl, PageFtlSegment, PageRequest};

/// `u64` words reserved for one segment's `use_bits` bitmap. Large enough for
/// any geometry a test uses.
const WORDS_PER_SEGMENT: usize = 64;

/// Failure switches read by [`TestBackend`].
#[derive(Debug, Default)]
pub struct TestFaults {
    /// Fail every read with `EIO`.
    pub fail_read: AtomicBool,
    /// Fail every erase with `EIO`.
    pub fail_erase: AtomicBool,
    /// Fail every open with `EIO`.
    pub fail_open: AtomicBool,
    /// Fail every flush with `EIO`.
    pub fail_flush: AtomicBool,
    /// Report a short write.
    pub short_write: AtomicBool,
    /// Keep the board geometry installed before open.
    pub keep_geometry: AtomicBool,
    /// Payload addresses observed by backend writes, oldest first.
    pub write_data_ptrs: Mutex<Vec<usize>>,
    /// Payload addresses observed by backend reads, oldest first.
    pub read_data_ptrs: Mutex<Vec<usize>>,
}

impl TestFaults {
    #[must_use]
    fn enabled(flag: &AtomicBool) -> bool {
        flag.load(Ordering::SeqCst)
    }
}

/// Test backend wrapping the ramdisk with configurable failures.
pub struct TestBackend {
    inner: Ramdisk,
    faults: Arc<TestFaults>,
}

impl TestBackend {
    /// Wrap a fresh ramdisk.
    #[must_use]
    pub fn new(faults: Arc<TestFaults>) -> Self {
        Self {
            inner: Ramdisk::new(),
            faults,
        }
    }
}

impl DeviceBackend for TestBackend {
    fn open(&mut self, board: &mut Board, name: Option<&CStr>, flags: c_int) -> c_int {
        if TestFaults::enabled(&self.faults.fail_open) {
            return -libc::EIO;
        }
        if TestFaults::enabled(&self.faults.keep_geometry) {
            return 0;
        }
        self.inner.open(board, name, flags)
    }

    fn write(&mut self, board: &Board, paddr: device_address, data: &[u8]) -> isize {
        self.faults
            .write_data_ptrs
            .lock()
            .expect("write pointer log lock")
            .push(data.as_ptr() as usize);
        if TestFaults::enabled(&self.faults.short_write) {
            return board.page_size() as isize - 1;
        }
        self.inner.write(board, paddr, data)
    }

    fn read(&self, board: &Board, paddr: device_address, data: &mut [u8]) -> isize {
        self.faults
            .read_data_ptrs
            .lock()
            .expect("read pointer log lock")
            .push(data.as_ptr() as usize);
        if TestFaults::enabled(&self.faults.fail_read) {
            return -(libc::EIO as isize);
        }
        self.inner.read(board, paddr, data)
    }

    fn erase(&mut self, board: &mut Board, paddr: device_address) -> c_int {
        if TestFaults::enabled(&self.faults.fail_erase) {
            return -libc::EIO;
        }
        self.inner.erase(board, paddr)
    }

    fn close(&mut self, board: &mut Board) -> c_int {
        self.inner.close(board)
    }

    fn flush(&mut self, board: &Board) -> c_int {
        if TestFaults::enabled(&self.faults.fail_flush) {
            return -libc::EIO;
        }
        self.inner.flush(board)
    }
}

/// Narrowed geometry used by both fixtures.
fn narrow_geometry(nr_segments: usize, pages_per_segment: usize) -> Geometry {
    Geometry {
        nr_bus: 1,
        nr_chips: 1,
        nr_blocks: nr_segments,
        pages_per_block: pages_per_segment,
        page_size: DEVICE_PAGE_SIZE,
    }
}

/// Fill `lpn_reverse_index` for a hand-built FTL whose `trans_map` is already
/// set.
pub fn init_lpn_reverse_index(pgftl: &mut PageFtl) {
    pgftl.lpn_reverse_index =
        LpnReverseIndex::try_new(pgftl.trans_map.len()).expect("allocate the reverse index");
}

/// Assert `lpn_list`, `nr_valid_pages`, `trans_map` and `lpn_reverse_index`
/// agree.
///
/// # Panics
/// When a mapped LPN has no matching reverse index entry, an unmapped LPN
/// keeps a stale entry, or the valid counts disagree with the lists.
pub fn assert_lpn_reverse_index_consistent(pgftl: &PageFtl) {
    assert_eq!(
        pgftl.lpn_reverse_index.len(),
        pgftl.trans_map.len(),
        "reverse index size"
    );
    let mapped = pgftl
        .trans_map
        .iter()
        .filter(|&&paddr| paddr != PADDR_EMPTY)
        .count();
    pgftl
        .trans_map
        .iter()
        .enumerate()
        .for_each(|(lpn, &paddr)| {
            if paddr == PADDR_EMPTY {
                assert!(
                    pgftl.lpn_reverse_index.locate(lpn).is_none(),
                    "unmapped lpn {lpn} has a reverse index entry"
                );
                return;
            }
            let segnum = segment_of_lpn(&pgftl.trans_map, lpn)
                .unwrap_or_else(|| panic!("mapped lpn {lpn} has no segment"));
            let entry = pgftl
                .lpn_reverse_index
                .locate(lpn)
                .unwrap_or_else(|| panic!("mapped lpn {lpn} has no reverse index entry"));
            let lpn_list_index = usize::from(entry.lpn_list_index);
            assert_eq!(
                pgftl.segments[segnum].lpn_list.get(lpn_list_index),
                Some(&lpn),
                "lpn {lpn} index {lpn_list_index} in segment {segnum}"
            );
        });
    let listed: usize = pgftl
        .segments
        .iter()
        .enumerate()
        .map(|(segnum, segment)| {
            let valid = segment.nr_valid_pages as usize;
            assert_eq!(
                segment.lpn_list.len(),
                valid,
                "segment {segnum} valid count"
            );
            segment
                .lpn_list
                .iter()
                .enumerate()
                .for_each(|(lpn_list_index, &lpn)| {
                    assert_ne!(pgftl.trans_map[lpn], PADDR_EMPTY, "listed lpn {lpn}");
                    let entry = pgftl
                        .lpn_reverse_index
                        .locate(lpn)
                        .unwrap_or_else(|| panic!("listed lpn {lpn} has no reverse index entry"));
                    assert_eq!(
                        usize::from(entry.lpn_list_index),
                        lpn_list_index,
                        "listed lpn {lpn} index"
                    );
                    assert_eq!(
                        segment_of_lpn(&pgftl.trans_map, lpn),
                        Some(segnum),
                        "listed lpn {lpn} segment"
                    );
                });
            segment.lpn_list.len()
        })
        .sum();
    assert_eq!(listed, mapped, "mapped entries and listed lpn count");
}

/// A ramdisk device plus the page FTL state the page paths need.
pub struct Fixture {
    /// The FTL's L2P table, segment array, bitmaps and GC bookkeeping.
    pub pgftl: Box<PageFtl>,
    /// Failure switches for the test backend.
    pub faults: Arc<TestFaults>,
}

impl Fixture {
    /// A ramdisk FTL of `nr_segments` segments with `pages_per_segment` pages
    /// each.
    ///
    /// # Panics
    /// When either count is zero.
    #[must_use]
    pub fn new(nr_segments: usize, pages_per_segment: usize) -> Self {
        assert!(nr_segments > 0 && pages_per_segment > 0);
        let faults = Arc::new(TestFaults::default());
        let mut dev = Device::new(TestBackend::new(Arc::clone(&faults)));
        dev.open(None, libc::O_CREAT | libc::O_RDWR)
            .expect("ramdisk open");
        dev.board_mut()
            .set_geometry(narrow_geometry(nr_segments, pages_per_segment));

        let mut pgftl = Box::new(PageFtl::new());
        pgftl.install_device(dev);
        pgftl.trans_map = vec![PADDR_EMPTY; nr_segments * pages_per_segment + 1];
        init_lpn_reverse_index(&mut pgftl);
        pgftl.segments = (0..nr_segments)
            .map(|_| PageFtlSegment::new(vec![0u64; WORDS_PER_SEGMENT], pages_per_segment as i32))
            .collect();
        pgftl.gc_seg_bits = vec![0u64; nr_segments.div_ceil(64)];

        Fixture { pgftl, faults }
    }

    /// The pointer to segment `segnum`.
    #[must_use]
    pub fn segment_ptr(&self, segnum: usize) -> *const PageFtlSegment {
        &self.pgftl.segments[segnum] as *const PageFtlSegment
    }

    /// The pointer to the segment at the head of the GC queue.
    #[must_use]
    pub fn gc_list_head(&self) -> *const PageFtlSegment {
        self.segment_ptr(self.pgftl.gc_list[0])
    }

    /// Free page count of segment `segnum`.
    #[must_use]
    pub fn free(&self, segnum: usize) -> i32 {
        self.pgftl.segments[segnum].free_pages()
    }

    /// Valid page count of segment `segnum`.
    #[must_use]
    pub fn valid(&self, segnum: usize) -> i32 {
        self.pgftl.segments[segnum].nr_valid_pages
    }

    /// Number of LPNs in segment `segnum`'s list.
    #[must_use]
    pub fn lpn_list_len(&self, segnum: usize) -> usize {
        self.pgftl.segments[segnum].lpn_list.len()
    }

    /// Number of segments queued for collection.
    #[must_use]
    pub fn gc_list_len(&self) -> usize {
        self.pgftl.gc_list.len()
    }

    /// Whether segment `segnum` is queued for collection.
    #[must_use]
    pub fn gc_bit(&self, segnum: usize) -> bool {
        bits::get_bit(&self.pgftl.gc_seg_bits, segnum as u64)
    }

    /// The first `u64` of a segment's `use_bits` bitmap.
    #[must_use]
    pub fn use_bits_word(&self, segnum: usize) -> u64 {
        self.pgftl.segments[segnum].use_bits[0]
    }

    /// Run `body` with the device's read operation failing, then restore it.
    pub fn with_failing_read<T>(&mut self, body: impl FnOnce(&mut Fixture) -> T) -> T {
        self.faults.fail_read.store(true, Ordering::SeqCst);
        let ret = body(self);
        self.faults.fail_read.store(false, Ordering::SeqCst);
        ret
    }

    /// Run `body` with the device's erase operation failing, then restore it.
    pub fn with_failing_erase<T>(&mut self, body: impl FnOnce(&mut Fixture) -> T) -> T {
        self.faults.fail_erase.store(true, Ordering::SeqCst);
        let ret = body(self);
        self.faults.fail_erase.store(false, Ordering::SeqCst);
        ret
    }

    /// Run `body` with short device writes, then restore it.
    pub fn with_short_write<T>(&mut self, body: impl FnOnce(&mut Fixture) -> T) -> T {
        self.faults.short_write.store(true, Ordering::SeqCst);
        let ret = body(self);
        self.faults.short_write.store(false, Ordering::SeqCst);
        ret
    }
}

/// A ramdisk device plus an unopened [`PageFtl`] for lifecycle tests.
pub struct CoreFixture {
    pub pgftl: Box<PageFtl>,
    pub faults: Arc<TestFaults>,
}

impl CoreFixture {
    /// A ramdisk of `nr_segments` segments with `pages_per_segment` pages each,
    /// and an unopened page FTL pointing at it.
    ///
    /// # Panics
    /// When either count is zero.
    #[must_use]
    pub fn new(nr_segments: usize, pages_per_segment: usize) -> Self {
        assert!(nr_segments > 0 && pages_per_segment > 0);
        let faults = Arc::new(TestFaults::default());
        let mut dev = Device::new(TestBackend::new(Arc::clone(&faults)));
        dev.open(None, libc::O_CREAT | libc::O_RDWR)
            .expect("ramdisk open");
        dev.board_mut().set_geometry(narrow_geometry(
            nr_segments + crate::ftl::page::journal::RESERVED_SEGMENTS,
            pages_per_segment,
        ));
        faults.keep_geometry.store(true, Ordering::SeqCst);

        let pgftl = Box::new(PageFtl::new());
        pgftl.install_device(dev);
        Self { pgftl, faults }
    }

    /// Run `body` with the device's read operation failing.
    pub fn with_failing_read<T>(&mut self, body: impl FnOnce(&mut CoreFixture) -> T) -> T {
        self.faults.fail_read.store(true, Ordering::SeqCst);
        let ret = body(self);
        self.faults.fail_read.store(false, Ordering::SeqCst);
        ret
    }

    /// Run `body` with the device's open operation failing.
    pub fn with_failing_open<T>(&mut self, body: impl FnOnce(&mut CoreFixture) -> T) -> T {
        self.faults.fail_open.store(true, Ordering::SeqCst);
        let ret = body(self);
        self.faults.fail_open.store(false, Ordering::SeqCst);
        ret
    }
}

impl Drop for CoreFixture {
    fn drop(&mut self) {
        if !self.pgftl.trans_map.is_empty() || !self.pgftl.segments.is_empty() {
            let _ = crate::ftl::page::core::close(self.pgftl.as_mut());
        }
    }
}

/// Write `data.len()` bytes at absolute byte `sector` through [`page::write::write_page`].
///
/// # Errors
/// Returns the write path's error.
pub fn write_at(f: &mut Fixture, sector: usize, data: &mut [u8]) -> io::Result<usize> {
    let mut request = PageRequest::new(DeviceDirection::Write, sector, data);
    page::write::write_page(&mut f.pgftl, &mut request)
}

/// Read `buf.len()` bytes at absolute byte `sector` through the read path.
///
/// # Errors
/// Returns the read path's error.
pub fn read_at(f: &mut Fixture, sector: usize, buf: &mut [u8]) -> io::Result<usize> {
    let mut request = PageRequest::new(DeviceDirection::Read, sector, buf);
    page::read::read_page(&f.pgftl, &mut request, true)
}

/// Read physical page `ppn` straight from the device.
///
/// # Panics
/// When `buf.len()` is not [`DEVICE_PAGE_SIZE`], the FTL has no backing
/// device, or the device read fails.
pub fn read_physical_page(f: &mut Fixture, ppn: u32, buf: &mut [u8]) {
    assert_eq!(buf.len(), DEVICE_PAGE_SIZE);
    f.pgftl
        .dev_mut()
        .read_page(device_address::from(ppn), buf)
        .expect("physical page read");
}

/// Program physical page `ppn` straight on the device, behind the FTL's back.
///
/// # Panics
/// When `buf.len()` is not [`DEVICE_PAGE_SIZE`], the FTL has no backing
/// device, or the device write fails.
pub fn write_physical_page(f: &mut Fixture, ppn: u32, buf: &mut [u8]) {
    assert_eq!(buf.len(), DEVICE_PAGE_SIZE);
    f.pgftl
        .dev_mut()
        .write_page(device_address::from(ppn), buf)
        .expect("physical page write");
}
