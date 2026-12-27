//! Native device layer shared by the page FTL and the device backends.
//!
//! This module owns the geometry, bad-segment bitmap and the [`DeviceBackend`]
//! interface between the page FTL and one backend. Backends implement the safe
//! trait with slices and a mutable `&mut self`, so requests carry no C structs
//! or callbacks between layers.
//!
//! The public C ABI lives only at the flash boundary. Device backends are
//! selected by [`DeviceModule`] when the page FTL is built and are not exposed
//! as C symbols.

pub mod ramdisk;

#[cfg(feature = "bluedbm")]
pub mod bluedbm;
#[cfg(feature = "file")]
pub mod file;
#[cfg(feature = "raspberry")]
pub mod raspberry;
#[cfg(feature = "zone")]
pub mod zone;

use core::ffi::{c_int, c_uint};
use std::ffi::CStr;
use std::io;

use crate::bits;

/// C's `PADDR_EMPTY`: the "physical address not assigned" sentinel.
pub const PADDR_EMPTY: u32 = u32::MAX;

/// `DEVICE_NR_*_BITS` and `DEVICE_PAGE_SIZE`, generated from `ftl.yaml` by
/// `tools/gen_config.py`.
///
/// Geometry stays compile-time: the address shifts and masks derive from it.
/// The cargo feature matches the `USE_*_DEVICE` switch. `make config`
/// regenerates them. `make check-config` fails when stale.
pub use crate::ftl_config::{
    DEVICE_NR_BLOCKS_BITS, DEVICE_NR_BUS_BITS, DEVICE_NR_CHIPS_BITS, DEVICE_NR_PAGES_BITS,
    DEVICE_PAGE_SIZE,
};

const BUS_SHIFT: u32 = 0;
const CHIP_SHIFT: u32 = DEVICE_NR_BUS_BITS;
const PAGE_SHIFT: u32 = DEVICE_NR_BUS_BITS + DEVICE_NR_CHIPS_BITS;
const BLOCK_SHIFT: u32 = PAGE_SHIFT + DEVICE_NR_PAGES_BITS;

const BUS_MASK: u32 = (1u32 << DEVICE_NR_BUS_BITS) - 1;
const CHIP_MASK: u32 = (1u32 << DEVICE_NR_CHIPS_BITS) - 1;
const PAGE_MASK: u32 = (1u32 << DEVICE_NR_PAGES_BITS) - 1;
const BLOCK_MASK: u32 = (1u32 << DEVICE_NR_BLOCKS_BITS) - 1;

/// Device backends selectable by the page FTL module flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceModule {
    /// RAM disk backend.
    Ramdisk = 0,
    /// `BlueDBM` backend.
    Bluedbm = 1,
    /// Zoned block device backend.
    Zone = 2,
    /// Raspberry Pi NAND backend.
    Raspberry = 3,
    /// Persistent file-backed flash device.
    File = 4,
}

/// Number of device modules.
pub const DEVICE_MODULE_COUNT: usize = 5;

impl DeviceModule {
    /// Map the module number the page FTL receives to a device module, or
    /// `None` when it is out of range.
    #[must_use]
    pub const fn from_modnum(modnum: u64) -> Option<Self> {
        match modnum {
            0 => Some(DeviceModule::Ramdisk),
            1 => Some(DeviceModule::Bluedbm),
            2 => Some(DeviceModule::Zone),
            3 => Some(DeviceModule::Raspberry),
            4 => Some(DeviceModule::File),
            _ => None,
        }
    }
}

#[cfg(test)]
pub mod test_flash;

/// Request direction used by the page FTL request layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceDirection {
    /// Program a page.
    Write = 0,
    /// Read a page.
    Read = 1,
    /// Erase a segment.
    Erase = 2,
}

impl DeviceDirection {
    /// Map a stored direction word to a direction.
    #[must_use]
    pub const fn from_flag(flag: c_uint) -> Option<Self> {
        match flag {
            0 => Some(DeviceDirection::Write),
            1 => Some(DeviceDirection::Read),
            2 => Some(DeviceDirection::Erase),
            _ => None,
        }
    }
}

impl From<DeviceDirection> for c_uint {
    fn from(direction: DeviceDirection) -> Self {
        direction as c_uint
    }
}

/// Packed physical device address.
///
/// The low bits are bus, chip and page within a block, and the remaining bits
/// carry the segment (`block`) number. The layout follows the generated
/// geometry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
// Mirrors C's `device_address` name so every layer uses the same spelling.
#[allow(non_camel_case_types)]
pub struct device_address {
    /// Packed address word.
    pub lpn: u32,
}

impl device_address {
    /// Pack a physical address.
    #[must_use]
    pub const fn new(bus: u32, chip: u32, block: u32, page: u32) -> Self {
        Self {
            lpn: ((bus & BUS_MASK) << BUS_SHIFT)
                | ((chip & CHIP_MASK) << CHIP_SHIFT)
                | ((page & PAGE_MASK) << PAGE_SHIFT)
                | ((block & BLOCK_MASK) << BLOCK_SHIFT),
        }
    }

    /// Pack a segment-local page index.
    ///
    /// The segment number is truncated to 16 bits, matching the C layout.
    #[must_use]
    pub const fn from_segment_page(segment: u16, page: u32) -> Self {
        Self {
            lpn: ((segment as u32) << BLOCK_SHIFT) | page,
        }
    }

    /// Pack a segment and a segment-local page without the `u16` truncation
    /// of [`Self::from_segment_page`].
    #[must_use]
    pub const fn from_segment(segment: u32, page: u32) -> Self {
        Self {
            lpn: ((segment & BLOCK_MASK) << BLOCK_SHIFT) | (page & ((1u32 << BLOCK_SHIFT) - 1)),
        }
    }

    /// Bus (channel) of this address.
    #[must_use]
    pub const fn bus(&self) -> u32 {
        (self.lpn >> BUS_SHIFT) & BUS_MASK
    }

    /// Chip (way) of this address.
    #[must_use]
    pub const fn chip(&self) -> u32 {
        (self.lpn >> CHIP_SHIFT) & CHIP_MASK
    }

    /// Page within the block.
    #[must_use]
    pub const fn page(&self) -> u32 {
        (self.lpn >> PAGE_SHIFT) & PAGE_MASK
    }

    /// Block (segment) of this address.
    #[must_use]
    pub const fn block(&self) -> u32 {
        (self.lpn >> BLOCK_SHIFT) & BLOCK_MASK
    }

    /// Page index inside the segment.
    #[must_use]
    pub const fn segment_page(&self) -> u32 {
        self.lpn & ((1 << BLOCK_SHIFT) - 1)
    }
}

impl core::fmt::Display for device_address {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}", self.lpn)
    }
}

impl From<u32> for device_address {
    fn from(lpn: u32) -> Self {
        Self { lpn }
    }
}

impl From<device_address> for u32 {
    fn from(address: device_address) -> Self {
        address.lpn
    }
}

/// Geometry a backend installs on `open`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Geometry {
    /// Buses (channels).
    pub nr_bus: usize,
    /// Chips (ways) per bus.
    pub nr_chips: usize,
    /// Blocks (segments) in the package.
    pub nr_blocks: usize,
    /// Pages in one block.
    pub pages_per_block: usize,
    /// Bytes in one page.
    pub page_size: usize,
}

/// Native device state shared with a backend: geometry and bad-segment bitmap.
///
/// Backends update geometry during `open` and read it for address validation.
/// The FTL owns the bitmap and passes `&mut Board` during erase so a backend can
/// mark a failed segment bad.
#[derive(Debug, Default)]
pub struct Board {
    geometry: Geometry,
    badseg_bitmap: Vec<u64>,
}

impl Board {
    /// Set the full geometry during backend open.
    pub fn set_geometry(&mut self, geometry: Geometry) {
        self.geometry = geometry;
    }

    /// Replace the block count after the zoned backend learns its zone count.
    pub fn set_nr_blocks(&mut self, nr_blocks: usize) {
        self.geometry.nr_blocks = nr_blocks;
    }

    /// Number of segments in the board.
    #[must_use]
    pub fn nr_segments(&self) -> usize {
        self.geometry.nr_blocks
    }

    /// Number of blocks (buses times chips) in one segment.
    #[must_use]
    pub fn blocks_per_segment(&self) -> usize {
        self.geometry.nr_bus * self.geometry.nr_chips
    }

    /// Number of pages in one segment.
    #[must_use]
    pub fn pages_per_segment(&self) -> usize {
        self.blocks_per_segment() * self.geometry.pages_per_block
    }

    /// Bytes in one page.
    #[must_use]
    pub fn page_size(&self) -> usize {
        self.geometry.page_size
    }

    /// Bytes in the whole board.
    #[must_use]
    pub fn total_size(&self) -> usize {
        self.nr_segments() * self.pages_per_segment() * self.page_size()
    }

    /// Pages in the whole board.
    ///
    /// # Panics
    /// When the page size is zero.
    #[must_use]
    pub fn total_pages(&self) -> usize {
        self.total_size() / self.page_size()
    }

    /// Allocate a fresh zeroed bad-segment bitmap for the current segment
    /// count. Returns `false` when allocation fails.
    pub fn allocate_badseg_bitmap(&mut self) -> bool {
        self.release_badseg_bitmap();
        let words = self.nr_segments().div_ceil(bits::BITS_PER_UINT64);
        let mut bitmap = Vec::new();
        if bitmap.try_reserve_exact(words).is_err() {
            return false;
        }
        bitmap.resize(words, 0);
        self.badseg_bitmap = bitmap;
        true
    }

    /// Release the bad-segment bitmap.
    pub fn release_badseg_bitmap(&mut self) {
        self.badseg_bitmap = Vec::new();
    }

    /// Number of words in the bad-segment bitmap, for tests.
    #[cfg(test)]
    #[must_use]
    pub fn badseg_bitmap_len(&self) -> usize {
        self.badseg_bitmap.len()
    }

    /// Whether `segnum` is marked bad. A missing bitmap means no bad segment.
    #[must_use]
    pub fn is_bad_segment(&self, segnum: usize) -> bool {
        !self.badseg_bitmap.is_empty() && bits::get_bit(&self.badseg_bitmap, segnum as u64)
    }

    /// Mark `segnum` bad. A missing bitmap makes this a no-op.
    pub fn mark_bad_segment(&mut self, segnum: usize) {
        if self.badseg_bitmap.is_empty() {
            return;
        }
        bits::set_bit(&mut self.badseg_bitmap, segnum as u64);
    }
}

/// Safe backend interface used by the page FTL.
///
/// Implementations receive the geometry through [`Board`] and transfer whole
/// pages as slices. Read takes `&self`, while operations that change backend
/// state take `&mut self`.
pub trait DeviceBackend: Send + 'static {
    /// Open the backend and initialize its geometry and buffers.
    fn open(&mut self, board: &mut Board, name: Option<&CStr>, flags: c_int) -> c_int;

    /// Program one page of `data` at `paddr`.
    fn write(&mut self, board: &Board, paddr: device_address, data: &[u8]) -> isize;

    /// Read one page into `data` from `paddr`.
    fn read(&self, board: &Board, paddr: device_address, data: &mut [u8]) -> isize;

    /// Erase the segment holding `paddr`.
    fn erase(&mut self, board: &mut Board, paddr: device_address) -> c_int;

    /// Close the backend and release its buffers.
    fn close(&mut self, board: &mut Board) -> c_int;

    /// Make earlier writes durable. Backends without a flush primitive return
    /// success.
    fn flush(&mut self, _board: &Board) -> c_int {
        0
    }
}

/// Device wrapper around one backend and its geometry.
pub struct Device {
    board: Board,
    backend: Box<dyn DeviceBackend>,
}

impl Device {
    /// Build a device around `backend`.
    #[must_use]
    pub fn new<B: DeviceBackend>(backend: B) -> Self {
        Self {
            board: Board::default(),
            backend: Box::new(backend),
        }
    }

    /// The device board.
    #[must_use]
    pub fn board(&self) -> &Board {
        &self.board
    }

    /// Mutable board access for tests that narrow geometry.
    #[cfg(test)]
    pub fn board_mut(&mut self) -> &mut Board {
        &mut self.board
    }

    /// Number of segments on the board.
    #[must_use]
    pub fn nr_segments(&self) -> usize {
        self.board.nr_segments()
    }

    /// Blocks (buses times chips) in one segment.
    #[cfg(any(feature = "bluedbm", feature = "raspberry"))]
    #[must_use]
    pub fn blocks_per_segment(&self) -> usize {
        self.board.blocks_per_segment()
    }

    /// Pages in one segment.
    #[must_use]
    pub fn pages_per_segment(&self) -> usize {
        self.board.pages_per_segment()
    }

    /// Bytes in one page.
    #[must_use]
    pub fn page_size(&self) -> usize {
        self.board.page_size()
    }

    /// Bytes in the whole board.
    #[must_use]
    pub fn total_size(&self) -> usize {
        self.board.total_size()
    }

    /// Pages in the whole board.
    #[must_use]
    pub fn total_pages(&self) -> usize {
        self.board.total_pages()
    }

    /// Whether `segnum` is marked bad.
    #[must_use]
    pub fn is_bad_segment(&self, segnum: usize) -> bool {
        self.board.is_bad_segment(segnum)
    }

    /// Open the backend.
    ///
    /// # Errors
    /// Returns the backend's non-zero status.
    pub fn open(&mut self, name: Option<&CStr>, flags: c_int) -> Result<(), c_int> {
        let ret = self.backend.open(&mut self.board, name, flags);
        if ret == 0 {
            Ok(())
        } else {
            Err(ret)
        }
    }

    /// Close the backend.
    pub fn close(&mut self) -> c_int {
        self.backend.close(&mut self.board)
    }

    /// Read one physical page into `buffer`.
    ///
    /// # Errors
    /// Returns the backend's negated error code when it reports one.
    pub fn read_page(&self, paddr: device_address, buffer: &mut [u8]) -> io::Result<()> {
        debug_assert_eq!(buffer.len(), self.page_size());
        let ret = self.backend.read(&self.board, paddr, buffer);
        if ret < 0 {
            return Err(io::Error::from_raw_os_error((-ret) as i32));
        }
        Ok(())
    }

    /// Write one physical page from `buffer`.
    ///
    /// # Errors
    /// Returns the backend's negated error when it reports one, and `EIO` when
    /// the backend reports a short write.
    pub fn write_page(&mut self, paddr: device_address, buffer: &[u8]) -> io::Result<()> {
        let page_size = self.page_size();
        debug_assert_eq!(buffer.len(), page_size);
        let ret = self.backend.write(&self.board, paddr, buffer);
        if ret != page_size as isize {
            let errno = if ret < 0 { -ret as i32 } else { libc::EIO };
            return Err(io::Error::from_raw_os_error(errno));
        }
        Ok(())
    }

    /// Erase the segment at `paddr`.
    ///
    /// # Errors
    /// Returns the backend's negated error when it reports one, and `EIO` when
    /// it reports a non-negative failure.
    pub fn erase_segment(&mut self, paddr: device_address) -> io::Result<()> {
        let ret = self.backend.erase(&mut self.board, paddr);
        if ret != 0 {
            let errno = if ret < 0 { -ret } else { libc::EIO };
            return Err(io::Error::from_raw_os_error(errno));
        }
        Ok(())
    }

    /// Flush earlier writes.
    ///
    /// # Errors
    /// Returns the backend's negated error when it reports one, and `EIO` when
    /// it reports a non-negative failure.
    pub fn flush(&mut self) -> io::Result<()> {
        let ret = self.backend.flush(&self.board);
        if ret == 0 {
            Ok(())
        } else {
            let errno = if ret < 0 { -ret } else { libc::EIO };
            Err(io::Error::from_raw_os_error(errno))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_packing_matches_the_bit_layout() {
        let addr = device_address::new(1, 2, 3, 4);
        assert_eq!(addr.bus(), 1);
        assert_eq!(addr.chip(), 2);
        assert_eq!(addr.block(), 3);
        assert_eq!(addr.page(), 4);
    }

    #[test]
    fn segment_page_uses_the_low_address_bits() {
        let addr = device_address::from_segment_page(5, 7);
        assert_eq!(addr.block(), 5);
        assert_eq!(addr.segment_page(), 7);
    }

    #[test]
    fn board_geometry_derives_page_and_byte_counts() {
        let mut board = Board::default();
        board.set_geometry(Geometry {
            nr_bus: 2,
            nr_chips: 2,
            nr_blocks: 4,
            pages_per_block: 8,
            page_size: 512,
        });
        assert_eq!(board.nr_segments(), 4);
        assert_eq!(board.blocks_per_segment(), 4);
        assert_eq!(board.pages_per_segment(), 32);
        assert_eq!(board.page_size(), 512);
        assert_eq!(board.total_size(), 4 * 32 * 512);
        assert_eq!(board.total_pages(), 4 * 32);
    }

    #[test]
    fn board_marks_and_clears_bad_segments() {
        let mut board = Board::default();
        board.set_geometry(Geometry {
            nr_blocks: 2,
            ..Geometry::default()
        });
        assert!(!board.is_bad_segment(1));
        assert!(board.allocate_badseg_bitmap());
        board.mark_bad_segment(1);
        assert!(board.is_bad_segment(1));
        assert!(!board.is_bad_segment(0));
        board.release_badseg_bitmap();
        assert!(!board.is_bad_segment(1));
    }

    #[test]
    fn module_numbers_map_to_backends() {
        assert_eq!(DeviceModule::from_modnum(0), Some(DeviceModule::Ramdisk));
        assert_eq!(DeviceModule::from_modnum(3), Some(DeviceModule::Raspberry));
        assert_eq!(DeviceModule::from_modnum(4), Some(DeviceModule::File));
        assert_eq!(DeviceModule::from_modnum(5), None);
    }
}
