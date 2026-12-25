//! Clean-close checkpoint for the block FTL.
//!
//! The checkpoint is a compact snapshot of the block map, log slots and
//! quarantine bits. It is not a write-ahead log: `close` writes it and `open`
//! loads it, so it only covers a clean shutdown. Power-loss recovery and
//! journaling are tracked as follow-up work in issue #177.

use ::core::ffi::{c_char, c_void};
use ::core::mem::size_of;
use std::collections::{HashSet, VecDeque};
use std::ffi::CStr;
use std::io;
use std::io::{Read, Write};

use crate::bits;
use crate::crc32;
use crate::device::PADDR_EMPTY;
use crate::ftl::block::{map, BlockFtl, LogSlot, SegmentKind};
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
    if name.is_empty() {
        return None;
    }
    Some(format!("{name}.bftl.ckpt").into_boxed_str())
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

fn expected_body_bytes(
    nr_segments: usize,
    logical_blocks: usize,
    log_slots: usize,
    pages_per_segment: usize,
) -> Option<usize> {
    let quarantine_bytes = nr_segments.div_ceil(64).checked_mul(size_of::<u64>())?;
    let block_map_bytes = logical_blocks.checked_mul(size_of::<u32>())?;
    let page_map_bytes = pages_per_segment.checked_mul(size_of::<u32>())?;
    let slot_bytes = page_map_bytes.checked_add(SLOT_FIXED_BYTES)?;
    let log_bytes = log_slots.checked_mul(slot_bytes)?;
    quarantine_bytes
        .checked_add(block_map_bytes)?
        .checked_add(log_bytes)
}

fn allocation_error() -> io::Error {
    io::Error::from_raw_os_error(libc::ENOMEM)
}

fn try_zeroed(body_len: usize) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    body.try_reserve_exact(body_len)
        .map_err(|_| allocation_error())?;
    body.resize(body_len, 0);
    Ok(body)
}

fn try_vec<T: Clone>(len: usize, value: T) -> io::Result<Vec<T>> {
    let mut vector = Vec::new();
    vector
        .try_reserve_exact(len)
        .map_err(|_| allocation_error())?;
    vector.resize(len, value);
    Ok(vector)
}

fn read_u32(body: &[u8], position: &mut usize) -> Option<u32> {
    let end = position.checked_add(size_of::<u32>())?;
    let bytes = body.get(*position..end)?;
    *position = end;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

fn read_u64(body: &[u8], position: &mut usize) -> Option<u64> {
    let end = position.checked_add(size_of::<u64>())?;
    let bytes = body.get(*position..end)?;
    *position = end;
    Some(u64::from_le_bytes(bytes.try_into().ok()?))
}

fn rejected(path: &str, reason: &str) -> io::Result<bool> {
    pr_warn!("checkpoint {} is rejected ({})", path, reason);
    Ok(false)
}

/// Save the clean-close checkpoint to `path`.
pub(crate) fn save(ftl: &BlockFtl, path: &str) -> io::Result<()> {
    let nr_segments = ftl.segments.len();
    let logical_blocks = ftl.logical_blocks;
    let log_slots = ftl.log_slots;
    let pages_per_segment = ftl.pages_per_segment();
    let page_size = ftl.page_size();
    if ftl.block_map.len() != logical_blocks
        || ftl.log_blocks.len() != log_slots
        || ftl.quarantine.len() < nr_segments.div_ceil(64)
    {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let body_len = expected_body_bytes(nr_segments, logical_blocks, log_slots, pages_per_segment)
        .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
    let mut body = Vec::new();
    body.try_reserve_exact(body_len)
        .map_err(|_| allocation_error())?;

    for word in ftl.quarantine.iter().take(nr_segments.div_ceil(64)) {
        body.extend_from_slice(&word.to_le_bytes());
    }
    for entry in &ftl.block_map {
        body.extend_from_slice(&entry.to_le_bytes());
    }
    for slot in &ftl.log_blocks {
        if slot.page_map.len() != pages_per_segment {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        body.extend_from_slice(&slot.pbn.to_le_bytes());
        body.extend_from_slice(&slot.owner.to_le_bytes());
        body.extend_from_slice(&slot.age.to_le_bytes());
        body.extend_from_slice(&slot.next_page.to_le_bytes());
        for entry in &slot.page_map {
            body.extend_from_slice(&entry.to_le_bytes());
        }
    }
    debug_assert_eq!(body.len(), body_len);

    let mut header = [0u8; CHECKPOINT_HEADER_BYTES];
    header[0..4].copy_from_slice(&CHECKPOINT_MAGIC.to_le_bytes());
    header[4..8].copy_from_slice(&CHECKPOINT_VERSION.to_le_bytes());
    header[8..16].copy_from_slice(&(nr_segments as u64).to_le_bytes());
    header[16..24].copy_from_slice(&(pages_per_segment as u64).to_le_bytes());
    header[24..32].copy_from_slice(&(page_size as u64).to_le_bytes());
    header[32..40].copy_from_slice(&(logical_blocks as u64).to_le_bytes());
    header[40..48].copy_from_slice(&(log_slots as u64).to_le_bytes());
    let crc = checkpoint_crc(&header[..CHECKPOINT_CRC_OFFSET], &body);
    header[CHECKPOINT_CRC_OFFSET..CHECKPOINT_HEADER_BYTES].copy_from_slice(&crc.to_le_bytes());

    let temporary = format!("{path}.tmp");
    let result = (|| -> io::Result<()> {
        let mut file = std::fs::File::create(&temporary)?;
        file.write_all(&header)?;
        file.write_all(&body)?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// Load the checkpoint at `path` into `ftl`.
///
/// Returns `Ok(false)` for a missing or invalid file, leaving the empty mapping
/// state in place. The geometry sizes every allocation, so a malformed file
/// cannot enlarge a buffer here.
pub(crate) fn load(ftl: &mut BlockFtl, path: &str) -> io::Result<bool> {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };

    let mut header = [0u8; CHECKPOINT_HEADER_BYTES];
    match file.read_exact(&mut header) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
            return rejected(path, "shorter than its header");
        }
        Err(err) => return Err(err),
    }
    let word = |offset: usize| u32::from_le_bytes(header[offset..offset + 4].try_into().unwrap());
    let long = |offset: usize| u64::from_le_bytes(header[offset..offset + 8].try_into().unwrap());

    if word(0) != CHECKPOINT_MAGIC {
        return rejected(path, "foreign magic");
    }
    if word(4) != CHECKPOINT_VERSION {
        return rejected(path, "unsupported version");
    }

    let nr_segments = ftl.segments.len();
    let pages_per_segment = ftl.pages_per_segment();
    let page_size = ftl.page_size();
    let logical_blocks = ftl.logical_blocks;
    let log_slots = ftl.log_slots;
    if long(8) != nr_segments as u64
        || long(16) != pages_per_segment as u64
        || long(24) != page_size as u64
        || long(32) != logical_blocks as u64
        || long(40) != log_slots as u64
    {
        return rejected(path, "geometry mismatch");
    }
    let stored_crc = word(CHECKPOINT_CRC_OFFSET);

    let Some(body_len) =
        expected_body_bytes(nr_segments, logical_blocks, log_slots, pages_per_segment)
    else {
        return rejected(path, "body size overflows");
    };
    let Ok(expected_len) = u64::try_from(body_len) else {
        return rejected(path, "body size overflows");
    };
    let Some(expected_file_len) = expected_len.checked_add(CHECKPOINT_HEADER_BYTES as u64) else {
        return rejected(path, "file size overflows");
    };
    if file.metadata()?.len() != expected_file_len {
        return rejected(path, "wrong file size");
    }

    let mut body = try_zeroed(body_len)?;
    if let Err(err) = file.read_exact(&mut body) {
        return rejected(path, &format!("unreadable body: {err}"));
    }
    if checkpoint_crc(&header[..CHECKPOINT_CRC_OFFSET], &body) != stored_crc {
        return rejected(path, "checksum mismatch");
    }

    let mut position = 0usize;
    let qwords = nr_segments.div_ceil(64);
    let mut quarantine = try_vec(qwords, 0u64)?;
    for word in &mut quarantine {
        let Some(value) = read_u64(&body, &mut position) else {
            return rejected(path, "truncated quarantine bitmap");
        };
        *word = value;
    }
    for segment in nr_segments..qwords * 64 {
        if bits::get_bit(&quarantine, segment as u64) {
            return rejected(path, "quarantine bit outside the device");
        }
    }

    let mut segments = try_vec(nr_segments, SegmentKind::Free)?;
    for (segment, kind) in segments.iter_mut().enumerate() {
        if map::device_segment_is_bad(ftl.dev(), segment as u32) {
            *kind = SegmentKind::Bad;
        } else if bits::get_bit(&quarantine, segment as u64) {
            *kind = SegmentKind::Quarantined;
        }
    }

    let mut block_map = Vec::new();
    block_map
        .try_reserve_exact(logical_blocks)
        .map_err(|_| allocation_error())?;
    for _ in 0..logical_blocks {
        let Some(entry) = read_u32(&body, &mut position) else {
            return rejected(path, "truncated block map");
        };
        if entry != PADDR_EMPTY {
            let Some(kind) = segments.get_mut(entry as usize) else {
                return rejected(path, "block map entry outside the device");
            };
            if *kind != SegmentKind::Free {
                return rejected(path, "block map entry reuses or quarantines a segment");
            }
            *kind = SegmentKind::Data;
        }
        block_map.push(entry);
    }

    let mut log_of = try_vec(logical_blocks, PADDR_EMPTY)?;
    let mut log_blocks = Vec::new();
    log_blocks
        .try_reserve_exact(log_slots)
        .map_err(|_| allocation_error())?;
    let mut any_active = false;
    let mut max_age = 0u64;

    for slot_index in 0..log_slots {
        let Some(pbn) = read_u32(&body, &mut position) else {
            return rejected(path, "truncated log slot");
        };
        let Some(owner) = read_u32(&body, &mut position) else {
            return rejected(path, "truncated log slot");
        };
        let Some(age) = read_u64(&body, &mut position) else {
            return rejected(path, "truncated log slot");
        };
        let Some(next_page) = read_u32(&body, &mut position) else {
            return rejected(path, "truncated log slot");
        };
        if next_page as usize > pages_per_segment {
            return rejected(path, "log slot next page is outside the segment");
        }

        let active = owner != PADDR_EMPTY;
        let mut page_map = Vec::new();
        page_map
            .try_reserve_exact(pages_per_segment)
            .map_err(|_| allocation_error())?;
        let mut seen_pages = HashSet::new();
        let mut has_page = false;
        for _ in 0..pages_per_segment {
            let Some(entry) = read_u32(&body, &mut position) else {
                return rejected(path, "truncated log page map");
            };
            if entry != PADDR_EMPTY {
                has_page = true;
                if !active {
                    return rejected(path, "inactive log slot has a page entry");
                }
                if entry >= next_page {
                    return rejected(path, "log page entry is at or past next_page");
                }
                if !seen_pages.insert(entry) {
                    return rejected(path, "two log page offsets share one physical page");
                }
            }
            page_map.push(entry);
        }

        if active {
            if owner as usize >= logical_blocks {
                return rejected(path, "log owner outside logical capacity");
            }
            if pbn == PADDR_EMPTY {
                return rejected(path, "active log slot has no physical segment");
            }
            let Some(kind) = segments.get_mut(pbn as usize) else {
                return rejected(path, "log segment outside the device");
            };
            if *kind != SegmentKind::Free {
                return rejected(path, "log segment is bad, quarantined, or reused");
            }
            if log_of[owner as usize] != PADDR_EMPTY {
                return rejected(path, "two log slots share one owner");
            }
            *kind = SegmentKind::Log;
            log_of[owner as usize] = slot_index as u32;
            any_active = true;
            max_age = max_age.max(age);
        } else if pbn != PADDR_EMPTY || next_page != 0 || has_page {
            return rejected(path, "inactive log slot has active state");
        }

        log_blocks.push(LogSlot {
            pbn,
            owner,
            age,
            next_page,
            page_map,
        });
    }

    if position != body.len() {
        return rejected(path, "trailing bytes");
    }

    let mut free_segments = VecDeque::new();
    free_segments
        .try_reserve(nr_segments)
        .map_err(|_| allocation_error())?;
    for (segment, kind) in segments.iter().enumerate() {
        if *kind == SegmentKind::Free {
            free_segments.push_back(segment as u32);
        }
    }

    ftl.block_map = block_map;
    ftl.log_of = log_of;
    ftl.log_blocks = log_blocks;
    ftl.segments = segments;
    ftl.free_segments = free_segments;
    ftl.quarantine = quarantine;
    ftl.next_age = if any_active {
        max_age.saturating_add(1)
    } else {
        0
    };
    pr_debug!("loaded block checkpoint {} ({} bytes)", path, body_len);

    Ok(true)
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

        for (case, bytes) in cases {
            std::fs::write(&file, bytes).expect("write malformed checkpoint");
            assert_eq!(fixture.open(Some(name.as_c_str())), 0, "{case}");
            assert_empty_mapping(&mut fixture);
            assert_eq!(fixture.close(), 0, "{case}");
        }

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
        for name in names {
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
        }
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
