use core::ffi::c_void;
use std::collections::HashSet;
use std::io;

use crate::crc32;
use crate::device::{device_address, PADDR_EMPTY};
use crate::ftl::PageFtl;

use super::{
    CHECKPOINT_MAGIC, CHECKPOINT_VERSION, CRC32_INIT, KIND_COMMIT, KIND_ERASE_BEGIN,
    KIND_ERASE_DONE, KIND_RESERVE, RECORD_HEADER_BYTES, RECORD_MAGIC, RECORD_VERSION,
};

/// Parsed journal record borrowed from a page buffer.
pub(super) struct RecordRef<'a> {
    pub(super) seq: u64,
    kind: u32,
    payload: &'a [u8],
}

pub(super) enum ParseRecordError {
    Blank,
    Invalid,
    UnsupportedVersion,
}

/// Serialized checkpoint header fields.
pub(super) struct CheckpointHeader {
    pub(super) generation: u64,
    pub(super) end_seq: u64,
    pub(super) alloc_segnum: u64,
    pub(super) nr_segments: u64,
    pub(super) user_segments: u64,
    pub(super) pages_per_segment: u64,
    pub(super) entry_count: u64,
    pub(super) body_len: usize,
    crc: u32,
}

/// Serialized checkpoint body fields.
pub(super) struct CheckpointBody {
    pub(super) trans_map: Vec<u32>,
    pub(super) free_pages: Vec<u32>,
}

/// Typed payload decoded from one journal record.
pub(super) enum RecordPayload {
    Reserve { paddr: u32 },
    Commit { lpn: usize, paddr: u32 },
    EraseBegin { segnum: usize },
    EraseDone { segnum: usize },
}

impl RecordRef<'_> {
    pub(super) fn payload(&self) -> io::Result<RecordPayload> {
        let payload = self.payload;
        match self.kind {
            KIND_RESERVE => {
                let paddr = payload_u32(payload)?;
                if paddr == PADDR_EMPTY {
                    return Err(corrupted());
                }
                Ok(RecordPayload::Reserve { paddr })
            }
            KIND_COMMIT => {
                if payload.len() != 8 {
                    return Err(corrupted());
                }
                let lpn = read_u32(payload, 0) as usize;
                let paddr = read_u32(payload, 4);
                if paddr == PADDR_EMPTY {
                    return Err(corrupted());
                }
                Ok(RecordPayload::Commit { lpn, paddr })
            }
            KIND_ERASE_BEGIN => Ok(RecordPayload::EraseBegin {
                segnum: payload_u32(payload)? as usize,
            }),
            KIND_ERASE_DONE => Ok(RecordPayload::EraseDone {
                segnum: payload_u32(payload)? as usize,
            }),
            _ => Err(invalid_format()),
        }
    }
}

fn payload_u32(payload: &[u8]) -> io::Result<u32> {
    if payload.len() != 4 {
        return Err(corrupted());
    }
    Ok(read_u32(payload, 0))
}

impl CheckpointHeader {
    pub(super) fn decode(page: &[u8]) -> io::Result<Option<Self>> {
        if blank(page) {
            return Ok(None);
        }
        if read_u32(page, 0) != CHECKPOINT_MAGIC {
            return Err(corrupted());
        }
        if read_u32(page, 4) != CHECKPOINT_VERSION {
            return Err(invalid_format());
        }
        Ok(Some(Self {
            generation: read_u64(page, 8),
            end_seq: read_u64(page, 16),
            alloc_segnum: read_u64(page, 24),
            nr_segments: read_u64(page, 32),
            user_segments: read_u64(page, 40),
            pages_per_segment: read_u64(page, 48),
            entry_count: read_u64(page, 56),
            body_len: read_u32(page, 64) as usize,
            crc: read_u32(page, 68),
        }))
    }

    pub(super) fn new(pgftl: &PageFtl, generation: u64, end_seq: u64, body_len: usize) -> Self {
        Self {
            generation,
            end_seq,
            alloc_segnum: pgftl.alloc_segnum,
            nr_segments: pgftl.dev().nr_segments() as u64,
            user_segments: pgftl.user_segments() as u64,
            pages_per_segment: pgftl.dev().pages_per_segment() as u64,
            entry_count: pgftl.map_entries() as u64,
            body_len,
            crc: 0,
        }
    }

    pub(super) fn encode(&self, body: &[u8]) -> Vec<u8> {
        let prefix: Vec<u8> = CHECKPOINT_MAGIC
            .to_le_bytes()
            .into_iter()
            .chain(CHECKPOINT_VERSION.to_le_bytes())
            .chain(self.generation.to_le_bytes())
            .chain(self.end_seq.to_le_bytes())
            .chain(self.alloc_segnum.to_le_bytes())
            .chain(self.nr_segments.to_le_bytes())
            .chain(self.user_segments.to_le_bytes())
            .chain(self.pages_per_segment.to_le_bytes())
            .chain(self.entry_count.to_le_bytes())
            .chain((self.body_len as u32).to_le_bytes())
            .collect();
        debug_assert_eq!(prefix.len(), 68);
        let crc = checksum_parts(&prefix, body);
        prefix.into_iter().chain(crc.to_le_bytes()).collect()
    }

    pub(super) fn checksum_matches(&self, header: &[u8], body: &[u8]) -> bool {
        checksum_parts(&header[..68], body) == self.crc
    }
}

impl CheckpointBody {
    pub(super) fn encode(&self) -> Vec<u8> {
        self.trans_map
            .iter()
            .chain(&self.free_pages)
            .flat_map(|value| value.to_le_bytes())
            .collect()
    }

    pub(super) fn decode(
        bytes: &[u8],
        entries: usize,
        user: usize,
        pages: usize,
    ) -> io::Result<Self> {
        let trans_map = (0..entries).map(|lpn| read_u32(bytes, lpn * 4)).collect();
        let free_offset = entries * 4;
        let free_pages = (0..user)
            .map(|segnum| {
                let free = read_u32(bytes, free_offset + segnum * 4);
                if free > pages as u32 {
                    Err(corrupted())
                } else {
                    Ok(free)
                }
            })
            .collect::<io::Result<Vec<_>>>()?;
        Ok(Self {
            trans_map,
            free_pages,
        })
    }

    pub(super) fn validate(&self, user: usize, pages: usize) -> io::Result<()> {
        let mapped: Vec<u32> = self
            .trans_map
            .iter()
            .copied()
            .filter(|&paddr| paddr != PADDR_EMPTY)
            .collect();
        mapped.iter().try_for_each(|&paddr| {
            let (segnum, pagenum) = paddr_parts(paddr);
            if segnum >= user || pagenum >= pages {
                return Err(corrupted());
            }
            let used = pages - self.free_pages[segnum] as usize;
            if pagenum >= used {
                return Err(corrupted());
            }
            Ok(())
        })?;
        let unique: HashSet<u32> = mapped.iter().copied().collect();
        if unique.len() != mapped.len() {
            return Err(corrupted());
        }
        Ok(())
    }
}

pub(super) fn paddr_parts(paddr: u32) -> (usize, usize) {
    let address = device_address::from(paddr);
    (address.block() as usize, address.segment_page() as usize)
}

fn checksum_parts(first: &[u8], second: &[u8]) -> u32 {
    // SAFETY: both slices are live and `crc32` reads exactly their lengths.
    let crc = unsafe { crc32::crc32(first.as_ptr().cast::<c_void>(), first.len(), CRC32_INIT) };
    // SAFETY: `second` is live and the final xor is undone for the
    // incremental form documented by `crc32`.
    unsafe {
        crc32::crc32(
            second.as_ptr().cast::<c_void>(),
            second.len(),
            crc ^ CRC32_INIT,
        )
    }
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn blank(page: &[u8]) -> bool {
    page.iter().all(|&byte| byte == 0) || page.iter().all(|&byte| byte == 0xff)
}

pub(super) fn encode_record(seq: u64, kind: u32, payload: &[u8]) -> io::Result<Vec<u8>> {
    let payload_len =
        u32::try_from(payload.len()).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    let prefix: Vec<u8> = RECORD_MAGIC
        .to_le_bytes()
        .into_iter()
        .chain(RECORD_VERSION.to_le_bytes())
        .chain(seq.to_le_bytes())
        .chain(kind.to_le_bytes())
        .chain(payload_len.to_le_bytes())
        .collect();
    let crc = checksum_parts(&prefix, payload);
    Ok(prefix
        .into_iter()
        .chain(crc.to_le_bytes())
        .chain(payload.iter().copied())
        .collect())
}

pub(super) fn parse_record(page: &[u8]) -> Result<RecordRef<'_>, ParseRecordError> {
    if blank(page) {
        return Err(ParseRecordError::Blank);
    }
    if page.len() < RECORD_HEADER_BYTES || read_u32(page, 0) != RECORD_MAGIC {
        return Err(ParseRecordError::Invalid);
    }
    if read_u32(page, 4) != RECORD_VERSION {
        return Err(ParseRecordError::UnsupportedVersion);
    }
    let payload_end = RECORD_HEADER_BYTES
        .checked_add(read_u32(page, 20) as usize)
        .filter(|&end| end <= page.len())
        .ok_or(ParseRecordError::Invalid)?;
    let crc = checksum_parts(&page[..24], &page[RECORD_HEADER_BYTES..payload_end]);
    if crc != read_u32(page, 24) {
        return Err(ParseRecordError::Invalid);
    }
    Ok(RecordRef {
        seq: read_u64(page, 8),
        kind: read_u32(page, 16),
        payload: &page[RECORD_HEADER_BYTES..payload_end],
    })
}

pub(super) fn corrupted() -> io::Error {
    io::Error::from_raw_os_error(libc::EIO)
}

pub(super) fn invalid_format() -> io::Error {
    io::Error::from_raw_os_error(libc::EINVAL)
}
