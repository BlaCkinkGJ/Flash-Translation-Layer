//! File-backed persistent flash device.
//!
//! [`FileDevice`] keeps the flash contents in a file named by the `name`
//! argument of `open`, with the geometry from `ftl.yaml`'s
//! `backend.file.geometry` section.
//! Writes and erases change an in-memory view and are persisted to the file by
//! `flush`, which calls `sync_data`. Reopening the same file restores the
//! programmed bitmap and the programmed pages, so recovery survives process
//! exit and a later open. When `backend.file.direct` in `ftl.yaml` is true, the
//! backend opens the file with `O_DIRECT` on Linux and sets `F_NOCACHE` on
//! macOS. On Linux the page data offset and size must be 4096 byte aligned, and
//! buffers are copied through an aligned bounce buffer.
//!
//! The file layout starts with a 4096 byte header holding the magic, version
//! and geometry. The programmed page set is split into 65536 page chunks, and
//! each chunk has two 4096 byte aligned metadata copies at offset 4096. Each
//! copy holds a generation, a serialized `RoaringBitmap` length, a CRC32 over
//! the header prefix and payload, and the serialized chunk page set, padded to
//! 4096 byte blocks. Flush writes changed chunks into each inactive copy and
//! publishes its header block last, so a torn write leaves the previous copy
//! valid. Page data begins at a 4096 byte aligned offset after the metadata.
//! Opening with `O_CREAT` creates a missing file. `O_TRUNC` formats an existing
//! file. An existing file whose header, version or length disagree with the
//! build is refused instead of being read as empty.

use core::ffi::c_int;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CStr;
use std::fs::{File, OpenOptions};
use std::io;
use std::ops::Range;
use std::os::unix::fs::FileExt;
#[cfg(target_os = "linux")]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(target_os = "macos")]
use std::os::unix::io::AsRawFd;

use roaring::RoaringBitmap;

use crate::crc32::{self, CRC32_INIT};
use crate::device::{
    device_address, Board, DeviceBackend, Geometry, DEVICE_NR_BLOCKS_BITS, DEVICE_NR_BUS_BITS,
    DEVICE_NR_CHIPS_BITS, DEVICE_NR_PAGES_BITS, DEVICE_PAGE_SIZE, PADDR_EMPTY,
};
use crate::ftl_config::FILE_DIRECT;
use crate::{pr_err, pr_info};

const FILE_MAGIC: u64 = 0x4649_4c45_4654_4c31;
const FILE_VERSION: u64 = 2;
const HEADER_BYTES: usize = 4096;
const META_MAGIC: u64 = 0x4d45_5441_534c_4f54;
const META_VERSION: u64 = 1;
const META_COPY_COUNT: usize = 2;
const META_HEADER_BYTES: usize = 64;
const META_CHUNK_ALIGN: usize = 4096;
const ROARING_CONTAINER_PAGES: usize = 1 << 16;
const ROARING_CONTAINER_BYTES: usize = 8192;
const ROARING_CONTAINER_OVERHEAD: usize = 8;
#[cfg(target_os = "linux")]
const DIRECT_ALIGN: usize = 4096;

/// Upper bound for the serialized roaring bitmap of `page_count` pages.
///
/// Each 65536 page high-key chunk holds at most one 8 KiB container body plus
/// its descriptor and offset entry.
fn max_serialized_bytes(page_count: usize) -> usize {
    let containers = page_count.div_ceil(ROARING_CONTAINER_PAGES).max(1);
    8 + containers * (ROARING_CONTAINER_OVERHEAD + ROARING_CONTAINER_BYTES)
}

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
    max_metadata_payload: usize,
    metadata_chunk_count: usize,
    metadata_copy_bytes: usize,
    metadata_bytes: usize,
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
        let metadata_chunk_count = page_count.div_ceil(ROARING_CONTAINER_PAGES).max(1);
        let max_metadata_payload = max_serialized_bytes(page_count.min(ROARING_CONTAINER_PAGES));
        let metadata_copy_bytes =
            align_up(META_HEADER_BYTES + max_metadata_payload, META_CHUNK_ALIGN);
        let metadata_bytes = metadata_chunk_count * META_COPY_COUNT * metadata_copy_bytes;
        let data_offset = align_up(HEADER_BYTES + metadata_bytes, META_CHUNK_ALIGN) as u64;
        Self {
            nr_bus,
            nr_chips,
            nr_blocks,
            pages_per_block,
            page_size,
            pages_per_segment,
            page_count,
            max_metadata_payload,
            metadata_chunk_count,
            metadata_copy_bytes,
            metadata_bytes,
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

fn chunk_range(geometry: FileGeometry, chunk: usize) -> Range<u32> {
    let start = chunk * ROARING_CONTAINER_PAGES;
    let end = (start + ROARING_CONTAINER_PAGES).min(geometry.page_count);
    start as u32..end as u32
}

#[cfg(test)]
fn chunk_bitmap(programmed: &RoaringBitmap, geometry: FileGeometry, chunk: usize) -> RoaringBitmap {
    let mut bitmap: RoaringBitmap = programmed.range(chunk_range(geometry, chunk)).collect();
    bitmap.optimize();
    bitmap
}

fn metadata_copy_start(geometry: FileGeometry, chunk: usize, copy_index: usize) -> usize {
    (chunk * META_COPY_COUNT + copy_index) * geometry.metadata_copy_bytes
}

#[cfg(target_os = "linux")]
struct AlignedBuffer {
    storage: Vec<u8>,
    offset: usize,
    len: usize,
}

#[cfg(target_os = "linux")]
impl AlignedBuffer {
    fn new(len: usize) -> Self {
        let storage = vec![0u8; len + DIRECT_ALIGN - 1];
        let misalignment = (storage.as_ptr() as usize) % DIRECT_ALIGN;
        let offset = (DIRECT_ALIGN - misalignment) % DIRECT_ALIGN;
        Self {
            storage,
            offset,
            len,
        }
    }

    fn from_slice(data: &[u8]) -> Self {
        let mut buffer = Self::new(align_up(data.len(), DIRECT_ALIGN));
        buffer.as_mut_slice()[..data.len()].copy_from_slice(data);
        buffer
    }

    fn as_slice(&self) -> &[u8] {
        &self.storage[self.offset..self.offset + self.len]
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.storage[self.offset..self.offset + self.len]
    }
}

#[cfg(target_os = "linux")]
fn check_direct_geometry(geometry: FileGeometry) -> io::Result<()> {
    (!FILE_DIRECT || geometry.page_size.is_multiple_of(DIRECT_ALIGN))
        .then_some(())
        .ok_or_else(|| invalid_data("file flash page size is not direct I/O aligned"))
}

#[cfg(not(target_os = "linux"))]
fn check_direct_geometry(_geometry: FileGeometry) -> io::Result<()> {
    Ok(())
}

#[cfg(target_os = "linux")]
fn read_file_at(file: &File, data: &mut [u8], offset: u64) -> io::Result<()> {
    if !FILE_DIRECT {
        return file.read_exact_at(data, offset);
    }
    let mut buffer = AlignedBuffer::new(align_up(data.len(), DIRECT_ALIGN));
    file.read_exact_at(buffer.as_mut_slice(), offset)?;
    data.copy_from_slice(&buffer.as_slice()[..data.len()]);
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn read_file_at(file: &File, data: &mut [u8], offset: u64) -> io::Result<()> {
    file.read_exact_at(data, offset)
}

#[cfg(target_os = "linux")]
fn write_file_at(file: &File, data: &[u8], offset: u64) -> io::Result<()> {
    if !FILE_DIRECT {
        return file.write_all_at(data, offset);
    }
    let buffer = AlignedBuffer::from_slice(data);
    file.write_all_at(buffer.as_slice(), offset)
}

#[cfg(not(target_os = "linux"))]
fn write_file_at(file: &File, data: &[u8], offset: u64) -> io::Result<()> {
    file.write_all_at(data, offset)
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn invalid_data(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn meta_header(generation: u64, payload_len: usize, crc: u32) -> [u8; META_HEADER_BYTES] {
    let mut header = [0u8; META_HEADER_BYTES];
    header[0..8].copy_from_slice(&META_MAGIC.to_le_bytes());
    header[8..16].copy_from_slice(&META_VERSION.to_le_bytes());
    header[16..24].copy_from_slice(&generation.to_le_bytes());
    header[24..32].copy_from_slice(&(payload_len as u64).to_le_bytes());
    header[32..36].copy_from_slice(&crc.to_le_bytes());
    header
}

fn checksum_parts(first: &[u8], second: &[u8]) -> u32 {
    let crc = crc32::crc32(first, CRC32_INIT);
    crc32::crc32(second, crc ^ CRC32_INIT)
}

/// Build the padded metadata copy for one page chunk, serializing its roaring
/// bitmap directly into the aligned metadata block buffer.
fn build_meta_copy(
    geometry: FileGeometry,
    generation: u64,
    programmed: &RoaringBitmap,
) -> io::Result<Vec<u8>> {
    let payload_len = programmed.serialized_size();
    if payload_len > geometry.max_metadata_payload {
        return Err(invalid_data("file flash metadata is too large"));
    }
    let image_len = align_up(META_HEADER_BYTES + payload_len, META_CHUNK_ALIGN);
    if image_len > geometry.metadata_copy_bytes {
        return Err(invalid_data("file flash metadata copy is too small"));
    }
    let mut image = vec![0u8; image_len];
    programmed.serialize_into(&mut image[META_HEADER_BYTES..META_HEADER_BYTES + payload_len])?;
    let payload = &image[META_HEADER_BYTES..META_HEADER_BYTES + payload_len];
    let mut header = meta_header(generation, payload_len, 0);
    let crc = checksum_parts(&header[..32], payload);
    header[32..36].copy_from_slice(&crc.to_le_bytes());
    image[..META_HEADER_BYTES].copy_from_slice(&header);
    Ok(image)
}

/// Decode one metadata copy and validate its magic, header checksum, serialized
/// length, chunk range and trailing bytes. Invalid or torn copies return `None`.
fn decode_meta_copy(
    copy: &[u8],
    geometry: FileGeometry,
    chunk: usize,
) -> Option<(u64, RoaringBitmap)> {
    if copy.len() < META_HEADER_BYTES
        || read_u64(copy, 0) != META_MAGIC
        || read_u64(copy, 8) != META_VERSION
    {
        return None;
    }
    let generation = read_u64(copy, 16);
    let payload_len = usize::try_from(read_u64(copy, 24)).ok()?;
    let stored_crc = read_u32(copy, 32);
    if payload_len > geometry.max_metadata_payload || META_HEADER_BYTES + payload_len > copy.len() {
        return None;
    }
    let payload = &copy[META_HEADER_BYTES..META_HEADER_BYTES + payload_len];
    if checksum_parts(&copy[..32], payload) != stored_crc {
        return None;
    }
    let mut cursor = io::Cursor::new(payload);
    let bitmap = RoaringBitmap::deserialize_from(&mut cursor).ok()?;
    let range = chunk_range(geometry, chunk);
    if cursor.position() != payload_len as u64
        || bitmap.serialized_size() != payload_len
        || bitmap.iter().any(|value| !range.contains(&value))
    {
        return None;
    }
    Some((generation, bitmap))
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

fn format_file(file: File, geometry: FileGeometry) -> io::Result<File> {
    file.set_len(0)?;
    write_file_at(&file, &header_image(geometry), 0)?;
    let empty_copy = build_meta_copy(geometry, 0, &RoaringBitmap::new())?;
    (0..geometry.metadata_chunk_count).try_for_each(|chunk| {
        let offset = (HEADER_BYTES + metadata_copy_start(geometry, chunk, 0)) as u64;
        write_file_at(&file, &empty_copy, offset)
    })?;
    file.set_len(geometry.total_bytes())?;
    file.sync_all()?;
    Ok(file)
}

fn open_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(target_os = "linux")]
    {
        if FILE_DIRECT {
            options.custom_flags(libc::O_DIRECT);
        }
    }
    options
}

fn open_file(path: &str, create: bool) -> io::Result<(File, bool)> {
    let open = || open_options().open(path);
    open().map(|file| (file, false)).or_else(|err| {
        if err.kind() != io::ErrorKind::NotFound || !create {
            return Err(err);
        }
        open_options()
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

#[cfg(target_os = "macos")]
fn enable_direct_io(file: &File) -> io::Result<()> {
    if !FILE_DIRECT {
        return Ok(());
    }
    let fd = file.as_raw_fd();
    // SAFETY: `fd` stays open for the duration of the call because `file` owns
    // it and is borrowed here.
    match unsafe { libc::fcntl(fd, libc::F_NOCACHE, 1) } {
        -1 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

fn open_state(path: &str, flags: c_int) -> io::Result<FileState> {
    let geometry = FileGeometry::current();
    check_direct_geometry(geometry)?;
    let (file, created) = open_file(path, flags & libc::O_CREAT != 0)?;
    #[cfg(target_os = "macos")]
    enable_direct_io(&file)?;
    let file = if created || flags & libc::O_TRUNC != 0 {
        format_file(file, geometry)?
    } else {
        file
    };
    FileState::load(file, geometry)
}

#[derive(Clone, Copy)]
struct MetaChunkState {
    active_copy: usize,
    generation: u64,
}

struct MetaUpdate {
    chunk: usize,
    target_copy: usize,
    generation: u64,
    image: Vec<u8>,
    copy_start: usize,
}

struct FileState {
    file: File,
    geometry: FileGeometry,
    programmed: Vec<RoaringBitmap>,
    dirty: RoaringBitmap,
    pending: BTreeMap<usize, Vec<u8>>,
    meta_image: Vec<u8>,
    chunk_states: Vec<MetaChunkState>,
    #[cfg(test)]
    meta_writes: Vec<(u64, usize)>,
}

impl FileState {
    fn load(file: File, geometry: FileGeometry) -> io::Result<Self> {
        let header = read_bytes_at(&file, 0, HEADER_BYTES)?;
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
        let meta_image = read_bytes_at(&file, HEADER_BYTES as u64, geometry.metadata_bytes)?;
        let chunks = (0..geometry.metadata_chunk_count)
            .map(|chunk| {
                (0..META_COPY_COUNT)
                    .filter_map(|copy_index| {
                        let start = metadata_copy_start(geometry, chunk, copy_index);
                        let image = &meta_image[start..start + geometry.metadata_copy_bytes];
                        decode_meta_copy(image, geometry, chunk)
                            .map(|(generation, programmed)| (generation, copy_index, programmed))
                    })
                    .max_by_key(|&(generation, copy_index, _)| (generation, copy_index))
                    .ok_or_else(|| invalid_data("file flash metadata is missing or corrupt"))
            })
            .collect::<io::Result<Vec<_>>>()?;
        let chunk_states = chunks
            .iter()
            .map(|&(generation, active_copy, _)| MetaChunkState {
                active_copy,
                generation,
            })
            .collect();
        let programmed = chunks.into_iter().map(|chunk| chunk.2).collect();
        Ok(Self {
            file,
            geometry,
            programmed,
            dirty: RoaringBitmap::new(),
            pending: BTreeMap::new(),
            meta_image,
            chunk_states,
            #[cfg(test)]
            meta_writes: Vec::new(),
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
        if self.dirty.is_empty() && self.pending.is_empty() {
            return Ok(());
        }
        let geometry = self.geometry;
        self.pending.iter().try_for_each(|(&index, data)| {
            let offset = geometry.data_offset + (index * geometry.page_size) as u64;
            write_file_at(&self.file, data, offset)
        })?;
        let updates = self.write_metadata()?;
        self.file.sync_data()?;
        self.pending.clear();
        self.commit_metadata(updates);
        Ok(())
    }

    fn metadata_updates(&mut self) -> io::Result<Vec<MetaUpdate>> {
        if self.dirty.is_empty() {
            return Ok(Vec::new());
        }
        let geometry = self.geometry;
        let dirty_chunks: Vec<usize> = self
            .dirty
            .iter()
            .map(|page| page as usize / ROARING_CONTAINER_PAGES)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        dirty_chunks
            .into_iter()
            .map(|chunk| {
                let chunk_state = self.chunk_states[chunk];
                let target_copy = 1 - chunk_state.active_copy;
                let generation = chunk_state.generation.wrapping_add(1);
                self.programmed[chunk].optimize();
                let image = build_meta_copy(geometry, generation, &self.programmed[chunk])?;
                let copy_start = metadata_copy_start(geometry, chunk, target_copy);
                Ok(MetaUpdate {
                    chunk,
                    target_copy,
                    generation,
                    image,
                    copy_start,
                })
            })
            .collect()
    }

    fn write_metadata(&mut self) -> io::Result<Vec<MetaUpdate>> {
        #[cfg(test)]
        {
            self.meta_writes.clear();
        }
        let geometry = self.geometry;
        let updates = self.metadata_updates()?;
        let changed: Vec<Vec<usize>> = updates
            .iter()
            .map(|update| {
                let copy_bytes = &self.meta_image
                    [update.copy_start..update.copy_start + geometry.metadata_copy_bytes];
                let (blocks, remainder) = update.image.as_chunks::<META_CHUNK_ALIGN>();
                debug_assert!(remainder.is_empty());
                blocks
                    .iter()
                    .enumerate()
                    .filter_map(|(block, bytes)| {
                        let start = block * META_CHUNK_ALIGN;
                        let old = &copy_bytes[start..start + META_CHUNK_ALIGN];
                        (old != &bytes[..]).then_some(block)
                    })
                    .collect()
            })
            .collect();
        updates
            .iter()
            .zip(changed.iter())
            .try_for_each(|(update, blocks)| {
                blocks
                    .iter()
                    .filter(|&&block| block != 0)
                    .chain(blocks.iter().filter(|&&block| block == 0))
                    .try_for_each(|&block| {
                        let offset = HEADER_BYTES as u64
                            + update.copy_start as u64
                            + (block * META_CHUNK_ALIGN) as u64;
                        let bytes =
                            &update.image[block * META_CHUNK_ALIGN..(block + 1) * META_CHUNK_ALIGN];
                        self.write_meta_block(offset, bytes)
                    })
            })?;
        Ok(updates)
    }

    fn commit_metadata(&mut self, updates: Vec<MetaUpdate>) {
        updates.iter().for_each(|update| {
            self.meta_image[update.copy_start..update.copy_start + update.image.len()]
                .copy_from_slice(&update.image);
            self.chunk_states[update.chunk] = MetaChunkState {
                active_copy: update.target_copy,
                generation: update.generation,
            };
        });
        self.dirty.clear();
    }

    fn write_meta_block(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        write_file_at(&self.file, data, offset)?;
        #[cfg(test)]
        self.meta_writes.push((offset, data.len()));
        Ok(())
    }
}

fn read_bytes_at(file: &File, offset: u64, len: usize) -> io::Result<Vec<u8>> {
    let mut data = vec![0u8; len];
    read_file_at(file, &mut data, offset)?;
    Ok(data)
}

/// Read one stored page without moving the shared file cursor.
fn read_at(state: &FileState, index: usize, data: &mut [u8]) -> io::Result<()> {
    let offset = state.geometry.data_offset + (index * state.geometry.page_size) as u64;
    read_file_at(&state.file, data, offset)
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
        let chunk = index / ROARING_CONTAINER_PAGES;
        if !state.programmed[chunk].insert(index as u32) {
            pr_err!("file flash page is already programmed");
            return -(libc::EINVAL as isize);
        }
        state.dirty.insert(index as u32);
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
            None if !state.programmed[index / ROARING_CONTAINER_PAGES].contains(index as u32) => {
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
        let end = start + state.geometry.pages_per_segment;
        (start / ROARING_CONTAINER_PAGES..=(end - 1) / ROARING_CONTAINER_PAGES).for_each(|chunk| {
            state.programmed[chunk].remove_range(start as u32..end as u32);
        });
        state.dirty.insert_range(start as u32..end as u32);
        state
            .pending
            .retain(|&index, _| !(start..end).contains(&index));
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
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::path::PathBuf;
    use std::time::Instant;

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

    fn page_address(geometry: FileGeometry, index: usize) -> device_address {
        device_address::from_segment_page(
            (index / geometry.pages_per_segment) as u16,
            (index % geometry.pages_per_segment) as u32,
        )
    }

    fn workload_bitmap(geometry: FileGeometry, kind: &str) -> RoaringBitmap {
        let mut bitmap = RoaringBitmap::new();
        match kind {
            "dense" => {
                bitmap.insert_range(0..geometry.page_count as u32);
            }
            "sparse" => (0..geometry.page_count).step_by(4096).for_each(|page| {
                bitmap.insert(page as u32);
            }),
            "fragmented" => (0..geometry.page_count).step_by(2).for_each(|page| {
                bitmap.insert(page as u32);
            }),
            _ => unreachable!("unknown workload"),
        }
        bitmap
    }

    #[test]
    fn single_page_flush_writes_only_changed_metadata_chunk() {
        let path = TempPath::new("meta-chunk");
        let name = path.cstring();
        let page = vec![0x5au8; DEVICE_PAGE_SIZE];
        let mut backend = FileDevice::new();
        let mut board = Board::default();
        assert_eq!(backend.open(&mut board, Some(&name), OPEN_FLAGS), 0);
        let geometry = backend.state.as_ref().expect("state").geometry;
        assert!(geometry.metadata_copy_bytes > META_CHUNK_ALIGN);

        let paddr = device_address::from_segment_page(0, 0);
        assert_eq!(
            backend.write(&board, paddr, &page),
            DEVICE_PAGE_SIZE as isize
        );
        assert_eq!(backend.flush(&board), 0);
        assert_eq!(
            backend.state.as_ref().expect("state").meta_writes,
            vec![(
                (HEADER_BYTES + metadata_copy_start(geometry, 0, 1)) as u64,
                META_CHUNK_ALIGN
            )]
        );

        let next = device_address::from_segment_page(0, 1);
        assert_eq!(
            backend.write(&board, next, &page),
            DEVICE_PAGE_SIZE as isize
        );
        assert_eq!(backend.flush(&board), 0);
        assert_eq!(
            backend.state.as_ref().expect("state").meta_writes,
            vec![(
                (HEADER_BYTES + metadata_copy_start(geometry, 0, 0)) as u64,
                META_CHUNK_ALIGN
            )]
        );
        assert_eq!(backend.close(&mut board), 0);

        let mut dev = Device::new(FileDevice::new());
        dev.open(Some(&name), libc::O_RDWR).expect("reopen");
        let mut read = vec![0u8; DEVICE_PAGE_SIZE];
        dev.read_page(next, &mut read).expect("read");
        assert!(read.iter().all(|&byte| byte == 0x5a));
        assert_eq!(dev.close(), 0);
    }

    #[test]
    fn fragmented_flush_rewrites_only_dirty_metadata_chunk() {
        let path = TempPath::new("fragmented-chunk");
        let name = path.cstring();
        let page = vec![0xa5u8; DEVICE_PAGE_SIZE];
        let mut backend = FileDevice::new();
        let mut board = Board::default();
        assert_eq!(backend.open(&mut board, Some(&name), OPEN_FLAGS), 0);
        let geometry = backend.state.as_ref().expect("state").geometry;
        assert!(geometry.metadata_chunk_count > 1);

        [0usize, 1024, 2048, 65536, 66560]
            .iter()
            .for_each(|&index| {
                let paddr = page_address(geometry, index);
                assert_eq!(
                    backend.write(&board, paddr, &page),
                    DEVICE_PAGE_SIZE as isize
                );
            });
        assert_eq!(backend.flush(&board), 0);
        assert_eq!(
            backend.state.as_ref().expect("state").meta_writes,
            vec![
                (
                    (HEADER_BYTES + metadata_copy_start(geometry, 0, 1)) as u64,
                    META_CHUNK_ALIGN
                ),
                (
                    (HEADER_BYTES + metadata_copy_start(geometry, 1, 1)) as u64,
                    META_CHUNK_ALIGN
                )
            ]
        );

        let extra = page_address(geometry, 67584);
        assert_eq!(
            backend.write(&board, extra, &page),
            DEVICE_PAGE_SIZE as isize
        );
        assert_eq!(backend.flush(&board), 0);
        assert_eq!(
            backend.state.as_ref().expect("state").meta_writes,
            vec![(
                (HEADER_BYTES + metadata_copy_start(geometry, 1, 0)) as u64,
                META_CHUNK_ALIGN
            )]
        );
        assert_eq!(backend.close(&mut board), 0);
    }

    #[test]
    fn metadata_payload_rejects_truncation_and_trailing_garbage() {
        let geometry = FileGeometry::current();
        let mut programmed = RoaringBitmap::new();
        programmed.insert(7);
        let valid = build_meta_copy(geometry, 3, &programmed).expect("copy");
        let (generation, decoded) = decode_meta_copy(&valid, geometry, 0).expect("valid copy");
        assert_eq!(generation, 3);
        assert_eq!(decoded, programmed);
        assert!(decode_meta_copy(&valid, geometry, 1).is_none());

        let mut torn_header = valid.clone();
        torn_header[16..24].copy_from_slice(&4u64.to_le_bytes());
        assert!(decode_meta_copy(&torn_header, geometry, 0).is_none());

        let mut full_payload = Vec::new();
        programmed
            .serialize_into(&mut full_payload)
            .expect("serialize");
        let mut truncated_payload = full_payload.clone();
        truncated_payload.pop();
        let mut truncated = vec![
            0u8;
            align_up(
                META_HEADER_BYTES + truncated_payload.len(),
                META_CHUNK_ALIGN
            )
        ];
        let mut header = meta_header(4, truncated_payload.len(), 0);
        let crc = checksum_parts(&header[..32], &truncated_payload);
        header[32..36].copy_from_slice(&crc.to_le_bytes());
        truncated[..META_HEADER_BYTES].copy_from_slice(&header);
        truncated[META_HEADER_BYTES..META_HEADER_BYTES + truncated_payload.len()]
            .copy_from_slice(&truncated_payload);
        assert!(decode_meta_copy(&truncated, geometry, 0).is_none());

        let mut oversized = valid.clone();
        oversized[24..32]
            .copy_from_slice(&((geometry.max_metadata_payload + 1) as u64).to_le_bytes());
        assert!(decode_meta_copy(&oversized, geometry, 0).is_none());

        let mut payload = full_payload;
        payload.push(0xaa);
        let mut garbage = vec![0u8; align_up(META_HEADER_BYTES + payload.len(), META_CHUNK_ALIGN)];
        let mut header = meta_header(4, payload.len(), 0);
        let crc = checksum_parts(&header[..32], &payload);
        header[32..36].copy_from_slice(&crc.to_le_bytes());
        garbage[..META_HEADER_BYTES].copy_from_slice(&header);
        garbage[META_HEADER_BYTES..META_HEADER_BYTES + payload.len()].copy_from_slice(&payload);
        assert!(decode_meta_copy(&garbage, geometry, 0).is_none());
    }

    #[test]
    fn corrupt_newest_metadata_copy_falls_back_to_previous() {
        let path = TempPath::new("fallback");
        let name = path.cstring();
        let first_page = vec![0x11u8; DEVICE_PAGE_SIZE];
        let second_page = vec![0x22u8; DEVICE_PAGE_SIZE];
        let geometry = FileGeometry::current();
        let first = page_address(geometry, 0);
        let second = page_address(geometry, 1);
        let mut dev = Device::new(FileDevice::new());
        dev.open(Some(&name), OPEN_FLAGS).expect("open");
        dev.write_page(first, &first_page).expect("write first");
        dev.flush().expect("flush first");
        dev.write_page(second, &second_page).expect("write second");
        dev.flush().expect("flush second");
        assert_eq!(dev.close(), 0);

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path.0)
            .expect("open file");
        let payload_offset =
            (HEADER_BYTES + metadata_copy_start(geometry, 0, 0) + META_HEADER_BYTES) as u64;
        let mut byte = [0u8; 1];
        file.read_exact_at(&mut byte, payload_offset)
            .expect("read metadata byte");
        byte[0] ^= 0xff;
        file.write_all_at(&byte, payload_offset)
            .expect("corrupt metadata byte");
        drop(file);

        let mut dev = Device::new(FileDevice::new());
        dev.open(Some(&name), libc::O_RDWR).expect("fallback open");
        let mut read = vec![0u8; DEVICE_PAGE_SIZE];
        dev.read_page(first, &mut read).expect("read first");
        assert!(read.iter().all(|&byte| byte == 0x11));
        dev.read_page(second, &mut read).expect("read second");
        assert!(read.iter().all(|&byte| byte == 0));

        let replacement = vec![0x33u8; DEVICE_PAGE_SIZE];
        dev.write_page(second, &replacement)
            .expect("write replacement");
        dev.flush().expect("flush replacement");
        assert_eq!(dev.close(), 0);

        let mut dev = Device::new(FileDevice::new());
        dev.open(Some(&name), libc::O_RDWR).expect("reopen");
        dev.read_page(first, &mut read).expect("read first again");
        assert!(read.iter().all(|&byte| byte == 0x11));
        dev.read_page(second, &mut read).expect("read second again");
        assert!(read.iter().all(|&byte| byte == 0x33));
        assert_eq!(dev.close(), 0);
    }

    #[test]
    fn old_format_version_is_rejected() {
        let path = TempPath::new("old-version");
        let name = path.cstring();
        let state = open_state(path.0.to_str().expect("utf8"), OPEN_FLAGS).expect("format");
        drop(state);

        let file = OpenOptions::new()
            .write(true)
            .open(&path.0)
            .expect("open file");
        file.write_all_at(&1u64.to_le_bytes(), 8)
            .expect("write old version");
        let mut dev = Device::new(FileDevice::new());
        assert_eq!(dev.open(Some(&name), libc::O_RDWR), Err(-libc::EINVAL));

        file.write_all_at(&FILE_VERSION.to_le_bytes(), 8)
            .expect("restore version");
        let huge_len = (u64::MAX).to_le_bytes();
        file.write_all_at(&huge_len, (HEADER_BYTES + 24) as u64)
            .expect("write bad metadata length");
        let mut dev = Device::new(FileDevice::new());
        assert_eq!(dev.open(Some(&name), libc::O_RDWR), Err(-libc::EINVAL));
    }

    #[test]
    fn roaring_metadata_is_compact_against_plain_bitset() {
        let geometry = FileGeometry::current();
        let plain_bytes = geometry.page_count.div_ceil(8);
        let sparse = workload_bitmap(geometry, "sparse");
        let sparse_bytes = (0..geometry.metadata_chunk_count)
            .map(|chunk| chunk_bitmap(&sparse, geometry, chunk).serialized_size())
            .sum::<usize>();
        assert!(sparse_bytes < plain_bytes);

        let dense = workload_bitmap(geometry, "dense");
        let first_chunk = chunk_bitmap(&dense, geometry, 0);
        assert!(first_chunk.serialized_size() < plain_bytes);
        assert!(
            build_meta_copy(geometry, 0, &first_chunk)
                .expect("copy")
                .len()
                <= geometry.metadata_copy_bytes
        );
    }

    #[test]
    #[ignore = "flush benchmark, run with --ignored --nocapture"]
    fn metadata_roaring_vs_plain_bitset_benchmark() {
        let geometry = FileGeometry::current();
        let page_count = geometry.page_count;
        let plain_bytes = page_count.div_ceil(8);
        let iterations = 1000usize;
        let toggle_page = 0u32;

        ["dense", "sparse", "fragmented"].iter().for_each(|&kind| {
            let tag = format!("bench-{kind}");
            let path = TempPath::new(&tag);
            let programmed = workload_bitmap(geometry, kind);
            let serialized_bytes = (0..geometry.metadata_chunk_count)
                .map(|chunk| chunk_bitmap(&programmed, geometry, chunk).serialized_size())
                .sum::<usize>();
            let mut plain = vec![0u8; plain_bytes];
            programmed.iter().for_each(|page| {
                plain[(page / 8) as usize] |= 1 << (page % 8);
            });
            let chunked_programmed: Vec<RoaringBitmap> = (0..geometry.metadata_chunk_count)
                .map(|chunk| chunk_bitmap(&programmed, geometry, chunk))
                .collect();

            let mut state = open_state(path.0.to_str().expect("utf8"), OPEN_FLAGS)
                .expect("format benchmark file");
            state.programmed = chunked_programmed;
            state.dirty = programmed;
            state.persist().expect("seed metadata flush");
            let mut present = true;
            (0..2).for_each(|_| {
                if present {
                    state.programmed[0].remove(toggle_page);
                } else {
                    state.programmed[0].insert(toggle_page);
                }
                state.dirty.clear();
                state.dirty.insert(toggle_page);
                state.persist().expect("warmup flush");
                present = !present;
            });

            let mut meta_bytes = 0usize;
            let start = Instant::now();
            (0..iterations).for_each(|_| {
                if present {
                    state.programmed[0].remove(toggle_page);
                } else {
                    state.programmed[0].insert(toggle_page);
                }
                state.dirty.clear();
                state.dirty.insert(toggle_page);
                let updates = state.write_metadata().expect("roaring flush");
                meta_bytes += state.meta_writes.iter().map(|&(_, len)| len).sum::<usize>();
                state.commit_metadata(updates);
                present = !present;
            });
            let roaring_elapsed = start.elapsed();
            drop(state);

            let plain_file = OpenOptions::new()
                .read(true)
                .write(true)
                .truncate(true)
                .open(&path.0)
                .expect("open plain benchmark file");
            plain_file
                .set_len(plain_bytes as u64)
                .expect("size plain benchmark file");
            let start = Instant::now();
            (0..iterations).for_each(|_| {
                plain[0] ^= 0x01;
                plain_file
                    .write_all_at(&plain[..META_CHUNK_ALIGN], 0)
                    .expect("plain flush");
            });
            let plain_elapsed = start.elapsed();

            println!(
                "{kind}: pages={page_count} roaring_bytes={serialized_bytes} \
                 plain_bitset_bytes={plain_bytes} roaring_meta_bytes={} \
                 roaring_flush={:?} plain_flush={:?}",
                meta_bytes / iterations,
                roaring_elapsed / iterations as u32,
                plain_elapsed / iterations as u32
            );
        });
    }
}
