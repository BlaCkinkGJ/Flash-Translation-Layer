//! Page FTL read path.
//!
//! [`read_page`] resolves the logical page and in-page offset, looks the
//! physical address up in the L2P table, serves an unmapped page with zeros and
//! rejects a read running past the page. A mapped read reads the whole page
//! through the safe device layer into the caller's buffer, or into a scratch
//! buffer for a partial page and then copies the requested subrange out.

use std::io;

use crate::device::{device_address, DeviceBackend, PADDR_EMPTY};
use crate::ftl::{PageFtl, PageRequest};
use crate::{pr_err, pr_warn};

/// Read `request.data_len` bytes at `request.sector`.
///
/// An unmapped logical page is zero filled. A whole-page read lets the backend
/// fill the caller's buffer directly, so no staging page is allocated.
///
/// # Errors
/// Returns `EINVAL` when the logical page is past the L2P table or the read
/// runs past the end of its page. A failed device read returns its negated
/// error code.
///
/// # Panics
/// When the FTL has no backing device.
pub fn read_page<B: DeviceBackend>(
    pgftl: &mut PageFtl<B>,
    request: &mut PageRequest,
) -> io::Result<usize> {
    let page_size = pgftl.dev().page_size();
    let lpn = pgftl.lpn(request.sector());
    let offset = pgftl.page_offset(request.sector());

    let map_entries = pgftl.map_entries();
    if lpn >= map_entries {
        pr_err!("invalid lpn detected (lpn: {}, max: {})", lpn, map_entries);
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }

    let paddr = device_address::from(pgftl.trans_map[lpn]);
    if paddr.lpn == PADDR_EMPTY {
        pr_warn!("cannot find the mapping information (lpn: {})", lpn);
        let len = request.data_len();
        if let Some(buf) = request.data_mut() {
            buf.fill(0);
        }
        return Ok(len);
    }

    if offset + request.data_len() > page_size {
        pr_err!(
            "overflow the read data (offset: {}, length: {})",
            offset,
            request.data_len()
        );
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }

    let data_len = request.data_len();
    let whole_page = offset == 0 && data_len == page_size && request.has_data();
    let result = if whole_page {
        let buffer = request.data_mut().expect("whole page has a payload");
        pgftl.dev_mut().read_page(paddr, buffer)
    } else {
        let mut scratch = vec![0u8; page_size];
        pgftl.dev_mut().read_page(paddr, &mut scratch).map(|()| {
            if data_len > 0 {
                if let Some(dst) = request.data_mut() {
                    dst.copy_from_slice(&scratch[offset..offset + data_len]);
                }
            }
        })
    };
    if let Err(err) = result {
        pr_err!("device read failed (ppn: {})", paddr);
        return Err(err);
    }
    Ok(data_len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::ramdisk::Ramdisk;
    use crate::device::{Board, Device, DeviceDirection, Geometry, DEVICE_PAGE_SIZE};
    use crate::ftl::page_map;
    use core::ffi::c_int;
    use std::ffi::CStr;

    struct Fixture {
        pgftl: PageFtl<Ramdisk>,
    }

    impl Fixture {
        fn new() -> Self {
            let mut dev = Device::new(Ramdisk::new());
            dev.open(None, libc::O_CREAT | libc::O_RDWR)
                .expect("ramdisk open");
            let entries = dev.total_pages() + 1;
            let mut pgftl = PageFtl::new();
            pgftl.install_device(dev);
            pgftl.trans_map = vec![PADDR_EMPTY; entries];
            Fixture { pgftl }
        }
    }

    struct FailingRead;

    impl DeviceBackend for FailingRead {
        fn open(&mut self, board: &mut Board, _name: Option<&CStr>, _flags: c_int) -> c_int {
            board.set_geometry(Geometry {
                nr_bus: 1,
                nr_chips: 1,
                nr_blocks: 1,
                pages_per_block: 1,
                page_size: DEVICE_PAGE_SIZE,
            });
            0
        }

        fn write(&mut self, _board: &Board, _paddr: device_address, _data: &[u8]) -> isize {
            -(libc::EIO as isize)
        }

        fn read(&mut self, _board: &Board, _paddr: device_address, _data: &mut [u8]) -> isize {
            -(libc::EIO as isize)
        }

        fn erase(&mut self, _board: &mut Board, _paddr: device_address) -> c_int {
            -libc::EIO
        }

        fn close(&mut self, _board: &mut Board) -> c_int {
            0
        }
    }

    fn pattern_byte(lpn: usize, offset: usize) -> u8 {
        ((lpn as u32).wrapping_mul(31).wrapping_add(offset as u32) & 0xff) as u8
    }

    fn expected_byte(sector: usize) -> u8 {
        pattern_byte(sector / DEVICE_PAGE_SIZE, sector % DEVICE_PAGE_SIZE)
    }

    fn program(f: &mut Fixture, lpn: usize) {
        let ppn = 1024 + lpn as u32;
        let page: Vec<u8> = (0..DEVICE_PAGE_SIZE)
            .map(|offset| pattern_byte(lpn, offset))
            .collect();
        f.pgftl
            .dev_mut()
            .write_page(device_address::from(ppn), &page)
            .expect("program physical page");
        page_map::update_map(&mut f.pgftl, lpn * DEVICE_PAGE_SIZE, ppn).unwrap();
    }

    fn read_at(f: &mut Fixture, sector: usize, buf: &mut [u8]) -> io::Result<usize> {
        let mut request = PageRequest::new(DeviceDirection::Read, sector, buf);
        read_page(&mut f.pgftl, &mut request)
    }

    fn assert_pattern(buf: &[u8], sector: usize) {
        for (index, byte) in buf.iter().enumerate() {
            assert_eq!(
                *byte,
                expected_byte(sector + index),
                "byte {index} of a read at sector {sector}"
            );
        }
    }

    #[test]
    fn unmapped_read_returns_zeros() {
        let mut f = Fixture::new();
        let mut buf = vec![0xffu8; 32];
        let n = read_at(&mut f, 5, &mut buf).unwrap();
        assert_eq!(n, 32);
        assert!(buf.iter().all(|byte| *byte == 0));
    }

    #[test]
    fn read_returns_programmed_data() {
        let mut f = Fixture::new();
        program(&mut f, 0);

        let mut whole = vec![0u8; 64];
        let n = read_at(&mut f, 0, &mut whole).unwrap();
        assert_eq!(n, 64);
        assert_pattern(&whole, 0);

        program(&mut f, 1);
        let start = DEVICE_PAGE_SIZE + 100;
        let mut mid = vec![0u8; 8];
        let n = read_at(&mut f, start, &mut mid).unwrap();
        assert_eq!(n, 8);
        assert_pattern(&mid, start);
    }

    #[test]
    fn read_starts_mid_page_and_ends_at_boundary() {
        let mut f = Fixture::new();
        program(&mut f, 0);
        let start = DEVICE_PAGE_SIZE - 4;
        let mut tail = vec![0u8; 4];
        let n = read_at(&mut f, start, &mut tail).unwrap();
        assert_eq!(n, 4);
        assert_pattern(&tail, start);

        let mut whole = vec![0u8; DEVICE_PAGE_SIZE];
        let n = read_at(&mut f, 0, &mut whole).unwrap();
        assert_eq!(n, DEVICE_PAGE_SIZE);
        assert_pattern(&whole, 0);
    }

    #[test]
    fn read_past_the_page_is_rejected() {
        let mut f = Fixture::new();
        program(&mut f, 0);
        let mut buf = vec![0u8; 8];
        let err = read_at(&mut f, DEVICE_PAGE_SIZE - 4, &mut buf).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
    }

    #[test]
    fn read_past_the_l2p_table_is_rejected() {
        let mut f = Fixture::new();
        let entries = f.pgftl.map_entries();
        assert!(entries > 1, "the fixture needs at least one table slot");
        let mut buf = vec![0u8; 8];
        for lpn in [entries, entries + 1] {
            let err = read_at(&mut f, lpn * DEVICE_PAGE_SIZE, &mut buf).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
        }
        let n = read_at(&mut f, (entries - 1) * DEVICE_PAGE_SIZE, &mut buf).unwrap();
        assert_eq!(n, 8);
        assert!(buf.iter().all(|byte| *byte == 0));
    }

    #[test]
    fn device_read_failure_returns_the_backend_error() {
        let mut dev = Device::new(FailingRead);
        dev.open(None, libc::O_CREAT | libc::O_RDWR)
            .expect("failing backend open");
        let mut pgftl = PageFtl::new();
        pgftl.install_device(dev);
        pgftl.trans_map = vec![7u32];

        let mut buf = vec![0u8; 16];
        let mut request = PageRequest::new(DeviceDirection::Read, 0, &mut buf);
        let err = read_page(&mut pgftl, &mut request).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));

        let mut whole = vec![0u8; DEVICE_PAGE_SIZE];
        let mut request = PageRequest::new(DeviceDirection::Read, 0, &mut whole);
        let err = read_page(&mut pgftl, &mut request).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
        assert!(whole.iter().all(|byte| *byte == 0));
    }
}
