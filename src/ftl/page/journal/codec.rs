use std::collections::HashSet;
use std::io;

use crate::crc32;
use crate::device::{device_address, PADDR_EMPTY};
use crate::ftl::page::PageFtl;

use super::{
    CommitEntry, CHECKPOINT_MAGIC, CHECKPOINT_VERSION, CRC32_INIT, KIND_CLAIM, KIND_CLAIM_BATCH,
    KIND_COMMIT, KIND_COMMIT_BATCH, KIND_ERASE_BEGIN, KIND_ERASE_DONE, RECORD_HEADER_BYTES,
    RECORD_MAGIC, RECORD_VERSION,
};

const BATCH_COUNT_BYTES: usize = 4;
const CLAIM_BATCH_ENTRY_BYTES: usize = 4;
const COMMIT_BATCH_ENTRY_BYTES: usize = 8;

/// Parsed journal record borrowed from a page buffer.
pub(super) struct RecordRef<'a> {
    pub(super) seq: u64,
    kind: u32,
    payload: &'a [u8],
}

#[derive(Debug)]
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
    Claim { paddr: u32 },
    Commit { lpn: usize, paddr: u32 },
    ClaimBatch { paddrs: Vec<u32> },
    CommitBatch { entries: Vec<CommitEntry> },
    EraseBegin { segnum: usize },
    EraseDone { segnum: usize },
}

impl RecordRef<'_> {
    pub(super) fn payload(&self) -> io::Result<RecordPayload> {
        let payload = self.payload;
        match self.kind {
            KIND_CLAIM => {
                let paddr = payload_u32(payload)?;
                if paddr == PADDR_EMPTY {
                    return Err(corrupted());
                }
                Ok(RecordPayload::Claim { paddr })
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
            KIND_CLAIM_BATCH => {
                let body = batch_body(payload, CLAIM_BATCH_ENTRY_BYTES)?;
                let paddrs = body
                    .as_chunks::<CLAIM_BATCH_ENTRY_BYTES>()
                    .0
                    .iter()
                    .map(|entry| {
                        let paddr = read_u32(entry, 0);
                        if paddr == PADDR_EMPTY {
                            Err(corrupted())
                        } else {
                            Ok(paddr)
                        }
                    })
                    .collect::<io::Result<Vec<_>>>()?;
                Ok(RecordPayload::ClaimBatch { paddrs })
            }
            KIND_COMMIT_BATCH => {
                let body = batch_body(payload, COMMIT_BATCH_ENTRY_BYTES)?;
                let entries = body
                    .as_chunks::<COMMIT_BATCH_ENTRY_BYTES>()
                    .0
                    .iter()
                    .map(|entry| {
                        let lpn = read_u32(entry, 0) as usize;
                        let paddr = read_u32(entry, 4);
                        if paddr == PADDR_EMPTY {
                            Err(corrupted())
                        } else {
                            Ok(CommitEntry::new(lpn, paddr))
                        }
                    })
                    .collect::<io::Result<Vec<_>>>()?;
                Ok(RecordPayload::CommitBatch { entries })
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

/// Validate the batch count and return the packed entries.
fn batch_body(payload: &[u8], entry_bytes: usize) -> io::Result<&[u8]> {
    if payload.len() < BATCH_COUNT_BYTES {
        return Err(corrupted());
    }
    let count = read_u32(payload, 0) as usize;
    if count == 0 {
        return Err(corrupted());
    }
    let body_len = count
        .checked_mul(entry_bytes)
        .and_then(|len| len.checked_add(BATCH_COUNT_BYTES))
        .ok_or_else(corrupted)?;
    if body_len != payload.len() {
        return Err(corrupted());
    }
    Ok(&payload[BATCH_COUNT_BYTES..])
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

    #[must_use]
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

    #[must_use]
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

    #[must_use]
    pub(super) fn checksum_matches(&self, header: &[u8], body: &[u8]) -> bool {
        checksum_parts(&header[..68], body) == self.crc
    }
}

impl CheckpointBody {
    #[must_use]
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

#[must_use]
pub(super) fn paddr_parts(paddr: u32) -> (usize, usize) {
    let address = device_address::from(paddr);
    (address.block() as usize, address.segment_page() as usize)
}

#[must_use]
fn checksum_parts(first: &[u8], second: &[u8]) -> u32 {
    let crc = crc32::crc32(first, CRC32_INIT);
    crc32::crc32(second, crc ^ CRC32_INIT)
}

#[must_use]
fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

#[must_use]
fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

#[must_use]
fn blank(page: &[u8]) -> bool {
    page.iter().all(|&byte| byte == 0) || page.iter().all(|&byte| byte == 0xff)
}

/// Maximum claim batch entries that fit in `page_size` bytes.
#[must_use]
pub(super) fn claim_batch_capacity(page_size: usize) -> usize {
    batch_capacity(
        page_size.saturating_sub(RECORD_HEADER_BYTES),
        CLAIM_BATCH_ENTRY_BYTES,
    )
}

/// Maximum commit batch entries that fit in `page_size` bytes.
#[must_use]
pub(super) fn commit_batch_capacity(page_size: usize) -> usize {
    batch_capacity(
        page_size.saturating_sub(RECORD_HEADER_BYTES),
        COMMIT_BATCH_ENTRY_BYTES,
    )
}

#[must_use]
fn batch_capacity(payload_space: usize, entry_bytes: usize) -> usize {
    payload_space.saturating_sub(BATCH_COUNT_BYTES) / entry_bytes
}

fn batch_count(payload_space: usize, entry_bytes: usize, count: usize) -> io::Result<u32> {
    if count == 0 || count > batch_capacity(payload_space, entry_bytes) {
        return Err(invalid_format());
    }
    u32::try_from(count).map_err(|_| invalid_format())
}

/// Encode a claim batch payload into `payload` and return its length.
///
/// # Errors
/// Returns `EINVAL` for an empty batch or one that exceeds the payload area.
pub(super) fn encode_claim_batch_payload(payload: &mut [u8], paddrs: &[u32]) -> io::Result<usize> {
    let count = batch_count(payload.len(), CLAIM_BATCH_ENTRY_BYTES, paddrs.len())?;
    payload[..BATCH_COUNT_BYTES].copy_from_slice(&count.to_le_bytes());
    paddrs.iter().enumerate().for_each(|(index, &paddr)| {
        let start = BATCH_COUNT_BYTES + index * CLAIM_BATCH_ENTRY_BYTES;
        payload[start..start + CLAIM_BATCH_ENTRY_BYTES].copy_from_slice(&paddr.to_le_bytes());
    });
    Ok(BATCH_COUNT_BYTES + paddrs.len() * CLAIM_BATCH_ENTRY_BYTES)
}

/// Encode a commit batch payload into `payload` and return its length.
///
/// # Errors
/// Returns `EINVAL` when the batch is empty, exceeds the payload area, or
/// when an LPN does not fit `u32`.
pub(super) fn encode_commit_batch_payload(
    payload: &mut [u8],
    entries: &[CommitEntry],
) -> io::Result<usize> {
    let count = batch_count(payload.len(), COMMIT_BATCH_ENTRY_BYTES, entries.len())?;
    payload[..BATCH_COUNT_BYTES].copy_from_slice(&count.to_le_bytes());
    entries
        .iter()
        .enumerate()
        .try_for_each(|(index, entry)| -> io::Result<()> {
            let lpn = u32::try_from(entry.lpn).map_err(|_| invalid_format())?;
            let start = BATCH_COUNT_BYTES + index * COMMIT_BATCH_ENTRY_BYTES;
            payload[start..start + 4].copy_from_slice(&lpn.to_le_bytes());
            payload[start + 4..start + COMMIT_BATCH_ENTRY_BYTES]
                .copy_from_slice(&entry.paddr.to_le_bytes());
            Ok(())
        })?;
    Ok(BATCH_COUNT_BYTES + entries.len() * COMMIT_BATCH_ENTRY_BYTES)
}

/// Write the record header and CRC into `page` for a payload already placed at
/// `page[RECORD_HEADER_BYTES..RECORD_HEADER_BYTES + payload_len]`. The bytes
/// after the payload are cleared.
///
/// # Errors
/// Returns `EINVAL` when the payload does not fit the page.
pub(super) fn finish_record(
    page: &mut [u8],
    seq: u64,
    kind: u32,
    payload_len: usize,
) -> io::Result<()> {
    let payload_end = RECORD_HEADER_BYTES
        .checked_add(payload_len)
        .filter(|&end| end <= page.len())
        .ok_or_else(invalid_format)?;
    let payload_len = u32::try_from(payload_len).map_err(|_| invalid_format())?;
    page[payload_end..].fill(0);
    page[0..4].copy_from_slice(&RECORD_MAGIC.to_le_bytes());
    page[4..8].copy_from_slice(&RECORD_VERSION.to_le_bytes());
    page[8..16].copy_from_slice(&seq.to_le_bytes());
    page[16..20].copy_from_slice(&kind.to_le_bytes());
    page[20..24].copy_from_slice(&payload_len.to_le_bytes());
    let crc = checksum_parts(&page[..24], &page[RECORD_HEADER_BYTES..payload_end]);
    page[24..28].copy_from_slice(&crc.to_le_bytes());
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE_SIZE: usize = 8192;

    fn encode_page(kind: u32, build: impl FnOnce(&mut [u8]) -> io::Result<usize>) -> Vec<u8> {
        let mut page = vec![0u8; PAGE_SIZE];
        let payload_len = build(&mut page[RECORD_HEADER_BYTES..]).expect("payload fits");
        finish_record(&mut page, 1, kind, payload_len).expect("record fits");
        page
    }

    fn payload_error(page: &[u8]) -> i32 {
        let record = parse_record(page).expect("record framing");
        match record.payload() {
            Ok(_) => panic!("expected corrupt payload"),
            Err(err) => err.raw_os_error().expect("errno"),
        }
    }

    #[test]
    fn claim_batch_round_trips() {
        let paddrs = [1u32, 0x1234, 0x00ff_00aa];
        let page = encode_page(KIND_CLAIM_BATCH, |area| {
            encode_claim_batch_payload(area, &paddrs)
        });
        let record = parse_record(&page).expect("claim batch record");
        assert_eq!(record.seq, 1);
        match record.payload().expect("claim batch payload") {
            RecordPayload::ClaimBatch { paddrs: decoded } => assert_eq!(decoded, paddrs),
            _ => panic!("expected a claim batch"),
        }
    }

    #[test]
    fn commit_batch_round_trips() {
        let entries = [
            CommitEntry::new(3, 9),
            CommitEntry::new(7, 10),
            CommitEntry::new(0x20, 0x0abc),
        ];
        let page = encode_page(KIND_COMMIT_BATCH, |area| {
            encode_commit_batch_payload(area, &entries)
        });
        let record = parse_record(&page).expect("commit batch record");
        assert_eq!(record.seq, 1);
        match record.payload().expect("commit batch payload") {
            RecordPayload::CommitBatch { entries: decoded } => {
                assert_eq!(decoded, entries)
            }
            _ => panic!("expected a commit batch"),
        }
    }

    #[test]
    fn batch_capacity_matches_page_and_entry_sizes() {
        assert_eq!(claim_batch_capacity(8192), 2040);
        assert_eq!(commit_batch_capacity(8192), 1020);
        assert_eq!(claim_batch_capacity(2048), 504);
        assert_eq!(commit_batch_capacity(2048), 252);
        assert_eq!(
            claim_batch_capacity(RECORD_HEADER_BYTES + BATCH_COUNT_BYTES),
            0
        );
        assert_eq!(
            commit_batch_capacity(RECORD_HEADER_BYTES + BATCH_COUNT_BYTES),
            0
        );

        let mut page = vec![0u8; PAGE_SIZE];
        let area = &mut page[RECORD_HEADER_BYTES..];
        let paddrs = vec![7u32; claim_batch_capacity(PAGE_SIZE)];
        let claim_len = encode_claim_batch_payload(area, &paddrs).expect("full claim page");
        assert_eq!(claim_len, area.len());

        let entries = vec![CommitEntry::new(1, 7); commit_batch_capacity(PAGE_SIZE)];
        let commit_len = encode_commit_batch_payload(area, &entries).expect("full commit page");
        assert_eq!(commit_len, area.len());
    }

    #[test]
    fn malformed_batch_counts_and_lengths_are_rejected() {
        let mut page = vec![0u8; PAGE_SIZE];
        let area = &mut page[RECORD_HEADER_BYTES..];
        area[..4].copy_from_slice(&2u32.to_le_bytes());
        area[4..8].copy_from_slice(&7u32.to_le_bytes());
        finish_record(&mut page, 1, KIND_CLAIM_BATCH, 8).expect("short claim batch");
        assert_eq!(payload_error(&page), libc::EIO);

        let mut page = vec![0u8; PAGE_SIZE];
        let area = &mut page[RECORD_HEADER_BYTES..];
        area[..4].copy_from_slice(&0u32.to_le_bytes());
        finish_record(&mut page, 1, KIND_CLAIM_BATCH, 4).expect("empty claim batch");
        assert_eq!(payload_error(&page), libc::EIO);

        let mut page = vec![0u8; PAGE_SIZE];
        let area = &mut page[RECORD_HEADER_BYTES..];
        area[..4].copy_from_slice(&u32::MAX.to_le_bytes());
        finish_record(&mut page, 1, KIND_CLAIM_BATCH, 4).expect("overflowing claim batch");
        assert_eq!(payload_error(&page), libc::EIO);

        let mut page = vec![0u8; PAGE_SIZE];
        let area = &mut page[RECORD_HEADER_BYTES..];
        area[..4].copy_from_slice(&1u32.to_le_bytes());
        finish_record(&mut page, 1, KIND_COMMIT_BATCH, 8).expect("short commit batch");
        assert_eq!(payload_error(&page), libc::EIO);

        let page = encode_page(KIND_CLAIM_BATCH, |area| {
            encode_claim_batch_payload(area, &[PADDR_EMPTY])
        });
        assert_eq!(payload_error(&page), libc::EIO);

        let page = encode_page(KIND_COMMIT_BATCH, |area| {
            encode_commit_batch_payload(area, &[CommitEntry::new(1, PADDR_EMPTY)])
        });
        assert_eq!(payload_error(&page), libc::EIO);
    }

    #[test]
    fn payloads_that_exceed_one_page_are_rejected() {
        let mut page = vec![0u8; PAGE_SIZE];
        let area = &mut page[RECORD_HEADER_BYTES..];
        let too_many_claims = vec![1u32; claim_batch_capacity(PAGE_SIZE) + 1];
        assert_eq!(
            encode_claim_batch_payload(area, &too_many_claims)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EINVAL)
        );

        let too_many_entries = vec![CommitEntry::new(0, 1); commit_batch_capacity(PAGE_SIZE) + 1];
        assert_eq!(
            encode_commit_batch_payload(area, &too_many_entries)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EINVAL)
        );

        assert_eq!(
            encode_claim_batch_payload(area, &[])
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EINVAL)
        );
        assert_eq!(
            encode_commit_batch_payload(area, &[])
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EINVAL)
        );
        assert_eq!(
            encode_commit_batch_payload(area, &[CommitEntry::new(usize::MAX, 1)])
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EINVAL)
        );
        assert_eq!(
            finish_record(&mut page, 1, KIND_CLAIM_BATCH, PAGE_SIZE)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EINVAL)
        );

        let mut page = vec![0u8; PAGE_SIZE];
        page[..4].copy_from_slice(&RECORD_MAGIC.to_le_bytes());
        page[4..8].copy_from_slice(&RECORD_VERSION.to_le_bytes());
        page[20..24].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            parse_record(&page),
            Err(ParseRecordError::Invalid)
        ));
    }

    #[test]
    fn old_record_version_is_rejected() {
        let mut page = encode_page(KIND_CLAIM_BATCH, |area| {
            encode_claim_batch_payload(area, &[5])
        });
        page[4..8].copy_from_slice(&(RECORD_VERSION - 1).to_le_bytes());
        assert!(matches!(
            parse_record(&page),
            Err(ParseRecordError::UnsupportedVersion)
        ));
    }
}
