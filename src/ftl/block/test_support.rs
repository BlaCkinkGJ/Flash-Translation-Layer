//! Test backend and fixture for the block FTL.
//!
//! The backend is a small in-memory NAND model. It enforces whole-page
//! transfers, strictly increasing contiguous page programs per segment
//! between erases, and injection of an upcoming write or erase failure. The
//! store survives a clean FTL close and reopen so checkpoint tests read back
//! the pages the backend actually holds.

use core::ffi::c_int;
use std::collections::HashMap;
use std::ffi::CStr;
use std::sync::{Arc, Mutex};

use crate::device::{device_address, Board, Device, DeviceBackend, Geometry, PADDR_EMPTY};
use crate::ftl::block::{merge, read, write, BlockFtl};

use anyhow::Result;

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
    nr_segments: usize,
    pages_per_segment: usize,
    page_size: usize,
    bad_segments: Vec<u32>,
}

impl DeviceBackend for TestBackend {
    fn open(&mut self, board: &mut Board, _name: Option<&CStr>, _flags: c_int) -> c_int {
        board.set_geometry(Geometry {
            nr_bus: 1,
            nr_chips: 1,
            nr_blocks: self.nr_segments,
            pages_per_block: self.pages_per_segment,
            page_size: self.page_size,
        });
        board.release_badseg_bitmap();
        if !self.bad_segments.is_empty() && !board.allocate_badseg_bitmap() {
            return -libc::ENOMEM;
        }
        self.bad_segments
            .iter()
            .for_each(|&segment| board.mark_bad_segment(segment as usize));
        0
    }

    fn write(&mut self, board: &Board, paddr: device_address, data: &[u8]) -> isize {
        if paddr.lpn == PADDR_EMPTY {
            return -(libc::EINVAL as isize);
        }
        if data.len() != self.page_size || data.len() != board.page_size() {
            return -(libc::EINVAL as isize);
        }
        let segment = paddr.block();
        let page = paddr.segment_page();
        if segment as usize >= self.nr_segments || page as usize >= self.pages_per_segment {
            return -(libc::EINVAL as isize);
        }

        let mut state = self.state.lock().unwrap();
        let key = (segment, page);
        if state.pages.contains_key(&key) {
            return -(libc::EINVAL as isize);
        }
        if page != state.next_page[segment as usize] {
            return -(libc::EINVAL as isize);
        }
        if consume_failure(&mut state.fail_write_in) {
            state.next_page[segment as usize] = page + 1;
            return -(libc::EIO as isize);
        }
        state.pages.insert(key, data.to_vec());
        state.next_page[segment as usize] = page + 1;
        state.writes += 1;
        self.page_size as isize
    }

    fn read(&self, board: &Board, paddr: device_address, data: &mut [u8]) -> isize {
        if paddr.lpn == PADDR_EMPTY
            || data.len() != self.page_size
            || data.len() != board.page_size()
        {
            return -(libc::EINVAL as isize);
        }
        let segment = paddr.block();
        let page = paddr.segment_page();
        if segment as usize >= self.nr_segments || page as usize >= self.pages_per_segment {
            return -(libc::EINVAL as isize);
        }
        let state = self.state.lock().unwrap();
        match state.pages.get(&(segment, page)) {
            Some(stored) => data.copy_from_slice(stored),
            None => data.fill(0),
        }
        self.page_size as isize
    }

    fn erase(&mut self, _board: &mut Board, paddr: device_address) -> c_int {
        if paddr.lpn == PADDR_EMPTY {
            return -libc::EINVAL;
        }
        let segment = paddr.block();
        if segment as usize >= self.nr_segments {
            return -libc::EINVAL;
        }
        let mut state = self.state.lock().unwrap();
        if consume_failure(&mut state.fail_erase_in) {
            return -libc::EIO;
        }
        state
            .pages
            .retain(|(stored_segment, _), _| *stored_segment != segment);
        state.next_page[segment as usize] = 0;
        state.erases += 1;
        0
    }

    fn close(&mut self, board: &mut Board) -> c_int {
        board.release_badseg_bitmap();
        0
    }
}

/// A block FTL over a test backend, with lifecycle cleanup.
pub(crate) struct BlockFixture {
    pub(crate) ftl: Box<BlockFtl>,
    state: Arc<Mutex<BackendState>>,
    opened: bool,
}

impl BlockFixture {
    pub(crate) fn new(nr_segments: usize, pages_per_segment: usize) -> Self {
        Self::with_config(TestConfig::new(nr_segments, pages_per_segment))
    }

    pub(crate) fn with_config(config: TestConfig) -> Self {
        let state = Arc::new(Mutex::new(BackendState {
            pages: HashMap::new(),
            next_page: vec![0; config.nr_segments],
            writes: 0,
            erases: 0,
            fail_write_in: None,
            fail_erase_in: None,
        }));
        let backend = TestBackend {
            state: Arc::clone(&state),
            nr_segments: config.nr_segments,
            pages_per_segment: config.pages_per_segment,
            page_size: config.page_size,
            bad_segments: config.bad_segments,
        };
        let ftl = Box::new(BlockFtl::new());
        ftl.install_device(Device::new(backend));
        Self {
            ftl,
            state,
            opened: false,
        }
    }

    pub(crate) fn open(&mut self, name: Option<&CStr>) -> c_int {
        let ret = crate::ftl::block::core::open(&mut self.ftl, name, libc::O_CREAT | libc::O_RDWR);
        if ret == 0 {
            self.opened = true;
        }
        ret
    }

    pub(crate) fn close(&mut self) -> c_int {
        self.opened = false;
        crate::ftl::block::core::close(&mut self.ftl)
    }

    pub(crate) fn write_at(&mut self, offset: usize, data: &[u8]) -> Result<usize> {
        write::write_range(&mut self.ftl, offset, data)
    }

    pub(crate) fn read_at(&mut self, offset: usize, buffer: &mut [u8]) -> Result<usize> {
        read::read_range(&self.ftl, offset, buffer)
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
    }
}
