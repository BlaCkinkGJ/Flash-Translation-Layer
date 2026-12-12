//! Symbolic checks of the buffer ownership in the read and write paths.
//!
//! `cargo kani` builds these with `--cfg kani`. The geometry is small on
//! purpose: the ramdisk's 1 GiB store is not something CBMC can model, so the
//! harnesses run over [`TinyDevice`], a four page store, and a page of
//! [`PAGE`] bytes. The symbolic inputs are the ones a caller controls: the
//! sector, the length and the payload bytes.

use crate::device::{
    device, device_operations, device_request, DeviceDirection, DEVICE_PAGE_SIZE,
};
use crate::ftl::test_support::{read_at, write_at, Fixture};
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::mem::MaybeUninit;
use core::slice;
use std::boxed::Box;

/// The page size these harnesses use. It is smaller than a real page so CBMC
/// can reason about whole-page buffers, and the FTL takes the size from the
/// device rather than from a constant.
const PAGE: usize = 64;

/// One segment of four pages.
const SEGMENTS: usize = 1;
const PAGES: usize = 4;

/// The store behind [`TinyDevice`].
struct Store(UnsafeCell<[u8; SEGMENTS * PAGES * PAGE]>);

// The device layer serializes access to the store.
unsafe impl Sync for Store {}

static STORE: Store = Store(UnsafeCell::new([0; SEGMENTS * PAGES * PAGE]));

unsafe extern "C" fn tiny_write(_dev: *mut device, request: *mut device_request) -> isize {
    let lpn = (*request).paddr.lpn as usize;
    let len = (*request).data_len;
    if lpn >= SEGMENTS * PAGES || len != PAGE {
        return -(libc::EINVAL as isize);
    }

    let src = slice::from_raw_parts((*request).data as *const u8, len);
    let store = &mut *STORE.0.get();
    store[lpn * PAGE..lpn * PAGE + len].copy_from_slice(src);

    if let Some(end_rq) = (*request).end_rq {
        end_rq(request);
    }
    len as isize
}

unsafe extern "C" fn tiny_read(_dev: *mut device, request: *mut device_request) -> isize {
    let lpn = (*request).paddr.lpn as usize;
    let len = (*request).data_len;
    if lpn >= SEGMENTS * PAGES || len != PAGE {
        return -(libc::EINVAL as isize);
    }

    let store = &*STORE.0.get();
    let dst = slice::from_raw_parts_mut((*request).data as *mut u8, len);
    dst.copy_from_slice(&store[lpn * PAGE..lpn * PAGE + len]);

    if let Some(end_rq) = (*request).end_rq {
        end_rq(request);
    }
    len as isize
}

unsafe extern "C" fn tiny_erase(_dev: *mut device, request: *mut device_request) -> i32 {
    let segment = (*request).paddr.block() as usize;
    if segment >= SEGMENTS {
        return -(libc::EINVAL as i32);
    }

    let store = &mut *STORE.0.get();
    store[segment * PAGES * PAGE..(segment + 1) * PAGES * PAGE].fill(0);

    if let Some(end_rq) = (*request).end_rq {
        end_rq(request);
    }
    0
}

static TINY_OPS: device_operations = device_operations {
    open: None,
    write: Some(tiny_write),
    read: Some(tiny_read),
    erase: Some(tiny_erase),
    close: None,
};

/// A four page device of [`PAGE`] byte pages, and a page FTL over it. The
/// device stays with the caller so the pointer the FTL holds stays valid, and
/// dropping the pair releases it.
fn tiny_fixture() -> (Box<device>, Fixture) {
    let mut dev = Box::new(unsafe { MaybeUninit::<device>::zeroed().assume_init() });
    let dev_ptr: *mut device = &mut *dev;

    unsafe {
        (*dev_ptr).info.nr_bus = 1;
        (*dev_ptr).info.nr_chips = 1;
        (*dev_ptr).info.package.nr_blocks = SEGMENTS;
        (*dev_ptr).info.package.block.nr_pages = PAGES;
        (*dev_ptr).info.package.block.page.size = PAGE;
        (*dev_ptr).d_op = &TINY_OPS;
    }

    let f = unsafe { Fixture::over_device(dev_ptr, SEGMENTS, PAGES) };
    (dev, f)
}

/// A write that runs past its page fails before it touches the map, and one
/// that fits lands.
#[kani::proof]
#[kani::unwind(2)]
fn write_past_the_page_is_rejected() {
    let (_dev, mut f) = tiny_fixture();

    let sector: usize = kani::any();
    kani::assume(sector < 2 * PAGE);

    let mut data = [0xa5u8; 8];
    let result = write_at(&mut f, sector, &mut data);
    let offset = sector % PAGE;

    if offset + data.len() > PAGE {
        assert!(result.is_err());
        assert_eq!(f.pgftl.trans_map[0], crate::device::PADDR_EMPTY);
    } else {
        assert_eq!(result.unwrap(), data.len());
    }
}

/// A whole-page write keeps every caller byte on the device, which is the
/// branch that hands the caller's buffer straight to the backend.
#[kani::proof]
#[kani::unwind(2)]
fn whole_page_write_round_trips() {
    let (_dev, mut f) = tiny_fixture();

    let mut payload = [0u8; PAGE];
    payload[0] = kani::any();
    payload[PAGE - 1] = kani::any();

    assert_eq!(write_at(&mut f, 0, &mut payload).unwrap(), PAGE);

    let mut back = [0u8; PAGE];
    assert_eq!(read_at(&mut f, 0, &mut back).unwrap(), PAGE);
    assert_eq!(back, payload);
}

/// A whole-page read fills the caller's buffer, the branch that lets the
/// device write into it and frees nothing afterwards.
#[kani::proof]
#[kani::unwind(2)]
fn whole_page_read_fills_the_caller_buffer() {
    let (_dev, mut f) = tiny_fixture();

    let mut payload = [0x5au8; PAGE];
    payload[1] = kani::any();
    assert_eq!(write_at(&mut f, 0, &mut payload).unwrap(), PAGE);

    let mut buf = [0u8; PAGE];
    assert_eq!(read_at(&mut f, 0, &mut buf).unwrap(), PAGE);
    assert_eq!(buf, payload);
}
