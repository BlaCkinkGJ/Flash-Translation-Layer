//! Raspberry Pi NAND backend.
//!
//! [`Raspberry`] talks to the controller through libnand (`nand_init`,
//! `nand_write`, `nand_read`, `nand_erase`, `nand_free` and
//! `nand_get_read_error_msg`). Callers pass whole-page buffers and the backend
//! translates the packed address through the Raspberry Pi address view.

use core::ffi::{c_char, c_int, c_uint, CStr};
use std::borrow::Cow;

use crate::device::{
    device_address, Board, DeviceBackend, Geometry, DEVICE_NR_BLOCKS_BITS as NR_BLOCKS_BITS,
    DEVICE_NR_BUS_BITS as NR_BUS_BITS, DEVICE_NR_CHIPS_BITS as NR_CHIPS_BITS,
    DEVICE_NR_PAGES_BITS as NR_PAGES_BITS, DEVICE_PAGE_SIZE as PAGE_SIZE, PADDR_EMPTY,
};
use crate::{pr_err, pr_info, pr_warn};

const NR_BLOCKS: usize = 1024;
const VIEW_BITS: u32 = NR_BUS_BITS + NR_CHIPS_BITS + NR_PAGES_BITS;
const PAGE_MASK: u32 = (1 << VIEW_BITS) - 1;
const FORMAT_MASK: u32 = (1 << (VIEW_BITS + NR_BLOCKS_BITS)) - 1;

#[link(name = "nand")]
extern "C" {
    fn nand_init() -> c_int;
    fn nand_free();
    fn nand_write(buffer: *mut c_char, block: c_uint, page: c_uint) -> c_int;
    fn nand_read(buffer: *mut c_char, block: c_uint, page: c_uint) -> c_int;
    fn nand_erase(block: c_uint) -> c_int;
    fn nand_get_read_error_msg(error: c_int) -> *const c_char;
}

#[link(name = "wiringPi")]
extern "C" {}

#[must_use]
fn raspberry_page(lpn: u32) -> u32 {
    lpn & PAGE_MASK
}

#[must_use]
fn raspberry_block(lpn: u32) -> u32 {
    lpn >> VIEW_BITS
}

type NandInit = unsafe extern "C" fn() -> c_int;
type NandFree = unsafe extern "C" fn();
type NandWrite = unsafe extern "C" fn(*mut c_char, c_uint, c_uint) -> c_int;
type NandRead = unsafe extern "C" fn(*mut c_char, c_uint, c_uint) -> c_int;
type NandErase = unsafe extern "C" fn(c_uint) -> c_int;
type NandReadErrorMsg = unsafe extern "C" fn(c_int) -> *const c_char;

#[derive(Clone, Copy)]
struct NandApi {
    init: NandInit,
    free: NandFree,
    write: NandWrite,
    read: NandRead,
    erase: NandErase,
    read_error_msg: NandReadErrorMsg,
}

impl NandApi {
    #[must_use]
    fn system() -> Self {
        Self {
            init: nand_init,
            free: nand_free,
            write: nand_write,
            read: nand_read,
            erase: nand_erase,
            read_error_msg: nand_get_read_error_msg,
        }
    }

    /// `nand_get_read_error_msg` as a string. A null result prints as
    /// `(null)`.
    ///
    /// # Safety
    /// The library returns a NUL terminated string or NULL.
    unsafe fn error_message(&self, error: c_int) -> Cow<'static, str> {
        let message = (self.read_error_msg)(error);
        if message.is_null() {
            Cow::Borrowed("(null)")
        } else {
            // SAFETY: the library contract returns a valid C string.
            unsafe { CStr::from_ptr(message) }.to_string_lossy()
        }
    }
}

/// Native Raspberry Pi NAND backend.
pub struct Raspberry {
    nand: NandApi,
}

impl Raspberry {
    /// Create the system backend and run `nand_init`.
    ///
    /// # Errors
    /// Returns the non-zero status from `nand_init`. The backend is dropped and
    /// `nand_free` runs.
    pub(crate) fn new() -> Result<Self, c_int> {
        Self::with_api(NandApi::system())
    }

    fn with_api(nand: NandApi) -> Result<Self, c_int> {
        let backend = Self { nand };
        // SAFETY: `nand.init` is the libnand entry point.
        let ret = unsafe { (backend.nand.init)() };
        if ret != 0 {
            drop(backend);
            return Err(ret);
        }
        Ok(backend)
    }
}

impl Drop for Raspberry {
    fn drop(&mut self) {
        // SAFETY: `self.nand.free` is the valid libnand release callback.
        unsafe { (self.nand.free)() }
    }
}

impl DeviceBackend for Raspberry {
    fn open(&mut self, board: &mut Board, _name: Option<&CStr>, _flags: c_int) -> c_int {
        board.set_geometry(Geometry {
            nr_bus: 1usize << NR_BUS_BITS,
            nr_chips: 1usize << NR_CHIPS_BITS,
            nr_blocks: NR_BLOCKS,
            pages_per_block: 1usize << NR_PAGES_BITS,
            page_size: PAGE_SIZE,
        });
        pr_info!("raspberry generated (size: {} bytes)", board.total_size());
        if !board.allocate_badseg_bitmap() {
            pr_err!("memory allocation failed");
            return -libc::ENOMEM;
        }
        (0..board.nr_segments()).for_each(|block| {
            // SAFETY: `self.nand.erase` is the libnand entry point.
            let status = unsafe { (self.nand.erase)(block as c_uint) };
            if status != 0 {
                board.mark_bad_segment(block);
            }
        });
        0
    }

    fn write(&mut self, board: &Board, paddr: device_address, data: &[u8]) -> isize {
        if paddr.lpn == PADDR_EMPTY {
            pr_err!("physical address is not specified");
            return -(libc::EINVAL as isize);
        }
        let page_size = board.page_size();
        if data.len() != page_size {
            pr_err!(
                "data write size is must be {} (current: {})",
                page_size,
                data.len()
            );
            return -(libc::EINVAL as isize);
        }
        let lpn = paddr.lpn & FORMAT_MASK;
        // SAFETY: `data` is a live page buffer and `lpn` is masked to libnand's
        // address shape.
        let ret = unsafe {
            (self.nand.write)(
                data.as_ptr().cast_mut().cast::<c_char>(),
                raspberry_block(lpn),
                raspberry_page(lpn),
            )
        };
        if ret != 0 {
            pr_err!("write error detected {}", ret);
            return ret as isize;
        }
        page_size as isize
    }

    fn read(&self, board: &Board, paddr: device_address, data: &mut [u8]) -> isize {
        if paddr.lpn == PADDR_EMPTY {
            pr_err!("physical address is not specified");
            return -(libc::EINVAL as isize);
        }
        let page_size = board.page_size();
        if data.len() != page_size {
            pr_err!(
                "data read size is must be {} (current: {})",
                page_size,
                data.len()
            );
            return -(libc::EINVAL as isize);
        }
        let lpn = paddr.lpn & FORMAT_MASK;
        // SAFETY: `data` is a live page buffer and `lpn` is masked to libnand's
        // address shape.
        let ret = unsafe {
            (self.nand.read)(
                data.as_mut_ptr().cast::<c_char>(),
                raspberry_block(lpn),
                raspberry_page(lpn),
            )
        };
        if ret != 0 {
            // SAFETY: the error code came from libnand.
            let message = unsafe { self.nand.error_message(ret) };
            pr_warn!("read error detected {}", message);
            return ret as isize;
        }
        page_size as isize
    }

    fn erase(&mut self, board: &mut Board, paddr: device_address) -> c_int {
        let segnum = raspberry_block(paddr.lpn) & 0xffff;
        // SAFETY: `segnum` is the truncated block libnand expects.
        let ret = unsafe { (self.nand.erase)(segnum) };
        if ret != 0 {
            pr_warn!("erase fail detected {}", ret);
            board.mark_bad_segment(segnum as usize);
            return ret;
        }
        0
    }

    fn close(&mut self, board: &mut Board) -> c_int {
        board.release_badseg_bitmap();
        0
    }

    /// libnand exposes no barrier call, so this backend cannot prove a write
    /// reached media before the journal continues. It reports success and stays
    /// outside the power-loss guarantee.
    fn flush(&mut self, _board: &Board) -> c_int {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::{device_address, Board};
    use core::ptr;
    use core::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
    use std::sync::Mutex;

    static TEST_LOCK: Mutex<()> = Mutex::new(());
    static INIT_RESULT: AtomicI32 = AtomicI32::new(0);
    static ERASE_CALLS: AtomicUsize = AtomicUsize::new(0);
    static ERASE_LAST: AtomicU32 = AtomicU32::new(u32::MAX);
    static ERASE_FAILS_FROM: AtomicI32 = AtomicI32::new(-1);
    static WRITE_CALLS: AtomicUsize = AtomicUsize::new(0);
    static WRITE_RESULT: AtomicI32 = AtomicI32::new(0);
    static WRITE_ADDRESS: AtomicU64 = AtomicU64::new(u64::MAX);
    static WRITE_FIRST_BYTE: AtomicU32 = AtomicU32::new(0);
    static READ_CALLS: AtomicUsize = AtomicUsize::new(0);
    static READ_RESULT: AtomicI32 = AtomicI32::new(0);
    static READ_ADDRESS: AtomicU64 = AtomicU64::new(u64::MAX);
    static FREE_CALLS: AtomicUsize = AtomicUsize::new(0);

    fn lock_tests() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn reset() {
        INIT_RESULT.store(0, Ordering::SeqCst);
        ERASE_CALLS.store(0, Ordering::SeqCst);
        ERASE_LAST.store(u32::MAX, Ordering::SeqCst);
        ERASE_FAILS_FROM.store(-1, Ordering::SeqCst);
        WRITE_CALLS.store(0, Ordering::SeqCst);
        WRITE_RESULT.store(0, Ordering::SeqCst);
        WRITE_ADDRESS.store(u64::MAX, Ordering::SeqCst);
        WRITE_FIRST_BYTE.store(0, Ordering::SeqCst);
        READ_CALLS.store(0, Ordering::SeqCst);
        READ_RESULT.store(0, Ordering::SeqCst);
        READ_ADDRESS.store(u64::MAX, Ordering::SeqCst);
        FREE_CALLS.store(0, Ordering::SeqCst);
    }

    #[must_use]
    fn pack(block: u32, page: u32) -> u64 {
        (u64::from(block) << 32) | u64::from(page)
    }

    fn unpack(packed: u64) -> (u32, u32) {
        ((packed >> 32) as u32, packed as u32)
    }

    unsafe extern "C" fn fake_init() -> c_int {
        INIT_RESULT.load(Ordering::SeqCst)
    }

    unsafe extern "C" fn fake_free() {
        FREE_CALLS.fetch_add(1, Ordering::SeqCst);
    }

    unsafe extern "C" fn fake_erase(block: c_uint) -> c_int {
        ERASE_CALLS.fetch_add(1, Ordering::SeqCst);
        ERASE_LAST.store(block, Ordering::SeqCst);
        let fails_from = ERASE_FAILS_FROM.load(Ordering::SeqCst);
        if fails_from >= 0 && block as i32 >= fails_from {
            libc::EIO
        } else {
            0
        }
    }

    unsafe extern "C" fn fake_write(buffer: *mut c_char, block: c_uint, page: c_uint) -> c_int {
        WRITE_CALLS.fetch_add(1, Ordering::SeqCst);
        WRITE_ADDRESS.store(pack(block, page), Ordering::SeqCst);
        if !buffer.is_null() {
            WRITE_FIRST_BYTE.store((*buffer as u8).into(), Ordering::SeqCst);
        }
        WRITE_RESULT.load(Ordering::SeqCst)
    }

    unsafe extern "C" fn fake_read(buffer: *mut c_char, block: c_uint, page: c_uint) -> c_int {
        READ_CALLS.fetch_add(1, Ordering::SeqCst);
        READ_ADDRESS.store(pack(block, page), Ordering::SeqCst);
        if !buffer.is_null() {
            *buffer = 0x5au8 as c_char;
        }
        READ_RESULT.load(Ordering::SeqCst)
    }

    unsafe extern "C" fn fake_read_error_msg(error: c_int) -> *const c_char {
        if error == 0 {
            ptr::null()
        } else {
            c"fake read error".as_ptr()
        }
    }

    fn fake_api() -> NandApi {
        NandApi {
            init: fake_init,
            free: fake_free,
            write: fake_write,
            read: fake_read,
            erase: fake_erase,
            read_error_msg: fake_read_error_msg,
        }
    }

    fn open_backend() -> (Raspberry, Board) {
        let mut backend = Raspberry::with_api(fake_api()).expect("nand init");
        let mut board = Board::default();
        assert_eq!(DeviceBackend::open(&mut backend, &mut board, None, 0), 0);
        (backend, board)
    }

    #[test]
    fn open_fills_the_raspberry_geometry_and_marks_bad_blocks() {
        let _guard = lock_tests();
        reset();
        ERASE_FAILS_FROM.store(1000, Ordering::SeqCst);
        let mut backend = Raspberry::with_api(fake_api()).expect("init");
        let mut board = Board::default();
        assert_eq!(DeviceBackend::open(&mut backend, &mut board, None, 0), 0);
        assert_eq!(board.nr_segments(), 1024);
        assert_eq!(board.blocks_per_segment(), 4);
        assert_eq!(board.pages_per_segment(), 64);
        assert_eq!(board.page_size(), PAGE_SIZE);
        assert_eq!(board.total_size(), 128 << 20);
        assert_eq!(ERASE_CALLS.load(Ordering::SeqCst), 1024);
        assert!(!board.is_bad_segment(999));
        assert!(board.is_bad_segment(1000));
        assert_eq!(DeviceBackend::close(&mut backend, &mut board), 0);
        assert_eq!(board.nr_segments(), 1024);
        assert_eq!(board.page_size(), PAGE_SIZE);
    }

    #[test]
    fn write_and_read_dispatch_to_libnand() {
        let _guard = lock_tests();
        reset();
        let (mut backend, board) = open_backend();
        let mut page = vec![0u8; PAGE_SIZE];
        page[0] = 0x77;
        let paddr = device_address::from((3 << VIEW_BITS) | 7);
        assert_eq!(
            DeviceBackend::write(&mut backend, &board, paddr, &page),
            PAGE_SIZE as isize
        );
        assert_eq!(WRITE_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(unpack(WRITE_ADDRESS.load(Ordering::SeqCst)), (3, 7));
        assert_eq!(WRITE_FIRST_BYTE.load(Ordering::SeqCst), 0x77);

        WRITE_RESULT.store(libc::EIO, Ordering::SeqCst);
        assert_eq!(
            DeviceBackend::write(&mut backend, &board, paddr, &page),
            libc::EIO as isize
        );

        WRITE_RESULT.store(0, Ordering::SeqCst);
        let mut page = vec![0u8; PAGE_SIZE];
        let read_paddr = device_address::from((5 << VIEW_BITS) | 9);
        READ_RESULT.store(libc::EIO, Ordering::SeqCst);
        assert_eq!(
            DeviceBackend::read(&backend, &board, read_paddr, &mut page),
            libc::EIO as isize
        );
        READ_RESULT.store(0, Ordering::SeqCst);
        assert_eq!(
            DeviceBackend::read(&backend, &board, read_paddr, &mut page),
            PAGE_SIZE as isize
        );
        assert_eq!(unpack(READ_ADDRESS.load(Ordering::SeqCst)), (5, 9));
        assert_eq!(page[0], 0x5a);
    }

    #[test]
    fn invalid_sizes_and_addresses_are_rejected() {
        let _guard = lock_tests();
        reset();
        let (mut backend, board) = open_backend();
        let page = vec![0u8; PAGE_SIZE];
        assert_eq!(
            DeviceBackend::write(
                &mut backend,
                &board,
                device_address::from(PADDR_EMPTY),
                &page
            ),
            -(libc::EINVAL as isize)
        );
        assert_eq!(
            DeviceBackend::write(&mut backend, &board, device_address::from(0u32), &page[..1]),
            -(libc::EINVAL as isize)
        );
        assert_eq!(
            DeviceBackend::read(
                &backend,
                &board,
                device_address::from(PADDR_EMPTY),
                &mut page.clone()
            ),
            -(libc::EINVAL as isize)
        );
        assert_eq!(WRITE_CALLS.load(Ordering::SeqCst), 0);
        assert_eq!(READ_CALLS.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn erase_truncates_the_block_and_marks_the_bitmap() {
        let _guard = lock_tests();
        reset();
        let (mut backend, mut board) = open_backend();
        ERASE_FAILS_FROM.store(0, Ordering::SeqCst);
        assert_eq!(
            DeviceBackend::erase(
                &mut backend,
                &mut board,
                device_address::from(4 << VIEW_BITS)
            ),
            libc::EIO
        );
        assert_eq!(ERASE_LAST.load(Ordering::SeqCst), 4);
        assert!(board.is_bad_segment(4));

        ERASE_FAILS_FROM.store(-1, Ordering::SeqCst);
        assert_eq!(
            DeviceBackend::erase(
                &mut backend,
                &mut board,
                device_address::from(0x1_0000 << VIEW_BITS)
            ),
            0
        );
        assert_eq!(ERASE_LAST.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn close_releases_the_bitmap_and_drop_calls_nand_free() {
        let _guard = lock_tests();
        reset();
        let mut backend = Raspberry::with_api(fake_api()).expect("init");
        let mut board = Board::default();
        assert_eq!(DeviceBackend::open(&mut backend, &mut board, None, 0), 0);
        assert_eq!(DeviceBackend::close(&mut backend, &mut board), 0);
        // SAFETY: this backend was built with the test's NandApi.
        let message = unsafe { backend.nand.error_message(0) };
        assert_eq!(message, "(null)");
        drop(backend);
        assert_eq!(FREE_CALLS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_failing_init_runs_nand_free() {
        let _guard = lock_tests();
        reset();
        INIT_RESULT.store(-libc::ENODEV, Ordering::SeqCst);
        assert!(Raspberry::with_api(fake_api()).is_err());
        assert_eq!(FREE_CALLS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn the_raspberry_view_is_the_low_bits_plus_the_block() {
        assert_eq!(raspberry_page(0x3f), 0x3f);
        assert_eq!(raspberry_block(0x3f), 0);
        assert_eq!(raspberry_page(0x40), 0);
        assert_eq!(raspberry_block(0x40), 1);
        assert_eq!(raspberry_page(PADDR_EMPTY), PAGE_MASK);
        assert_eq!(raspberry_block(PADDR_EMPTY), PADDR_EMPTY >> VIEW_BITS);
    }
}
