//! Zoned block device backend.
//!
//! [`ZoneBackend`] drives a host-managed zoned block device through libzbd.
//! `open` keeps a read-only and an `O_DIRECT` write-only descriptor, lists the
//! zones once and caches them. Writes and reads move whole pages through a
//! page-aligned bounce buffer. Erase resets one zone and rewinds its write
//! pointer.

use core::ffi::{c_char, c_int, c_uint, c_void};
use core::mem;
use core::ptr;
use std::alloc::{self, Layout};
use std::ffi::CStr;
use std::io;

use crate::device::{
    device_address, Board, DeviceBackend, DeviceDirection, Geometry, DEVICE_NR_BUS_BITS,
    DEVICE_NR_CHIPS_BITS, DEVICE_NR_PAGES_BITS, DEVICE_PAGE_SIZE, PADDR_EMPTY,
};
use crate::pr_err;

/// `ZBD_RO_ALL`, `enum zbd_report_option` in `libzbd/zbd.h`.
const ZBD_RO_ALL: c_uint = 0x00;
/// `ZBD_DM_HOST_MANAGED`, `enum zbd_dev_model` in `libzbd/zbd.h`.
const ZBD_DM_HOST_MANAGED: c_uint = 1;
/// `ZBD_ZONE_TYPE_SWR`, which is `BLK_ZONE_TYPE_SEQWRITE_REQ`.
const ZBD_ZONE_TYPE_SWR: c_uint = 0x2;
/// `ZBD_OP_RESET`, `enum zbd_zone_op`.
const ZBD_OP_RESET: c_int = 0x01;
/// `ZBD_OP_FINISH`, `enum zbd_zone_op`.
const ZBD_OP_FINISH: c_int = 0x04;

/// `O_DIRECT` on Linux, where zoned block devices live. Other targets compile
/// the backend with the flag omitted.
#[cfg(target_os = "linux")]
const OPEN_DIRECT: c_int = libc::O_DIRECT;
#[cfg(not(target_os = "linux"))]
const OPEN_DIRECT: c_int = 0;

/// `struct zbd_info` from `libzbd/zbd.h`.
#[repr(C)]
#[derive(Clone, Copy)]
struct ZbdInfo {
    vendor_id: [c_char; 32],
    nr_sectors: u64,
    nr_lblocks: u64,
    nr_pblocks: u64,
    zone_size: u64,
    zone_sectors: c_uint,
    lblock_size: c_uint,
    pblock_size: c_uint,
    nr_zones: c_uint,
    max_nr_open_zones: c_uint,
    max_nr_active_zones: c_uint,
    model: c_uint,
    reserved: [u8; 36],
}

/// `struct zbd_zone` from `libzbd/zbd.h`.
#[repr(C)]
#[derive(Clone, Copy)]
struct ZbdZone {
    start: u64,
    len: u64,
    capacity: u64,
    wp: u64,
    flags: c_uint,
    type_: c_uint,
    cond: c_uint,
    reserved: [u8; 20],
}

const _: () = assert!(mem::size_of::<ZbdInfo>() == 128);
const _: () = assert!(mem::size_of::<ZbdZone>() == 64);

#[link(name = "zbd")]
extern "C" {
    fn zbd_open(filename: *const c_char, flags: c_int, info: *mut ZbdInfo) -> c_int;
    fn zbd_close(fd: c_int);
    fn zbd_list_zones(
        fd: c_int,
        ofst: libc::off_t,
        len: libc::off_t,
        ro: c_uint,
        zones: *mut *mut ZbdZone,
        nr_zones: *mut c_uint,
    ) -> c_int;
    fn zbd_zones_operation(fd: c_int, op: c_int, ofst: libc::off_t, len: libc::off_t) -> c_int;
}

fn last_errno() -> c_int {
    io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// State of one opened zone device.
struct ZoneState {
    total_size: usize,
    zone_size: u64,
    nr_zones: u64,
    o_flags: c_int,
    read_fd: c_int,
    write_fd: c_int,
    zones: Vec<ZbdZone>,
}

impl ZoneState {
    #[must_use]
    fn new() -> Self {
        Self {
            total_size: 0,
            zone_size: 0,
            nr_zones: 0,
            o_flags: 0,
            read_fd: -1,
            write_fd: -1,
            zones: Vec::new(),
        }
    }
}

/// Page-aligned scratch buffer for the `O_DIRECT` descriptor.
struct AlignedBuffer {
    ptr: *mut u8,
    layout: Layout,
}

impl AlignedBuffer {
    fn new(size: usize) -> Option<Self> {
        // SAFETY: `sysconf` has no preconditions for `_SC_PAGESIZE`.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let align = page.max(1) as usize;
        let layout = Layout::from_size_align(size, align).ok()?;
        // SAFETY: `layout` has non-zero size and valid alignment.
        let ptr = unsafe { alloc::alloc(layout) };
        if ptr.is_null() {
            return None;
        }
        Some(Self { ptr, layout })
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `ptr` is a live allocation of `layout.size()` bytes.
        unsafe { core::slice::from_raw_parts_mut(self.ptr, self.layout.size()) }
    }

    fn as_mut_ptr(&mut self) -> *mut u8 {
        self.ptr
    }
}

impl Drop for AlignedBuffer {
    fn drop(&mut self) {
        // SAFETY: this is the sole owner of the allocation from `alloc`.
        unsafe { alloc::dealloc(self.ptr, self.layout) };
    }
}

/// Native zoned block device backend.
pub struct ZoneBackend {
    state: ZoneState,
}

impl ZoneBackend {
    /// An unopened zoned backend.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            state: ZoneState::new(),
        }
    }

    fn close_state(&mut self) {
        if self.state.read_fd >= 0 {
            // SAFETY: `read_fd` was returned by `zbd_open`.
            unsafe { zbd_close(self.state.read_fd) };
            self.state.read_fd = -1;
        }
        if self.state.write_fd >= 0 {
            // SAFETY: `write_fd` was returned by `zbd_open`.
            unsafe { zbd_close(self.state.write_fd) };
            self.state.write_fd = -1;
        }
        self.state.zones = Vec::new();
    }

    fn close_after_failed_open(&mut self, ret: c_int) -> c_int {
        self.close_state();
        ret
    }
}

impl DeviceBackend for ZoneBackend {
    fn open(&mut self, board: &mut Board, name: Option<&CStr>, flags: c_int) -> c_int {
        board.set_geometry(Geometry {
            nr_bus: 1usize << DEVICE_NR_BUS_BITS,
            nr_chips: 1usize << DEVICE_NR_CHIPS_BITS,
            nr_blocks: 0,
            pages_per_block: 1usize << DEVICE_NR_PAGES_BITS,
            page_size: DEVICE_PAGE_SIZE,
        });

        self.close_state();
        self.state.o_flags = flags;
        let name_ptr = name.map_or(ptr::null(), CStr::as_ptr);
        // SAFETY: `ZbdInfo` is a C struct whose all-zero pattern is valid.
        let mut info: ZbdInfo = unsafe { mem::zeroed() };

        // SAFETY: `zbd_open` takes a NULL or NUL terminated path.
        let read_fd = unsafe { zbd_open(name_ptr, libc::O_RDONLY, &mut info) };
        if read_fd < 0 {
            let ret = -last_errno();
            pr_err!("zone read file descriptor open failed");
            return self.close_after_failed_open(ret);
        }
        self.state.read_fd = read_fd;

        // SAFETY: `zbd_open` takes a NULL or NUL terminated path.
        let write_fd = unsafe { zbd_open(name_ptr, libc::O_WRONLY | OPEN_DIRECT, &mut info) };
        if write_fd < 0 {
            let ret = -last_errno();
            pr_err!("zone write file descriptor open failed");
            return self.close_after_failed_open(ret);
        }
        self.state.write_fd = write_fd;

        let total_size = info.nr_zones as usize * info.zone_size as usize;
        self.state.total_size = total_size;
        if flags & libc::O_CREAT != 0 {
            // SAFETY: `write_fd` is an open descriptor.
            let ret = unsafe {
                zbd_zones_operation(write_fd, ZBD_OP_RESET, 0, total_size as libc::off_t)
            };
            if ret != 0 {
                pr_err!("zone reset failed");
                return self.close_after_failed_open(ret);
            }
        }

        let page_size = board.page_size();
        self.state.zone_size = info.zone_size;
        self.state.nr_zones = u64::from(info.nr_zones);
        board.set_nr_blocks(info.nr_zones as usize);
        if !self.state.zone_size.is_multiple_of(page_size as u64) {
            pr_err!("zone size is not aligned {} bytes", page_size);
            return self.close_after_failed_open(-libc::EINVAL);
        }
        if info.model != ZBD_DM_HOST_MANAGED {
            pr_err!("not host managed");
            return self.close_after_failed_open(-libc::EINVAL);
        }

        let mut zones: *mut ZbdZone = ptr::null_mut();
        let mut reported: c_uint = 0;
        // SAFETY: `read_fd` is open and libzbd fills the out-parameters.
        let ret = unsafe {
            zbd_list_zones(
                read_fd,
                0,
                total_size as libc::off_t,
                ZBD_RO_ALL,
                &mut zones,
                &mut reported,
            )
        };
        if !zones.is_null() && (ret != 0 || u64::from(reported) != self.state.nr_zones) {
            // SAFETY: libzbd allocated `reported` entries with `calloc`.
            drop(unsafe { Vec::from_raw_parts(zones, reported as usize, reported as usize) });
        }
        if ret != 0 || u64::from(reported) != self.state.nr_zones {
            pr_err!("failed to list zones, err {}", ret);
            return self.close_after_failed_open(-libc::EINVAL);
        }
        let zones = if zones.is_null() {
            Vec::new()
        } else {
            // SAFETY: libzbd allocated `reported` entries with `calloc`.
            unsafe { Vec::from_raw_parts(zones, reported as usize, reported as usize) }
        };
        for zone in &zones {
            if zone.type_ != ZBD_ZONE_TYPE_SWR {
                pr_err!("zone type is not sequential mode");
                return self.close_after_failed_open(-libc::EINVAL);
            }
        }
        self.state.zones = zones;
        0
    }

    fn write(&mut self, board: &Board, paddr: device_address, data: &[u8]) -> isize {
        let page_size = board.page_size();
        if paddr.lpn == PADDR_EMPTY {
            pr_err!("physical address is not specified");
            return -(libc::EINVAL as isize);
        }
        if data.len() != page_size {
            pr_err!(
                "data write size is must be {} (current: {})",
                page_size,
                data.len()
            );
            return -(libc::EINVAL as isize);
        }
        let Some(mut buffer) = AlignedBuffer::new(page_size) else {
            pr_err!("buffer allocation failed");
            return -(libc::ENOMEM as isize);
        };
        buffer.as_mut_slice().copy_from_slice(data);
        let lpn = paddr.lpn;
        let zone_num = u64::from(paddr.block());
        let state = &mut self.state;
        if zone_num >= state.nr_zones {
            pr_err!("invalid address value detected (lpn: {})", lpn);
            return -(libc::EINVAL as isize);
        }
        let Some(zone) = state.zones.get_mut(zone_num as usize) else {
            pr_err!("invalid address value detected (lpn: {})", lpn);
            return -(libc::EINVAL as isize);
        };
        let expected = lpn as u64 * page_size as u64;
        if zone.wp != expected {
            pr_err!(
                "write pointer doesn't match (expected: {}, actual: {}, zone: {})",
                expected,
                zone.wp,
                zone_num
            );
            return -(libc::EINVAL as isize);
        }
        let write_fd = state.write_fd;
        // SAFETY: `write_fd` is open and the aligned buffer holds `page_size`
        // bytes.
        let ret = unsafe {
            zone_do_rw(
                write_fd,
                DeviceDirection::Write,
                buffer.as_mut_ptr(),
                page_size,
                lpn as libc::off_t * page_size as libc::off_t,
            )
        };
        if ret != page_size as isize {
            pr_err!(
                "do io sequence failed(expected: {}, actual: {})",
                ret,
                page_size
            );
            return -(libc::EFAULT as isize);
        }
        zone.wp += ret as u64;
        if zone.wp == zone.start + zone.len {
            // SAFETY: `write_fd` is open and the zone bounds come from libzbd.
            let status = unsafe {
                zbd_zones_operation(
                    write_fd,
                    ZBD_OP_FINISH,
                    zone.start as libc::off_t,
                    zone.len as libc::off_t,
                )
            };
            if status != 0 {
                pr_err!(
                    "zone close failed (start:{}, len: {})",
                    zone.start,
                    zone.len
                );
                return status as isize;
            }
        }
        ret
    }

    fn read(&self, board: &Board, paddr: device_address, data: &mut [u8]) -> isize {
        let page_size = board.page_size();
        if paddr.lpn == PADDR_EMPTY {
            pr_err!("physical address is not specified");
            return -(libc::EINVAL as isize);
        }
        if data.len() != page_size {
            pr_err!(
                "data read size is must be {} (current: {})",
                page_size,
                data.len()
            );
            return -(libc::EINVAL as isize);
        }
        let lpn = paddr.lpn;
        let zone_num = u64::from(paddr.block());
        if zone_num >= self.state.nr_zones || zone_num as usize >= self.state.zones.len() {
            pr_err!("invalid address value detected (lpn: {})", lpn);
            return -(libc::EINVAL as isize);
        }
        let Some(mut buffer) = AlignedBuffer::new(page_size) else {
            pr_err!("buffer allocation failed");
            return -(libc::ENOMEM as isize);
        };
        buffer.as_mut_slice().fill(0);
        let read_fd = self.state.read_fd;
        // SAFETY: `read_fd` is open and the aligned buffer holds `page_size`
        // bytes.
        let ret = unsafe {
            zone_do_rw(
                read_fd,
                DeviceDirection::Read,
                buffer.as_mut_ptr(),
                page_size,
                lpn as libc::off_t * page_size as libc::off_t,
            )
        };
        data.copy_from_slice(buffer.as_mut_slice());
        ret
    }

    fn erase(&mut self, _board: &mut Board, paddr: device_address) -> c_int {
        let zone_num = u64::from(paddr.block());
        let state = &mut self.state;
        if zone_num >= state.nr_zones || zone_num as usize >= state.zones.len() {
            pr_err!("invalid address detected");
            return -libc::EINVAL;
        }
        let offset = state.zone_size * zone_num;
        let length = state.zone_size;
        // SAFETY: `write_fd` is open.
        let ret = unsafe {
            zbd_zones_operation(
                state.write_fd,
                ZBD_OP_RESET,
                offset as libc::off_t,
                length as libc::off_t,
            )
        };
        if ret != 0 {
            pr_err!("zone reset failed ({} ~ {})", offset, offset + length);
            return ret;
        }
        let zone = &mut state.zones[zone_num as usize];
        zone.wp = zone.start;
        0
    }

    fn close(&mut self, _board: &mut Board) -> c_int {
        self.close_state();
        0
    }

    /// Flush the write descriptor so an earlier `pwrite` survives a power
    /// loss, the barrier the journal relies on.
    fn flush(&mut self, _board: &Board) -> c_int {
        if self.state.write_fd < 0 {
            return -libc::EBADF;
        }
        // SAFETY: `write_fd` is an open descriptor checked above.
        if unsafe { libc::fsync(self.state.write_fd) } != 0 {
            return -last_errno();
        }
        0
    }
}

/// Move `count` bytes at `offset`, looping while the descriptor reports a
/// short transfer.
///
/// # Safety
/// `fd` is open and `buffer` points at `count` writable bytes.
unsafe fn zone_do_rw(
    fd: c_int,
    direction: DeviceDirection,
    buffer: *mut u8,
    count: usize,
    offset: libc::off_t,
) -> isize {
    let mut remaining = count;
    let mut ofst = offset;
    while remaining != 0 {
        let done = count - remaining;
        let ret = match direction {
            DeviceDirection::Read => {
                // SAFETY: `buffer` has `count` bytes and `done < count`.
                unsafe { libc::pread(fd, buffer.add(done).cast::<c_void>(), remaining, ofst) }
            }
            DeviceDirection::Write => {
                // SAFETY: `buffer` has `count` bytes and `done < count`.
                unsafe { libc::pwrite(fd, buffer.add(done).cast::<c_void>(), remaining, ofst) }
            }
            DeviceDirection::Erase => {
                pr_err!("invalid direction for a read/write transfer");
                return -(libc::EINVAL as isize);
            }
        };
        if ret < 0 {
            let errno = last_errno();
            pr_err!("zone io failed ({}, {})", errno, io::Error::last_os_error());
            return -(errno as isize);
        }
        if ret == 0 {
            break;
        }
        remaining -= ret as usize;
        ofst += ret as libc::off_t;
    }
    (count - remaining) as isize
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::{Device, PADDR_EMPTY};
    use std::ffi::CString;
    use std::path::Path;

    const PAGE: usize = DEVICE_PAGE_SIZE;
    const ZONE: u64 = 16 << 20;

    fn synthetic_zone(start: u64, len: u64, wp: u64) -> ZbdZone {
        ZbdZone {
            start,
            len,
            capacity: len,
            wp,
            flags: 0,
            type_: ZBD_ZONE_TYPE_SWR,
            cond: 0x1,
            reserved: [0; 20],
        }
    }

    fn offline(backend: &mut ZoneBackend, nr_zones: u64, zone_size: u64) -> Board {
        let mut board = Board::default();
        board.set_geometry(Geometry {
            nr_bus: 1usize << DEVICE_NR_BUS_BITS,
            nr_chips: 1usize << DEVICE_NR_CHIPS_BITS,
            nr_blocks: nr_zones as usize,
            pages_per_block: 1usize << DEVICE_NR_PAGES_BITS,
            page_size: DEVICE_PAGE_SIZE,
        });
        backend.state.total_size = (nr_zones * zone_size) as usize;
        backend.state.zone_size = zone_size;
        backend.state.nr_zones = nr_zones;
        backend.state.zones = (0..nr_zones)
            .map(|i| synthetic_zone(i * zone_size, zone_size, i * zone_size))
            .collect();
        board
    }

    fn scratch_file(tag: &str) -> (CString, c_int) {
        let path = std::env::temp_dir().join(format!("ftl-zone-test-{}-{tag}", std::process::id()));
        let path =
            CString::new(path.into_os_string().into_encoded_bytes()).expect("temp path has no NUL");
        // SAFETY: `path` is NUL terminated, and the flags create or truncate a
        // private temporary file.
        let fd = unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_CREAT | libc::O_RDWR | libc::O_TRUNC,
                0o600,
            )
        };
        assert!(fd >= 0, "open the scratch file");
        (path, fd)
    }

    fn close_scratch(path: &CString, fd: c_int) {
        // SAFETY: `fd` is the open descriptor from `scratch_file` and `path`
        // is its NUL terminated path.
        unsafe {
            libc::close(fd);
            libc::unlink(path.as_ptr());
        }
    }

    fn unlink_scratch(path: &CString) {
        // SAFETY: `path` is the NUL terminated path from `scratch_file`.
        unsafe { libc::unlink(path.as_ptr()) };
    }

    fn dup_scratch(fd: c_int) -> c_int {
        // SAFETY: `fd` is the open descriptor from `scratch_file`.
        let dup = unsafe { libc::dup(fd) };
        assert!(dup >= 0, "duplicate the scratch file descriptor");
        dup
    }

    #[test]
    fn offline_backend_geometry() {
        let mut backend = ZoneBackend::new();
        let board = offline(&mut backend, 2, ZONE);
        assert_eq!(board.nr_segments(), 2);
        assert_eq!(backend.state.zone_size, ZONE);
    }

    #[test]
    fn write_rejects_bad_requests_and_a_stale_zone_index() {
        let mut backend = ZoneBackend::new();
        let board = offline(&mut backend, 1, ZONE);
        let page = vec![0u8; PAGE];
        assert_eq!(
            backend.write(&board, device_address::from(PADDR_EMPTY), &page),
            -(libc::EINVAL as isize)
        );
        assert_eq!(
            backend.write(&board, device_address::from(0u32), &page[..PAGE - 1]),
            -(libc::EINVAL as isize)
        );
        assert_eq!(
            backend.write(&board, device_address::new(0, 0, 1, 0), &page),
            -(libc::EINVAL as isize)
        );
        assert_eq!(
            backend.write(&board, device_address::from(1u32), &page),
            -(libc::EINVAL as isize)
        );
        backend.state.zones.clear();
        assert_eq!(
            backend.write(&board, device_address::from(0u32), &page),
            -(libc::EINVAL as isize)
        );
    }

    #[test]
    fn write_and_read_move_pages_through_a_descriptor() {
        let mut backend = ZoneBackend::new();
        let mut board = offline(&mut backend, 1, ZONE);
        let (path, fd) = scratch_file("rw");
        backend.state.read_fd = dup_scratch(fd);
        backend.state.write_fd = fd;
        let mut page = vec![0u8; PAGE];
        for lpn in 0u32..2 {
            page[..4].copy_from_slice(&lpn.to_ne_bytes());
            assert_eq!(
                backend.write(&board, device_address::from(lpn), &page),
                PAGE as isize
            );
        }
        assert_eq!(
            backend.write(&board, device_address::from(0u32), &page),
            -(libc::EINVAL as isize)
        );
        for lpn in 0u32..2 {
            page.fill(0xff);
            assert_eq!(
                backend.read(&board, device_address::from(lpn), &mut page),
                PAGE as isize
            );
            let stamp = u32::from_ne_bytes(page[..4].try_into().unwrap());
            assert_eq!(stamp, lpn);
        }
        page.fill(0xff);
        assert_eq!(
            backend.read(&board, device_address::from(100u32), &mut page),
            0
        );
        assert!(page.iter().all(|byte| *byte == 0));
        assert_eq!(backend.close(&mut board), 0);
        unlink_scratch(&path);
    }

    #[test]
    fn a_full_zone_is_finished_and_reports_the_failure() {
        let mut backend = ZoneBackend::new();
        let board = offline(&mut backend, 1, 2 * PAGE as u64);
        let (path, fd) = scratch_file("finish");
        backend.state.write_fd = fd;
        let page = vec![0u8; PAGE];
        assert_eq!(
            backend.write(&board, device_address::from(0u32), &page),
            PAGE as isize
        );
        assert_eq!(backend.write(&board, device_address::from(1u32), &page), -1);
        assert_eq!(backend.state.zones[0].wp, 2 * PAGE as u64);
        close_scratch(&path, fd);
    }

    #[test]
    fn read_validates_requests_and_reports_descriptor_errors() {
        let mut backend = ZoneBackend::new();
        let board = offline(&mut backend, 1, ZONE);
        let mut page = vec![0u8; PAGE];
        assert_eq!(
            backend.read(&board, device_address::from(PADDR_EMPTY), &mut page),
            -(libc::EINVAL as isize)
        );
        assert_eq!(
            backend.read(&board, device_address::from(0u32), &mut page[..PAGE - 1]),
            -(libc::EINVAL as isize)
        );
        assert_eq!(
            backend.read(&board, device_address::new(0, 0, 1, 0), &mut page),
            -(libc::EINVAL as isize)
        );
        assert_eq!(
            backend.read(&board, device_address::from(0u32), &mut page),
            -(libc::EBADF as isize)
        );
    }

    #[test]
    fn erase_validates_the_zone_and_reports_a_failed_reset() {
        let mut backend = ZoneBackend::new();
        let mut board = offline(&mut backend, 1, ZONE);
        assert_eq!(
            backend.erase(&mut board, device_address::new(0, 0, 1, 0)),
            -libc::EINVAL
        );
        assert_eq!(backend.erase(&mut board, device_address::from(0u32)), -1);
    }

    #[test]
    fn close_releases_descriptors_and_is_idempotent() {
        let mut backend = ZoneBackend::new();
        let mut board = offline(&mut backend, 1, ZONE);
        let (path, fd) = scratch_file("close");
        backend.state.read_fd = dup_scratch(fd);
        backend.state.write_fd = fd;
        assert_eq!(backend.close(&mut board), 0);
        assert_eq!(backend.state.read_fd, -1);
        assert_eq!(backend.state.write_fd, -1);
        assert!(backend.state.zones.is_empty());
        assert_eq!(backend.close(&mut board), 0);
        unlink_scratch(&path);
    }

    #[test]
    #[ignore = "needs the null_blk emulator, run `make zone-smoke`"]
    fn emulator_writes_reads_and_resets_a_zone() {
        let path = std::env::var("FTL_ZONE_DEVICE").unwrap_or_else(|_| "/dev/nullb0".to_string());
        if !Path::new(&path).exists() {
            println!("SKIP: {path} is missing");
            return;
        }
        let name = CString::new(path.clone()).expect("device path has no NUL");
        let mut dev = Device::new(ZoneBackend::new());
        // SAFETY: `CString` owns a NUL terminated string for this call.
        let name_ref = unsafe { CStr::from_ptr(name.as_ptr()) };
        assert_eq!(
            dev.open(Some(name_ref), libc::O_CREAT | libc::O_RDWR),
            Ok(())
        );
        assert_eq!(dev.page_size(), PAGE);
        let zone_pages = ZONE as usize / PAGE;

        let mut page = vec![0u8; PAGE];
        for lpn in 0..zone_pages as u32 {
            page[..4].copy_from_slice(&lpn.to_ne_bytes());
            dev.write_page(device_address::from(lpn), &page)
                .expect("write page");
        }
        assert!(dev.write_page(device_address::from(0u32), &page).is_err());
        page.fill(0xff);
        dev.read_page(device_address::from(0u32), &mut page)
            .expect("read page");
        assert_eq!(u32::from_ne_bytes(page[..4].try_into().unwrap()), 0);
        dev.erase_segment(device_address::new(0, 0, 0, 0))
            .expect("erase zone");
        page[..4].copy_from_slice(&0xabcdu32.to_ne_bytes());
        dev.write_page(device_address::from(0u32), &page)
            .expect("write after reset");
        assert_eq!(dev.close(), 0);
    }
}
