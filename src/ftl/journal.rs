//! Shared on-device journal and checkpoint core.
//!
//! The last reserved device segments hold two alternating checkpoint slots and
//! one append-only journal segment. A checkpoint slot takes as many segments as
//! its geometry needs for the mapping body, which is one for ramdisk and file,
//! two for bluedbm and three for raspberry. Each journal record
//! occupies one page and carries a magic, format version, sequence number,
//! kind, payload length and CRC32. Each checkpoint is a header page followed by
//! body pages, with its generation, end sequence and CRC in the header.
//!
//! [`recover`] loads the newest valid checkpoint, replays the journal records
//! after it, discards an incomplete or corrupt tail, resolves an interrupted
//! erase and validates the rebuilt mapping before [`crate::ftl::page_core`]
//! returns from open. [`append`] writes one record with a device flush after
//! it. [`compact`] writes a new checkpoint to the inactive slot, flushes it,
//! then erases and resets the journal.

use core::ffi::c_void;
use core::sync::atomic::Ordering;
use std::collections::HashSet;
use std::io;

use crate::bits;
use crate::crc32;
use crate::device::{device_address, Request, PADDR_EMPTY};
use crate::ftl::page_core;
use crate::ftl::PageFtl;

/// Minimum reserved segments for a geometry whose checkpoint fits one segment.
#[cfg(test)]
pub(crate) const RESERVED_SEGMENTS: usize = 3;

const CRC32_INIT: u32 = 0xFFFF_FFFF;
const RECORD_MAGIC: u32 = 0x5046_4a31;
const RECORD_VERSION: u32 = 1;
const RECORD_HEADER_BYTES: usize = 28;

const KIND_RESERVE: u32 = 1;
const KIND_COMMIT: u32 = 2;
const KIND_ERASE_BEGIN: u32 = 3;
const KIND_ERASE_DONE: u32 = 4;

const CHECKPOINT_MAGIC: u32 = 0x5046_434b;
const CHECKPOINT_VERSION: u32 = 1;
const CHECKPOINT_HEADER_BYTES: usize = 72;

/// Persistent journal cursor and checkpoint slot state.
pub(crate) struct JournalState {
    /// Starting segment of each alternating checkpoint slot.
    pub(crate) checkpoint_slots: [usize; 2],
    /// Segments backing each checkpoint slot.
    pub(crate) slot_segments: usize,
    pub(crate) journal_segment: usize,
    pub(crate) active_slot: Option<usize>,
    pub(crate) generation: u64,
    pub(crate) last_seq: u64,
    pub(crate) next_page: usize,
    /// Records exist that the active checkpoint does not cover.
    pub(crate) dirty: bool,
    /// A journal or checkpoint write failed, so no further mutation may use
    /// this in-memory state.
    pub(crate) broken: bool,
}

/// Parsed journal record borrowed from a page buffer.
struct RecordRef<'a> {
    seq: u64,
    kind: u32,
    payload: &'a [u8],
}

enum ParseRecordError {
    Blank,
    Invalid,
    UnsupportedVersion,
}

enum SlotCheck {
    Empty,
    Invalid(io::Error),
    Valid(Checkpoint),
}

struct Checkpoint {
    slot: usize,
    generation: u64,
    end_seq: u64,
    alloc_segnum: u64,
    trans_map: Vec<u32>,
    free_pages: Vec<u32>,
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

fn write_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn write_u64(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn blank(page: &[u8]) -> bool {
    page.iter().all(|&byte| byte == 0) || page.iter().all(|&byte| byte == 0xff)
}

fn page_address(segment: usize, page: usize) -> device_address {
    device_address::from_segment_page(segment as u16, page as u32)
}

fn read_page(pgftl: &PageFtl, segment: usize, page: usize, buf: &mut [u8]) -> io::Result<()> {
    let page_size = pgftl.dev().page_size();
    if buf.len() != page_size {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let mut request = Request::new()?;
    request.flag = crate::device::DeviceDirection::Read.into();
    request.paddr = page_address(segment, page);
    request.sector = request.paddr.lpn as usize * page_size;
    request.data_len = page_size;
    request.data = buf.as_mut_ptr().cast::<c_void>();
    request.end_rq = None;

    let dev = pgftl.dev;
    // SAFETY: `dev` is the live backing device and `request` is owned here.
    let ret = unsafe {
        let ops = (*dev).d_op;
        let Some(read) = (*ops).read else {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        };
        read(dev, request.as_ptr())
    };
    if ret == page_size as isize {
        Ok(())
    } else {
        let errno = if ret < 0 { (-ret) as i32 } else { libc::EIO };
        Err(io::Error::from_raw_os_error(errno))
    }
}

fn write_page(pgftl: &PageFtl, segment: usize, page: usize, data: &[u8]) -> io::Result<()> {
    let page_size = pgftl.dev().page_size();
    if data.len() != page_size {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let mut request = Request::new()?;
    request.flag = crate::device::DeviceDirection::Write.into();
    request.paddr = page_address(segment, page);
    request.sector = request.paddr.lpn as usize * page_size;
    request.data_len = page_size;
    request.data = data.as_ptr() as *mut c_void;
    request.end_rq = None;

    let dev = pgftl.dev;
    // SAFETY: `dev` is the live backing device, `request` is owned here and
    // `data` stays alive for the call.
    let ret = unsafe {
        let ops = (*dev).d_op;
        let Some(write) = (*ops).write else {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        };
        write(dev, request.as_ptr())
    };
    if ret == page_size as isize {
        Ok(())
    } else {
        let errno = if ret < 0 { (-ret) as i32 } else { libc::EIO };
        Err(io::Error::from_raw_os_error(errno))
    }
}

fn erase_segment(pgftl: &PageFtl, segment: usize) -> io::Result<()> {
    let mut request = Request::new()?;
    request.flag = crate::device::DeviceDirection::Erase.into();
    request.paddr = device_address::from_segment_page(segment as u16, 0);
    request.end_rq = None;

    let dev = pgftl.dev;
    // SAFETY: `dev` is the live backing device and `request` is owned here.
    let ret = unsafe {
        let ops = (*dev).d_op;
        let Some(erase) = (*ops).erase else {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        };
        erase(dev, request.as_ptr())
    };
    if ret == 0 {
        Ok(())
    } else {
        let errno = if ret < 0 { -ret } else { libc::EIO };
        Err(io::Error::from_raw_os_error(errno))
    }
}

/// Mark the attached journal unusable for further mutation.
pub(crate) fn mark_broken(pgftl: &mut PageFtl) {
    if let Some(journal) = pgftl.journal.as_mut() {
        journal.broken = true;
    }
}

/// Flush earlier device writes so the journal and data ordering holds.
///
/// # Errors
/// Returns the backend's flush error or `EIO` when the device is not open.
pub(crate) fn flush_device(pgftl: &PageFtl) -> io::Result<()> {
    let dev = pgftl.dev;
    // SAFETY: `dev` is the live backing device of an opened FTL.
    let ret = unsafe {
        let Some(ops) = (*dev).d_op.as_ref() else {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        };
        match ops.flush {
            Some(flush) => flush(dev),
            None => 0,
        }
    };
    if ret == 0 {
        Ok(())
    } else {
        let errno = if ret < 0 { -ret } else { libc::EIO };
        Err(io::Error::from_raw_os_error(errno))
    }
}

fn encode_record(seq: u64, kind: u32, payload: &[u8]) -> io::Result<Vec<u8>> {
    let length = RECORD_HEADER_BYTES
        .checked_add(payload.len())
        .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
    let mut record = vec![0u8; length];
    write_u32(&mut record, 0, RECORD_MAGIC);
    write_u32(&mut record, 4, RECORD_VERSION);
    write_u64(&mut record, 8, seq);
    write_u32(&mut record, 16, kind);
    write_u32(&mut record, 20, payload.len() as u32);
    record[RECORD_HEADER_BYTES..].copy_from_slice(payload);
    let crc = checksum_parts(&record[..24], &record[RECORD_HEADER_BYTES..]);
    write_u32(&mut record, 24, crc);
    Ok(record)
}

fn parse_record(page: &[u8]) -> Result<RecordRef<'_>, ParseRecordError> {
    if blank(page) {
        return Err(ParseRecordError::Blank);
    }
    if page.len() < RECORD_HEADER_BYTES {
        return Err(ParseRecordError::Invalid);
    }
    if read_u32(page, 0) != RECORD_MAGIC {
        return Err(ParseRecordError::Invalid);
    }
    if read_u32(page, 4) != RECORD_VERSION {
        return Err(ParseRecordError::UnsupportedVersion);
    }
    let length = read_u32(page, 20) as usize;
    let Some(payload_end) = RECORD_HEADER_BYTES.checked_add(length) else {
        return Err(ParseRecordError::Invalid);
    };
    if payload_end > page.len() {
        return Err(ParseRecordError::Invalid);
    }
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

fn corrupted() -> io::Error {
    io::Error::from_raw_os_error(libc::EIO)
}

fn invalid_format() -> io::Error {
    io::Error::from_raw_os_error(libc::EINVAL)
}

/// Re-read pages after a corrupt tail and reject a valid newer record behind
/// it. That separates an incomplete tail from corruption in the middle of the
/// journal.
fn check_no_record_after(
    pgftl: &PageFtl,
    segment: usize,
    start: usize,
    base_seq: u64,
) -> io::Result<()> {
    let page_size = pgftl.dev().page_size();
    let pages = pgftl.dev().pages_per_segment();
    let mut buf = vec![0u8; page_size];
    for page in start..pages {
        read_page(pgftl, segment, page, &mut buf)?;
        match parse_record(&buf) {
            Err(ParseRecordError::Blank) => return Ok(()),
            Err(ParseRecordError::UnsupportedVersion) => return Err(invalid_format()),
            Err(ParseRecordError::Invalid) => {}
            Ok(record) => {
                if record.seq > base_seq {
                    return Err(corrupted());
                }
            }
        }
    }
    Ok(())
}

fn read_checkpoint(
    pgftl: &PageFtl,
    slot: usize,
    slot_start: usize,
    slot_segments: usize,
) -> io::Result<SlotCheck> {
    let page_size = pgftl.dev().page_size();
    let pages = pgftl.dev().pages_per_segment();
    let mut header_page = vec![0u8; page_size];
    let Some((header_segment, header_index)) = slot_location(slot_start, slot_segments, pages, 0)
    else {
        return Ok(SlotCheck::Invalid(invalid_format()));
    };
    read_page(pgftl, header_segment, header_index, &mut header_page)?;
    if blank(&header_page) {
        return Ok(SlotCheck::Empty);
    }
    if read_u32(&header_page, 0) != CHECKPOINT_MAGIC {
        return Ok(SlotCheck::Invalid(corrupted()));
    }
    if read_u32(&header_page, 4) != CHECKPOINT_VERSION {
        return Ok(SlotCheck::Invalid(invalid_format()));
    }
    let generation = read_u64(&header_page, 8);
    let end_seq = read_u64(&header_page, 16);
    let alloc_segnum = read_u64(&header_page, 24);
    let nr_segments = read_u64(&header_page, 32);
    let user_segments = read_u64(&header_page, 40);
    let pages_per_segment = read_u64(&header_page, 48);
    let entry_count = read_u64(&header_page, 56);
    let body_len = read_u32(&header_page, 64) as usize;
    let stored_crc = read_u32(&header_page, 68);

    let user = pgftl.user_segments();
    let pages = pgftl.dev().pages_per_segment();
    let entries = pgftl.map_entries();
    if nr_segments != pgftl.dev().nr_segments() as u64
        || user_segments != user as u64
        || pages_per_segment != pages as u64
        || entry_count != entries as u64
    {
        return Ok(SlotCheck::Invalid(invalid_format()));
    }
    let expected_body = entries
        .checked_mul(4)
        .and_then(|value| value.checked_add(user * 4))
        .ok_or_else(corrupted)?;
    if body_len != expected_body || alloc_segnum >= user as u64 {
        return Ok(SlotCheck::Invalid(corrupted()));
    }
    let body_pages = body_len.div_ceil(page_size);
    if 1 + body_pages > slot_segments * pages {
        return Ok(SlotCheck::Invalid(corrupted()));
    }

    let mut body = Vec::with_capacity(body_len);
    let mut page = vec![0u8; page_size];
    for index in 0..body_pages {
        let Some((segment, page_index)) =
            slot_location(slot_start, slot_segments, pages, index + 1)
        else {
            return Ok(SlotCheck::Invalid(corrupted()));
        };
        read_page(pgftl, segment, page_index, &mut page)?;
        let take = (body_len - body.len()).min(page_size);
        body.extend_from_slice(&page[..take]);
    }
    if checksum_parts(&header_page[..68], &body) != stored_crc {
        return Ok(SlotCheck::Invalid(corrupted()));
    }

    let mut trans_map = vec![PADDR_EMPTY; entries];
    for (lpn, slot_value) in trans_map.iter_mut().enumerate() {
        *slot_value = read_u32(&body, lpn * 4);
    }
    let free_offset = entries * 4;
    let mut free_pages = Vec::with_capacity(user);
    for segnum in 0..user {
        let free = read_u32(&body, free_offset + segnum * 4);
        if free > pages as u32 {
            return Ok(SlotCheck::Invalid(corrupted()));
        }
        free_pages.push(free);
    }

    let mut claimed = HashSet::new();
    for &paddr in &trans_map {
        if paddr == PADDR_EMPTY {
            continue;
        }
        let address = device_address::from(paddr);
        let segnum = address.block() as usize;
        let pagenum = address.segment_page() as usize;
        if segnum >= user || pagenum >= pages {
            return Ok(SlotCheck::Invalid(corrupted()));
        }
        let used = pages - free_pages[segnum] as usize;
        if pagenum >= used || !claimed.insert(paddr) {
            return Ok(SlotCheck::Invalid(corrupted()));
        }
    }

    Ok(SlotCheck::Valid(Checkpoint {
        slot,
        generation,
        end_seq,
        alloc_segnum,
        trans_map,
        free_pages,
    }))
}

fn apply_record(
    record: &RecordRef<'_>,
    trans_map: &mut [u32],
    used: &mut [usize],
    alloc: &mut u64,
    pending: &mut [bool],
) -> io::Result<()> {
    let user = used.len();
    let pages = trans_map.len().saturating_sub(1) / user.max(1);
    match record.kind {
        KIND_RESERVE => {
            if record.payload.len() != 4 {
                return Err(corrupted());
            }
            let paddr = read_u32(record.payload, 0);
            if paddr == PADDR_EMPTY {
                return Err(corrupted());
            }
            let address = device_address::from(paddr);
            let segnum = address.block() as usize;
            let pagenum = address.segment_page() as usize;
            if segnum >= user || pagenum >= pages {
                return Err(corrupted());
            }
            if pagenum >= used[segnum] {
                if pagenum != used[segnum] {
                    return Err(corrupted());
                }
                used[segnum] += 1;
            }
            *alloc = segnum as u64;
        }
        KIND_COMMIT => {
            if record.payload.len() != 8 {
                return Err(corrupted());
            }
            let lpn = read_u32(record.payload, 0) as usize;
            let paddr = read_u32(record.payload, 4);
            if lpn >= trans_map.len() || paddr == PADDR_EMPTY {
                return Err(corrupted());
            }
            let address = device_address::from(paddr);
            let segnum = address.block() as usize;
            let pagenum = address.segment_page() as usize;
            if segnum >= user || pagenum >= used[segnum] {
                return Err(corrupted());
            }
            trans_map[lpn] = paddr;
        }
        KIND_ERASE_BEGIN => {
            if record.payload.len() != 4 {
                return Err(corrupted());
            }
            let segnum = read_u32(record.payload, 0) as usize;
            if segnum >= user {
                return Err(corrupted());
            }
            pending[segnum] = true;
        }
        KIND_ERASE_DONE => {
            if record.payload.len() != 4 {
                return Err(corrupted());
            }
            let segnum = read_u32(record.payload, 0) as usize;
            if segnum >= user {
                return Err(corrupted());
            }
            pending[segnum] = false;
            used[segnum] = 0;
        }
        _ => return Err(invalid_format()),
    }
    Ok(())
}

struct Layout {
    user_segments: usize,
    checkpoint_slots: [usize; 2],
    slot_segments: usize,
    journal_segment: usize,
}

fn slot_location(
    slot_start: usize,
    slot_segments: usize,
    pages_per_segment: usize,
    index: usize,
) -> Option<(usize, usize)> {
    let pages = slot_segments.checked_mul(pages_per_segment)?;
    if index >= pages {
        return None;
    }
    Some((
        slot_start + index / pages_per_segment,
        index % pages_per_segment,
    ))
}

fn checkpoint_pages(
    user_segments: usize,
    pages_per_segment: usize,
    page_size: usize,
) -> Option<usize> {
    let entries = user_segments
        .checked_mul(pages_per_segment)?
        .checked_add(1)?;
    let body_bytes = entries
        .checked_mul(4)?
        .checked_add(user_segments.checked_mul(4)?)?;
    Some(1 + body_bytes.div_ceil(page_size))
}

fn layout_fits(
    total_segments: usize,
    pages_per_segment: usize,
    page_size: usize,
    slot_segments: usize,
) -> Option<bool> {
    let reserved = slot_segments.checked_mul(2)?.checked_add(1)?;
    let Some(user_segments) = total_segments.checked_sub(reserved) else {
        return Some(false);
    };
    if user_segments == 0 {
        return Some(false);
    }
    let needed = checkpoint_pages(user_segments, pages_per_segment, page_size)?;
    Some(needed <= slot_segments.checked_mul(pages_per_segment)?)
}

fn layout_for(total_segments: usize, pages_per_segment: usize, page_size: usize) -> Option<Layout> {
    if total_segments < 4 || pages_per_segment == 0 || page_size == 0 {
        return None;
    }
    let mut high = (total_segments - 2) / 2;
    if !layout_fits(total_segments, pages_per_segment, page_size, high)? {
        return None;
    }
    let mut low = 1usize;
    while low < high {
        let mid = low + (high - low) / 2;
        if layout_fits(total_segments, pages_per_segment, page_size, mid)? {
            high = mid;
        } else {
            low = mid + 1;
        }
    }
    let slot_segments = low;
    let reserved = slot_segments.checked_mul(2)?.checked_add(1)?;
    let user_segments = total_segments.checked_sub(reserved)?;
    let checkpoint_slots = [user_segments, user_segments + slot_segments];
    Some(Layout {
        user_segments,
        checkpoint_slots,
        slot_segments,
        journal_segment: user_segments + slot_segments * 2,
    })
}

pub(crate) fn reserved_segments(
    total_segments: usize,
    pages_per_segment: usize,
    page_size: usize,
) -> Option<usize> {
    let layout = layout_for(total_segments, pages_per_segment, page_size)?;
    Some(total_segments - layout.user_segments)
}

/// Load the newest valid checkpoint, replay the journal and rebuild segment
/// metadata. Returns the journal state to attach to `pgftl`.
///
/// # Errors
/// `EINVAL` for unsupported format or geometry and `EIO` for a failed device
/// read or corrupt durable state. A fresh erased device opens empty.
pub(crate) fn recover(pgftl: &mut PageFtl) -> io::Result<JournalState> {
    let total_segments = pgftl.dev().nr_segments();
    let pages = pgftl.dev().pages_per_segment();
    let page_size = pgftl.dev().page_size();
    let layout = layout_for(total_segments, pages, page_size).ok_or_else(invalid_format)?;
    if layout.user_segments != pgftl.user_segments() {
        return Err(invalid_format());
    }
    let checkpoint_slots = layout.checkpoint_slots;
    let slot_segments = layout.slot_segments;
    let journal_segment = layout.journal_segment;
    let user = layout.user_segments;
    let entries = pgftl.map_entries();

    let mut valid_checkpoints: Vec<Checkpoint> = Vec::new();
    let mut invalid_slot: Option<io::Error> = None;
    for (slot, &slot_start) in checkpoint_slots.iter().enumerate() {
        match read_checkpoint(pgftl, slot, slot_start, slot_segments)? {
            SlotCheck::Empty => {}
            SlotCheck::Invalid(err) => {
                if invalid_slot.is_none() {
                    invalid_slot = Some(err);
                }
            }
            SlotCheck::Valid(checkpoint) => valid_checkpoints.push(checkpoint),
        }
    }
    let checkpoint = valid_checkpoints.into_iter().max_by(|left, right| {
        left.generation
            .cmp(&right.generation)
            .then_with(|| left.slot.cmp(&right.slot))
    });

    let mut trans_map = vec![PADDR_EMPTY; entries];
    let mut used = vec![0usize; user];
    let mut alloc = 0u64;
    let mut base_seq = 0u64;
    let mut generation = 0u64;
    let mut active_slot = None;
    let have_checkpoint = if let Some(checkpoint) = checkpoint {
        trans_map.copy_from_slice(&checkpoint.trans_map);
        for (segnum, used_slots) in used.iter_mut().enumerate() {
            *used_slots = pages - checkpoint.free_pages[segnum] as usize;
        }
        alloc = checkpoint.alloc_segnum;
        base_seq = checkpoint.end_seq;
        generation = checkpoint.generation;
        active_slot = Some(checkpoint.slot);
        true
    } else {
        false
    };

    let mut pending = vec![false; user];
    let mut expected = base_seq + 1;
    let mut last_valid: Option<usize> = None;
    let mut had_records = false;
    let mut blank_tail = false;
    let mut first_tail: Option<usize> = None;
    let mut journal_obsolete = false;
    let mut buf = vec![0u8; page_size];

    for page in 0..pages {
        read_page(pgftl, journal_segment, page, &mut buf)?;
        let record = match parse_record(&buf) {
            Err(ParseRecordError::Blank) => {
                blank_tail = true;
                first_tail = Some(page);
                break;
            }
            Err(ParseRecordError::UnsupportedVersion) => return Err(invalid_format()),
            Err(ParseRecordError::Invalid) => {
                first_tail = Some(page);
                break;
            }
            Ok(record) => record,
        };
        if record.seq <= base_seq && have_checkpoint {
            if !had_records {
                journal_obsolete = true;
                first_tail = Some(page);
                break;
            }
            first_tail = Some(page);
            break;
        }
        if record.seq != expected {
            if !have_checkpoint && !had_records && record.seq != 1 {
                return Err(corrupted());
            }
            first_tail = Some(page);
            break;
        }
        apply_record(&record, &mut trans_map, &mut used, &mut alloc, &mut pending)?;
        had_records = true;
        last_valid = Some(page);
        expected += 1;
    }

    if let Some(tail) = first_tail {
        if !blank_tail && !journal_obsolete {
            check_no_record_after(pgftl, journal_segment, tail + 1, base_seq)?;
        }
    }

    if !had_records && !have_checkpoint {
        if let Some(err) = invalid_slot {
            return Err(err);
        }
    }

    if pending.iter().any(|&value| value) {
        for (segnum, is_pending) in pending.iter().enumerate() {
            if !is_pending {
                continue;
            }
            let live = trans_map.iter().any(|&paddr| {
                paddr != PADDR_EMPTY && device_address::from(paddr).block() as usize == segnum
            });
            if live {
                return Err(corrupted());
            }
            erase_segment(pgftl, segnum)?;
            flush_device(pgftl)?;
            used[segnum] = 0;
        }
    }

    if alloc >= user as u64 {
        return Err(corrupted());
    }

    let mut claimed = HashSet::new();
    pgftl.trans_map = trans_map;
    for (segnum, &used_slots) in used.iter().enumerate() {
        page_core::segment_data_init(pgftl, segnum);
        let segment = &mut pgftl.segments[segnum];
        segment
            .nr_free_pages
            .store((pages - used_slots) as i32, Ordering::SeqCst);
        for page in 0..used_slots {
            bits::set_bit(&mut segment.use_bits, page as u64);
        }
    }
    for lpn in 0..pgftl.map_entries() {
        let paddr = pgftl.trans_map[lpn];
        if paddr == PADDR_EMPTY {
            continue;
        }
        let address = device_address::from(paddr);
        let segnum = address.block() as usize;
        let pagenum = address.segment_page() as usize;
        if segnum >= user || pagenum >= pages || pagenum >= used[segnum] {
            return Err(corrupted());
        }
        if !claimed.insert(paddr) {
            return Err(corrupted());
        }
        let segment = &mut pgftl.segments[segnum];
        segment.nr_valid_pages.fetch_add(1, Ordering::SeqCst);
        segment.lpn_list.push(lpn);
    }
    pgftl.alloc_segnum = alloc;
    pgftl.gc_list.clear();
    pgftl.gc_seg_bits.fill(0);
    let queued: Vec<usize> = pgftl.segments[..user]
        .iter()
        .enumerate()
        .filter_map(|(segnum, segment)| {
            let valid = segment.nr_valid_pages.load(Ordering::SeqCst);
            (segment.free_pages() == 0 && valid < pages as i32).then_some(segnum)
        })
        .collect();
    for segnum in queued {
        pgftl.gc_list.push(segnum);
        bits::set_bit(&mut pgftl.gc_seg_bits, segnum as u64);
    }

    let next_page = if let Some(last) = last_valid {
        let tail_is_programmed = match first_tail {
            None => false,
            Some(tail) => tail == last + 1 && !blank_tail,
        };
        (last + 1 + usize::from(tail_is_programmed)).min(pages)
    } else {
        0
    };

    // With no records above the checkpoint, the journal is either stale, a
    // torn tail or a partially interrupted erase. Erase it so no programmed
    // page can sit below the next append. A fresh device with no checkpoint
    // and an erased first page needs no erase.
    if !had_records
        && (have_checkpoint
            || first_tail.is_some_and(|tail| tail == 0 && !blank_tail)
            || journal_obsolete)
    {
        erase_segment(pgftl, journal_segment)?;
        flush_device(pgftl)?;
    }

    Ok(JournalState {
        checkpoint_slots,
        slot_segments,
        journal_segment,
        active_slot,
        generation,
        last_seq: if had_records { expected - 1 } else { base_seq },
        next_page,
        dirty: had_records,
        broken: false,
    })
}

fn encode_checkpoint_header(
    pgftl: &PageFtl,
    generation: u64,
    end_seq: u64,
    body: &[u8],
) -> Vec<u8> {
    let mut header = vec![0u8; CHECKPOINT_HEADER_BYTES];
    write_u32(&mut header, 0, CHECKPOINT_MAGIC);
    write_u32(&mut header, 4, CHECKPOINT_VERSION);
    write_u64(&mut header, 8, generation);
    write_u64(&mut header, 16, end_seq);
    write_u64(&mut header, 24, pgftl.alloc_segnum);
    write_u64(&mut header, 32, pgftl.dev().nr_segments() as u64);
    write_u64(&mut header, 40, pgftl.user_segments() as u64);
    write_u64(&mut header, 48, pgftl.dev().pages_per_segment() as u64);
    write_u64(&mut header, 56, pgftl.map_entries() as u64);
    write_u32(&mut header, 64, body.len() as u32);
    let crc = checksum_parts(&header[..68], body);
    write_u32(&mut header, 68, crc);
    header
}

fn write_checkpoint(
    pgftl: &PageFtl,
    slot_start: usize,
    slot_segments: usize,
    generation: u64,
    end_seq: u64,
) -> io::Result<()> {
    let page_size = pgftl.dev().page_size();
    let pages = pgftl.dev().pages_per_segment();
    let user = pgftl.user_segments();
    let entries = pgftl.map_entries();
    let mut body = Vec::with_capacity(entries * 4 + user * 4);
    for &entry in &pgftl.trans_map[..entries] {
        body.extend_from_slice(&entry.to_le_bytes());
    }
    for segment in &pgftl.segments[..user] {
        let free = segment.free_pages().clamp(0, pages as i32) as u32;
        body.extend_from_slice(&free.to_le_bytes());
    }
    let body_pages = body.len().div_ceil(page_size);
    if 1 + body_pages > slot_segments * pages {
        return Err(io::Error::from_raw_os_error(libc::ENOSPC));
    }
    let header = encode_checkpoint_header(pgftl, generation, end_seq, &body);

    for segment in slot_start..slot_start + slot_segments {
        erase_segment(pgftl, segment)?;
    }
    flush_device(pgftl)?;
    let mut page_buffer = vec![0u8; page_size];
    for (index, chunk) in body.chunks(page_size).enumerate() {
        page_buffer.fill(0);
        page_buffer[..chunk.len()].copy_from_slice(chunk);
        let Some((segment, page_index)) =
            slot_location(slot_start, slot_segments, pages, index + 1)
        else {
            return Err(io::Error::from_raw_os_error(libc::ENOSPC));
        };
        write_page(pgftl, segment, page_index, &page_buffer)?;
    }
    flush_device(pgftl)?;
    page_buffer.fill(0);
    page_buffer[..CHECKPOINT_HEADER_BYTES].copy_from_slice(&header);
    let Some((segment, page_index)) = slot_location(slot_start, slot_segments, pages, 0) else {
        return Err(io::Error::from_raw_os_error(libc::ENOSPC));
    };
    write_page(pgftl, segment, page_index, &page_buffer)?;
    flush_device(pgftl)?;
    Ok(())
}

/// Write a checkpoint covering the current in-memory state to the inactive
/// slot, then erase and reset the journal.
pub(crate) fn compact(pgftl: &mut PageFtl) -> io::Result<()> {
    let result = compact_inner(pgftl);
    if result.is_err() {
        if let Some(journal) = pgftl.journal.as_mut() {
            journal.broken = true;
        }
    }
    result
}

fn compact_inner(pgftl: &mut PageFtl) -> io::Result<()> {
    let pages = pgftl.dev().pages_per_segment();
    let (checkpoint_slots, slot_segments, journal_segment, active_slot, generation, last_seq) = {
        let journal = pgftl
            .journal
            .as_ref()
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
        if journal.broken {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        (
            journal.checkpoint_slots,
            journal.slot_segments,
            journal.journal_segment,
            journal.active_slot,
            journal.generation,
            journal.last_seq,
        )
    };
    let slot = match active_slot {
        Some(0) => 1,
        Some(1) => 0,
        _ => 0,
    };
    let slot_start = checkpoint_slots[slot];
    let next_generation = generation + 1;
    write_checkpoint(pgftl, slot_start, slot_segments, next_generation, last_seq)?;

    let journal = pgftl
        .journal
        .as_mut()
        .expect("journal state was checked before checkpoint");
    journal.active_slot = Some(slot);
    journal.generation = next_generation;

    match erase_segment(pgftl, journal_segment).and_then(|()| flush_device(pgftl)) {
        Ok(()) => {
            let journal = pgftl
                .journal
                .as_mut()
                .expect("journal state stays attached during compaction");
            journal.next_page = 0;
            journal.dirty = false;
            Ok(())
        }
        Err(err) => {
            let journal = pgftl
                .journal
                .as_mut()
                .expect("journal state stays attached during compaction");
            journal.next_page = pages;
            journal.dirty = false;
            Err(err)
        }
    }
}

fn append_inner(pgftl: &mut PageFtl, kind: u32, payload: &[u8]) -> io::Result<()> {
    let pages = pgftl.dev().pages_per_segment();
    let page_size = pgftl.dev().page_size();
    let needs_compact = {
        let journal = pgftl
            .journal
            .as_ref()
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
        if journal.broken {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        journal.next_page >= pages
    };
    if needs_compact {
        compact(pgftl)?;
    }
    let (journal_segment, page, seq) = {
        let journal = pgftl
            .journal
            .as_ref()
            .expect("journal state stays attached during append");
        (
            journal.journal_segment,
            journal.next_page,
            journal.last_seq + 1,
        )
    };
    let record = encode_record(seq, kind, payload)?;
    if record.len() > page_size {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let mut page_buffer = vec![0u8; page_size];
    page_buffer[..record.len()].copy_from_slice(&record);
    write_page(pgftl, journal_segment, page, &page_buffer)?;
    flush_device(pgftl)?;
    let journal = pgftl
        .journal
        .as_mut()
        .expect("journal state stays attached during append");
    journal.next_page = page + 1;
    journal.last_seq = seq;
    journal.dirty = true;
    Ok(())
}

/// Append one journal record and flush it. A failure marks the journal broken
/// so an in-memory state with an unknown durable tail is not used again.
pub(crate) fn append(pgftl: &mut PageFtl, kind: u32, payload: &[u8]) -> io::Result<()> {
    let result = append_inner(pgftl, kind, payload);
    if result.is_err() {
        if let Some(journal) = pgftl.journal.as_mut() {
            journal.broken = true;
        }
    }
    result
}

/// Append a reserve record before programming `paddr`.
///
/// # Errors
/// Returns a journal append or checkpoint error.
pub(crate) fn append_reserve(pgftl: &mut PageFtl, paddr: device_address) -> io::Result<()> {
    append(pgftl, KIND_RESERVE, &paddr.lpn.to_le_bytes())
}

/// Append a commit record that maps `lpn` to `paddr`.
///
/// # Errors
/// Returns `EINVAL` when the LPN does not fit `u32`, or a journal append
/// error.
pub(crate) fn append_commit(
    pgftl: &mut PageFtl,
    lpn: usize,
    paddr: device_address,
) -> io::Result<()> {
    let lpn = u32::try_from(lpn).map_err(|_| invalid_format())?;
    let mut payload = [0u8; 8];
    payload[..4].copy_from_slice(&lpn.to_le_bytes());
    payload[4..].copy_from_slice(&paddr.lpn.to_le_bytes());
    append(pgftl, KIND_COMMIT, &payload)
}

/// Append the record written before erasing `segnum`.
///
/// # Errors
/// Returns `EINVAL` when the segment does not fit `u32`, or a journal append
/// error.
pub(crate) fn append_erase_begin(pgftl: &mut PageFtl, segnum: usize) -> io::Result<()> {
    let segnum = u32::try_from(segnum).map_err(|_| invalid_format())?;
    append(pgftl, KIND_ERASE_BEGIN, &segnum.to_le_bytes())
}

/// Append the record written after erasing and resetting `segnum`.
///
/// # Errors
/// Returns `EINVAL` when the segment does not fit `u32`, or a journal append
/// error.
pub(crate) fn append_erase_done(pgftl: &mut PageFtl, segnum: usize) -> io::Result<()> {
    let segnum = u32::try_from(segnum).map_err(|_| invalid_format())?;
    append(pgftl, KIND_ERASE_DONE, &segnum.to_le_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::test_flash::{self, CrashMode, Fault, TestFlashState};
    use crate::device::{device, DeviceDirection, Request, DEVICE_PAGE_SIZE};
    use crate::ftl::page_gc;
    use crate::ftl::page_read;
    use crate::ftl::page_write;
    use core::ffi::{c_int, c_void};
    use std::sync::{Arc, Mutex};

    const NR_USER_SEGMENTS: usize = 12;
    const NR_SEGMENTS: usize = NR_USER_SEGMENTS + RESERVED_SEGMENTS;
    const PAGES_PER_SEGMENT: usize = 4;
    const FLAGS: c_int = libc::O_CREAT | libc::O_RDWR;

    struct Harness {
        dev: *mut device,
        pgftl: Box<PageFtl>,
    }

    impl Harness {
        fn try_open(state: Arc<Mutex<TestFlashState>>) -> Result<Self, c_int> {
            // SAFETY: `state` is the shared store and the device is freed below
            // on either path.
            let dev = unsafe { test_flash::test_device(state.clone()) };
            let mut pgftl = Box::new(PageFtl::new());
            pgftl.dev = dev;
            // SAFETY: `pgftl` is live and unmoved for the call.
            let ret = unsafe {
                page_core::open_without_collector(
                    core::ptr::addr_of_mut!(*pgftl),
                    core::ptr::null(),
                    FLAGS,
                )
            };
            if ret != 0 {
                // SAFETY: the failed open closed the device and no FTL uses it.
                unsafe { test_flash::free_test_device(dev) };
                return Err(ret);
            }
            Ok(Self { dev, pgftl })
        }

        fn open_expect(state: Arc<Mutex<TestFlashState>>) -> Self {
            Self::try_open(state).expect("page FTL open")
        }

        fn write_byte(&mut self, lpn: usize, byte: u8) -> io::Result<()> {
            let mut data = vec![byte; DEVICE_PAGE_SIZE];
            let mut request = Request::new()?;
            request.flag = DeviceDirection::Write.into();
            request.sector = lpn * DEVICE_PAGE_SIZE;
            request.data_len = data.len();
            request.data = data.as_mut_ptr().cast::<c_void>();
            request.end_rq = None;
            page_write::write_page(&mut self.pgftl, &mut request).map(|_| ())
        }

        fn read_page(&mut self, lpn: usize) -> Vec<u8> {
            let mut data = vec![0u8; DEVICE_PAGE_SIZE];
            let mut request = Request::new().expect("allocate a read request");
            request.flag = DeviceDirection::Read.into();
            request.sector = lpn * DEVICE_PAGE_SIZE;
            request.data_len = data.len();
            request.data = data.as_mut_ptr().cast::<c_void>();
            request.end_rq = None;
            page_read::read_page(&mut self.pgftl, &mut request).expect("read page");
            data
        }

        fn do_gc(&mut self) -> io::Result<()> {
            page_gc::do_gc(&mut self.pgftl)
        }

        fn close(self) {
            let Self { dev, mut pgftl } = self;
            // SAFETY: the FTL is live and unused after this call.
            let ret = unsafe { page_core::close(core::ptr::addr_of_mut!(*pgftl)) };
            assert_eq!(ret, 0);
            // SAFETY: the FTL gave up the device and it stays alive here.
            unsafe { test_flash::free_test_device(dev) };
        }

        fn abandon(self) {
            let Self { dev, pgftl } = self;
            drop(pgftl);
            // SAFETY: no FTL uses the device after the drop.
            unsafe { test_flash::free_test_device(dev) };
        }
    }

    fn fresh_state() -> Arc<Mutex<TestFlashState>> {
        Arc::new(Mutex::new(TestFlashState::new(
            NR_SEGMENTS,
            PAGES_PER_SEGMENT,
        )))
    }

    fn clone_state(state: &Arc<Mutex<TestFlashState>>) -> Arc<Mutex<TestFlashState>> {
        let inner = state.lock().expect("state lock").clone();
        Arc::new(Mutex::new(inner))
    }

    fn restore_power(state: &Arc<Mutex<TestFlashState>>) {
        let mut inner = state.lock().expect("state lock");
        inner.clear_fault();
        inner.ops = 0;
        inner.reads = 0;
        inner.read_fail_at = None;
    }

    struct Outcome {
        acked: Vec<Option<u8>>,
        inflight: Option<(usize, Option<u8>, u8)>,
        completed: bool,
    }

    fn run_scenario(state: Arc<Mutex<TestFlashState>>) -> Outcome {
        let mut h = Harness::open_expect(state);
        let mut acked: Vec<Option<u8>> = vec![None; 16];
        let writes = [(0usize, 0x10u8), (1, 0x11), (2, 0x12), (3, 0x13), (0, 0x20)];
        for (lpn, value) in writes {
            match h.write_byte(lpn, value) {
                Ok(()) => acked[lpn] = Some(value),
                Err(_) => {
                    let old = acked[lpn];
                    h.abandon();
                    return Outcome {
                        acked,
                        inflight: Some((lpn, old, value)),
                        completed: false,
                    };
                }
            }
        }
        if h.do_gc().is_err() {
            h.abandon();
            return Outcome {
                acked,
                inflight: None,
                completed: false,
            };
        }
        match h.write_byte(4, 0x30) {
            Ok(()) => acked[4] = Some(0x30),
            Err(_) => {
                h.abandon();
                return Outcome {
                    acked,
                    inflight: Some((4, None, 0x30)),
                    completed: false,
                };
            }
        }
        h.close();
        Outcome {
            acked,
            inflight: None,
            completed: true,
        }
    }

    fn verify_page(h: &mut Harness, lpn: usize, byte: u8) {
        let page = h.read_page(lpn);
        assert!(
            page.iter().all(|&value| value == byte),
            "lpn {lpn} expected byte {byte:#x}"
        );
    }

    fn verify_acked(h: &mut Harness, acked: &[Option<u8>], skip: Option<usize>) {
        for (lpn, value) in acked.iter().enumerate() {
            if Some(lpn) == skip {
                continue;
            }
            if let Some(byte) = value {
                verify_page(h, lpn, *byte);
            }
        }
    }

    #[test]
    fn layout_grows_slots_for_wide_geometries() {
        for (label, total, pages, page_size, expected) in [
            ("ramdisk", 64, 2048, 8192, 3),
            ("bluedbm", 4096, 8192, 8192, 5),
            ("raspberry", 1024, 64, 2048, 7),
        ] {
            let reserved = reserved_segments(total, pages, page_size)
                .unwrap_or_else(|| panic!("{label} layout"));
            assert_eq!(reserved, expected, "{label} reserved segments");
            let layout = layout_for(total, pages, page_size).expect("layout");
            let needed = checkpoint_pages(layout.user_segments, pages, page_size).expect("pages");
            assert!(
                needed <= layout.slot_segments * pages,
                "{label} checkpoint fits its slots"
            );
        }
    }

    #[test]
    fn clean_reopen_and_journal_recovery_preserve_pages() {
        let state = fresh_state();
        let mut h = Harness::open_expect(state.clone());
        assert_eq!(h.pgftl.user_segments(), NR_USER_SEGMENTS);
        assert_eq!(
            h.pgftl.map_entries(),
            NR_USER_SEGMENTS * PAGES_PER_SEGMENT + 1
        );
        assert_eq!(h.pgftl.free_pages(), NR_USER_SEGMENTS * PAGES_PER_SEGMENT);
        for lpn in 0..4 {
            h.write_byte(lpn, 0x40 + lpn as u8).unwrap();
        }
        // Abandon without close: the next open replays the journal alone.
        h.abandon();

        let mut h = Harness::open_expect(state.clone());
        for lpn in 0..4 {
            verify_page(&mut h, lpn, 0x40 + lpn as u8);
        }
        h.close();

        let mut h = Harness::open_expect(state.clone());
        for lpn in 0..4 {
            verify_page(&mut h, lpn, 0x40 + lpn as u8);
        }
        h.close();
        assert_eq!(state.lock().unwrap().double_programs, 0);
    }

    #[test]
    fn crash_matrix_preserves_acknowledged_pages() {
        let baseline = fresh_state();
        let outcome = run_scenario(baseline.clone());
        assert!(outcome.completed);
        let total_ops = baseline.lock().unwrap().ops;
        assert!(total_ops > 20, "the scenario needs a real crash matrix");

        for mode in [CrashMode::Dropped, CrashMode::Partial] {
            for crash_at in 1..=total_ops {
                let state = fresh_state();
                state.lock().unwrap().fault = Some(Fault { crash_at, mode });
                let outcome = run_scenario(state.clone());
                restore_power(&state);

                let inflight_lpn = outcome.inflight.map(|(lpn, _, _)| lpn);
                let mut h = Harness::open_expect(state.clone());
                verify_acked(&mut h, &outcome.acked, inflight_lpn);
                if let Some((lpn, old, new)) = outcome.inflight {
                    let page = h.read_page(lpn);
                    let old_ok = match old {
                        Some(byte) => page.iter().all(|&value| value == byte),
                        None => page.iter().all(|&value| value == 0),
                    };
                    let new_ok = page.iter().all(|&value| value == new);
                    assert!(
                        old_ok || new_ok,
                        "crash_at {crash_at} mode {mode:?} tore in-flight lpn {lpn}"
                    );
                }

                h.write_byte(10, 0x77).expect("post-recovery write");
                verify_page(&mut h, 10, 0x77);
                h.close();

                let mut h = Harness::open_expect(state.clone());
                verify_acked(&mut h, &outcome.acked, inflight_lpn);
                if let Some((lpn, old, new)) = outcome.inflight {
                    let page = h.read_page(lpn);
                    let old_ok = match old {
                        Some(byte) => page.iter().all(|&value| value == byte),
                        None => page.iter().all(|&value| value == 0),
                    };
                    let new_ok = page.iter().all(|&value| value == new);
                    assert!(
                        old_ok || new_ok,
                        "crash_at {crash_at} second reopen tore lpn {lpn}"
                    );
                }
                verify_page(&mut h, 10, 0x77);
                h.close();
                assert_eq!(
                    state.lock().unwrap().double_programs,
                    0,
                    "crash_at {crash_at} mode {mode:?}"
                );
            }
        }
    }

    #[test]
    fn corrupt_durable_state_fails_open_instead_of_opening_empty() {
        let clean = fresh_state();
        {
            let mut h = Harness::open_expect(clean.clone());
            h.write_byte(0, 0x5a).unwrap();
            h.close();
        }

        let corrupted = clone_state(&clean);
        corrupted.lock().unwrap().page_mut(NR_USER_SEGMENTS, 0)[8] ^= 0xff;
        assert_eq!(
            Harness::try_open(corrupted).err(),
            Some(-libc::EIO),
            "header corruption"
        );

        let corrupted = clone_state(&clean);
        corrupted.lock().unwrap().page_mut(NR_USER_SEGMENTS, 1)[0] ^= 0xff;
        assert_eq!(
            Harness::try_open(corrupted).err(),
            Some(-libc::EIO),
            "body corruption"
        );

        let unsupported = clone_state(&clean);
        unsupported.lock().unwrap().page_mut(NR_USER_SEGMENTS, 0)[4..8]
            .copy_from_slice(&2u32.to_le_bytes());
        assert_eq!(
            Harness::try_open(unsupported).err(),
            Some(-libc::EINVAL),
            "unsupported checkpoint version"
        );

        let unreadable = clone_state(&clean);
        {
            let mut inner = unreadable.lock().unwrap();
            inner.reads = 0;
            inner.read_fail_at = Some(1);
        }
        assert_eq!(Harness::try_open(unreadable).err(), Some(-libc::EIO));

        let unreadable_journal = fresh_state();
        unreadable_journal.lock().unwrap().read_fail_at = Some(3);
        assert_eq!(
            Harness::try_open(unreadable_journal).err(),
            Some(-libc::EIO)
        );
    }

    #[test]
    fn torn_journal_tail_is_discarded_and_mid_journal_corruption_errors() {
        let tail = fresh_state();
        {
            let mut h = Harness::open_expect(tail.clone());
            h.write_byte(0, 0x31).unwrap();
            h.abandon();
        }
        // Journal segment is the last reserved segment. Page 0 is the reserve
        // and page 1 the commit, so corrupt only the tail commit.
        tail.lock().unwrap().page_mut(NR_SEGMENTS - 1, 1)[8] ^= 0xff;
        let mut h = Harness::open_expect(tail.clone());
        verify_page(&mut h, 0, 0x00);
        h.write_byte(1, 0x32).unwrap();
        verify_page(&mut h, 1, 0x32);
        h.close();
        assert_eq!(tail.lock().unwrap().double_programs, 0);

        let middle = fresh_state();
        {
            let mut h = Harness::open_expect(middle.clone());
            h.write_byte(0, 0x31).unwrap();
            h.write_byte(1, 0x32).unwrap();
            h.abandon();
        }
        middle.lock().unwrap().page_mut(NR_SEGMENTS - 1, 0)[0] ^= 0xff;
        assert_eq!(Harness::try_open(middle).err(), Some(-libc::EIO));
    }

    #[test]
    fn recovery_crash_is_idempotent() {
        let state = fresh_state();
        let mut h = Harness::open_expect(state.clone());
        h.write_byte(0, 0x11).unwrap();
        h.write_byte(1, 0x22).unwrap();
        let before_close = state.lock().unwrap().ops;
        // The close checkpoint erases its slot, flushes, writes one body page,
        // flushes, writes the header, flushes, then erases the journal.
        state.lock().unwrap().fault = Some(Fault {
            crash_at: before_close + 7,
            mode: CrashMode::Dropped,
        });
        h.close();
        assert!(state.lock().unwrap().crashed, "the journal erase failed");

        let base = clone_state(&state);
        {
            let mut inner = base.lock().unwrap();
            inner.clear_fault();
        }
        let mut h = Harness::open_expect(base.clone());
        verify_page(&mut h, 0, 0x11);
        verify_page(&mut h, 1, 0x22);
        h.close();

        for crash_at in 1..=4 {
            let trial = clone_state(&base);
            {
                let mut inner = trial.lock().unwrap();
                inner.ops = 0;
                inner.reads = 0;
                inner.fault = Some(Fault {
                    crash_at,
                    mode: CrashMode::Partial,
                });
            }
            let mut h = match Harness::try_open(trial.clone()) {
                Ok(h) => {
                    trial.lock().unwrap().clear_fault();
                    h
                }
                Err(_) => {
                    trial.lock().unwrap().clear_fault();
                    Harness::open_expect(trial.clone())
                }
            };
            verify_page(&mut h, 0, 0x11);
            verify_page(&mut h, 1, 0x22);
            h.write_byte(2, 0x33).unwrap();
            verify_page(&mut h, 2, 0x33);
            h.close();
            assert_eq!(
                trial.lock().unwrap().double_programs,
                0,
                "recovery crash_at {crash_at}"
            );
        }
    }
}
