//! In-memory ramdisk backend.
//!
//! [`Ramdisk`] stores every page in a byte buffer and tracks programmed pages
//! with an `is_used` bitmap. A page is written at most once between erases, and
//! an erase zeroes a whole segment. This is the default backend.

use core::ffi::c_int;
use std::ffi::CStr;

use crate::bits;
use crate::device::{
    device_address, Board, DeviceBackend, Geometry, DEVICE_NR_BUS_BITS, DEVICE_NR_CHIPS_BITS,
    DEVICE_NR_PAGES_BITS, DEVICE_PAGE_SIZE, PADDR_EMPTY,
};
use crate::{pr_err, pr_info};

/// Number of blocks (segments) on the ramdisk.
const RAMDISK_NR_BLOCKS: usize = 64;

/// In-memory page store for the default backend.
pub struct Ramdisk {
    buffer: Vec<u8>,
    is_used: Vec<u64>,
}

impl Ramdisk {
    /// An unopened ramdisk with no storage allocated.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            buffer: Vec::new(),
            is_used: Vec::new(),
        }
    }

    fn index(&self, board: &Board, paddr: device_address) -> Result<usize, isize> {
        if paddr.lpn == PADDR_EMPTY {
            pr_err!("physical address is not specified");
            return Err(-(libc::EINVAL as isize));
        }
        let lpn = paddr.lpn as usize;
        let capacity = self.buffer.len() / board.page_size().max(1);
        if lpn >= capacity {
            pr_err!("invalid page address (lpn: {}, max: {})", lpn, capacity);
            return Err(-(libc::EINVAL as isize));
        }
        Ok(lpn)
    }
}

impl DeviceBackend for Ramdisk {
    fn open(&mut self, board: &mut Board, _name: Option<&CStr>, _flags: c_int) -> c_int {
        board.set_geometry(Geometry {
            nr_bus: 1usize << DEVICE_NR_BUS_BITS,
            nr_chips: 1usize << DEVICE_NR_CHIPS_BITS,
            nr_blocks: RAMDISK_NR_BLOCKS,
            pages_per_block: 1usize << DEVICE_NR_PAGES_BITS,
            page_size: DEVICE_PAGE_SIZE,
        });

        let size = board.total_size();
        let total_pages = board.total_pages();
        let buffer = vec![0u8; size];
        let is_used = vec![0u64; total_pages.div_ceil(bits::BITS_PER_UINT64)];
        if !board.allocate_badseg_bitmap() {
            pr_err!("memory allocation failed");
            return -libc::ENOMEM;
        }
        self.buffer = buffer;
        self.is_used = is_used;
        pr_info!("ramdisk generated (size: {} bytes)", size);
        0
    }

    fn write(&mut self, board: &Board, paddr: device_address, data: &[u8]) -> isize {
        let page_size = board.page_size();
        if data.len() != page_size {
            pr_err!(
                "data write size is must be {} (current: {})",
                page_size,
                data.len()
            );
            return -(libc::EINVAL as isize);
        }
        let lpn = match self.index(board, paddr) {
            Ok(lpn) => lpn,
            Err(err) => return err,
        };
        if bits::get_bit(&self.is_used, lpn as u64) {
            pr_err!("you overwrite the already written page");
            return -(libc::EINVAL as isize);
        }
        bits::set_bit(&mut self.is_used, lpn as u64);
        let start = lpn * page_size;
        self.buffer[start..start + page_size].copy_from_slice(data);
        data.len() as isize
    }

    fn read(&self, board: &Board, paddr: device_address, data: &mut [u8]) -> isize {
        let page_size = board.page_size();
        if data.len() != page_size {
            pr_err!(
                "data read size is must be {} (current: {})",
                page_size,
                data.len()
            );
            return -(libc::EINVAL as isize);
        }
        let lpn = match self.index(board, paddr) {
            Ok(lpn) => lpn,
            Err(err) => return err,
        };
        let start = lpn * page_size;
        data.copy_from_slice(&self.buffer[start..start + page_size]);
        data.len() as isize
    }

    fn erase(&mut self, board: &mut Board, paddr: device_address) -> c_int {
        let segnum = (paddr.block() & 0xffff) as usize;
        let nr_segments = board.nr_segments();
        if segnum >= nr_segments {
            pr_err!(
                "invalid segment detected (segnum: {}, max: {})",
                segnum,
                nr_segments
            );
            return -libc::EINVAL;
        }
        let page_size = board.page_size();
        let nr_pages = board.pages_per_segment();
        let start_lpn = device_address::new(0, 0, segnum as u32, 0).lpn;
        (start_lpn..start_lpn + nr_pages as u32).for_each(|lpn| {
            let start = lpn as usize * page_size;
            self.buffer[start..start + page_size].fill(0);
            bits::reset_bit(&mut self.is_used, lpn as u64);
        });
        0
    }

    fn close(&mut self, board: &mut Board) -> c_int {
        board.release_badseg_bitmap();
        self.buffer = Vec::new();
        self.is_used = Vec::new();
        0
    }

    /// The store is memory, so every completed write is already visible.
    /// Durability across a power loss belongs to a persistent backend.
    fn flush(&mut self, _board: &Board) -> c_int {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::Device;

    fn opened(nr_segments: usize) -> Device {
        let mut dev = Device::new(Ramdisk::new());
        dev.open(None, libc::O_CREAT | libc::O_RDWR)
            .expect("ramdisk open");
        dev.board_mut().set_geometry(Geometry {
            nr_bus: 1,
            nr_chips: 1,
            nr_blocks: nr_segments,
            pages_per_block: 4,
            page_size: DEVICE_PAGE_SIZE,
        });
        dev
    }

    #[must_use]
    fn page_pattern(byte: u8) -> Vec<u8> {
        vec![byte; DEVICE_PAGE_SIZE]
    }

    #[test]
    fn open_installs_the_default_geometry() {
        let mut dev = Device::new(Ramdisk::new());
        dev.open(None, libc::O_CREAT | libc::O_RDWR)
            .expect("ramdisk open");
        assert_eq!(dev.nr_segments(), RAMDISK_NR_BLOCKS);
        assert_eq!(dev.page_size(), DEVICE_PAGE_SIZE);
        let expected = RAMDISK_NR_BLOCKS
            * (1usize << DEVICE_NR_BUS_BITS)
            * (1usize << DEVICE_NR_CHIPS_BITS)
            * (1usize << DEVICE_NR_PAGES_BITS)
            * DEVICE_PAGE_SIZE;
        assert_eq!(dev.total_size(), expected);
    }

    #[test]
    fn write_read_and_erase_round_trip() {
        let mut dev = opened(2);
        let paddr = device_address::from(1u32);
        let payload = page_pattern(0x5a);
        dev.write_page(paddr, &payload).expect("write");

        let mut readback = vec![0u8; DEVICE_PAGE_SIZE];
        dev.read_page(paddr, &mut readback).expect("read");
        assert_eq!(readback, payload);

        let err = dev.write_page(paddr, &payload).expect_err("overwrite");
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));

        dev.erase_segment(device_address::new(0, 0, 0, 0))
            .expect("erase");
        let mut cleared = vec![0xffu8; DEVICE_PAGE_SIZE];
        dev.read_page(paddr, &mut cleared)
            .expect("read after erase");
        assert!(cleared.iter().all(|byte| *byte == 0));
        dev.write_page(paddr, &payload).expect("write after erase");
    }

    #[test]
    fn bad_page_and_segment_addresses_are_refused() {
        let mut dev = opened(1);
        let payload = page_pattern(0);
        let err = dev
            .write_page(device_address::from(PADDR_EMPTY), &payload)
            .expect_err("empty address");
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
        let err = dev
            .erase_segment(device_address::from_segment_page(1, 0))
            .expect_err("out of range segment");
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
    }

    #[test]
    fn close_releases_storage_and_refuses_further_writes() {
        let mut dev = opened(1);
        let page = page_pattern(0x33);
        dev.write_page(device_address::new(0, 0, 0, 0), &page)
            .expect("write");
        assert_eq!(dev.close(), 0);
        let err = dev
            .write_page(device_address::new(0, 0, 0, 0), &page)
            .expect_err("closed");
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
    }
}
