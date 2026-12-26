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

use core::ffi::c_int;
use std::collections::HashMap;
use std::ffi::CStr;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;

use crate::device::{
    device_address, Board, DeviceBackend, Geometry, DEVICE_NR_BLOCKS_BITS, DEVICE_NR_BUS_BITS,
    DEVICE_NR_CHIPS_BITS, DEVICE_NR_PAGES_BITS, DEVICE_PAGE_SIZE, PADDR_EMPTY,
};
use crate::{pr_err, pr_info};

const FILE_MAGIC: u64 = 0x4649_4c45_4654_4c31;
const FILE_VERSION: u64 = 1;
const HEADER_BYTES: usize = 4096;

/// Runtime geometry this backend installs into the device.
#[derive(Clone, Copy)]
struct FileGeometry {
    nr_bus: usize,
    nr_chips: usize,
    nr_blocks: usize,
    pages_per_block: usize,
    page_size: usize,
    pages_per_segment: usize,
    page_count: usize,
    data_offset: u64,
}

impl FileGeometry {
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

    fn board_geometry(self) -> Geometry {
        Geometry {
            nr_bus: self.nr_bus,
            nr_chips: self.nr_chips,
            nr_blocks: self.nr_blocks,
            pages_per_block: self.pages_per_block,
            page_size: self.page_size,
        }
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

fn header_image(geometry: FileGeometry) -> Vec<u8> {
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

fn format_file(mut file: File, geometry: FileGeometry) -> io::Result<File> {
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

fn open_state(path: &str, flags: c_int) -> io::Result<FileState> {
    let geometry = FileGeometry::current();
    let (file, created) = open_file(path, flags & libc::O_CREAT != 0)?;
    let file = if created || flags & libc::O_TRUNC != 0 {
        format_file(file, geometry)?
    } else {
        file
    };
    FileState::load(file, geometry)
}

struct FileState {
    file: File,
    geometry: FileGeometry,
    programmed: Vec<u8>,
    pending: HashMap<usize, Vec<u8>>,
    meta_dirty: bool,
}

impl FileState {
    fn load(mut file: File, geometry: FileGeometry) -> io::Result<Self> {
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
        self.pending.iter().try_for_each(|(&index, data)| {
            let offset = geometry.data_offset + (index * geometry.page_size) as u64;
            self.file.seek(SeekFrom::Start(offset))?;
            self.file.write_all(data)
        })?;
        if self.meta_dirty {
            self.file.seek(SeekFrom::Start(HEADER_BYTES as u64))?;
            self.file.write_all(&self.programmed)?;
        }
        self.file.sync_data()?;
        self.pending.clear();
        self.meta_dirty = false;
        Ok(())
    }
}

/// Read one stored page without moving the shared file cursor.
fn read_at(state: &FileState, index: usize, data: &mut [u8]) -> io::Result<()> {
    let mut offset = state.geometry.data_offset + (index * state.geometry.page_size) as u64;
    let mut filled = 0;
    while filled < data.len() {
        match state.file.read_at(&mut data[filled..], offset) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "file flash read reached end of file",
                ));
            }
            Ok(count) => {
                filled += count;
                offset += count as u64;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Persistent file-backed flash device.
pub struct FileDevice {
    state: Option<FileState>,
}

impl FileDevice {
    /// Create a closed file-backed device.
    #[must_use]
    pub fn new() -> Self {
        Self { state: None }
    }
}

impl Default for FileDevice {
    fn default() -> Self {
        Self::new()
    }
}

impl DeviceBackend for FileDevice {
    fn open(&mut self, board: &mut Board, name: Option<&CStr>, flags: c_int) -> c_int {
        let path = match name
            .and_then(|name| name.to_str().ok())
            .filter(|path| !path.is_empty())
        {
            Some(path) => path,
            None => {
                pr_err!("file flash name is not a valid path");
                return -libc::EINVAL;
            }
        };
        let state = match open_state(path, flags) {
            Ok(state) => state,
            Err(err) => {
                pr_err!("file flash open failed ({})", err);
                return -errno(&err);
            }
        };
        board.set_geometry(state.geometry.board_geometry());
        let total_bytes = state.geometry.total_bytes();
        self.state = Some(state);
        pr_info!(
            "file flash opened (path: {}, size: {} bytes)",
            path,
            total_bytes
        );
        0
    }

    fn write(&mut self, _board: &Board, paddr: device_address, data: &[u8]) -> isize {
        let Some(state) = self.state.as_mut() else {
            pr_err!("file flash is not open");
            return -(libc::EBADF as isize);
        };
        if data.len() != state.geometry.page_size {
            pr_err!("file flash write length mismatch");
            return -(libc::EINVAL as isize);
        }
        let Some(index) = state.index_of(paddr) else {
            pr_err!("file flash write address is out of range");
            return -(libc::EINVAL as isize);
        };
        if state.programmed[index] != 0 {
            pr_err!("file flash page is already programmed");
            return -(libc::EINVAL as isize);
        }
        state.programmed[index] = 1;
        state.meta_dirty = true;
        state.pending.insert(index, data.to_vec());
        state.geometry.page_size as isize
    }

    fn read(&self, _board: &Board, paddr: device_address, data: &mut [u8]) -> isize {
        let Some(state) = self.state.as_ref() else {
            pr_err!("file flash is not open");
            return -(libc::EBADF as isize);
        };
        if data.len() != state.geometry.page_size {
            pr_err!("file flash read length mismatch");
            return -(libc::EINVAL as isize);
        }
        let Some(index) = state.index_of(paddr) else {
            pr_err!("file flash read address is out of range");
            return -(libc::EINVAL as isize);
        };
        let result = match state.pending.get(&index) {
            Some(pending) => {
                data.copy_from_slice(pending);
                Ok(())
            }
            None if state.programmed[index] == 0 => {
                data.fill(0);
                Ok(())
            }
            None => read_at(state, index, data),
        };
        result.map_or_else(
            |err| {
                pr_err!("file flash read failed ({})", err);
                -errno(&err) as isize
            },
            |()| state.geometry.page_size as isize,
        )
    }

    fn erase(&mut self, _board: &mut Board, paddr: device_address) -> c_int {
        let Some(state) = self.state.as_mut() else {
            pr_err!("file flash is not open");
            return -libc::EBADF;
        };
        let segment = paddr.block() as usize;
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
        0
    }

    fn close(&mut self, _board: &mut Board) -> c_int {
        let Some(mut state) = self.state.take() else {
            return 0;
        };
        state.persist().map(|()| 0).unwrap_or_else(|err| {
            pr_err!("file flash close flush failed ({})", err);
            -errno(&err)
        })
    }

    fn flush(&mut self, _board: &Board) -> c_int {
        let Some(state) = self.state.as_mut() else {
            pr_err!("file flash is not open");
            return -libc::EBADF;
        };
        state.persist().map(|()| 0).unwrap_or_else(|err| {
            pr_err!("file flash flush failed ({})", err);
            -errno(&err)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::Device;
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

    #[test]
    fn write_read_flush_and_reopen_round_trip() {
        let path = TempPath::new("roundtrip");
        let name = path.cstring();
        let mut page = vec![0x5au8; DEVICE_PAGE_SIZE];
        let paddr = device_address::from_segment_page(0, 0);

        let mut dev = Device::new(FileDevice::new());
        dev.open(Some(&name), OPEN_FLAGS).expect("open");
        assert_eq!(dev.nr_segments(), 1usize << DEVICE_NR_BLOCKS_BITS);
        assert_eq!(
            dev.pages_per_segment(),
            (1 << DEVICE_NR_BUS_BITS) * (1 << DEVICE_NR_CHIPS_BITS) * (1 << DEVICE_NR_PAGES_BITS)
        );
        dev.write_page(paddr, &page).expect("write");
        dev.read_page(paddr, &mut page).expect("read");
        dev.flush().expect("flush");
        assert_eq!(dev.close(), 0);

        let mut dev = Device::new(FileDevice::new());
        dev.open(Some(&name), libc::O_RDWR).expect("reopen");
        let mut read = vec![0u8; DEVICE_PAGE_SIZE];
        dev.read_page(paddr, &mut read).expect("read");
        assert!(read.iter().all(|&byte| byte == 0x5a));
        dev.erase_segment(paddr).expect("erase");
        dev.flush().expect("flush");
        assert_eq!(dev.close(), 0);

        let mut dev = Device::new(FileDevice::new());
        dev.open(Some(&name), libc::O_RDWR).expect("reopen");
        let mut read = vec![0u8; DEVICE_PAGE_SIZE];
        dev.read_page(paddr, &mut read).expect("read");
        assert!(read.iter().all(|&byte| byte == 0));
        assert_eq!(dev.close(), 0);
    }

    #[test]
    fn flush_boundary_and_double_program_are_enforced() {
        let path = TempPath::new("flush");
        let name = path.cstring();
        let page = vec![0x33u8; DEVICE_PAGE_SIZE];
        let paddr = device_address::from_segment_page(0, 0);

        let mut dev = Device::new(FileDevice::new());
        dev.open(Some(&name), OPEN_FLAGS).expect("open");
        dev.write_page(paddr, &page).expect("write");

        let mut second = Device::new(FileDevice::new());
        second.open(Some(&name), libc::O_RDWR).expect("reopen");
        let mut zero = vec![0xaau8; DEVICE_PAGE_SIZE];
        second.read_page(paddr, &mut zero).expect("read");
        assert!(zero.iter().all(|&byte| byte == 0));
        assert_eq!(second.close(), 0);

        dev.flush().expect("flush");
        let err = dev.write_page(paddr, &page).expect_err("double program");
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
        assert_eq!(dev.close(), 0);

        let mut dev = Device::new(FileDevice::new());
        dev.open(Some(&name), libc::O_RDWR).expect("reopen");
        let err = dev
            .write_page(paddr, &page)
            .expect_err("durable double program");
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
        dev.flush().expect("flush");
        assert_eq!(dev.close(), 0);
    }

    #[test]
    fn open_rejects_errors_and_trunc_formats() {
        let path = TempPath::new("errors");
        let name = path.cstring();
        let mut dev = Device::new(FileDevice::new());
        assert_eq!(dev.open(None, OPEN_FLAGS), Err(-libc::EINVAL));
        let missing = dev.open(Some(&name), libc::O_RDWR);
        assert_eq!(missing.err(), Some(-libc::ENOENT));
        dev.open(Some(&name), OPEN_FLAGS).expect("open");
        assert_eq!(dev.close(), 0);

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

        let mut dev = Device::new(FileDevice::new());
        assert_eq!(dev.open(Some(&name), libc::O_RDWR), Err(-libc::EINVAL));

        dev.open(Some(&name), OPEN_FLAGS | libc::O_TRUNC)
            .expect("trunc");
        let page = vec![0x77u8; DEVICE_PAGE_SIZE];
        let paddr = device_address::from_segment_page(0, 0);
        dev.write_page(paddr, &page).expect("write");
        assert_eq!(dev.close(), 0);

        let mut dev = Device::new(FileDevice::new());
        dev.open(Some(&name), OPEN_FLAGS | libc::O_TRUNC)
            .expect("trunc");
        let mut page = vec![0x77u8; DEVICE_PAGE_SIZE];
        dev.read_page(paddr, &mut page).expect("read");
        assert!(page.iter().all(|&byte| byte == 0));
        assert_eq!(dev.close(), 0);
    }

    #[test]
    fn short_requests_are_rejected() {
        let path = TempPath::new("bad");
        let name = path.cstring();
        let mut backend = FileDevice::new();
        let mut board = Board::default();
        assert_eq!(backend.open(&mut board, Some(&name), OPEN_FLAGS), 0);
        let paddr = device_address::from_segment_page(0, 0);
        let mut short = vec![0u8; 4];
        assert_eq!(
            backend.read(&board, paddr, &mut short),
            -(libc::EINVAL as isize)
        );
        assert_eq!(
            backend.write(&board, paddr, &short),
            -(libc::EINVAL as isize)
        );
        assert_eq!(backend.close(&mut board), 0);
    }
}
