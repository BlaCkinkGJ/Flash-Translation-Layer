//! Clean-close checkpoint for the block FTL.
//!
//! The checkpoint is a compact snapshot of the block map, log slots and
//! quarantine bits. It is not a write-ahead log: `close` writes it and `open`
//! loads it, so it only covers a clean shutdown. Power-loss recovery and
//! journaling are tracked as follow-up work in issue #177.

use ::core::ffi::{c_char, c_void};
use ::core::mem::size_of;
use anyhow::{anyhow, bail, ensure, Result};
use std::collections::{HashSet, VecDeque};
use std::ffi::CStr;
use std::fs::File;
use std::io::{self, Read, Write};

use crate::bits;
use crate::crc32;
use crate::device::PADDR_EMPTY;
use crate::ftl::block::{
    map, optional_errno, os_error, try_collect, try_collect_deque, try_collect_results, try_vec,
    BlockFtl, LogSlot, SegmentKind,
};
use crate::{pr_debug, pr_warn};

const CHECKPOINT_MAGIC: u32 = 0x4C54_4642;
const CHECKPOINT_VERSION: u32 = 1;
const CRC32_INIT: u32 = 0xFFFF_FFFF;
const CHECKPOINT_CRC_OFFSET: usize = 48;
const CHECKPOINT_HEADER_BYTES: usize = 52;
const SLOT_FIXED_BYTES: usize = 20;

pub(crate) fn checkpoint_path(name: *const c_char) -> Option<Box<str>> {
    if name.is_null() {
        return None;
    }
    // SAFETY: the open contract says `name` is NULL or NUL terminated.
    let name = unsafe { CStr::from_ptr(name) }.to_str().ok()?;
    (!name.is_empty()).then(|| format!("{name}.bftl.ckpt").into_boxed_str())
}

fn checkpoint_crc(before_crc: &[u8], body: &[u8]) -> u32 {
    // SAFETY: both slices are live for the duration of their calls.
    let crc = unsafe {
        crc32::crc32(
            before_crc.as_ptr() as *const c_void,
            before_crc.len(),
            CRC32_INIT,
        )
    };
    // SAFETY: `body` is live for the duration of this call.
    unsafe {
        crc32::crc32(
            body.as_ptr() as *const c_void,
            body.len(),
            crc ^ 0xFFFF_FFFF,
        )
    }
}

fn slot_bytes(pages_per_segment: usize) -> Option<usize> {
    pages_per_segment
        .checked_mul(size_of::<u32>())
        .and_then(|bytes| bytes.checked_add(SLOT_FIXED_BYTES))
}

fn expected_body_bytes(
    nr_segments: usize,
    logical_blocks: usize,
    log_slots: usize,
    pages_per_segment: usize,
) -> Option<usize> {
    let quarantine_bytes = nr_segments.div_ceil(64).checked_mul(size_of::<u64>())?;
    let block_map_bytes = logical_blocks.checked_mul(size_of::<u32>())?;
    let log_bytes = log_slots.checked_mul(slot_bytes(pages_per_segment)?)?;
    quarantine_bytes
        .checked_add(block_map_bytes)?
        .checked_add(log_bytes)
}

fn rejected(path: &str, reason: impl std::fmt::Display) -> Result<bool> {
    pr_warn!("checkpoint {} is rejected ({})", path, reason);
    Ok(false)
}

fn split_prefix<'a>(
    bytes: &'a [u8],
    len: usize,
    what: &'static str,
) -> Result<(&'a [u8], &'a [u8])> {
    let Some(prefix) = bytes.get(..len) else {
        bail!("truncated {what}");
    };
    Ok((prefix, &bytes[len..]))
}

fn read_u32(bytes: &[u8]) -> Result<u32> {
    let bytes: [u8; 4] = bytes.try_into().map_err(|_| anyhow!("invalid u32 field"))?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_u64(bytes: &[u8]) -> Result<u64> {
    let bytes: [u8; 8] = bytes.try_into().map_err(|_| anyhow!("invalid u64 field"))?;
    Ok(u64::from_le_bytes(bytes))
}

fn encode_header(
    nr_segments: usize,
    pages_per_segment: usize,
    page_size: usize,
    logical_blocks: usize,
    log_slots: usize,
    body: &[u8],
) -> Result<[u8; CHECKPOINT_HEADER_BYTES]> {
    let magic = CHECKPOINT_MAGIC.to_le_bytes();
    let version = CHECKPOINT_VERSION.to_le_bytes();
    let nr_segments = (nr_segments as u64).to_le_bytes();
    let pages_per_segment = (pages_per_segment as u64).to_le_bytes();
    let page_size = (page_size as u64).to_le_bytes();
    let logical_blocks = (logical_blocks as u64).to_le_bytes();
    let log_slots = (log_slots as u64).to_le_bytes();
    let parts: [&[u8]; 7] = [
        &magic,
        &version,
        &nr_segments,
        &pages_per_segment,
        &page_size,
        &logical_blocks,
        &log_slots,
    ];
    let prefix = try_collect(
        CHECKPOINT_CRC_OFFSET,
        parts.into_iter().flat_map(|part| part.iter().copied()),
    )?;
    let crc = checkpoint_crc(&prefix, body);
    let header = try_collect(
        CHECKPOINT_HEADER_BYTES,
        prefix.into_iter().chain(crc.to_le_bytes()),
    )?;
    header.try_into().map_err(|_| os_error(libc::EINVAL))
}

/// Save the clean-close checkpoint to `path`.
pub(crate) fn save(ftl: &BlockFtl, path: &str) -> Result<()> {
    let nr_segments = ftl.segments.len();
    let logical_blocks = ftl.logical_blocks;
    let log_slots = ftl.log_slots;
    let pages_per_segment = ftl.pages_per_segment();
    let page_size = ftl.page_size();
    ensure!(
        ftl.block_map.len() == logical_blocks
            && ftl.log_blocks.len() == log_slots
            && ftl.quarantine.len() >= nr_segments.div_ceil(64),
        os_error(libc::EINVAL)
    );
    ensure!(
        ftl.log_blocks
            .iter()
            .all(|slot| slot.page_map.len() == pages_per_segment),
        os_error(libc::EINVAL)
    );
    let body_len = expected_body_bytes(nr_segments, logical_blocks, log_slots, pages_per_segment)
        .ok_or_else(|| os_error(libc::EINVAL))?;
    let quarantine_words = ftl.quarantine.iter().take(nr_segments.div_ceil(64));
    let log_bytes = ftl.log_blocks.iter().flat_map(|slot| {
        slot.pbn
            .to_le_bytes()
            .into_iter()
            .chain(slot.owner.to_le_bytes())
            .chain(slot.age.to_le_bytes())
            .chain(slot.next_page.to_le_bytes())
            .chain(slot.page_map.iter().flat_map(|entry| entry.to_le_bytes()))
    });
    let body = try_collect(
        body_len,
        quarantine_words
            .flat_map(|word| word.to_le_bytes())
            .chain(ftl.block_map.iter().flat_map(|entry| entry.to_le_bytes()))
            .chain(log_bytes),
    )?;
    debug_assert_eq!(body.len(), body_len);
    let header = encode_header(
        nr_segments,
        pages_per_segment,
        page_size,
        logical_blocks,
        log_slots,
        &body,
    )?;

    let temporary = format!("{path}.tmp");
    write_checkpoint_file(&temporary, &header, &body)
        .and_then(|()| std::fs::rename(&temporary, path).map_err(anyhow::Error::from))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&temporary);
        })
}

fn write_checkpoint_file(
    path: &str,
    header: &[u8; CHECKPOINT_HEADER_BYTES],
    body: &[u8],
) -> Result<()> {
    let mut file = File::create(path)?;
    file.write_all(header)?;
    file.write_all(body)?;
    file.sync_all()?;
    Ok(())
}

/// Load the checkpoint at `path` into `ftl`.
///
/// Returns `Ok(false)` for a missing or invalid file, leaving the empty mapping
/// state in place. The geometry sizes every allocation, so a malformed file
/// cannot enlarge a buffer here.
pub(crate) fn load(ftl: &mut BlockFtl, path: &str) -> Result<bool> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    let header = match read_header(&mut file) {
        Ok(header) => header,
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
            return rejected(path, "shorter than its header");
        }
        Err(err) => return Err(err.into()),
    };
    let (stored_crc, body_len) = match parse_header(ftl, &header) {
        Ok(header) => header,
        Err(err) => return rejected(path, format!("{err:#}")),
    };
    let Some(expected_file_len) = u64::try_from(body_len)
        .ok()
        .and_then(|len| len.checked_add(CHECKPOINT_HEADER_BYTES as u64))
    else {
        return rejected(path, "file size overflows");
    };
    if file.metadata()?.len() != expected_file_len {
        return rejected(path, "wrong file size");
    }
    let body = match read_body(&mut file, body_len) {
        Ok(body) => body,
        Err(err) if optional_errno(&err) == Some(libc::ENOMEM) => return Err(err),
        Err(err) => return rejected(path, format!("unreadable body: {err}")),
    };

    match decode_body(ftl, &header, &body, stored_crc) {
        Ok(loaded) => {
            apply_loaded(ftl, loaded);
            pr_debug!("loaded block checkpoint {} ({} bytes)", path, body_len);
            Ok(true)
        }
        Err(err) if optional_errno(&err) == Some(libc::ENOMEM) => Err(err),
        Err(err) => rejected(path, format!("{err:#}")),
    }
}

fn read_header(file: &mut File) -> io::Result<[u8; CHECKPOINT_HEADER_BYTES]> {
    let mut header = [0u8; CHECKPOINT_HEADER_BYTES];
    file.read_exact(&mut header).map(|()| header)
}

fn read_body(file: &mut File, body_len: usize) -> Result<Vec<u8>> {
    let mut body = try_vec(body_len, 0u8)?;
    file.read_exact(&mut body)?;
    Ok(body)
}

struct LoadedCheckpoint {
    block_map: Vec<u32>,
    log_of: Vec<u32>,
    log_blocks: Vec<LogSlot>,
    segments: Vec<SegmentKind>,
    free_segments: VecDeque<u32>,
    quarantine: Vec<u64>,
    next_age: u64,
}

fn parse_header(ftl: &BlockFtl, header: &[u8; CHECKPOINT_HEADER_BYTES]) -> Result<(u32, usize)> {
    let (magic_bytes, rest) = split_prefix(header, 4, "checkpoint header")?;
    let (version_bytes, rest) = split_prefix(rest, 4, "checkpoint header")?;
    let (file_nr_segments_bytes, rest) = split_prefix(rest, 8, "checkpoint header")?;
    let (file_pages_per_segment_bytes, rest) = split_prefix(rest, 8, "checkpoint header")?;
    let (file_page_size_bytes, rest) = split_prefix(rest, 8, "checkpoint header")?;
    let (file_logical_blocks_bytes, rest) = split_prefix(rest, 8, "checkpoint header")?;
    let (file_log_slots_bytes, rest) = split_prefix(rest, 8, "checkpoint header")?;
    let (stored_crc_bytes, rest) = split_prefix(rest, 4, "checkpoint header")?;
    ensure!(rest.is_empty(), "trailing checkpoint header bytes");

    let magic = read_u32(magic_bytes)?;
    let version = read_u32(version_bytes)?;
    let file_nr_segments = read_u64(file_nr_segments_bytes)?;
    let file_pages_per_segment = read_u64(file_pages_per_segment_bytes)?;
    let file_page_size = read_u64(file_page_size_bytes)?;
    let file_logical_blocks = read_u64(file_logical_blocks_bytes)?;
    let file_log_slots = read_u64(file_log_slots_bytes)?;
    let stored_crc = read_u32(stored_crc_bytes)?;

    ensure!(magic == CHECKPOINT_MAGIC, "foreign magic");
    ensure!(version == CHECKPOINT_VERSION, "unsupported version");
    let nr_segments = ftl.segments.len();
    let pages_per_segment = ftl.pages_per_segment();
    let page_size = ftl.page_size();
    let logical_blocks = ftl.logical_blocks;
    let log_slots = ftl.log_slots;
    ensure!(
        file_nr_segments == nr_segments as u64
            && file_pages_per_segment == pages_per_segment as u64
            && file_page_size == page_size as u64
            && file_logical_blocks == logical_blocks as u64
            && file_log_slots == log_slots as u64,
        "geometry mismatch"
    );
    let body_len = expected_body_bytes(nr_segments, logical_blocks, log_slots, pages_per_segment)
        .ok_or_else(|| anyhow!("body size overflows"))?;
    Ok((stored_crc, body_len))
}

fn parse_log_slot(chunk: &[u8], pages_per_segment: usize) -> Result<LogSlot> {
    let (pbn_bytes, rest) = split_prefix(chunk, 4, "log slot")?;
    let (owner_bytes, rest) = split_prefix(rest, 4, "log slot")?;
    let (age_bytes, rest) = split_prefix(rest, 8, "log slot")?;
    let (next_page_bytes, rest) = split_prefix(rest, 4, "log slot")?;
    let page_map_len = pages_per_segment
        .checked_mul(size_of::<u32>())
        .ok_or_else(|| anyhow!("log page map size overflows"))?;
    let (page_map_bytes, rest) = split_prefix(rest, page_map_len, "log page map")?;
    ensure!(rest.is_empty(), "trailing log slot bytes");

    let pbn = read_u32(pbn_bytes)?;
    let owner = read_u32(owner_bytes)?;
    let age = read_u64(age_bytes)?;
    let next_page = read_u32(next_page_bytes)?;
    ensure!(
        (next_page as usize) <= pages_per_segment,
        "log slot next page is outside the segment"
    );
    let (page_map_chunks, remainder) = page_map_bytes.as_chunks::<4>();
    debug_assert!(remainder.is_empty());
    let page_map = try_collect_results(
        pages_per_segment,
        page_map_chunks
            .iter()
            .map(|chunk| Ok(u32::from_le_bytes(*chunk))),
    )?;
    let active = owner != PADDR_EMPTY;
    validate_page_map(active, next_page, &page_map)?;
    ensure!(
        active || (pbn == PADDR_EMPTY && next_page == 0),
        "inactive log slot has active state"
    );
    Ok(LogSlot {
        pbn,
        owner,
        age,
        next_page,
        page_map,
    })
}

fn decode_body(
    ftl: &BlockFtl,
    header: &[u8; CHECKPOINT_HEADER_BYTES],
    body: &[u8],
    stored_crc: u32,
) -> Result<LoadedCheckpoint> {
    ensure!(
        checkpoint_crc(&header[..CHECKPOINT_CRC_OFFSET], body) == stored_crc,
        "checksum mismatch"
    );
    let nr_segments = ftl.segments.len();
    let qwords = nr_segments.div_ceil(64);
    let quarantine_len = qwords
        .checked_mul(size_of::<u64>())
        .ok_or_else(|| anyhow!("quarantine bitmap size overflows"))?;
    let (quarantine_bytes, rest) = split_prefix(body, quarantine_len, "quarantine bitmap")?;
    let (quarantine_chunks, remainder) = quarantine_bytes.as_chunks::<8>();
    debug_assert!(remainder.is_empty());
    let quarantine = try_collect_results(
        qwords,
        quarantine_chunks
            .iter()
            .map(|chunk| Ok(u64::from_le_bytes(*chunk))),
    )?;
    ensure!(
        (nr_segments..qwords * 64).all(|segment| !bits::get_bit(&quarantine, segment as u64)),
        "quarantine bit outside the device"
    );

    let logical_blocks = ftl.logical_blocks;
    let log_slots = ftl.log_slots;
    let pages_per_segment = ftl.pages_per_segment();
    let block_map_len = logical_blocks
        .checked_mul(size_of::<u32>())
        .ok_or_else(|| anyhow!("block map size overflows"))?;
    let (block_map_bytes, rest) = split_prefix(rest, block_map_len, "block map")?;
    let (block_map_chunks, remainder) = block_map_bytes.as_chunks::<4>();
    debug_assert!(remainder.is_empty());
    let block_map = try_collect_results(
        logical_blocks,
        block_map_chunks
            .iter()
            .map(|chunk| Ok(u32::from_le_bytes(*chunk))),
    )?;
    let slot_size =
        slot_bytes(pages_per_segment).ok_or_else(|| anyhow!("log slot size overflows"))?;
    let log_bytes_len = log_slots
        .checked_mul(slot_size)
        .ok_or_else(|| anyhow!("log slots size overflows"))?;
    let (log_bytes, rest) = split_prefix(rest, log_bytes_len, "log slots")?;
    let log_blocks = try_collect_results(
        log_slots,
        log_bytes
            .chunks_exact(slot_size)
            .map(|chunk| parse_log_slot(chunk, pages_per_segment)),
    )?;
    ensure!(rest.is_empty(), "trailing bytes");

    let mut segments = try_collect(
        nr_segments,
        (0..nr_segments).map(|segment| {
            if map::device_segment_is_bad(ftl.dev(), segment as u32) {
                SegmentKind::Bad
            } else if bits::get_bit(&quarantine, segment as u64) {
                SegmentKind::Quarantined
            } else {
                SegmentKind::Free
            }
        }),
    )?;
    block_map
        .iter()
        .try_for_each(|&entry| mark_data_segment(&mut segments, entry))?;

    let mut log_of = try_vec(logical_blocks, PADDR_EMPTY)?;
    log_blocks
        .iter()
        .enumerate()
        .try_for_each(|(slot_index, slot)| {
            if slot.owner == PADDR_EMPTY {
                return Ok(());
            }
            ensure!(
                (slot.owner as usize) < logical_blocks,
                "log owner outside logical capacity"
            );
            ensure!(
                slot.pbn != PADDR_EMPTY,
                "active log slot has no physical segment"
            );
            let Some(kind) = segments.get_mut(slot.pbn as usize) else {
                bail!("log segment outside the device");
            };
            ensure!(
                *kind == SegmentKind::Free,
                "log segment is bad, quarantined, or reused"
            );
            ensure!(
                log_of[slot.owner as usize] == PADDR_EMPTY,
                "two log slots share one owner"
            );
            *kind = SegmentKind::Log;
            log_of[slot.owner as usize] = slot_index as u32;
            Ok(())
        })?;

    let free_segments = try_collect_deque(
        nr_segments,
        segments
            .iter()
            .enumerate()
            .filter_map(|(segment, kind)| (*kind == SegmentKind::Free).then_some(segment as u32)),
    )?;
    let next_age = log_blocks
        .iter()
        .filter(|slot| slot.owner != PADDR_EMPTY)
        .map(|slot| slot.age)
        .max()
        .map_or(0, |max_age| max_age.saturating_add(1));
    Ok(LoadedCheckpoint {
        block_map,
        log_of,
        log_blocks,
        segments,
        free_segments,
        quarantine,
        next_age,
    })
}

fn mark_data_segment(segments: &mut [SegmentKind], entry: u32) -> Result<()> {
    if entry == PADDR_EMPTY {
        return Ok(());
    }
    let Some(kind) = segments.get_mut(entry as usize) else {
        bail!("block map entry outside the device");
    };
    ensure!(
        *kind == SegmentKind::Free,
        "block map entry reuses or quarantines a segment"
    );
    *kind = SegmentKind::Data;
    Ok(())
}

fn validate_page_map(active: bool, next_page: u32, page_map: &[u32]) -> Result<()> {
    if !active {
        ensure!(
            page_map.iter().all(|&entry| entry == PADDR_EMPTY),
            "inactive log slot has a page entry"
        );
        return Ok(());
    }
    let entries: Vec<u32> = page_map
        .iter()
        .copied()
        .filter(|&entry| entry != PADDR_EMPTY)
        .collect();
    ensure!(
        entries.iter().all(|&entry| entry < next_page),
        "log page entry is at or past next_page"
    );
    let unique: HashSet<u32> = entries.iter().copied().collect();
    ensure!(
        unique.len() == entries.len(),
        "two log page offsets share one physical page"
    );
    Ok(())
}

fn apply_loaded(ftl: &mut BlockFtl, loaded: LoadedCheckpoint) {
    ftl.block_map = loaded.block_map;
    ftl.log_of = loaded.log_of;
    ftl.log_blocks = loaded.log_blocks;
    ftl.segments = loaded.segments;
    ftl.free_segments = loaded.free_segments;
    ftl.quarantine = loaded.quarantine;
    ftl.next_age = loaded.next_age;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::PADDR_EMPTY;
    use crate::ftl::block::test_support::{BlockFixture, TestConfig};
    use crate::ftl::block::SegmentKind;
    use std::ffi::CString;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const PAGE: usize = 64;

    static NEXT_NAME: AtomicUsize = AtomicUsize::new(0);

    struct TempCheckpoint(String);

    impl TempCheckpoint {
        fn new(tag: &str) -> Self {
            let counter = NEXT_NAME.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir()
                .join(format!("ftl-bftl-{tag}-{}-{counter}", std::process::id()));
            Self(path.to_str().expect("temp path is UTF-8").to_string())
        }

        fn cstring(&self) -> CString {
            CString::new(self.0.clone()).expect("temp name has no NUL")
        }

        fn file(&self) -> String {
            format!("{}.bftl.ckpt", self.0)
        }
    }

    impl Drop for TempCheckpoint {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.file());
            let _ = std::fs::remove_file(format!("{}.tmp", self.file()));
        }
    }

    fn page(byte: u8) -> Vec<u8> {
        vec![byte; PAGE]
    }

    fn read_page(fixture: &mut BlockFixture, lbn: usize, offset: usize) -> Vec<u8> {
        let mut buffer = vec![0u8; PAGE];
        let pages_per_segment = fixture.ftl.pages_per_segment();
        let sector = (lbn * pages_per_segment + offset) * PAGE;
        assert_eq!(fixture.read_at(sector, &mut buffer).unwrap(), PAGE);
        buffer
    }

    /// LBN 0 has a data block with pages A1/B1 and an active full log block
    /// holding C1 then C2 for logical page 0. C1 is stale in the log.
    fn fill_data_and_stale_log(fixture: &mut BlockFixture) {
        fixture.write_at(0, &page(0xA1)).unwrap();
        fixture.write_at(PAGE, &page(0xB1)).unwrap();
        fixture.write_at(0, &page(0xC1)).unwrap();
        fixture.write_at(0, &page(0xC2)).unwrap();
    }

    fn assert_empty_mapping(fixture: &mut BlockFixture) {
        assert!(fixture
            .ftl
            .block_map
            .iter()
            .all(|entry| *entry == PADDR_EMPTY));
        assert!(fixture.ftl.log_of.iter().all(|entry| *entry == PADDR_EMPTY));
        assert!(fixture
            .ftl
            .log_blocks
            .iter()
            .all(|slot| slot.owner == PADDR_EMPTY && slot.pbn == PADDR_EMPTY));
        let mut buffer = vec![0xffu8; PAGE];
        assert_eq!(fixture.read_at(0, &mut buffer).unwrap(), PAGE);
        assert!(buffer.iter().all(|byte| *byte == 0));
    }

    fn rewrite_crc(bytes: &mut [u8]) {
        let crc = checkpoint_crc(
            &bytes[..CHECKPOINT_CRC_OFFSET],
            &bytes[CHECKPOINT_HEADER_BYTES..],
        );
        bytes[CHECKPOINT_CRC_OFFSET..CHECKPOINT_HEADER_BYTES].copy_from_slice(&crc.to_le_bytes());
    }

    fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    #[test]
    fn checkpoint_roundtrip_preserves_data_block_stale_log_and_quarantine_free_state() {
        let temp = TempCheckpoint::new("roundtrip");
        let name = temp.cstring();
        let mut fixture = BlockFixture::new(4, 2);
        assert_eq!(fixture.open(Some(name.as_c_str())), 0);
        fill_data_and_stale_log(&mut fixture);
        assert_eq!(fixture.ftl.block_map[0], 1);
        assert_ne!(fixture.ftl.block_map[0], PADDR_EMPTY);
        let slot = fixture.ftl.log_of[0] as usize;
        assert_eq!(fixture.ftl.log_blocks[slot].next_page, 2);
        assert_eq!(fixture.ftl.log_blocks[slot].page_map[0], 1);
        assert_eq!(fixture.ftl.log_blocks[slot].age, 1);
        let saved_map = fixture.ftl.block_map.clone();
        let saved_log_of = fixture.ftl.log_of.clone();
        let saved_age = fixture.ftl.next_age;
        assert_eq!(fixture.close(), 0);
        assert!(std::path::Path::new(&temp.file()).exists());

        assert_eq!(fixture.open(Some(name.as_c_str())), 0);
        assert_eq!(fixture.ftl.block_map, saved_map);
        assert_eq!(fixture.ftl.log_of, saved_log_of);
        assert_eq!(fixture.ftl.next_age, saved_age);
        assert_eq!(fixture.ftl.log_blocks[slot].next_page, 2);
        assert_eq!(fixture.ftl.log_blocks[slot].page_map[0], 1);
        assert_eq!(read_page(&mut fixture, 0, 0), page(0xC2));
        assert_eq!(read_page(&mut fixture, 0, 1), page(0xB1));
        assert!(fixture
            .ftl
            .segments
            .iter()
            .all(|kind| *kind != SegmentKind::Bad));

        // The loaded stale log page must not override page 0, and the next
        // write merges the newest log page with the data block.
        fixture.write_at(PAGE, &page(0xD2)).unwrap();
        assert_eq!(read_page(&mut fixture, 0, 0), page(0xC2));
        assert_eq!(read_page(&mut fixture, 0, 1), page(0xD2));
        assert_eq!(fixture.close(), 0);
    }

    #[test]
    fn checkpoint_roundtrip_preserves_bad_segments_and_active_logs() {
        let temp = TempCheckpoint::new("badseg");
        let name = temp.cstring();
        let mut fixture = BlockFixture::with_config(TestConfig::new(4, 2).bad_segment(3));
        assert_eq!(fixture.open(Some(name.as_c_str())), 0);
        assert_eq!(fixture.ftl.logical_blocks(), 1);
        fixture.write_at(0, &page(0x11)).unwrap();
        fixture.write_at(PAGE, &page(0x22)).unwrap();
        assert_eq!(fixture.ftl.block_map[0], PADDR_EMPTY);
        let slot = fixture.ftl.log_of[0] as usize;
        assert_eq!(fixture.ftl.log_blocks[slot].next_page, 2);
        assert_eq!(fixture.close(), 0);

        assert_eq!(fixture.open(Some(name.as_c_str())), 0);
        assert_eq!(fixture.ftl.segments[3], SegmentKind::Bad);
        assert_eq!(fixture.ftl.logical_blocks(), 1);
        assert_eq!(fixture.ftl.log_blocks[slot].next_page, 2);
        assert_eq!(read_page(&mut fixture, 0, 0), page(0x11));
        assert_eq!(read_page(&mut fixture, 0, 1), page(0x22));
        assert_eq!(fixture.close(), 0);
    }

    #[test]
    fn checkpoint_roundtrip_preserves_quarantined_segments() {
        let temp = TempCheckpoint::new("quarantine");
        let name = temp.cstring();
        let mut fixture = BlockFixture::new(4, 2);
        assert_eq!(fixture.open(Some(name.as_c_str())), 0);
        fixture.write_at(0, &page(0x31)).unwrap();
        fixture.write_at(PAGE, &page(0x42)).unwrap();
        let old_log = fixture.ftl.log_blocks[fixture.ftl.log_of[0] as usize].pbn;
        fixture.fail_erase_in(0);
        assert!(fixture.write_at(0, &page(0x53)).is_err());
        assert_eq!(
            fixture.ftl.segments[old_log as usize],
            SegmentKind::Quarantined
        );
        assert!(bits::get_bit(&fixture.ftl.quarantine, old_log as u64));
        assert_eq!(fixture.ftl.block_map[0], 1);
        assert_eq!(read_page(&mut fixture, 0, 0), page(0x31));
        assert_eq!(read_page(&mut fixture, 0, 1), page(0x42));
        assert_eq!(fixture.close(), 0);

        assert_eq!(fixture.open(Some(name.as_c_str())), 0);
        assert_eq!(
            fixture.ftl.segments[old_log as usize],
            SegmentKind::Quarantined
        );
        assert!(bits::get_bit(&fixture.ftl.quarantine, old_log as u64));
        assert!(!fixture.ftl.free_segments.contains(&old_log));
        assert_eq!(fixture.ftl.block_map[0], 1);
        assert_eq!(read_page(&mut fixture, 0, 0), page(0x31));
        assert_eq!(read_page(&mut fixture, 0, 1), page(0x42));
        assert_eq!(fixture.close(), 0);
    }

    #[test]
    fn malformed_checkpoints_are_rejected_and_start_empty() {
        let temp = TempCheckpoint::new("malformed");
        let name = temp.cstring();
        let file = temp.file();
        let mut fixture = BlockFixture::new(4, 2);
        assert_eq!(fixture.open(Some(name.as_c_str())), 0);
        fill_data_and_stale_log(&mut fixture);
        assert_eq!(fixture.close(), 0);
        let base = std::fs::read(&file).expect("valid checkpoint file");
        assert!(base.len() > CHECKPOINT_HEADER_BYTES);

        let block_map_offset = CHECKPOINT_HEADER_BYTES + 8;
        let slot_offset = block_map_offset + 2 * 4;
        let slot_owner = slot_offset + 4;
        let slot_next = slot_offset + 16;
        let slot_page_map = slot_offset + 20;

        let mut cases: Vec<(&str, Vec<u8>)> = Vec::new();
        let mut bytes = base.clone();
        bytes[0] ^= 0xff;
        cases.push(("foreign magic", bytes));

        let mut bytes = base.clone();
        bytes[4] ^= 1;
        cases.push(("wrong version", bytes));

        let mut bytes = base.clone();
        bytes[8] ^= 1;
        cases.push(("wrong geometry", bytes));

        let mut bytes = base.clone();
        bytes.pop();
        cases.push(("truncated body", bytes));

        let mut bytes = base.clone();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        cases.push(("checksum mismatch", bytes));

        let mut bytes = base.clone();
        put_u32(&mut bytes, block_map_offset, 99);
        rewrite_crc(&mut bytes);
        cases.push(("out-of-range block map pbn", bytes));

        let mut bytes = base.clone();
        put_u32(&mut bytes, block_map_offset + 4, 1);
        rewrite_crc(&mut bytes);
        cases.push(("duplicate block map pbn", bytes));

        let mut bytes = base.clone();
        put_u32(&mut bytes, slot_offset, 1);
        rewrite_crc(&mut bytes);
        cases.push(("log segment reused as data", bytes));

        let mut bytes = base.clone();
        put_u32(&mut bytes, slot_owner, 99);
        rewrite_crc(&mut bytes);
        cases.push(("log owner outside capacity", bytes));

        let mut bytes = base.clone();
        put_u32(&mut bytes, slot_next, 3);
        rewrite_crc(&mut bytes);
        cases.push(("log next_page outside segment", bytes));

        let mut bytes = base.clone();
        put_u32(&mut bytes, slot_page_map, 2);
        rewrite_crc(&mut bytes);
        cases.push(("log page entry at next_page", bytes));

        let mut bytes = base.clone();
        bytes[CHECKPOINT_HEADER_BYTES] |= 1 << 1;
        rewrite_crc(&mut bytes);
        cases.push(("quarantined data segment", bytes));

        cases.into_iter().for_each(|(case, bytes)| {
            std::fs::write(&file, bytes).expect("write malformed checkpoint");
            assert_eq!(fixture.open(Some(name.as_c_str())), 0, "{case}");
            assert_empty_mapping(&mut fixture);
            assert_eq!(fixture.close(), 0, "{case}");
        });

        // A checkpoint with a short header is also ignored.
        std::fs::write(&file, &base[..8]).unwrap();
        assert_eq!(fixture.open(Some(name.as_c_str())), 0);
        assert_empty_mapping(&mut fixture);
        assert_eq!(fixture.close(), 0);
    }

    #[test]
    fn null_empty_and_invalid_utf8_names_disable_checkpointing() {
        let names: [Option<CString>; 3] = [
            None,
            Some(CString::new("").unwrap()),
            Some(CString::new(vec![0x80]).unwrap()),
        ];
        names.into_iter().for_each(|name| {
            let mut fixture = BlockFixture::new(4, 2);
            let name_ref = name.as_deref();
            assert_eq!(fixture.open(name_ref), 0);
            assert!(fixture.ftl.checkpoint.is_none());
            fixture.write_at(0, &page(0x5a)).unwrap();
            assert_eq!(read_page(&mut fixture, 0, 0), page(0x5a));
            assert_eq!(fixture.close(), 0);
            assert_eq!(fixture.open(name_ref), 0);
            assert_empty_mapping(&mut fixture);
            assert_eq!(fixture.close(), 0);
        });
    }

    #[test]
    fn unwritable_checkpoint_path_does_not_fail_open_or_close() {
        let temp = TempCheckpoint::new("unwritable");
        let name = format!("{}/missing-directory/device", temp.0);
        let c_name = CString::new(name).expect("name has no NUL");
        let mut fixture = BlockFixture::new(4, 2);
        assert_eq!(fixture.open(Some(c_name.as_c_str())), 0);
        assert!(fixture.ftl.checkpoint.is_some());
        fixture.write_at(0, &page(0x6b)).unwrap();
        assert_eq!(read_page(&mut fixture, 0, 0), page(0x6b));
        assert_eq!(fixture.close(), 0);
        assert_eq!(fixture.open(Some(c_name.as_c_str())), 0);
        assert_empty_mapping(&mut fixture);
        assert_eq!(fixture.close(), 0);
    }
}
