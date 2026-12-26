//! File-backed persistent flash device.
//!
//! [`FileDevice`] keeps the flash contents in a file named by the `name`
//! argument of `open`, with the geometry from `ftl.yaml`'s `file` section.
//! Writes and erases change an in-memory view and are persisted to the file by
//! `flush`, which calls `sync_data`. Reopening the same file restores the
//! programmed bitmap and the programmed pages, so recovery survives process
//! exit and a later open.
//!
//! The file layout starts with a 4096 byte header holding the magic, version
//! and geometry. A one byte programmed flag per physical page follows at
//! offset 4096, then the page data begins at a 4096 byte aligned offset.
//! Opening with `O_CREAT` creates a missing file. `O_TRUNC` formats an existing
//! file. An existing file whose header or length disagree with the build is
//! refused instead of being read as empty.

use core::ffi::{c_char, c_int};
use core::ptr;
use core::slice;
use std::collections::HashMap;
use std::ffi::CStr;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::Mutex;

use crate::device::{
    device, device_address, device_request, DeviceDirection, DeviceOperations,
    DEVICE_NR_BLOCKS_BITS, DEVICE_NR_BUS_BITS, DEVICE_NR_CHIPS_BITS, DEVICE_NR_PAGES_BITS,
    DEVICE_PAGE_SIZE, PADDR_EMPTY,
};
use crate::{pr_err, pr_info};

const FILE_MAGIC: u64 = 0x4649_4c45_4654_4c31;
const FILE_VERSION: u64 = 1;
const HEADER_BYTES: usize = 4096;

/// Runtime geometry this backend installs into the device.
#[derive(Clone, Copy)]
struct Geometry {
    nr_bus: usize,
    nr_chips: usize,
    nr_blocks: usize,
    pages_per_block: usize,
    page_size: usize,
    pages_per_segment: usize,
    page_count: usize,
    data_offset: u64,
}

impl Geometry {
    fn current() -> Self {
        let nr_bus = 1usize << DEVICE_NR_BUS_BITS;
        let nr_chips = 1usize << DEVICE_NR_CHIPS_BITS;
        let nr_blocks = 1usize << DEVICE_NR_BLOCKS_BITS;
        let pages_per_block = 1usize << DEVICE_NR_PAGES_BITS;
        let page_size = DEVICE_PAGE_SIZE;
        let pages_per_segment = nr_bus * nr_chips * pages_per_block;
        let page_count = nr_blocks * pages_per_segment;
        let data_offset = align_up(HEADER_BYTES + page_count, HEADER_BYTES) as u64;
        Self {
            nr_bus,
            nr_chips,
            nr_blocks,
            pages_per_block,
            page_size,
            pages_per_segment,
            page_count,
            data_offset,
        }
    }

    fn total_bytes(self) -> u64 {
        self.data_offset + (self.page_count * self.page_size) as u64
    }
}

fn align_up(value: usize, align: usize) -> usize {
    value.div_ceil(align) * align
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn invalid_data(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn errno(err: &io::Error) -> c_int {
    err.raw_os_error().unwrap_or(match err.kind() {
        io::ErrorKind::InvalidData => libc::EINVAL,
        _ => libc::EIO,
    })
}

fn header_image(geometry: Geometry) -> Vec<u8> {
    FILE_MAGIC
        .to_le_bytes()
        .into_iter()
        .chain(FILE_VERSION.to_le_bytes())
        .chain((geometry.nr_bus as u64).to_le_bytes())
        .chain((geometry.nr_chips as u64).to_le_bytes())
        .chain((geometry.nr_blocks as u64).to_le_bytes())
        .chain((geometry.pages_per_block as u64).to_le_bytes())
        .chain((geometry.page_size as u64).to_le_bytes())
        .chain(std::iter::repeat_n(0, HEADER_BYTES - 56))
        .collect()
}

fn format_file(mut file: File, geometry: Geometry) -> io::Result<File> {
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&header_image(geometry))?;
    file.set_len(geometry.total_bytes())?;
    file.sync_all()?;
    Ok(file)
}

fn open_file(path: &str, create: bool) -> io::Result<(File, bool)> {
    let open = || OpenOptions::new().read(true).write(true).open(path);
    open().map(|file| (file, false)).or_else(|err| {
        if err.kind() != io::ErrorKind::NotFound || !create {
            return Err(err);
        }
        OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
            .map(|file| (file, true))
            .or_else(|create_err| {
                if create_err.kind() != io::ErrorKind::AlreadyExists {
                    return Err(create_err);
                }
                open().map(|file| (file, false))
            })
    })
}

fn open_state(path: &str, flags: c_int) -> io::Result<(FileState, Geometry)> {
    let geometry = Geometry::current();
    let (file, created) = open_file(path, flags & libc::O_CREAT != 0)?;
    let file = if created || flags & libc::O_TRUNC != 0 {
        format_file(file, geometry)?
    } else {
        file
    };
    let state = FileState::load(file, geometry)?;
    Ok((state, geometry))
}

struct FileState {
    file: File,
    geometry: Geometry,
    programmed: Vec<u8>,
    pending: HashMap<usize, Vec<u8>>,
    meta_dirty: bool,
}

impl FileState {
    fn load(mut file: File, geometry: Geometry) -> io::Result<Self> {
        let mut header = vec![0u8; HEADER_BYTES];
        file.seek(SeekFrom::Start(0))?;
        file.read_exact(&mut header)?;
        if read_u64(&header, 0) != FILE_MAGIC {
            return Err(invalid_data("bad file flash magic"));
        }
        if read_u64(&header, 8) != FILE_VERSION {
            return Err(invalid_data("unsupported file flash version"));
        }
        let stored = [
            read_u64(&header, 16),
            read_u64(&header, 24),
            read_u64(&header, 32),
            read_u64(&header, 40),
            read_u64(&header, 48),
        ];
        let expected = [
            geometry.nr_bus as u64,
            geometry.nr_chips as u64,
            geometry.nr_blocks as u64,
            geometry.pages_per_block as u64,
            geometry.page_size as u64,
        ];
        if stored != expected {
            return Err(invalid_data("file flash geometry mismatch"));
        }
        if file.metadata()?.len() != geometry.total_bytes() {
            return Err(invalid_data("file flash length mismatch"));
        }
        let mut programmed = vec![0u8; geometry.page_count];
        file.seek(SeekFrom::Start(HEADER_BYTES as u64))?;
        file.read_exact(&mut programmed)?;
        Ok(Self {
            file,
            geometry,
            programmed,
            pending: HashMap::new(),
            meta_dirty: false,
        })
    }

    fn index_of(&self, paddr: device_address) -> Option<usize> {
        if paddr.lpn == PADDR_EMPTY {
            return None;
        }
        let segment = paddr.block() as usize;
        let page = paddr.segment_page() as usize;
        if segment >= self.geometry.nr_blocks || page >= self.geometry.pages_per_segment {
            return None;
        }
        Some(segment * self.geometry.pages_per_segment + page)
    }

    fn persist(&mut self) -> io::Result<()> {
        if !self.meta_dirty && self.pending.is_empty() {
            return Ok(());
        }
        let geometry = self.geometry;
        let file = &mut self.file;
        self.pending.iter().try_for_each(|(&index, data)| {
            let offset = geometry.data_offset + (index * geometry.page_size) as u64;
            file.seek(SeekFrom::Start(offset))?;
            file.write_all(data)
        })?;
        if self.meta_dirty {
            file.seek(SeekFrom::Start(HEADER_BYTES as u64))?;
            file.write_all(&self.programmed)?;
        }
        file.sync_data()?;
        self.pending.clear();
        self.meta_dirty = false;
        Ok(())
    }
}

/// Persistent file-backed flash device.
struct FileDevice {
    state: Mutex<Option<FileState>>,
}

impl FileDevice {
    fn new() -> Self {
        Self {
            state: Mutex::new(None),
        }
    }
}

impl DeviceOperations for FileDevice {
    /// Open the file `name` and load its programmed bitmap. A missing file is
    /// created when `O_CREAT` is set. `O_TRUNC` formats an existing file.
    ///
    /// # Safety
    /// `dev` is the device this backend was installed into.
    unsafe fn open(&self, dev: *mut device, name: *const c_char, flags: c_int) -> c_int {
        if name.is_null() {
            pr_err!("file flash needs a path name");
            return -libc::EINVAL;
        }
        // SAFETY: the open contract gives a NUL terminated string when the
        // pointer is not null.
        let path = match unsafe { CStr::from_ptr(name) }
            .to_str()
            .ok()
            .filter(|path| !path.is_empty())
        {
            Some(path) => path,
            None => {
                pr_err!("file flash name is not a valid path");
                return -libc::EINVAL;
            }
        };
        let (state, geometry) = match open_state(path, flags) {
            Ok(opened) => opened,
            Err(err) => {
                pr_err!("file flash open failed ({})", err);
                return -errno(&err);
            }
        };

        // SAFETY: `dev` is the live device this backend was installed into.
        unsafe {
            (*dev).info.nr_bus = geometry.nr_bus;
            (*dev).info.nr_chips = geometry.nr_chips;
            (*dev).info.package.nr_blocks = geometry.nr_blocks;
            (*dev).info.package.block.nr_pages = geometry.pages_per_block;
            (*dev).info.package.block.page.size = geometry.page_size;
            (*dev).badseg_bitmap = ptr::null_mut();
        }
        *self.state.lock().expect("file flash state lock") = Some(state);
        pr_info!(
            "file flash opened (path: {}, size: {} bytes)",
            path,
            geometry.total_bytes()
        );
        0
    }

    /// Program one page in the in-memory view. A page already programmed since
    /// its last erase is refused.
    ///
    /// # Safety
    /// `dev` is the device this backend was installed into and `request` is a
    /// live request.
    unsafe fn write(&self, _dev: *mut device, request: *mut device_request) -> isize {
        // SAFETY: `request` is live for this call.
        let request = unsafe { &mut *request };
        if request.data.is_null() || request.direction() != Some(DeviceDirection::Write) {
            pr_err!("file flash write needs a data pointer and the write flag");
            return -(libc::EINVAL as isize);
        }
        let mut guard = self.state.lock().expect("file flash state lock");
        let Some(state) = guard.as_mut() else {
            pr_err!("file flash is not open");
            return -(libc::EBADF as isize);
        };
        if request.data_len != state.geometry.page_size {
            pr_err!("file flash write length mismatch");
            return -(libc::EINVAL as isize);
        }
        let Some(index) = state.index_of(request.paddr) else {
            pr_err!("file flash write address is out of range");
            return -(libc::EINVAL as isize);
        };
        if state.programmed[index] != 0 {
            pr_err!("file flash page is already programmed");
            return -(libc::EINVAL as isize);
        }
        // SAFETY: the request contract ties `data` to `data_len` readable
        // bytes.
        let source =
            unsafe { slice::from_raw_parts(request.data as *const u8, state.geometry.page_size) };
        state.programmed[index] = 1;
        state.meta_dirty = true;
        state.pending.insert(index, source.to_vec());
        let page_size = state.geometry.page_size;
        drop(guard);
        if let Some(end_rq) = request.end_rq {
            // SAFETY: `request` is live and its completion callback, when
            // present, is valid.
            unsafe { end_rq(request) };
        }
        page_size as isize
    }

    /// Read one page from the pending view, the file, or an erased zero fill.
    ///
    /// # Safety
    /// `dev` is the device this backend was installed into and `request` is a
    /// live request.
    unsafe fn read(&self, _dev: *mut device, request: *mut device_request) -> isize {
        // SAFETY: `request` is live for this call.
        let request = unsafe { &mut *request };
        if request.data.is_null() || request.direction() != Some(DeviceDirection::Read) {
            pr_err!("file flash read needs a data pointer and the read flag");
            return -(libc::EINVAL as isize);
        }
        let mut guard = self.state.lock().expect("file flash state lock");
        let Some(state) = guard.as_mut() else {
            pr_err!("file flash is not open");
            return -(libc::EBADF as isize);
        };
        if request.data_len != state.geometry.page_size {
            pr_err!("file flash read length mismatch");
            return -(libc::EINVAL as isize);
        }
        let Some(index) = state.index_of(request.paddr) else {
            pr_err!("file flash read address is out of range");
            return -(libc::EINVAL as isize);
        };
        let page_size = state.geometry.page_size;
        // SAFETY: the request contract ties `data` to `data_len` writable
        // bytes.
        let destination = unsafe { slice::from_raw_parts_mut(request.data as *mut u8, page_size) };
        let result = match state.pending.get(&index) {
            Some(data) => {
                destination.copy_from_slice(data);
                Ok(())
            }
            None if state.programmed[index] == 0 => {
                destination.fill(0);
                Ok(())
            }
            None => {
                let offset = state.geometry.data_offset + (index * page_size) as u64;
                state
                    .file
                    .seek(SeekFrom::Start(offset))
                    .and_then(|_| state.file.read_exact(destination))
            }
        };
        drop(guard);
        result.map_or_else(
            |err| {
                pr_err!("file flash read failed ({})", err);
                -errno(&err) as isize
            },
            |()| {
                if let Some(end_rq) = request.end_rq {
                    // SAFETY: `request` is live and its completion callback,
                    // when present, is valid.
                    unsafe { end_rq(request) };
                }
                page_size as isize
            },
        )
    }

    /// Erase one segment in the in-memory view.
    ///
    /// # Safety
    /// `dev` is the device this backend was installed into and `request` is a
    /// live request.
    unsafe fn erase(&self, _dev: *mut device, request: *mut device_request) -> c_int {
        // SAFETY: `request` is live for this call.
        let request = unsafe { &mut *request };
        if request.direction() != Some(DeviceDirection::Erase) {
            pr_err!("file flash erase needs the erase flag");
            return -libc::EINVAL;
        }
        let mut guard = self.state.lock().expect("file flash state lock");
        let Some(state) = guard.as_mut() else {
            pr_err!("file flash is not open");
            return -libc::EBADF;
        };
        let segment = request.paddr.block() as usize;
        if segment >= state.geometry.nr_blocks {
            pr_err!("file flash erase segment is out of range");
            return -libc::EINVAL;
        }
        let start = segment * state.geometry.pages_per_segment;
        (start..start + state.geometry.pages_per_segment).for_each(|index| {
            state.programmed[index] = 0;
            state.pending.remove(&index);
        });
        state.meta_dirty = true;
        drop(guard);
        if let Some(end_rq) = request.end_rq {
            // SAFETY: `request` is live and its completion callback, when
            // present, is valid.
            unsafe { end_rq(request) };
        }
        0
    }

    /// Persist the pending view and release the open file.
    ///
    /// # Safety
    /// `dev` is the device this backend was installed into.
    unsafe fn close(&self, _dev: *mut device) -> c_int {
        let mut guard = self.state.lock().expect("file flash state lock");
        let Some(mut state) = guard.take() else {
            return 0;
        };
        state.persist().map(|()| 0).unwrap_or_else(|err| {
            pr_err!("file flash close flush failed ({})", err);
            -errno(&err)
        })
    }

    /// Persist the pending view to the file and sync it.
    ///
    /// # Safety
    /// `dev` is the device this backend was installed into.
    unsafe fn flush(&self, _dev: *mut device) -> c_int {
        let mut guard = self.state.lock().expect("file flash state lock");
        let Some(state) = guard.as_mut() else {
            pr_err!("file flash is not open");
            return -libc::EBADF;
        };
        state.persist().map(|()| 0).unwrap_or_else(|err| {
            pr_err!("file flash flush failed ({})", err);
            -errno(&err)
        })
    }
}

/// Initialize the file backend on `dev`.
///
/// # Safety
/// `dev` is `NULL` or a live device with no backend installed yet.
#[no_mangle]
pub unsafe extern "C" fn ffi_file_device_init(dev: *mut device, _flags: u64) -> c_int {
    if dev.is_null() {
        return -libc::EINVAL;
    }
    // SAFETY: the null check above keeps `dev` live and it has no backend.
    unsafe {
        (*dev).install_backend(FileDevice::new());
        (*dev).d_submodule_exit = Some(ffi_file_device_exit);
    }
    0
}

/// Deallocate the file backend.
///
/// # Safety
/// `dev` is `NULL` or a device whose backend is a [`FileDevice`] from
/// [`ffi_file_device_init`].
#[no_mangle]
pub unsafe extern "C" fn ffi_file_device_exit(dev: *mut device) -> c_int {
    if dev.is_null() || (*dev).d_private.is_null() {
        return 0;
    }
    // SAFETY: `dev` has a live vtable installed by `ffi_file_device_init`.
    unsafe {
        if let Some(close) = (*dev).d_op.as_ref().and_then(|ops| ops.close) {
            let _ = close(dev);
        }
        (*dev).uninstall_backend::<FileDevice>();
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::{ffi_device_module_exit, ffi_device_module_init, DeviceModule, Request};
    #[cfg(not(feature = "no-journal"))]
    use crate::ftl::{page_core, page_read, page_write, PageFtl};
    use core::ffi::c_void;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use std::ffi::CString;
    use std::path::PathBuf;

    const OPEN_FLAGS: c_int = libc::O_CREAT | libc::O_RDWR;

    struct TempPath(PathBuf);

    impl TempPath {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "ftl-file-device-{}-{}-{}",
                std::process::id(),
                tag,
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = std::fs::remove_file(&path);
            Self(path)
        }

        fn cstring(&self) -> CString {
            CString::new(self.0.to_str().expect("utf8 temp path")).expect("no interior NUL")
        }
    }

    impl Drop for TempPath {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn init_device() -> *mut device {
        let mut dev: *mut device = ptr::null_mut();
        // SAFETY: `dev` is a writable out parameter and `DeviceModule::File`
        // names this backend.
        let ret = unsafe { ffi_device_module_init(DeviceModule::File as u64, &mut dev, 0) };
        assert_eq!(ret, 0, "file device module init");
        assert!(!dev.is_null());
        dev
    }

    unsafe fn open_device(dev: *mut device, name: *const c_char, flags: c_int) -> c_int {
        // SAFETY: `dev` is a live device with its vtable installed.
        let open = unsafe { (*(*dev).d_op).open }.expect("file vtable has open");
        // SAFETY: `dev` is live and `name` is null or a C string.
        unsafe { open(dev, name, flags) }
    }

    unsafe fn dev_write(dev: *mut device, request: *mut device_request) -> isize {
        // SAFETY: `dev` is a live device with its vtable installed.
        let write = unsafe { (*(*dev).d_op).write }.expect("file vtable has write");
        // SAFETY: `dev` and `request` are live.
        unsafe { write(dev, request) }
    }

    unsafe fn dev_read(dev: *mut device, request: *mut device_request) -> isize {
        // SAFETY: `dev` is a live device with its vtable installed.
        let read = unsafe { (*(*dev).d_op).read }.expect("file vtable has read");
        // SAFETY: `dev` and `request` are live.
        unsafe { read(dev, request) }
    }

    unsafe fn dev_erase(dev: *mut device, request: *mut device_request) -> c_int {
        // SAFETY: `dev` is a live device with its vtable installed.
        let erase = unsafe { (*(*dev).d_op).erase }.expect("file vtable has erase");
        // SAFETY: `dev` and `request` are live.
        unsafe { erase(dev, request) }
    }

    unsafe fn dev_flush(dev: *mut device) -> c_int {
        // SAFETY: `dev` is a live device with its vtable installed.
        let flush = unsafe { (*(*dev).d_op).flush }.expect("file vtable has flush");
        // SAFETY: `dev` is live.
        unsafe { flush(dev) }
    }

    fn make_request(direction: DeviceDirection, paddr: device_address, data: &mut [u8]) -> Request {
        let mut request = Request::new().expect("allocate request");
        request.flag = direction.into();
        request.paddr = paddr;
        request.data_len = data.len();
        request.data = data.as_mut_ptr().cast::<c_void>();
        request.end_rq = None;
        request
    }

    #[test]
    fn write_read_flush_and_reopen_round_trip() {
        let path = TempPath::new("roundtrip");
        let name = path.cstring();
        let mut page = vec![0x5au8; DEVICE_PAGE_SIZE];
        let paddr = device_address::from_segment_page(0, 0);

        let dev = init_device();
        // SAFETY: `dev` is live and `name` is a C string.
        assert_eq!(unsafe { open_device(dev, name.as_ptr(), OPEN_FLAGS) }, 0);
        // SAFETY: `dev` is open and `page` is a full page.
        unsafe {
            assert_eq!((*dev).nr_segments(), 1usize << DEVICE_NR_BLOCKS_BITS);
            assert_eq!(
                (*dev).pages_per_segment(),
                (1 << DEVICE_NR_BUS_BITS)
                    * (1 << DEVICE_NR_CHIPS_BITS)
                    * (1 << DEVICE_NR_PAGES_BITS)
            );
        }
        let write = make_request(DeviceDirection::Write, paddr, &mut page);
        // SAFETY: `dev` and `write` are live.
        assert_eq!(
            unsafe { dev_write(dev, write.as_ptr()) },
            DEVICE_PAGE_SIZE as isize
        );
        let read = make_request(DeviceDirection::Read, paddr, &mut page);
        // SAFETY: `dev` and `read` are live.
        assert_eq!(
            unsafe { dev_read(dev, read.as_ptr()) },
            DEVICE_PAGE_SIZE as isize
        );
        // SAFETY: `dev` is live.
        assert_eq!(unsafe { dev_flush(dev) }, 0);
        // SAFETY: `dev` is live and no request is in flight.
        assert_eq!(unsafe { ffi_device_module_exit(dev) }, 0);

        let dev = init_device();
        // SAFETY: `dev` is live and `name` is a C string.
        assert_eq!(unsafe { open_device(dev, name.as_ptr(), libc::O_RDWR) }, 0);
        let read = make_request(DeviceDirection::Read, paddr, &mut page);
        // SAFETY: `dev` and `read` are live.
        assert_eq!(
            unsafe { dev_read(dev, read.as_ptr()) },
            DEVICE_PAGE_SIZE as isize
        );
        assert!(page.iter().all(|&byte| byte == 0x5a));

        let erase = make_request(DeviceDirection::Erase, paddr, &mut []);
        // SAFETY: `dev` and `erase` are live.
        assert_eq!(unsafe { dev_erase(dev, erase.as_ptr()) }, 0);
        // SAFETY: `dev` is live.
        assert_eq!(unsafe { dev_flush(dev) }, 0);
        // SAFETY: `dev` is live and no request is in flight.
        assert_eq!(unsafe { ffi_device_module_exit(dev) }, 0);

        let dev = init_device();
        // SAFETY: `dev` is live and `name` is a C string.
        assert_eq!(unsafe { open_device(dev, name.as_ptr(), libc::O_RDWR) }, 0);
        let read = make_request(DeviceDirection::Read, paddr, &mut page);
        // SAFETY: `dev` and `read` are live.
        assert_eq!(
            unsafe { dev_read(dev, read.as_ptr()) },
            DEVICE_PAGE_SIZE as isize
        );
        assert!(page.iter().all(|&byte| byte == 0));
        // SAFETY: `dev` is live and no request is in flight.
        assert_eq!(unsafe { ffi_device_module_exit(dev) }, 0);
    }

    #[test]
    fn flush_boundary_and_double_program_are_enforced() {
        let path = TempPath::new("flush");
        let name = path.cstring();
        let mut page = vec![0x33u8; DEVICE_PAGE_SIZE];
        let paddr = device_address::from_segment_page(0, 0);

        let dev = init_device();
        // SAFETY: `dev` is live and `name` is a C string.
        assert_eq!(unsafe { open_device(dev, name.as_ptr(), OPEN_FLAGS) }, 0);
        let write = make_request(DeviceDirection::Write, paddr, &mut page);
        // SAFETY: `dev` and `write` are live.
        assert_eq!(
            unsafe { dev_write(dev, write.as_ptr()) },
            DEVICE_PAGE_SIZE as isize
        );

        // A second open sees only the durable state before the first device
        // flushes.
        let second = init_device();
        // SAFETY: `second` is live and `name` is a C string.
        assert_eq!(
            unsafe { open_device(second, name.as_ptr(), libc::O_RDWR) },
            0
        );
        let mut zero = vec![0xaau8; DEVICE_PAGE_SIZE];
        let read = make_request(DeviceDirection::Read, paddr, &mut zero);
        // SAFETY: `second` and `read` are live.
        assert_eq!(
            unsafe { dev_read(second, read.as_ptr()) },
            DEVICE_PAGE_SIZE as isize
        );
        assert!(zero.iter().all(|&byte| byte == 0));
        // SAFETY: `second` is live and no request is in flight.
        assert_eq!(unsafe { ffi_device_module_exit(second) }, 0);

        // SAFETY: `dev` is live.
        assert_eq!(unsafe { dev_flush(dev) }, 0);
        let second_write = make_request(DeviceDirection::Write, paddr, &mut page);
        // SAFETY: `dev` and `second_write` are live.
        assert_eq!(
            unsafe { dev_write(dev, second_write.as_ptr()) },
            -(libc::EINVAL as isize)
        );
        // SAFETY: `dev` is live and no request is in flight.
        assert_eq!(unsafe { ffi_device_module_exit(dev) }, 0);

        let dev = init_device();
        // SAFETY: `dev` is live and `name` is a C string.
        assert_eq!(unsafe { open_device(dev, name.as_ptr(), libc::O_RDWR) }, 0);
        let again = make_request(DeviceDirection::Write, paddr, &mut page);
        // SAFETY: `dev` and `again` are live.
        assert_eq!(
            unsafe { dev_write(dev, again.as_ptr()) },
            -(libc::EINVAL as isize)
        );
        // SAFETY: `dev` is live.
        assert_eq!(unsafe { dev_flush(dev) }, 0);
        // SAFETY: `dev` is live and no request is in flight.
        assert_eq!(unsafe { ffi_device_module_exit(dev) }, 0);
    }

    #[test]
    fn open_rejects_errors_and_trunc_formats() {
        let path = TempPath::new("errors");
        let name = path.cstring();
        let dev = init_device();
        // SAFETY: `dev` is live.
        assert_eq!(
            unsafe { open_device(dev, ptr::null(), OPEN_FLAGS) },
            -libc::EINVAL
        );
        // SAFETY: `dev` is live and no file exists at `name` yet.
        assert_eq!(
            unsafe { open_device(dev, name.as_ptr(), libc::O_RDWR) },
            -libc::ENOENT
        );
        // SAFETY: `dev` is live and `name` is a C string.
        assert_eq!(unsafe { open_device(dev, name.as_ptr(), OPEN_FLAGS) }, 0);
        // SAFETY: `dev` is live and no request is in flight.
        assert_eq!(unsafe { ffi_device_module_exit(dev) }, 0);

        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path.0)
            .expect("open file for corruption");
        let mut byte = [0u8; 8];
        file.seek(SeekFrom::Start(0)).unwrap();
        file.read_exact(&mut byte).unwrap();
        byte[0] ^= 0xff;
        file.seek(SeekFrom::Start(0)).unwrap();
        file.write_all(&byte).unwrap();

        let dev = init_device();
        // SAFETY: `dev` is live and `name` is a C string.
        assert_eq!(
            unsafe { open_device(dev, name.as_ptr(), libc::O_RDWR) },
            -libc::EINVAL
        );

        // `O_TRUNC` recreates a valid empty file.
        // SAFETY: `dev` is live and `name` is a C string.
        assert_eq!(
            unsafe { open_device(dev, name.as_ptr(), OPEN_FLAGS | libc::O_TRUNC) },
            0
        );
        let mut page = vec![0x77u8; DEVICE_PAGE_SIZE];
        let paddr = device_address::from_segment_page(0, 0);
        let write = make_request(DeviceDirection::Write, paddr, &mut page);
        // SAFETY: `dev` and `write` are live.
        assert_eq!(
            unsafe { dev_write(dev, write.as_ptr()) },
            DEVICE_PAGE_SIZE as isize
        );
        // SAFETY: `dev` is live and no request is in flight.
        assert_eq!(unsafe { ffi_device_module_exit(dev) }, 0);

        let dev = init_device();
        // SAFETY: `dev` is live and `name` is a C string.
        assert_eq!(
            unsafe { open_device(dev, name.as_ptr(), OPEN_FLAGS | libc::O_TRUNC) },
            0
        );
        let read = make_request(DeviceDirection::Read, paddr, &mut page);
        // SAFETY: `dev` and `read` are live.
        assert_eq!(
            unsafe { dev_read(dev, read.as_ptr()) },
            DEVICE_PAGE_SIZE as isize
        );
        assert!(page.iter().all(|&byte| byte == 0));
        // SAFETY: `dev` is live and no request is in flight.
        assert_eq!(unsafe { ffi_device_module_exit(dev) }, 0);
    }

    #[cfg(not(feature = "no-journal"))]
    fn ftl_request(direction: DeviceDirection, sector: usize, data: &mut [u8]) -> Request {
        let mut request = Request::new().expect("allocate request");
        request.flag = direction.into();
        request.sector = sector;
        request.data_len = data.len();
        request.data = data.as_mut_ptr().cast::<c_void>();
        request.end_rq = None;
        request
    }

    #[test]
    #[cfg(not(feature = "no-journal"))]
    fn page_ftl_recovers_over_file_device() {
        let path = TempPath::new("ftl-recover");
        let name = path.cstring();

        let dev = init_device();
        let mut pgftl = Box::new(PageFtl::new());
        pgftl.dev = dev;
        // SAFETY: `pgftl` is live and unmoved for the call, and `name` is a C
        // string.
        assert_eq!(
            unsafe {
                page_core::open_without_collector(
                    ptr::addr_of_mut!(*pgftl),
                    name.as_ptr(),
                    OPEN_FLAGS,
                )
            },
            0
        );
        for lpn in 0..2 {
            let mut data = vec![0x20 + lpn as u8; DEVICE_PAGE_SIZE];
            let mut request =
                ftl_request(DeviceDirection::Write, lpn * DEVICE_PAGE_SIZE, &mut data);
            assert_eq!(
                page_write::write_page(&mut pgftl, &mut request).expect("write page"),
                DEVICE_PAGE_SIZE
            );
        }
        // Abandon without the page FTL close: the journal alone must recover.
        drop(pgftl);
        // SAFETY: no FTL uses the device now.
        assert_eq!(unsafe { ffi_device_module_exit(dev) }, 0);

        let dev = init_device();
        let mut pgftl = Box::new(PageFtl::new());
        pgftl.dev = dev;
        // SAFETY: `pgftl` is live and unmoved for the call, and `name` is a C
        // string.
        assert_eq!(
            unsafe {
                page_core::open_without_collector(
                    ptr::addr_of_mut!(*pgftl),
                    name.as_ptr(),
                    OPEN_FLAGS,
                )
            },
            0
        );
        for lpn in 0..2 {
            let mut data = vec![0u8; DEVICE_PAGE_SIZE];
            let mut request = ftl_request(DeviceDirection::Read, lpn * DEVICE_PAGE_SIZE, &mut data);
            assert_eq!(
                page_read::read_page(&mut pgftl, &mut request).expect("read page"),
                DEVICE_PAGE_SIZE
            );
            assert!(data.iter().all(|&byte| byte == 0x20 + lpn as u8));
        }
        // Clean close writes a checkpoint and erases the journal.
        // SAFETY: `pgftl` is live and no collector thread exists.
        assert_eq!(unsafe { page_core::close(ptr::addr_of_mut!(*pgftl)) }, 0);
        // SAFETY: the FTL closed the device and no request is in flight.
        assert_eq!(unsafe { ffi_device_module_exit(dev) }, 0);

        let dev = init_device();
        let mut pgftl = Box::new(PageFtl::new());
        pgftl.dev = dev;
        // SAFETY: `pgftl` is live and unmoved for the call, and `name` is a C
        // string.
        assert_eq!(
            unsafe {
                page_core::open_without_collector(
                    ptr::addr_of_mut!(*pgftl),
                    name.as_ptr(),
                    OPEN_FLAGS,
                )
            },
            0
        );
        for lpn in 0..2 {
            let mut data = vec![0u8; DEVICE_PAGE_SIZE];
            let mut request = ftl_request(DeviceDirection::Read, lpn * DEVICE_PAGE_SIZE, &mut data);
            assert_eq!(
                page_read::read_page(&mut pgftl, &mut request).expect("read page"),
                DEVICE_PAGE_SIZE
            );
            assert!(data.iter().all(|&byte| byte == 0x20 + lpn as u8));
        }
        // SAFETY: `pgftl` is live and no collector thread exists.
        assert_eq!(unsafe { page_core::close(ptr::addr_of_mut!(*pgftl)) }, 0);
        // SAFETY: the FTL closed the device and no request is in flight.
        assert_eq!(unsafe { ffi_device_module_exit(dev) }, 0);
    }

    #[test]
    fn null_init_and_bad_requests_are_rejected() {
        // SAFETY: null inputs are the documented error path.
        unsafe {
            assert_eq!(ffi_file_device_init(ptr::null_mut(), 0), -libc::EINVAL);
        }
        let path = TempPath::new("bad");
        let name = path.cstring();
        let dev = init_device();
        // SAFETY: `dev` is live and `name` is a C string.
        assert_eq!(unsafe { open_device(dev, name.as_ptr(), OPEN_FLAGS) }, 0);
        let mut page = vec![0u8; DEVICE_PAGE_SIZE];
        let paddr = device_address::from_segment_page(0, 0);
        let wrong = make_request(DeviceDirection::Read, paddr, &mut page);
        // SAFETY: `dev` and `wrong` are live.
        assert_eq!(
            unsafe { dev_write(dev, wrong.as_ptr()) },
            -(libc::EINVAL as isize)
        );
        let mut short = vec![0u8; 4];
        let request = make_request(DeviceDirection::Read, paddr, &mut short);
        // SAFETY: `dev` and `request` are live.
        assert_eq!(
            unsafe { dev_read(dev, request.as_ptr()) },
            -(libc::EINVAL as isize)
        );
        // SAFETY: `dev` is live and no request is in flight.
        assert_eq!(unsafe { ffi_device_module_exit(dev) }, 0);
    }
}
