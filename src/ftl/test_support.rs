//! Shared ramdisk fixture for the page FTL test modules (test builds only).
//!
//! The write and GC paths share one setup: a real ramdisk narrowed to a
//! geometry small enough that a handful of writes fills a segment. The FTL
//! state those paths read and write (L2P table, segment array, `use_bits`
//! bitmaps, `gc_seg_bits` / `gc_list`) is the FTL's own, built the way
//! `page_ftl_open` builds it.
//!
//! The ramdisk sizes its store from the 1GiB geometry `open` installs, and the
//! fixture narrows `dev.info` so a test can fill a segment in a few writes.
//! Every narrowed address still lands inside the store: the packed address
//! keeps the segment in the high bits and the store is sized by the *default*
//! page count.

use core::ffi::{c_char, c_int};
use core::ptr;
use core::sync::atomic::Ordering;
use std::io;

use crate::bits;
use crate::device::{
    device, device_address, device_operations, device_request, DeviceDirection, DeviceHandle,
    DeviceModule, DEVICE_PAGE_SIZE, PADDR_EMPTY,
};
use crate::ftl::page_read;
use crate::ftl::page_write;
use crate::ftl::{PageFtl, PageFtlSegment, PageRequest};

/// `u64` words reserved for one segment's `use_bits` bitmap. C sizes it with
/// `BITS_TO_UINT64_ALIGN(pages_per_segment)`, and this is comfortably past it
/// for every geometry a test uses, so a test can narrow the geometry after the
/// fixture is built.
const WORDS_PER_SEGMENT: usize = 64;

/// A real ramdisk device plus the page FTL state the page paths need.
pub struct Fixture {
    pub dev: *mut device,
    /// The FTL's L2P table, segment array, `use_bits` bitmaps and the
    /// `gc_seg_bits` / `gc_list` bookkeeping are the FTL's own, so the tests
    /// read them through [`Fixture::pgftl`].
    pub pgftl: Box<PageFtl>,
}

impl Fixture {
    /// A ramdisk FTL of `nr_segments` segments with `pages_per_segment` pages
    /// each.
    pub fn new(nr_segments: usize, pages_per_segment: usize) -> Self {
        assert!(nr_segments > 0 && pages_per_segment > 0);

        let mut dev =
            DeviceHandle::init_module(DeviceModule::Ramdisk as u64, 0).expect("module init");
        assert_eq!(
            dev.open(None, libc::O_CREAT | libc::O_RDWR),
            Ok(()),
            "ramdisk open"
        );
        let dev_ptr = dev.raw_ptr();
        unsafe {
            (*dev_ptr).info.nr_bus = 1;
            (*dev_ptr).info.nr_chips = 1;
            (*dev_ptr).info.package.nr_blocks = nr_segments;
            (*dev_ptr).info.package.block.nr_pages = pages_per_segment;
        }

        let mut pgftl = Box::new(PageFtl::new());
        pgftl.install_device(dev);
        pgftl.trans_map = vec![PADDR_EMPTY; nr_segments * pages_per_segment + 1];
        pgftl.segments = (0..nr_segments)
            .map(|_| PageFtlSegment::new(vec![0u64; WORDS_PER_SEGMENT], pages_per_segment as i32))
            .collect();
        pgftl.gc_seg_bits = vec![0u64; nr_segments.div_ceil(64)];

        Fixture {
            dev: dev_ptr,
            pgftl,
        }
    }

    /// The raw pointer to segment `segnum`, for identity assertions against
    /// the segment the GC queue names.
    pub fn segment_ptr(&self, segnum: usize) -> *const PageFtlSegment {
        &self.pgftl.segments[segnum] as *const PageFtlSegment
    }

    /// The pointer to the segment at the head of the GC queue, which is the
    /// segment C's list node would hold.
    pub fn gc_list_head(&self) -> *const PageFtlSegment {
        self.segment_ptr(self.pgftl.gc_list[0])
    }

    pub fn free(&self, segnum: usize) -> i32 {
        self.pgftl.segments[segnum].free_pages()
    }

    pub fn valid(&self, segnum: usize) -> i32 {
        self.pgftl.segments[segnum]
            .nr_valid_pages
            .load(Ordering::SeqCst)
    }

    pub fn lpn_list_len(&self, segnum: usize) -> usize {
        self.pgftl.segments[segnum].lpn_list.len()
    }

    pub fn gc_list_len(&self) -> usize {
        self.pgftl.gc_list.len()
    }

    pub fn gc_bit(&self, segnum: usize) -> bool {
        bits::get_bit(&self.pgftl.gc_seg_bits, segnum as u64)
    }

    /// The first `u64` of a segment's `use_bits` bitmap.
    pub fn use_bits_word(&self, segnum: usize) -> u64 {
        self.pgftl.segments[segnum].use_bits[0]
    }

    /// Run `body` with the device's read operation failing, then restore the
    /// real backend.
    ///
    /// # Safety
    /// The body must not leave a request in flight.
    pub unsafe fn with_failing_read<T>(&mut self, body: impl FnOnce(&mut Fixture) -> T) -> T {
        self.with_op(
            device_operations {
                open: None,
                write: None,
                read: Some(failing_read),
                erase: None,
                close: None,
            },
            body,
        )
    }

    /// Run `body` with the device's erase operation failing, then restore the
    /// real backend.
    ///
    /// # Safety
    /// The body must not leave a request in flight.
    pub unsafe fn with_failing_erase<T>(&mut self, body: impl FnOnce(&mut Fixture) -> T) -> T {
        self.with_op(
            device_operations {
                open: None,
                write: None,
                read: None,
                erase: Some(failing_erase),
                close: None,
            },
            body,
        )
    }

    /// Swap the operations `ops` names for the ramdisk's, run `body`, then
    /// restore the real backend. Every `None` field keeps the ramdisk's
    /// operation, so a caller names only the one it wants to break.
    unsafe fn with_op<T>(
        &mut self,
        ops: device_operations,
        body: impl FnOnce(&mut Fixture) -> T,
    ) -> T {
        let saved = (*self.dev).d_op;
        let real = &*saved;
        let broken = device_operations {
            open: real.open,
            write: ops.write.or(real.write),
            read: ops.read.or(real.read),
            erase: ops.erase.or(real.erase),
            close: real.close,
        };
        (*self.dev).d_op = &broken;
        let ret = body(self);
        (*self.dev).d_op = saved;
        ret
    }
}

/// Fails every device read with `EIO`.
unsafe extern "C" fn failing_read(_dev: *mut device, _request: *mut device_request) -> isize {
    -(libc::EIO as isize)
}

/// Fails every device erase with `EIO`. It deliberately skips the completion
/// callback, as a failing backend does, which keeps the request owned by the
/// caller.
unsafe extern "C" fn failing_erase(_dev: *mut device, _request: *mut device_request) -> i32 {
    -libc::EIO
}

/// Leaves the ramdisk's installed geometry alone, so [`CoreFixture`] keeps the
/// narrowed geometry and the store the ramdisk already allocated while
/// `page_ftl_open` runs.
unsafe extern "C" fn keep_geometry_open(
    _dev: *mut device,
    _name: *const c_char,
    _flags: c_int,
) -> c_int {
    0
}

/// Fails every device open with `EIO`, so a test can drive the FTL's open error
/// path. The ramdisk has no failing case of its own.
pub unsafe extern "C" fn failing_open(
    _dev: *mut device,
    _name: *const c_char,
    _flags: c_int,
) -> c_int {
    -libc::EIO
}

/// A ramdisk device plus an unopened [`PageFtl`], for the `page_core`
/// lifecycle tests.
///
/// [`Fixture`] builds the FTL's state by hand because the read, write and GC
/// paths take it as input. `page_ftl_open` builds that state itself, so this
/// fixture owns only the device and zeroed structure. The FTL's allocations
/// belong to the lifecycle the test drives.
pub struct CoreFixture {
    pub dev: *mut device,
    pub pgftl: Box<PageFtl>,
    /// The operations installed for the fixture's life: the ramdisk's, with
    /// [`keep_geometry_open`] in place of its `open`. Held as a raw pointer
    /// because the device keeps a pointer to it, and moving a `Box` retags what
    /// it points at, which Miri rejects once the device reads it.
    ops: *mut device_operations,
    /// The operations to restore on drop.
    saved_ops: *const device_operations,
}

impl CoreFixture {
    /// A ramdisk of `nr_segments` segments with `pages_per_segment` pages each,
    /// and a zeroed page FTL pointing at it.
    ///
    /// The ramdisk's `open` installs the module's default geometry and
    /// `page_ftl_open` calls it again, which would undo the narrowing below.
    /// The fixture therefore installs [`keep_geometry_open`] before the FTL is
    /// opened, so the narrowed geometry and the store the ramdisk already
    /// allocated survive.
    pub fn new(nr_segments: usize, pages_per_segment: usize) -> Self {
        assert!(nr_segments > 0 && pages_per_segment > 0);

        let mut dev =
            DeviceHandle::init_module(DeviceModule::Ramdisk as u64, 0).expect("module init");
        assert_eq!(
            dev.open(None, libc::O_CREAT | libc::O_RDWR),
            Ok(()),
            "ramdisk open"
        );
        let dev_ptr = dev.raw_ptr();
        unsafe {
            (*dev_ptr).info.nr_bus = 1;
            (*dev_ptr).info.nr_chips = 1;
            (*dev_ptr).info.package.nr_blocks = nr_segments;
            (*dev_ptr).info.package.block.nr_pages = pages_per_segment;
        }

        let mut pgftl = Box::new(PageFtl::new());
        pgftl.install_device(dev);

        let saved_ops = unsafe { (*dev_ptr).d_op };
        let real = unsafe { &*saved_ops };
        let ops = Box::into_raw(Box::new(device_operations {
            open: Some(keep_geometry_open),
            write: real.write,
            read: real.read,
            erase: real.erase,
            close: real.close,
        }));
        unsafe { (*dev_ptr).d_op = ops };

        CoreFixture {
            dev: dev_ptr,
            pgftl,
            ops,
            saved_ops,
        }
    }

    /// Install `ops` as the device's operations, run `body`, then restore the
    /// fixture's own. `ops` must outlive the call.
    ///
    /// # Safety
    /// The body must not leave a request in flight, and it must leave the
    /// device in a state the fixture's teardown can release.
    pub unsafe fn with_ops<T>(
        &mut self,
        ops: &device_operations,
        body: impl FnOnce(&mut CoreFixture) -> T,
    ) -> T {
        let saved = (*self.dev).d_op;
        (*self.dev).d_op = ops;
        let ret = body(self);
        (*self.dev).d_op = saved;
        ret
    }

    /// Run `body` with the device's read operation failing, then restore.
    ///
    /// # Safety
    /// The body must not leave a request in flight.
    pub unsafe fn with_failing_read<T>(&mut self, body: impl FnOnce(&mut CoreFixture) -> T) -> T {
        let real = &*self.ops;
        let broken = device_operations {
            open: real.open,
            write: real.write,
            read: Some(failing_read),
            erase: real.erase,
            close: real.close,
        };
        self.with_ops(&broken, body)
    }
}

impl Drop for CoreFixture {
    fn drop(&mut self) {
        unsafe {
            // A test that opened and did not close leaves the FTL's state to
            // this teardown, which is also what releases the thread.
            if !self.pgftl.trans_map.is_empty() || !self.pgftl.segments.is_empty() {
                let _ = crate::ftl::page_core::close(ptr::addr_of_mut!(*self.pgftl));
            }
            (*self.dev).d_op = self.saved_ops;
            drop(Box::from_raw(self.ops));
        }
        // Dropping `pgftl` drops its owned `DeviceHandle`, which runs the
        // ramdisk exit and releases the device allocation.
    }
}

/// Write `data.len()` bytes at absolute byte `sector` through
/// [`page_write::write_page`].
pub fn write_at(f: &mut Fixture, sector: usize, data: &mut [u8]) -> io::Result<usize> {
    let mut request = PageRequest::new(DeviceDirection::Write, sector, data);
    page_write::write_page(&mut f.pgftl, &mut request)
}

/// Read `buf.len()` bytes at absolute byte `sector` through the read path.
pub fn read_at(f: &mut Fixture, sector: usize, buf: &mut [u8]) -> io::Result<usize> {
    let mut request = PageRequest::new(DeviceDirection::Read, sector, buf);
    page_read::read_page(&mut f.pgftl, &mut request)
}

/// Read physical page `ppn` straight from the device.
pub fn read_physical_page(f: &mut Fixture, ppn: u32, buf: &mut [u8]) {
    assert_eq!(buf.len(), DEVICE_PAGE_SIZE);
    f.pgftl
        .dev()
        .read_page(device_address::from(ppn), buf)
        .expect("physical page read");
}

/// Program physical page `ppn` straight on the device, behind the FTL's back.
/// The ramdisk refuses to write a page twice, so this is how a test makes a
/// later FTL write to that page fail.
pub fn write_physical_page(f: &mut Fixture, ppn: u32, buf: &mut [u8]) {
    assert_eq!(buf.len(), DEVICE_PAGE_SIZE);
    f.pgftl
        .dev()
        .write_page(device_address::from(ppn), buf)
        .expect("physical page write");
}
