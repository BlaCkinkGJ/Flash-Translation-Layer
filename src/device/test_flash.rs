//! Persistent, fault-injecting test backend for recovery tests.
//!
//! [`TestFlashState`] keeps the page contents and per-page program flags across
//! FTL open and close, so a test can abandon an FTL and reopen over the same
//! state. A fault at mutating operation `crash_at` can either drop the
//! operation or leave a partially programmed page or interrupted erase.

use core::ffi::{c_int, CStr};
use std::sync::{Arc, Mutex};

use crate::device::{
    device_address, Board, DeviceBackend, Geometry, DEVICE_PAGE_SIZE, PADDR_EMPTY,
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
    /// Page writes attempted so far, including journal record pages.
    pub writes: usize,
    /// Device flushes attempted so far.
    pub flushes: usize,
    /// Injected fault, or `None` for a clean run.
    pub fault: Option<Fault>,
    /// Whether a fault already stopped the device.
    pub crashed: bool,
    /// Reads attempted so far.
    pub reads: usize,
    /// Fail the one-based read number in this field with `EIO`.
    pub read_fail_at: Option<usize>,
    /// Fail the next write to this physical address once with `EIO`.
    pub fail_write_once: Option<u32>,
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
            writes: 0,
            flushes: 0,
            fault: None,
            crashed: false,
            reads: 0,
            read_fail_at: None,
            fail_write_once: None,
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
        self.fail_write_once = None;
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

impl DeviceBackend for TestFlash {
    fn open(&mut self, board: &mut Board, _name: Option<&CStr>, _flags: c_int) -> c_int {
        let state = self.state.lock().expect("test flash state lock");
        board.set_geometry(Geometry {
            nr_bus: 1,
            nr_chips: 1,
            nr_blocks: state.nr_segments,
            pages_per_block: state.pages_per_segment,
            page_size: state.page_size,
        });
        0
    }

    fn write(&mut self, _board: &Board, paddr: device_address, data: &[u8]) -> isize {
        let mut state = self.state.lock().expect("test flash state lock");
        if data.len() != state.page_size {
            return -(libc::EINVAL as isize);
        }
        let Ok((segment, page)) = locate(&state, paddr) else {
            return -(libc::EINVAL as isize);
        };
        state.writes += 1;
        if state.fail_write_once == Some(paddr.lpn) {
            state.fail_write_once = None;
            return -(libc::EIO as isize);
        }
        let page_size = state.page_size;
        if let Some(mode) = fault_fires(&mut state) {
            if mode == CrashMode::Partial {
                let half = page_size / 2;
                let index = state.index(segment, page);
                let start = index * page_size;
                state.pages[start..start + half].copy_from_slice(&data[..half]);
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
        state.pages[start..start + page_size].copy_from_slice(data);
        state.page_size as isize
    }

    fn read(&self, _board: &Board, paddr: device_address, data: &mut [u8]) -> isize {
        let mut state = self.state.lock().expect("test flash state lock");
        if data.len() != state.page_size {
            return -(libc::EINVAL as isize);
        }
        state.reads += 1;
        if state.read_fail_at == Some(state.reads) {
            return -(libc::EIO as isize);
        }
        let Ok((segment, page)) = locate(&state, paddr) else {
            return -(libc::EINVAL as isize);
        };
        let page_size = state.page_size;
        let index = state.index(segment, page);
        let start = index * page_size;
        data.copy_from_slice(&state.pages[start..start + page_size]);
        state.page_size as isize
    }

    fn erase(&mut self, _board: &mut Board, paddr: device_address) -> c_int {
        let mut state = self.state.lock().expect("test flash state lock");
        let segment = paddr.block() as usize;
        if segment >= state.nr_segments {
            return -libc::EINVAL;
        }
        let page_size = state.page_size;
        let pages_per_segment = state.pages_per_segment;
        if let Some(mode) = fault_fires(&mut state) {
            if mode == CrashMode::Partial {
                (0..pages_per_segment / 2).for_each(|page| {
                    let index = state.index(segment, page);
                    let start = index * page_size;
                    state.pages[start..start + page_size].fill(0);
                    state.programmed[index] = false;
                });
            }
            return -libc::EIO;
        }
        (0..pages_per_segment).for_each(|page| {
            let index = state.index(segment, page);
            let start = index * page_size;
            state.pages[start..start + page_size].fill(0);
            state.programmed[index] = false;
        });
        0
    }

    fn close(&mut self, _board: &mut Board) -> c_int {
        0
    }

    fn flush(&mut self, _board: &Board) -> c_int {
        let mut state = self.state.lock().expect("test flash state lock");
        state.flushes += 1;
        if fault_fires(&mut state).is_some() {
            return -libc::EIO;
        }
        0
    }
}
