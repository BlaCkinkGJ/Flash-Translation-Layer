//! Shared ramdisk fixture for the page FTL test modules.
//!
//! [`TestBackend`] wraps a real [`Ramdisk`] and exposes injected failures
//! through [`TestFaults`]. The fixture narrows the board geometry so a handful
//! of writes fills a segment while the allocated backing store stays large
//! enough for every narrowed address.

use core::ffi::c_int;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::ffi::CStr;
use std::io;
use std::sync::Arc;

use crate::bits;
use crate::device::ramdisk::Ramdisk;
use crate::device::{
    device_address, Board, Device, DeviceBackend, DeviceDirection, Geometry, DEVICE_PAGE_SIZE,
    PADDR_EMPTY,
};
use crate::ftl::page;
use crate::ftl::page::{PageFtl, PageFtlSegment, PageRequest};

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
    /// Writes attempted so far.
    pub writes: AtomicUsize,
    /// One-based write ordinal that fails once with `EIO`, or zero.
    pub fail_write_at: AtomicUsize,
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
        let write_number = self.faults.writes.fetch_add(1, Ordering::SeqCst) + 1;
        if self.faults.fail_write_at.load(Ordering::SeqCst) == write_number {
            self.faults.fail_write_at.store(0, Ordering::SeqCst);
            return -(libc::EIO as isize);
        }
        if TestFaults::enabled(&self.faults.short_write) {
            return board.page_size() as isize - 1;
        }
        self.inner.write(board, paddr, data)
    }

    fn read(&self, board: &Board, paddr: device_address, data: &mut [u8]) -> isize {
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
        self.pgftl.segments[segnum]
            .nr_valid_pages
            .load(Ordering::SeqCst)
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

    /// Run `body` with the `nth` write from now failing once with `EIO`.
    ///
    /// # Panics
    /// When `nth` is zero.
    pub fn with_failing_write_at<T>(
        &mut self,
        nth: usize,
        body: impl FnOnce(&mut Fixture) -> T,
    ) -> T {
        assert!(nth > 0);
        let target = self.faults.writes.load(Ordering::SeqCst) + nth;
        self.faults.fail_write_at.store(target, Ordering::SeqCst);
        let ret = body(self);
        self.faults.fail_write_at.store(0, Ordering::SeqCst);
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
