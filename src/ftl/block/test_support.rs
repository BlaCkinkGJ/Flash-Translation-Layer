//! Test backend and fixture for the block FTL.
//!
//! The backend is a small in-memory NAND model with a whole-page request
//! contract. It can enforce strictly increasing contiguous page programs per
//! segment between erases, fail a chosen upcoming write or erase, and preserve
//! its store across a clean FTL close and reopen so checkpoint tests read back
//! the real programmed pages.

use ::core::ffi::{c_char, c_int};
use ::core::ptr;
use ::core::slice;
use anyhow::Result;
use std::collections::HashMap;
use std::ffi::CStr;
use std::sync::{Arc, Mutex};

use crate::bits;
use crate::device::ramdisk::Ramdisk;
use crate::device::{
    device, device_request, DeviceDirection, DeviceModule, DeviceOperations, PADDR_EMPTY,
};
use crate::ftl::block::{core, merge, read, write, BlockFtl};
use crate::pr_err;

/// Configuration for [`BlockFixture`].
#[derive(Clone, Debug)]
pub(crate) struct TestConfig {
    pub(crate) nr_segments: usize,
    pub(crate) pages_per_segment: usize,
    pub(crate) page_size: usize,
    pub(crate) bad_segments: Vec<u32>,
}

impl TestConfig {
    pub(crate) fn new(nr_segments: usize, pages_per_segment: usize) -> Self {
        Self {
            nr_segments,
            pages_per_segment,
            page_size: 64,
            bad_segments: Vec::new(),
        }
    }

    pub(crate) fn bad_segment(mut self, segment: u32) -> Self {
        self.bad_segments.push(segment);
        self
    }
}

/// Mutable test backend state shared with the fixture.
pub(crate) struct BackendState {
    pages: HashMap<(u32, u32), Vec<u8>>,
    next_page: Vec<u32>,
    pub(crate) writes: usize,
    pub(crate) erases: usize,
    pub(crate) fail_write_in: Option<usize>,
    pub(crate) fail_erase_in: Option<usize>,
}

fn consume_failure(slot: &mut Option<usize>) -> bool {
    match slot {
        Some(0) => {
            *slot = None;
            true
        }
        Some(remaining) => {
            *slot = Some(*remaining - 1);
            false
        }
        None => false,
    }
}

struct TestBackend {
    state: Arc<Mutex<BackendState>>,
    badseg: Box<[u64]>,
    nr_segments: usize,
    pages_per_segment: usize,
    page_size: usize,
}

impl DeviceOperations for TestBackend {
    unsafe fn open(&self, dev: *mut device, _name: *const c_char, _flags: c_int) -> c_int {
        (*dev).info.nr_bus = 1;
        (*dev).info.nr_chips = 1;
        (*dev).info.package.nr_blocks = self.nr_segments;
        (*dev).info.package.block.nr_pages = self.pages_per_segment;
        (*dev).info.package.block.page.size = self.page_size;
        (*dev).badseg_bitmap = self.badseg.as_ptr() as *mut u64;
        0
    }

    unsafe fn write(&self, _dev: *mut device, request: *mut device_request) -> isize {
        if (*request).data.is_null() {
            pr_err!("test backend write data is NULL");
            return -(libc::ENODATA as isize);
        }
        if (*request).direction() != Some(DeviceDirection::Write) {
            return -(libc::EINVAL as isize);
        }
        if (*request).paddr.lpn == PADDR_EMPTY {
            return -(libc::EINVAL as isize);
        }
        if (*request).data_len != self.page_size {
            return -(libc::EINVAL as isize);
        }
        let segment = (*request).paddr.block();
        let page = (*request).paddr.segment_page();
        if segment as usize >= self.nr_segments || page as usize >= self.pages_per_segment {
            return -(libc::EINVAL as isize);
        }

        let mut state = self.state.lock().unwrap();
        let key = (segment, page);
        if state.pages.contains_key(&key) {
            pr_err!("test backend refuses to program page twice ({:?})", key);
            return -(libc::EINVAL as isize);
        }
        if page != state.next_page[segment as usize] {
            pr_err!(
                "test backend refuses non-contiguous page (segment {}, page {}, expected {})",
                segment,
                page,
                state.next_page[segment as usize]
            );
            return -(libc::EINVAL as isize);
        }
        if consume_failure(&mut state.fail_write_in) {
            // A failed program retires the attempted page at the segment's
            // write pointer, so a retry starts at the next page.
            state.next_page[segment as usize] = page + 1;
            return -(libc::EIO as isize);
        }
        let data = slice::from_raw_parts((*request).data as *const u8, self.page_size).to_vec();
        state.pages.insert(key, data);
        state.next_page[segment as usize] = page + 1;
        state.writes += 1;
        drop(state);

        if let Some(end_rq) = (*request).end_rq {
            end_rq(request);
        }
        self.page_size as isize
    }

    unsafe fn read(&self, _dev: *mut device, request: *mut device_request) -> isize {
        if (*request).data.is_null() {
            return -(libc::ENODATA as isize);
        }
        if (*request).direction() != Some(DeviceDirection::Read) {
            return -(libc::EINVAL as isize);
        }
        if (*request).paddr.lpn == PADDR_EMPTY || (*request).data_len != self.page_size {
            return -(libc::EINVAL as isize);
        }
        let segment = (*request).paddr.block();
        let page = (*request).paddr.segment_page();
        if segment as usize >= self.nr_segments || page as usize >= self.pages_per_segment {
            return -(libc::EINVAL as isize);
        }
        let dst = slice::from_raw_parts_mut((*request).data as *mut u8, self.page_size);
        let state = self.state.lock().unwrap();
        match state.pages.get(&(segment, page)) {
            Some(data) => dst.copy_from_slice(data),
            None => dst.fill(0),
        }
        drop(state);

        if let Some(end_rq) = (*request).end_rq {
            end_rq(request);
        }
        self.page_size as isize
    }

    unsafe fn erase(&self, _dev: *mut device, request: *mut device_request) -> c_int {
        if (*request).direction() != Some(DeviceDirection::Erase) {
            return -libc::EINVAL;
        }
        if (*request).paddr.lpn == PADDR_EMPTY {
            return -libc::EINVAL;
        }
        let segment = (*request).paddr.block();
        if segment as usize >= self.nr_segments {
            return -libc::EINVAL;
        }

        let mut state = self.state.lock().unwrap();
        if consume_failure(&mut state.fail_erase_in) {
            return -libc::EIO;
        }
        state.pages.retain(|(seg, _), _| *seg != segment);
        state.next_page[segment as usize] = 0;
        state.erases += 1;
        drop(state);

        if let Some(end_rq) = (*request).end_rq {
            end_rq(request);
        }
        0
    }

    unsafe fn close(&self, dev: *mut device) -> c_int {
        if !dev.is_null() {
            (*dev).badseg_bitmap = ptr::null_mut();
        }
        0
    }

    unsafe fn flush(&self, _dev: *mut device) -> c_int {
        0
    }
}

/// A block FTL over a test backend, with lifecycle cleanup.
pub(crate) struct BlockFixture {
    pub(crate) ftl: Box<BlockFtl>,
    pub(crate) dev: *mut device,
    state: Arc<Mutex<BackendState>>,
    opened: bool,
}

impl BlockFixture {
    pub(crate) fn new(nr_segments: usize, pages_per_segment: usize) -> Self {
        Self::with_config(TestConfig::new(nr_segments, pages_per_segment))
    }

    pub(crate) fn with_config(config: TestConfig) -> Self {
        let mut dev: *mut device = ptr::null_mut();
        unsafe {
            assert_eq!(
                crate::device::ffi_device_module_init(DeviceModule::Ramdisk as u64, &mut dev, 0),
                0
            );
            (*dev).uninstall_backend::<Ramdisk>();
            (*dev).d_submodule_exit = None;
        }

        let state = Arc::new(Mutex::new(BackendState {
            pages: HashMap::new(),
            next_page: vec![0; config.nr_segments],
            writes: 0,
            erases: 0,
            fail_write_in: None,
            fail_erase_in: None,
        }));
        let mut badseg = vec![0u64; config.nr_segments.div_ceil(bits::BITS_PER_UINT64)];
        config.bad_segments.iter().for_each(|&segment| {
            assert!((segment as usize) < config.nr_segments);
            bits::set_bit(&mut badseg, segment as u64);
        });
        let backend = TestBackend {
            state: Arc::clone(&state),
            badseg: badseg.into_boxed_slice(),
            nr_segments: config.nr_segments,
            pages_per_segment: config.pages_per_segment,
            page_size: config.page_size,
        };
        unsafe {
            (*dev).install_backend(backend);
            (*dev).d_submodule_exit = None;
        }

        let mut ftl = Box::new(BlockFtl::new());
        ftl.dev = dev;
        Self {
            ftl,
            dev,
            state,
            opened: false,
        }
    }

    pub(crate) fn open(&mut self, name: Option<&CStr>) -> c_int {
        let name_ptr = name.map_or(ptr::null(), CStr::as_ptr);
        let ret = unsafe {
            core::open(
                ptr::addr_of_mut!(*self.ftl),
                name_ptr,
                libc::O_CREAT | libc::O_RDWR,
            )
        };
        if ret == 0 {
            self.opened = true;
        }
        ret
    }

    pub(crate) fn close(&mut self) -> c_int {
        self.opened = false;
        unsafe { core::close(ptr::addr_of_mut!(*self.ftl)) }
    }

    pub(crate) fn write_at(&mut self, offset: usize, data: &[u8]) -> Result<usize> {
        write::write_range(&mut self.ftl, offset, data)
    }

    pub(crate) fn read_at(&mut self, offset: usize, buffer: &mut [u8]) -> Result<usize> {
        read::read_range(&mut self.ftl, offset, buffer)
    }

    pub(crate) fn trim(&mut self) -> Result<()> {
        merge::trim_all(&mut self.ftl)
    }

    pub(crate) fn fail_write_in(&self, calls: usize) {
        self.state.lock().unwrap().fail_write_in = Some(calls);
    }

    pub(crate) fn fail_erase_in(&self, calls: usize) {
        self.state.lock().unwrap().fail_erase_in = Some(calls);
    }

    pub(crate) fn writes(&self) -> usize {
        self.state.lock().unwrap().writes
    }

    pub(crate) fn erases(&self) -> usize {
        self.state.lock().unwrap().erases
    }
}

impl Drop for BlockFixture {
    fn drop(&mut self) {
        if self.opened || !self.ftl.block_map.is_empty() {
            let _ = self.close();
        }
        unsafe {
            if !self.dev.is_null() {
                (*self.dev).d_submodule_exit = None;
                (*self.dev).uninstall_backend::<TestBackend>();
                let _ = crate::device::ffi_device_module_exit(self.dev);
            }
        }
    }
}
