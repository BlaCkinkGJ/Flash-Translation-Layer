//! Persistent, fault-injecting test backend for recovery tests.
//!
//! [`TestFlashState`] keeps the page contents and per-page program flags across
//! FTL open and close, so a test can abandon an FTL and reopen over the same
//! state. A fault at mutating operation `crash_at` can either drop the
//! operation or leave a partially programmed page or interrupted erase.

use core::ffi::{c_char, c_int, c_uint, c_void};
use core::mem::MaybeUninit;
use core::ptr;
use core::slice;
use std::sync::{Arc, Mutex};

use crate::device::{
    device, device_address, device_request, DeviceDirection, DeviceOperations, DEVICE_PAGE_SIZE,
    PADDR_EMPTY,
};

/// How a fault at a mutating operation leaves the storage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrashMode {
    /// The operation left no effect.
    Dropped,
    /// A page write left half a page programmed, or an erase left half a
    /// segment erased.
    Partial,
}

/// One injected fault at the `crash_at`-th mutating device operation, one
/// based.
#[derive(Clone, Copy, Debug)]
pub struct Fault {
    /// One-based mutating operation number that loses power.
    pub crash_at: usize,
    /// How the faulting operation leaves the storage.
    pub mode: CrashMode,
}

/// Durable flash contents plus volatile counters and fault configuration.
#[derive(Clone)]
pub struct TestFlashState {
    /// Total segments, including reserved journal and checkpoint segments.
    pub nr_segments: usize,
    /// Pages in each segment.
    pub pages_per_segment: usize,
    /// Device page size.
    pub page_size: usize,
    /// Flat page store indexed by segment then segment-local page.
    pub pages: Vec<u8>,
    /// Whether each page was programmed since its segment's last erase.
    pub programmed: Vec<bool>,
    /// Double programs observed since the state was created.
    pub double_programs: usize,
    /// Mutating operations attempted so far, including a faulting one.
    pub ops: usize,
    /// Injected fault, or `None` for a clean run.
    pub fault: Option<Fault>,
    /// Whether a fault already stopped the device.
    pub crashed: bool,
    /// Reads attempted so far.
    pub reads: usize,
    /// Fail the one-based read number in this field with `EIO`.
    pub read_fail_at: Option<usize>,
    /// Segments erased so far.
    pub erased_segments: usize,
}

impl TestFlashState {
    /// An erased flash of `nr_segments` segments with `pages_per_segment`
    /// pages each.
    #[must_use]
    pub fn new(nr_segments: usize, pages_per_segment: usize) -> Self {
        let pages = nr_segments * pages_per_segment;
        Self {
            nr_segments,
            pages_per_segment,
            page_size: DEVICE_PAGE_SIZE,
            pages: vec![0u8; pages * DEVICE_PAGE_SIZE],
            programmed: vec![false; pages],
            double_programs: 0,
            ops: 0,
            fault: None,
            crashed: false,
            reads: 0,
            read_fail_at: None,
            erased_segments: 0,
        }
    }

    /// The one-based page index of `(segment, page)` in the flat store.
    fn index(&self, segment: usize, page: usize) -> usize {
        segment * self.pages_per_segment + page
    }

    /// Borrow one stored page.
    #[must_use]
    pub fn page(&self, segment: usize, page: usize) -> &[u8] {
        let start = self.index(segment, page) * self.page_size;
        &self.pages[start..start + self.page_size]
    }

    /// Borrow one stored page mutably.
    pub fn page_mut(&mut self, segment: usize, page: usize) -> &mut [u8] {
        let start = self.index(segment, page) * self.page_size;
        &mut self.pages[start..start + self.page_size]
    }

    /// Forget the injected fault and clear the crashed flag, keeping storage.
    pub fn clear_fault(&mut self) {
        self.fault = None;
        self.crashed = false;
    }
}

/// Backend over a shared [`TestFlashState`].
pub struct TestFlash {
    state: Arc<Mutex<TestFlashState>>,
}

impl TestFlash {
    /// A backend that reads and writes `state`.
    #[must_use]
    pub fn new(state: Arc<Mutex<TestFlashState>>) -> Self {
        Self { state }
    }
}

/// Allocate a device with [`TestFlash`] installed over `state`.
///
/// # Safety
/// The returned device must be released with [`free_test_device`] after the FTL
/// using it is dropped.
pub unsafe fn test_device(state: Arc<Mutex<TestFlashState>>) -> *mut device {
    let mut dev = Box::new(MaybeUninit::<device>::zeroed().assume_init());
    // SAFETY: `dev` is a fresh zeroed device with no backend installed.
    dev.install_backend(TestFlash::new(state));
    Box::into_raw(dev)
}

/// Release a device allocated by [`test_device`].
///
/// # Safety
/// `dev` came from [`test_device`] and no FTL uses it.
pub unsafe fn free_test_device(dev: *mut device) {
    // SAFETY: `dev` came from `test_device` with `TestFlash` installed.
    (*dev).uninstall_backend::<TestFlash>();
    // SAFETY: `dev` is the allocation from `Box::into_raw` in `test_device`.
    drop(Box::from_raw(dev));
}

/// Whether a fault fires on this mutating operation, updating the counters.
fn fault_fires(state: &mut TestFlashState) -> Option<CrashMode> {
    if state.crashed {
        return Some(CrashMode::Dropped);
    }
    state.ops += 1;
    let fault = state.fault?;
    if state.ops == fault.crash_at {
        state.crashed = true;
        Some(fault.mode)
    } else {
        None
    }
}

/// Translate a physical address into a checked `(segment, page)`.
fn locate(state: &TestFlashState, paddr: device_address) -> Result<(usize, usize), c_int> {
    if paddr.lpn == PADDR_EMPTY {
        return Err(-libc::EINVAL);
    }
    let segment = paddr.block() as usize;
    let page = paddr.segment_page() as usize;
    if segment >= state.nr_segments || page >= state.pages_per_segment {
        return Err(-libc::EINVAL);
    }
    Ok((segment, page))
}

impl DeviceOperations for TestFlash {
    unsafe fn open(&self, dev: *mut device, _name: *const c_char, _flags: c_int) -> c_int {
        let state = self.state.lock().expect("test flash state lock");
        // SAFETY: `dev` is the live device this backend was installed into.
        unsafe {
            (*dev).info.nr_bus = 1;
            (*dev).info.nr_chips = 1;
            (*dev).info.package.block.nr_pages = state.pages_per_segment;
            (*dev).info.package.block.page.size = state.page_size;
            (*dev).info.package.nr_blocks = state.nr_segments;
            (*dev).badseg_bitmap = ptr::null_mut();
        }
        0
    }

    unsafe fn write(&self, _dev: *mut device, request: *mut device_request) -> isize {
        let mut state = self.state.lock().expect("test flash state lock");
        // SAFETY: `request` is a live request for the duration of the call.
        let request = unsafe { &mut *request };
        if request.data.is_null() || request.direction() != Some(DeviceDirection::Write) {
            return -(libc::EINVAL as isize);
        }
        if request.data_len != state.page_size {
            return -(libc::EINVAL as isize);
        }
        let Ok((segment, page)) = locate(&state, request.paddr) else {
            return -(libc::EINVAL as isize);
        };
        let page_size = state.page_size;
        if let Some(mode) = fault_fires(&mut state) {
            if mode == CrashMode::Partial {
                let half = page_size / 2;
                let source = unsafe { slice::from_raw_parts(request.data as *const u8, half) };
                let index = state.index(segment, page);
                let start = index * page_size;
                state.pages[start..start + half].copy_from_slice(source);
                state.programmed[index] = true;
            }
            return -(libc::EIO as isize);
        }
        let index = state.index(segment, page);
        if state.programmed[index] {
            state.double_programs += 1;
            return -(libc::EINVAL as isize);
        }
        state.programmed[index] = true;
        let start = index * page_size;
        // SAFETY: the request contract gives `data` `data_len` readable bytes.
        let source = unsafe { slice::from_raw_parts(request.data as *const u8, page_size) };
        state.pages[start..start + page_size].copy_from_slice(source);
        // SAFETY: `request` is live and its callback, when present, is valid.
        if let Some(end_rq) = request.end_rq {
            unsafe { end_rq(request) };
        }
        state.page_size as isize
    }

    unsafe fn read(&self, _dev: *mut device, request: *mut device_request) -> isize {
        let mut state = self.state.lock().expect("test flash state lock");
        // SAFETY: `request` is a live request for the duration of the call.
        let request = unsafe { &mut *request };
        if request.data.is_null() || request.direction() != Some(DeviceDirection::Read) {
            return -(libc::EINVAL as isize);
        }
        if request.data_len != state.page_size {
            return -(libc::EINVAL as isize);
        }
        state.reads += 1;
        if state.read_fail_at == Some(state.reads) {
            return -(libc::EIO as isize);
        }
        let Ok((segment, page)) = locate(&state, request.paddr) else {
            return -(libc::EINVAL as isize);
        };
        let page_size = state.page_size;
        let index = state.index(segment, page);
        let start = index * page_size;
        // SAFETY: the request contract gives `data` `data_len` writable bytes.
        let destination = unsafe { slice::from_raw_parts_mut(request.data as *mut u8, page_size) };
        destination.copy_from_slice(&state.pages[start..start + page_size]);
        // SAFETY: `request` is live and its callback, when present, is valid.
        if let Some(end_rq) = request.end_rq {
            unsafe { end_rq(request) };
        }
        state.page_size as isize
    }

    unsafe fn erase(&self, _dev: *mut device, request: *mut device_request) -> c_int {
        let mut state = self.state.lock().expect("test flash state lock");
        // SAFETY: `request` is a live request for the duration of the call.
        let request = unsafe { &mut *request };
        if request.direction() != Some(DeviceDirection::Erase) {
            return -libc::EINVAL;
        }
        let segment = request.paddr.block() as usize;
        if segment >= state.nr_segments {
            return -libc::EINVAL;
        }
        let page_size = state.page_size;
        let first_page = 0usize;
        if let Some(mode) = fault_fires(&mut state) {
            if mode == CrashMode::Partial {
                for page in first_page..state.pages_per_segment / 2 {
                    let index = state.index(segment, page);
                    let start = index * page_size;
                    state.pages[start..start + page_size].fill(0);
                    state.programmed[index] = false;
                }
            }
            return -libc::EIO;
        }
        for page in first_page..state.pages_per_segment {
            let index = state.index(segment, page);
            let start = index * page_size;
            state.pages[start..start + page_size].fill(0);
            state.programmed[index] = false;
        }
        state.erased_segments += 1;
        // SAFETY: `request` is live and its callback, when present, is valid.
        if let Some(end_rq) = request.end_rq {
            unsafe { end_rq(request) };
        }
        0
    }

    unsafe fn close(&self, _dev: *mut device) -> c_int {
        0
    }

    unsafe fn flush(&self, _dev: *mut device) -> c_int {
        let mut state = self.state.lock().expect("test flash state lock");
        if fault_fires(&mut state).is_some() {
            return -libc::EIO;
        }
        0
    }
}

/// Make an erased request for `request`, used by tests that inspect the
/// backend directly.
///
/// # Safety
/// `request` is a live request.
pub unsafe fn set_erase(request: *mut device_request, segment: u16) {
    // SAFETY: the caller owns `request`.
    unsafe {
        (*request).flag = DeviceDirection::Erase as c_uint;
        (*request).paddr = device_address::from_segment_page(segment, 0);
        (*request).end_rq = None;
    }
}

/// Silence an unused import warning when the module is compiled without a
/// caller touching `c_void`.
#[allow(dead_code)]
fn _keeps_c_void(_: *mut c_void) {}
