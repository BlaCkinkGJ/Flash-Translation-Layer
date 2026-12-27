//! Persistent block journal records, checkpoints and recovery.
//!
//! [`layout_for`] places the reserved checkpoint and journal segments,
//! [`recover`] rebuilds block state, [`compact`] writes a checkpoint, and
//! [`flush_device`] plus the append functions make writes durable. The
//! `journal` facade exposes these entry points to the block FTL.

use anyhow::{anyhow, bail, ensure, Result};
use std::collections::{HashSet, VecDeque};
use std::io;

use crate::bits;
use crate::crc32;
use crate::device::{device_address, PADDR_EMPTY};
use crate::ftl::block;
use crate::ftl::block::{BlockFtl, LogBlock, SegmentKind};
use crate::pr_err;

use super::{JournalState, Layout};

const CHECKPOINT_MAGIC: u32 = 0x4246_434b;
const CHECKPOINT_VERSION: u32 = 1;
const CHECKPOINT_CRC_OFFSET: usize = 52;
const CHECKPOINT_HEADER_BYTES: usize = 56;
const RECORD_MAGIC: u32 = 0x4246_4a31;
const RECORD_VERSION: u32 = 1;
const RECORD_HEADER_BYTES: usize = 28;
const CRC32_INIT: u32 = 0xffff_ffff;
const LOG_BLOCK_FIXED_BYTES: usize = 20;
const MAX_RECORD_PAYLOAD_BYTES: usize = 12;

const KIND_LOG_ACTIVATE: u32 = 1;
const KIND_LOG_CLAIM: u32 = 2;
const KIND_LOG_COMMIT: u32 = 3;
const KIND_MERGE_BEGIN: u32 = 4;
const KIND_MERGE_COMMIT: u32 = 5;
const KIND_ERASE_DONE: u32 = 6;
const KIND_QUARANTINE: u32 = 7;

fn log_block_bytes(pages: usize) -> Option<usize> {
    pages.checked_mul(4)?.checked_add(LOG_BLOCK_FIXED_BYTES)
}

fn body_bytes(user: usize, logical: usize, max_log_blocks: usize, pages: usize) -> Option<usize> {
    user.checked_add(logical.checked_mul(4)?)?
        .checked_add(max_log_blocks.checked_mul(log_block_bytes(pages)?)?)
}

fn slot_fits(
    total_segments: usize,
    pages_per_segment: usize,
    page_size: usize,
    slot_segments: usize,
) -> bool {
    let Some(reserved) = slot_segments
        .checked_mul(2)
        .and_then(|value| value.checked_add(1))
    else {
        return false;
    };
    let Some(user) = total_segments.checked_sub(reserved) else {
        return false;
    };
    let Some((max_log_blocks, logical)) = block::split_geometry(user) else {
        return false;
    };
    let Some(body) = body_bytes(user, logical, max_log_blocks, pages_per_segment) else {
        return false;
    };
    let body_pages = body.div_ceil(page_size);
    let total_pages = body_pages.checked_add(1);
    total_pages.is_some_and(|pages| {
        slot_segments
            .checked_mul(pages_per_segment)
            .is_some_and(|capacity| pages <= capacity)
    })
}

pub(crate) fn layout_for(
    total_segments: usize,
    pages_per_segment: usize,
    page_size: usize,
) -> Option<Layout> {
    if total_segments < 4
        || pages_per_segment == 0
        || page_size < CHECKPOINT_HEADER_BYTES.max(RECORD_HEADER_BYTES + MAX_RECORD_PAYLOAD_BYTES)
    {
        return None;
    }
    let high = (total_segments - 2) / 2;
    let slot_segments = (1..=high)
        .find(|&segments| slot_fits(total_segments, pages_per_segment, page_size, segments))?;
    let reserved = slot_segments.checked_mul(2)?.checked_add(1)?;
    let user_segments = total_segments.checked_sub(reserved)?;
    Some(Layout {
        user_segments,
        checkpoint_slots: [user_segments, user_segments + slot_segments],
        slot_segments,
        journal_segment: user_segments + slot_segments * 2,
    })
}

#[cfg(test)]
pub(crate) fn total_segments_for_user(
    user_segments: usize,
    pages_per_segment: usize,
    page_size: usize,
) -> Option<usize> {
    let limit = user_segments.saturating_mul(4).saturating_add(64);
    (user_segments.saturating_add(3)..=limit).find(|&total| {
        layout_for(total, pages_per_segment, page_size)
            .is_some_and(|layout| layout.user_segments == user_segments)
    })
}

fn page_address(segment: usize, page: usize) -> device_address {
    device_address::from_segment(segment as u32, page as u32)
}

fn storage_read(ftl: &BlockFtl, segment: usize, page: usize, buf: &mut [u8]) -> io::Result<()> {
    ftl.dev().read_page(page_address(segment, page), buf)
}

fn storage_write(ftl: &mut BlockFtl, segment: usize, page: usize, data: &[u8]) -> io::Result<()> {
    ftl.dev_mut().write_page(page_address(segment, page), data)
}

fn storage_erase(ftl: &mut BlockFtl, segment: usize) -> io::Result<()> {
    ftl.dev_mut().erase_segment(page_address(segment, 0))
}

fn storage_flush(ftl: &mut BlockFtl) -> io::Result<()> {
    ftl.dev_mut().flush()
}

fn blank(page: &[u8]) -> bool {
    page.iter().all(|&byte| byte == 0) || page.iter().all(|&byte| byte == 0xff)
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn checksum_parts(first: &[u8], second: &[u8]) -> u32 {
    let crc = crc32::crc32(first, CRC32_INIT);
    crc32::crc32(second, crc ^ CRC32_INIT)
}

fn corrupted() -> anyhow::Error {
    block::os_error(libc::EIO)
}

fn invalid_format() -> anyhow::Error {
    block::os_error(libc::EINVAL)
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

fn encode_kind(kind: SegmentKind) -> u8 {
    match kind {
        SegmentKind::Free => 0,
        SegmentKind::Data => 1,
        SegmentKind::Log => 2,
        SegmentKind::Bad => 3,
        SegmentKind::Quarantined => 4,
        SegmentKind::Pending => 5,
    }
}

fn decode_kind(byte: u8) -> Option<SegmentKind> {
    match byte {
        0 => Some(SegmentKind::Free),
        1 => Some(SegmentKind::Data),
        2 => Some(SegmentKind::Log),
        3 => Some(SegmentKind::Bad),
        4 => Some(SegmentKind::Quarantined),
        5 => Some(SegmentKind::Pending),
        _ => None,
    }
}

#[derive(Clone, Debug)]
struct State {
    block_map: Vec<u32>,
    log_of: Vec<u32>,
    log_blocks: Vec<LogBlock>,
    segments: Vec<SegmentKind>,
    free_segments: VecDeque<u32>,
    quarantine: Vec<u64>,
    next_age: u64,
}

fn empty_state(ftl: &BlockFtl) -> Result<State> {
    let quarantine_words = ftl.segments.len().div_ceil(64);
    Ok(State {
        block_map: block::try_vec(ftl.logical_blocks, PADDR_EMPTY)?,
        log_of: block::try_vec(ftl.logical_blocks, PADDR_EMPTY)?,
        log_blocks: block::try_collect_results(
            ftl.max_log_blocks,
            ftl.log_blocks.iter().map(LogBlock::clone).map(Ok),
        )?,
        segments: ftl.segments.clone(),
        free_segments: block::try_collect_deque(
            ftl.segments.len(),
            ftl.segments
                .iter()
                .enumerate()
                .filter_map(|(segment, kind)| {
                    (*kind == SegmentKind::Free).then_some(segment as u32)
                }),
        )?,
        quarantine: block::try_vec(quarantine_words, 0u64)?,
        next_age: 0,
    })
}

fn apply_state(ftl: &mut BlockFtl, state: State) {
    ftl.block_map = state.block_map;
    ftl.log_of = state.log_of;
    ftl.log_blocks = state.log_blocks;
    ftl.segments = state.segments;
    ftl.free_segments = state.free_segments;
    ftl.quarantine = state.quarantine;
    ftl.next_age = state.next_age;
}

fn validate_state(ftl: &BlockFtl, state: &State) -> Result<()> {
    let user = state.segments.len();
    let pages = ftl.pages_per_segment();
    let logical = ftl.logical_blocks;
    let max_log_blocks = ftl.max_log_blocks;
    ensure!(
        state.block_map.len() == logical,
        "checkpoint block map size"
    );
    ensure!(state.log_of.len() == logical, "checkpoint log map size");
    ensure!(
        state.log_blocks.len() == max_log_blocks,
        "checkpoint log block count"
    );
    state
        .segments
        .iter()
        .enumerate()
        .try_for_each(|(segment, &kind)| {
            ensure!(
                (kind == SegmentKind::Bad) == ftl.dev().is_bad_segment(segment),
                "bad segment mark does not match the device"
            );
            Ok(())
        })?;
    state
        .segments
        .iter()
        .enumerate()
        .filter(|(_, &kind)| kind == SegmentKind::Data)
        .try_for_each(|(segment, _)| {
            let mapped = state
                .block_map
                .iter()
                .filter(|&&entry| entry == segment as u32)
                .count();
            ensure!(mapped == 1, "data segment is not mapped exactly once");
            Ok(())
        })?;
    let mapped: Vec<u32> = state
        .block_map
        .iter()
        .copied()
        .filter(|&entry| entry != PADDR_EMPTY)
        .collect();
    let unique_mapped: HashSet<u32> = mapped.iter().copied().collect();
    ensure!(
        unique_mapped.len() == mapped.len(),
        "two logical blocks share one data segment"
    );
    mapped.iter().try_for_each(|&segment| {
        ensure!(
            state.segments.get(segment as usize) == Some(&SegmentKind::Data),
            "block map points at a non-data segment"
        );
        Ok(())
    })?;
    let data_segments = state
        .segments
        .iter()
        .filter(|&&kind| kind == SegmentKind::Data)
        .count();
    ensure!(
        data_segments == mapped.len(),
        "data segment count does not match the block map"
    );
    let mut owners = vec![false; logical];
    let mut log_segments = HashSet::new();
    state
        .log_blocks
        .iter()
        .enumerate()
        .try_for_each(|(log_block_index, log_block)| {
            let active = log_block.owner != PADDR_EMPTY;
            if !active {
                ensure!(
                    log_block.pbn == PADDR_EMPTY
                        && log_block.next_page == 0
                        && log_block.page_map.len() == pages
                        && log_block.page_map.iter().all(|&entry| entry == PADDR_EMPTY),
                    "inactive log block carries active state"
                );
                return Ok(());
            }
            let owner = log_block.owner as usize;
            ensure!(owner < logical, "log owner is outside the logical map");
            ensure!(
                log_block.pbn != PADDR_EMPTY,
                "active log block has no segment"
            );
            ensure!(
                (log_block.next_page as usize) <= pages,
                "log block next page is outside the segment"
            );
            ensure!(
                state.segments.get(log_block.pbn as usize) == Some(&SegmentKind::Log),
                "log block points at a non-log segment"
            );
            ensure!(
                state.log_of.get(owner).copied() == Some(log_block_index as u32),
                "log map does not match the log block"
            );
            ensure!(!owners[owner], "two log blocks share one owner");
            owners[owner] = true;
            ensure!(
                log_segments.insert(log_block.pbn),
                "two log blocks share one segment"
            );
            ensure!(
                log_block.page_map.len() == pages,
                "log block page map has the wrong length"
            );
            let seen = HashSet::new();
            let seen =
                log_block
                    .page_map
                    .iter()
                    .enumerate()
                    .try_fold(seen, |mut seen, (_, &page)| {
                        if page == PADDR_EMPTY {
                            return Ok(seen);
                        }
                        ensure!(
                            page < log_block.next_page,
                            "log page entry is at or past next_page"
                        );
                        ensure!(seen.insert(page), "two logical offsets share one log page");
                        Ok(seen)
                    })?;
            debug_assert_eq!(
                seen.len(),
                log_block
                    .page_map
                    .iter()
                    .filter(|&&page| page != PADDR_EMPTY)
                    .count()
            );
            Ok(())
        })?;
    let log_count = state
        .segments
        .iter()
        .filter(|&&kind| kind == SegmentKind::Log)
        .count();
    ensure!(
        log_count == log_segments.len(),
        "log segment count does not match active slots"
    );
    ensure!(unique_mapped.len() <= user, "too many mapped data segments");
    Ok(())
}

fn reconstruct_state(
    ftl: &BlockFtl,
    segments: Vec<SegmentKind>,
    block_map: Vec<u32>,
    log_blocks: Vec<LogBlock>,
) -> Result<State> {
    let logical = ftl.logical_blocks;
    let log_of = log_blocks.iter().enumerate().try_fold(
        vec![PADDR_EMPTY; logical],
        |mut log_of, (index, log_block)| -> Result<_> {
            if log_block.owner == PADDR_EMPTY {
                return Ok(log_of);
            }
            let owner = log_block.owner as usize;
            ensure!(owner < logical, "log owner is outside the logical map");
            log_of[owner] = index as u32;
            Ok(log_of)
        },
    )?;
    let quarantine_words = segments.len().div_ceil(64);
    let quarantine = segments.iter().enumerate().try_fold(
        block::try_vec(quarantine_words, 0u64)?,
        |mut quarantine, (segment, &kind)| -> Result<_> {
            if kind == SegmentKind::Quarantined {
                bits::set_bit(&mut quarantine, segment as u64);
            }
            Ok(quarantine)
        },
    )?;
    let free_segments = block::try_collect_deque(
        segments.len(),
        segments
            .iter()
            .enumerate()
            .filter_map(|(segment, &kind)| (kind == SegmentKind::Free).then_some(segment as u32)),
    )?;
    let next_age = log_blocks
        .iter()
        .filter(|log_block| log_block.owner != PADDR_EMPTY)
        .map(|log_block| log_block.age)
        .max()
        .map_or(0, |max_age| max_age.saturating_add(1));
    let state = State {
        block_map,
        log_of,
        log_blocks,
        segments,
        free_segments,
        quarantine,
        next_age,
    };
    validate_state(ftl, &state)?;
    Ok(state)
}

fn parse_log_block(chunk: &[u8], pages: usize) -> Result<LogBlock> {
    let (pbn_bytes, rest) = split_prefix(chunk, 4, "log block")?;
    let (owner_bytes, rest) = split_prefix(rest, 4, "log block")?;
    let (age_bytes, rest) = split_prefix(rest, 8, "log block")?;
    let (next_page_bytes, rest) = split_prefix(rest, 4, "log block")?;
    let map_len = pages
        .checked_mul(4)
        .ok_or_else(|| anyhow!("log map size"))?;
    let (page_map_bytes, rest) = split_prefix(rest, map_len, "log page map")?;
    ensure!(rest.is_empty(), "trailing log block bytes");
    let next_page = read_u32(next_page_bytes, 0);
    let (chunks, remainder) = page_map_bytes.as_chunks::<4>();
    debug_assert!(remainder.is_empty());
    let page_map = block::try_collect_results(
        pages,
        chunks.iter().map(|chunk| Ok(u32::from_le_bytes(*chunk))),
    )?;
    Ok(LogBlock {
        pbn: read_u32(pbn_bytes, 0),
        owner: read_u32(owner_bytes, 0),
        age: read_u64(age_bytes, 0),
        next_page,
        page_map,
    })
}

fn encode_body(ftl: &BlockFtl) -> Result<Vec<u8>> {
    let user = ftl.segments.len();
    let logical = ftl.logical_blocks;
    let max_log_blocks = ftl.max_log_blocks;
    let pages = ftl.pages_per_segment();
    let len = body_bytes(user, logical, max_log_blocks, pages).ok_or_else(invalid_format)?;
    let kinds = ftl.segments.iter().map(|&kind| encode_kind(kind));
    let block_map = ftl.block_map.iter().flat_map(|entry| entry.to_le_bytes());
    let logs = ftl.log_blocks.iter().flat_map(|log_block| {
        log_block
            .pbn
            .to_le_bytes()
            .into_iter()
            .chain(log_block.owner.to_le_bytes())
            .chain(log_block.age.to_le_bytes())
            .chain(log_block.next_page.to_le_bytes())
            .chain(
                log_block
                    .page_map
                    .iter()
                    .flat_map(|entry| entry.to_le_bytes()),
            )
    });
    let body = block::try_collect(len, kinds.chain(block_map).chain(logs))?;
    debug_assert_eq!(body.len(), len);
    Ok(body)
}

fn u32_of(value: usize) -> Result<u32> {
    u32::try_from(value).map_err(|_| invalid_format())
}

fn encode_header(ftl: &BlockFtl, generation: u64, end_seq: u64, body: &[u8]) -> Result<Vec<u8>> {
    let body_len = u32_of(body.len())?;
    let mut prefix = Vec::with_capacity(CHECKPOINT_CRC_OFFSET);
    prefix.extend_from_slice(&CHECKPOINT_MAGIC.to_le_bytes());
    prefix.extend_from_slice(&CHECKPOINT_VERSION.to_le_bytes());
    prefix.extend_from_slice(&generation.to_le_bytes());
    prefix.extend_from_slice(&end_seq.to_le_bytes());
    prefix.extend_from_slice(&u32_of(ftl.dev().nr_segments())?.to_le_bytes());
    prefix.extend_from_slice(&u32_of(ftl.segments.len())?.to_le_bytes());
    prefix.extend_from_slice(&u32_of(ftl.pages_per_segment())?.to_le_bytes());
    prefix.extend_from_slice(&u32_of(ftl.page_size())?.to_le_bytes());
    prefix.extend_from_slice(&u32_of(ftl.logical_blocks)?.to_le_bytes());
    prefix.extend_from_slice(&u32_of(ftl.max_log_blocks)?.to_le_bytes());
    prefix.extend_from_slice(&body_len.to_le_bytes());
    debug_assert_eq!(prefix.len(), CHECKPOINT_CRC_OFFSET);
    let crc = checksum_parts(&prefix, body);
    prefix.extend_from_slice(&crc.to_le_bytes());
    Ok(prefix)
}

fn decode_header(ftl: &BlockFtl, header: &[u8]) -> Result<(u32, usize, u64, u64)> {
    ensure!(
        header.len() >= CHECKPOINT_HEADER_BYTES,
        "short checkpoint header"
    );
    ensure!(
        read_u32(header, 0) == CHECKPOINT_MAGIC,
        "foreign checkpoint magic"
    );
    ensure!(
        read_u32(header, 4) == CHECKPOINT_VERSION,
        "unsupported checkpoint version"
    );
    let generation = read_u64(header, 8);
    let end_seq = read_u64(header, 16);
    let nr_segments = read_u32(header, 24) as usize;
    let user = read_u32(header, 28) as usize;
    let pages = read_u32(header, 32) as usize;
    let page_size = read_u32(header, 36) as usize;
    let logical = read_u32(header, 40) as usize;
    let max_log_blocks = read_u32(header, 44) as usize;
    let body_len = read_u32(header, 48) as usize;
    let stored_crc = read_u32(header, CHECKPOINT_CRC_OFFSET);
    ensure!(
        nr_segments == ftl.dev().nr_segments()
            && user == ftl.segments.len()
            && pages == ftl.pages_per_segment()
            && page_size == ftl.page_size()
            && logical == ftl.logical_blocks
            && max_log_blocks == ftl.max_log_blocks,
        "checkpoint geometry mismatch"
    );
    let expected = body_bytes(
        ftl.segments.len(),
        ftl.logical_blocks,
        ftl.max_log_blocks,
        ftl.pages_per_segment(),
    )
    .ok_or_else(invalid_format)?;
    ensure!(body_len == expected, "checkpoint body length mismatch");
    Ok((stored_crc, body_len, generation, end_seq))
}

fn decode_body(ftl: &BlockFtl, header: &[u8], body: &[u8], stored_crc: u32) -> Result<State> {
    ensure!(
        checksum_parts(&header[..CHECKPOINT_CRC_OFFSET], body) == stored_crc,
        "checkpoint checksum mismatch"
    );
    let user = ftl.segments.len();
    let logical = ftl.logical_blocks;
    let max_log_blocks = ftl.max_log_blocks;
    let pages = ftl.pages_per_segment();
    let (kinds_bytes, rest) = split_prefix(body, user, "segment kinds")?;
    let segments = block::try_collect_results(
        user,
        kinds_bytes
            .iter()
            .map(|&byte| decode_kind(byte).ok_or_else(corrupted)),
    )?;
    let map_len = logical.checked_mul(4).ok_or_else(invalid_format)?;
    let (map_bytes, rest) = split_prefix(rest, map_len, "block map")?;
    let (chunks, remainder) = map_bytes.as_chunks::<4>();
    debug_assert!(remainder.is_empty());
    let block_map = block::try_collect_results(
        logical,
        chunks.iter().map(|chunk| Ok(u32::from_le_bytes(*chunk))),
    )?;
    let log_block_size = log_block_bytes(pages).ok_or_else(invalid_format)?;
    let log_len = max_log_blocks
        .checked_mul(log_block_size)
        .ok_or_else(invalid_format)?;
    let (log_bytes, rest) = split_prefix(rest, log_len, "log blocks")?;
    let log_blocks = block::try_collect_results(
        max_log_blocks,
        log_bytes
            .chunks_exact(log_block_size)
            .map(|chunk| parse_log_block(chunk, pages)),
    )?;
    ensure!(rest.is_empty(), "trailing checkpoint bytes");
    reconstruct_state(ftl, segments, block_map, log_blocks)
}

fn slot_location(
    slot_start: usize,
    slot_segments: usize,
    pages: usize,
    index: usize,
) -> Option<(usize, usize)> {
    if index >= slot_segments.checked_mul(pages)? {
        return None;
    }
    Some((slot_start + index / pages, index % pages))
}

fn write_checkpoint(
    ftl: &mut BlockFtl,
    slot_start: usize,
    slot_segments: usize,
    generation: u64,
    end_seq: u64,
) -> Result<()> {
    let pages = ftl.pages_per_segment();
    let page_size = ftl.page_size();
    let body = encode_body(ftl)?;
    let body_pages = body.len().div_ceil(page_size);
    ensure!(
        body_pages
            .checked_add(1)
            .is_some_and(|need| need <= slot_segments.saturating_mul(pages)),
        block::os_error(libc::ENOSPC)
    );
    let header = encode_header(ftl, generation, end_seq, &body)?;
    (slot_start..slot_start + slot_segments).try_for_each(|segment| storage_erase(ftl, segment))?;
    storage_flush(ftl)?;
    body.chunks(page_size)
        .enumerate()
        .try_for_each(|(index, chunk)| {
            let Some((segment, page)) = slot_location(slot_start, slot_segments, pages, index)
            else {
                return Err(block::os_error(libc::ENOSPC));
            };
            let buffer = block::try_collect(
                page_size,
                chunk
                    .iter()
                    .copied()
                    .chain(std::iter::repeat_n(0, page_size - chunk.len())),
            )?;
            storage_write(ftl, segment, page, &buffer)?;
            Ok(())
        })?;
    storage_flush(ftl)?;
    let header_page = block::try_collect(
        page_size,
        header
            .into_iter()
            .chain(std::iter::repeat_n(0, page_size - CHECKPOINT_HEADER_BYTES)),
    )?;
    let Some((segment, page)) = slot_location(slot_start, slot_segments, pages, body_pages) else {
        return Err(block::os_error(libc::ENOSPC));
    };
    storage_write(ftl, segment, page, &header_page)?;
    storage_flush(ftl)?;
    Ok(())
}

enum SlotCheck {
    Empty,
    Invalid(anyhow::Error),
    Valid(Checkpoint),
}

struct Checkpoint {
    slot: usize,
    generation: u64,
    end_seq: u64,
    state: State,
}

fn read_checkpoint_body(
    ftl: &BlockFtl,
    slot_start: usize,
    slot_segments: usize,
    pages: usize,
    page_size: usize,
    body_len: usize,
) -> Result<Option<Vec<u8>>> {
    let body_pages = body_len.div_ceil(page_size);
    if body_pages
        .checked_add(1)
        .is_none_or(|need| need > slot_segments.saturating_mul(pages))
    {
        return Ok(None);
    }
    let body = (0..body_pages).try_fold(
        Vec::with_capacity(body_len),
        |mut body, index| -> Result<Vec<u8>> {
            let Some((segment, page)) = slot_location(slot_start, slot_segments, pages, index)
            else {
                return Ok(body);
            };
            let mut page_buf = vec![0u8; page_size];
            storage_read(ftl, segment, page, &mut page_buf)?;
            let take = (body_len - body.len()).min(page_size);
            body.extend_from_slice(&page_buf[..take]);
            Ok(body)
        },
    )?;
    Ok((body.len() == body_len).then_some(body))
}

fn read_checkpoint(ftl: &BlockFtl, layout: &Layout, slot: usize) -> Result<SlotCheck> {
    let pages = ftl.pages_per_segment();
    let page_size = ftl.page_size();
    let slot_start = layout.checkpoint_slots[slot];
    let expected_body = body_bytes(
        ftl.segments.len(),
        ftl.logical_blocks,
        ftl.max_log_blocks,
        pages,
    )
    .ok_or_else(invalid_format)?;
    let expected_body_pages = expected_body.div_ceil(page_size);
    let Some((header_segment, header_page)) =
        slot_location(slot_start, layout.slot_segments, pages, expected_body_pages)
    else {
        return Ok(SlotCheck::Invalid(invalid_format()));
    };
    let mut header_buf = vec![0u8; page_size];
    storage_read(ftl, header_segment, header_page, &mut header_buf)?;
    if blank(&header_buf) {
        return Ok(SlotCheck::Empty);
    }
    let (stored_crc, body_len, generation, end_seq) = match decode_header(ftl, &header_buf) {
        Ok(header) => header,
        Err(err) => return Ok(SlotCheck::Invalid(err)),
    };
    let Some(body) = read_checkpoint_body(
        ftl,
        slot_start,
        layout.slot_segments,
        pages,
        page_size,
        body_len,
    )?
    else {
        return Ok(SlotCheck::Invalid(corrupted()));
    };
    match decode_body(ftl, &header_buf, &body, stored_crc) {
        Ok(state) => Ok(SlotCheck::Valid(Checkpoint {
            slot,
            generation,
            end_seq,
            state,
        })),
        Err(err) => Ok(SlotCheck::Invalid(err)),
    }
}

struct CheckpointSelection {
    selected: Option<Checkpoint>,
    invalid: Option<anyhow::Error>,
}

fn load_checkpoints(ftl: &BlockFtl, layout: &Layout) -> Result<CheckpointSelection> {
    layout.checkpoint_slots.iter().enumerate().try_fold(
        CheckpointSelection {
            selected: None,
            invalid: None,
        },
        |selection, (slot, _)| {
            let check = read_checkpoint(ftl, layout, slot)?;
            Ok(match check {
                SlotCheck::Empty => selection,
                SlotCheck::Invalid(err) => CheckpointSelection {
                    selected: selection.selected,
                    invalid: selection.invalid.or(Some(err)),
                },
                SlotCheck::Valid(checkpoint) => {
                    let replace = match &selection.selected {
                        None => true,
                        Some(current) => {
                            checkpoint.generation > current.generation
                                || (checkpoint.generation == current.generation
                                    && checkpoint.slot > current.slot)
                        }
                    };
                    CheckpointSelection {
                        selected: replace.then_some(checkpoint).or(selection.selected),
                        invalid: selection.invalid,
                    }
                }
            })
        },
    )
}

fn encode_record(seq: u64, kind: u32, payload: &[u8]) -> Result<Vec<u8>> {
    let payload_len = u32::try_from(payload.len()).map_err(|_| invalid_format())?;
    let mut prefix = Vec::with_capacity(24);
    prefix.extend_from_slice(&RECORD_MAGIC.to_le_bytes());
    prefix.extend_from_slice(&RECORD_VERSION.to_le_bytes());
    prefix.extend_from_slice(&seq.to_le_bytes());
    prefix.extend_from_slice(&kind.to_le_bytes());
    prefix.extend_from_slice(&payload_len.to_le_bytes());
    let crc = crc32::crc32(&prefix, CRC32_INIT);
    let crc = crc32::crc32(payload, crc ^ CRC32_INIT);
    prefix.extend_from_slice(&crc.to_le_bytes());
    Ok(prefix.into_iter().chain(payload.iter().copied()).collect())
}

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

fn parse_record(page: &[u8]) -> std::result::Result<RecordRef<'_>, ParseRecordError> {
    if blank(page) {
        return Err(ParseRecordError::Blank);
    }
    if page.len() < RECORD_HEADER_BYTES || read_u32(page, 0) != RECORD_MAGIC {
        return Err(ParseRecordError::Invalid);
    }
    if read_u32(page, 4) != RECORD_VERSION {
        return Err(ParseRecordError::UnsupportedVersion);
    }
    let payload_len = read_u32(page, 20) as usize;
    let payload_end = RECORD_HEADER_BYTES
        .checked_add(payload_len)
        .filter(|&end| end <= page.len())
        .ok_or(ParseRecordError::Invalid)?;
    let mut crc = crc32::crc32(&page[..24], CRC32_INIT);
    crc = crc32::crc32(&page[RECORD_HEADER_BYTES..payload_end], crc ^ CRC32_INIT);
    if crc != read_u32(page, 24) {
        return Err(ParseRecordError::Invalid);
    }
    Ok(RecordRef {
        seq: read_u64(page, 8),
        kind: read_u32(page, 16),
        payload: &page[RECORD_HEADER_BYTES..payload_end],
    })
}

enum Payload {
    LogActivate {
        lbn: usize,
        log_block: usize,
        pbn: u32,
    },
    LogClaim {
        lbn: usize,
        offset: usize,
        page: u32,
    },
    LogCommit {
        lbn: usize,
        offset: usize,
        page: u32,
    },
    MergeBegin {
        lbn: usize,
        target: u32,
    },
    MergeCommit {
        lbn: usize,
        target: u32,
    },
    EraseDone {
        segment: u32,
    },
    Quarantine {
        segment: u32,
    },
}

fn payload_u32(payload: &[u8]) -> Result<u32> {
    ensure!(payload.len() == 4, "invalid u32 payload");
    Ok(read_u32(payload, 0))
}

fn payload_pair(payload: &[u8]) -> Result<(u32, u32)> {
    ensure!(payload.len() == 8, "invalid pair payload");
    Ok((read_u32(payload, 0), read_u32(payload, 4)))
}

fn payload_triple(payload: &[u8]) -> Result<(u32, u32, u32)> {
    ensure!(payload.len() == 12, "invalid triple payload");
    Ok((
        read_u32(payload, 0),
        read_u32(payload, 4),
        read_u32(payload, 8),
    ))
}

fn decode_payload(kind: u32, payload: &[u8]) -> Result<Payload> {
    match kind {
        KIND_LOG_ACTIVATE => {
            let (lbn, log_block, pbn) = payload_triple(payload)?;
            Ok(Payload::LogActivate {
                lbn: lbn as usize,
                log_block: log_block as usize,
                pbn,
            })
        }
        KIND_LOG_CLAIM => {
            let (lbn, offset, page) = payload_triple(payload)?;
            Ok(Payload::LogClaim {
                lbn: lbn as usize,
                offset: offset as usize,
                page,
            })
        }
        KIND_LOG_COMMIT => {
            let (lbn, offset, page) = payload_triple(payload)?;
            Ok(Payload::LogCommit {
                lbn: lbn as usize,
                offset: offset as usize,
                page,
            })
        }
        KIND_MERGE_BEGIN => {
            let (lbn, target) = payload_pair(payload)?;
            Ok(Payload::MergeBegin {
                lbn: lbn as usize,
                target,
            })
        }
        KIND_MERGE_COMMIT => {
            let (lbn, target) = payload_pair(payload)?;
            Ok(Payload::MergeCommit {
                lbn: lbn as usize,
                target,
            })
        }
        KIND_ERASE_DONE => Ok(Payload::EraseDone {
            segment: payload_u32(payload)?,
        }),
        KIND_QUARANTINE => Ok(Payload::Quarantine {
            segment: payload_u32(payload)?,
        }),
        _ => Err(corrupted()),
    }
}

fn state_segment(state: &State, segment: u32) -> Result<usize> {
    let index = segment as usize;
    ensure!(
        index < state.segments.len(),
        "segment outside the block area"
    );
    Ok(index)
}

fn take_free(state: &mut State, segment: u32) -> Result<()> {
    let index = state
        .free_segments
        .iter()
        .position(|&entry| entry == segment)
        .ok_or_else(corrupted)?;
    state.free_segments.remove(index);
    Ok(())
}

fn active_log_block(state: &State, lbn: usize) -> Option<usize> {
    let log_block = state.log_of.get(lbn).copied()?;
    if log_block == PADDR_EMPTY {
        return None;
    }
    let index = log_block as usize;
    state
        .log_blocks
        .get(index)
        .filter(|entry| entry.owner == lbn as u32 && entry.pbn != PADDR_EMPTY)
        .map(|_| index)
}

impl State {
    fn apply(&mut self, payload: Payload, pages: usize) -> Result<()> {
        match payload {
            Payload::LogActivate {
                lbn,
                log_block,
                pbn,
            } => {
                ensure!(lbn < self.log_of.len(), "log activation LBN");
                ensure!(
                    log_block < self.log_blocks.len(),
                    "log activation log block"
                );
                ensure!(self.log_of[lbn] == PADDR_EMPTY, "LBN already has a log");
                let segment = state_segment(self, pbn)?;
                ensure!(
                    self.segments[segment] == SegmentKind::Free,
                    "log segment is not free"
                );
                ensure!(
                    self.log_blocks[log_block].owner == PADDR_EMPTY
                        && self.log_blocks[log_block].pbn == PADDR_EMPTY,
                    "log block is already active"
                );
                take_free(self, pbn)?;
                let age = self.next_age;
                self.next_age = self.next_age.wrapping_add(1);
                let entry = &mut self.log_blocks[log_block];
                entry.pbn = pbn;
                entry.owner = lbn as u32;
                entry.age = age;
                entry.next_page = 0;
                entry.page_map.fill(PADDR_EMPTY);
                self.log_of[lbn] = log_block as u32;
                self.segments[segment] = SegmentKind::Log;
                Ok(())
            }
            Payload::LogClaim { lbn, offset, page } => {
                ensure!(lbn < self.log_of.len(), "log claim LBN");
                let log_block_index = active_log_block(self, lbn).ok_or_else(corrupted)?;
                let log_block = &mut self.log_blocks[log_block_index];
                ensure!(offset < log_block.page_map.len(), "log claim offset");
                ensure!(page < pages as u32, "log claim page");
                ensure!(page == log_block.next_page, "log claim is out of order");
                log_block.next_page = page + 1;
                Ok(())
            }
            Payload::LogCommit { lbn, offset, page } => {
                ensure!(lbn < self.log_of.len(), "log commit LBN");
                let log_block_index = active_log_block(self, lbn).ok_or_else(corrupted)?;
                let log_block = &mut self.log_blocks[log_block_index];
                ensure!(offset < log_block.page_map.len(), "log commit offset");
                ensure!(
                    page < pages as u32 && page < log_block.next_page,
                    "log commit page"
                );
                ensure!(
                    log_block
                        .page_map
                        .iter()
                        .enumerate()
                        .all(|(index, &entry)| index == offset || entry != page),
                    "log page is mapped at two offsets"
                );
                log_block.page_map[offset] = page;
                Ok(())
            }
            Payload::MergeBegin { lbn, target } => {
                ensure!(lbn < self.log_of.len(), "merge begin LBN");
                let segment = state_segment(self, target)?;
                ensure!(
                    self.segments[segment] == SegmentKind::Free,
                    "merge target is not free"
                );
                take_free(self, target)?;
                self.segments[segment] = SegmentKind::Pending;
                Ok(())
            }
            Payload::MergeCommit { lbn, target } => {
                ensure!(lbn < self.log_of.len(), "merge commit LBN");
                let target_index = state_segment(self, target)?;
                ensure!(
                    self.segments[target_index] == SegmentKind::Pending,
                    "merge target is not pending"
                );
                let log_block_index = active_log_block(self, lbn).ok_or_else(corrupted)?;
                let old_data = self.block_map[lbn];
                let old_log = self.log_blocks[log_block_index].pbn;
                ensure!(
                    old_data != target && old_log != target,
                    "merge target is live"
                );
                ensure!(
                    old_data == PADDR_EMPTY
                        || self.segments[old_data as usize] == SegmentKind::Data,
                    "old data segment is not data"
                );
                ensure!(
                    self.segments[old_log as usize] == SegmentKind::Log,
                    "old log segment is not log"
                );
                self.block_map[lbn] = target;
                self.segments[target_index] = SegmentKind::Data;
                self.log_of[lbn] = PADDR_EMPTY;
                self.log_blocks[log_block_index].reset();
                if old_data != PADDR_EMPTY {
                    self.segments[old_data as usize] = SegmentKind::Pending;
                }
                self.segments[old_log as usize] = SegmentKind::Pending;
                Ok(())
            }
            Payload::EraseDone { segment } => {
                let index = state_segment(self, segment)?;
                ensure!(
                    self.segments[index] == SegmentKind::Pending,
                    "erase done is not pending"
                );
                self.segments[index] = SegmentKind::Free;
                self.free_segments.push_back(segment);
                Ok(())
            }
            Payload::Quarantine { segment } => {
                let index = state_segment(self, segment)?;
                ensure!(
                    self.segments[index] == SegmentKind::Pending,
                    "quarantine is not pending"
                );
                self.segments[index] = SegmentKind::Quarantined;
                bits::set_bit(&mut self.quarantine, segment as u64);
                Ok(())
            }
        }
    }
}

struct ReplayResult {
    expected: u64,
    last_valid: Option<usize>,
    first_tail: Option<usize>,
    blank_tail: bool,
    had_records: bool,
    journal_obsolete: bool,
    finished: bool,
}

impl ReplayResult {
    fn new(base_seq: u64) -> Self {
        Self {
            expected: base_seq + 1,
            last_valid: None,
            first_tail: None,
            blank_tail: false,
            had_records: false,
            journal_obsolete: false,
            finished: false,
        }
    }

    fn with_record(self, page: usize) -> Self {
        Self {
            expected: self.expected + 1,
            last_valid: Some(page),
            had_records: true,
            ..self
        }
    }

    fn with_tail(self, page: usize) -> Self {
        Self {
            first_tail: Some(page),
            finished: true,
            ..self
        }
    }

    fn with_blank_tail(self, page: usize) -> Self {
        Self {
            blank_tail: true,
            ..self.with_tail(page)
        }
    }

    fn with_obsolete_journal(self, page: usize) -> Self {
        Self {
            journal_obsolete: !self.had_records,
            ..self.with_tail(page)
        }
    }

    fn next_page(&self, pages: usize) -> usize {
        let Some(last) = self.last_valid else {
            return 0;
        };
        let tail = self
            .first_tail
            .is_some_and(|tail| tail == last + 1 && !self.blank_tail);
        (last + 1 + usize::from(tail)).min(pages)
    }

    fn last_seq(&self, base_seq: u64) -> u64 {
        if self.had_records {
            self.expected - 1
        } else {
            base_seq
        }
    }

    fn needs_erase(&self, have_checkpoint: bool) -> bool {
        !self.had_records
            && (have_checkpoint
                || self
                    .first_tail
                    .is_some_and(|tail| tail == 0 && !self.blank_tail)
                || self.journal_obsolete)
    }
}

struct RecoveryState {
    state: State,
    base_seq: u64,
    generation: u64,
    active_slot: Option<usize>,
    have_checkpoint: bool,
}

impl RecoveryState {
    fn new(ftl: &BlockFtl, checkpoint: Option<Checkpoint>) -> Result<Self> {
        match checkpoint {
            None => Ok(Self {
                state: empty_state(ftl)?,
                base_seq: 0,
                generation: 0,
                active_slot: None,
                have_checkpoint: false,
            }),
            Some(checkpoint) => Ok(Self {
                state: checkpoint.state,
                base_seq: checkpoint.end_seq,
                generation: checkpoint.generation,
                active_slot: Some(checkpoint.slot),
                have_checkpoint: true,
            }),
        }
    }
}

fn check_no_record_after(
    ftl: &BlockFtl,
    journal_segment: usize,
    start: usize,
    base_seq: u64,
) -> Result<()> {
    let pages = ftl.pages_per_segment();
    let page_size = ftl.page_size();
    let mut buf = vec![0u8; page_size];
    (start..pages).try_fold(false, |done, page| -> Result<bool> {
        if done {
            return Ok(true);
        }
        storage_read(ftl, journal_segment, page, &mut buf)?;
        match parse_record(&buf) {
            Err(ParseRecordError::Blank) => Ok(true),
            Err(ParseRecordError::UnsupportedVersion) => Err(invalid_format()),
            Err(ParseRecordError::Invalid) => Ok(false),
            Ok(record) if record.seq > base_seq => Err(corrupted()),
            Ok(_) => Ok(false),
        }
    })?;
    Ok(())
}

fn replay_records(
    ftl: &mut BlockFtl,
    layout: &Layout,
    recovery: &mut RecoveryState,
) -> Result<ReplayResult> {
    let pages = ftl.pages_per_segment();
    let page_size = ftl.page_size();
    let mut buf = vec![0u8; page_size];
    let replay = (0..pages).try_fold(ReplayResult::new(recovery.base_seq), |replay, page| {
        if replay.finished {
            return Ok(replay);
        }
        storage_read(ftl, layout.journal_segment, page, &mut buf)?;
        match parse_record(&buf) {
            Err(ParseRecordError::Blank) => Ok(replay.with_blank_tail(page)),
            Err(ParseRecordError::UnsupportedVersion) => Err(invalid_format()),
            Err(ParseRecordError::Invalid) => Ok(replay.with_tail(page)),
            Ok(record) if record.seq <= recovery.base_seq && recovery.have_checkpoint => {
                Ok(replay.with_obsolete_journal(page))
            }
            Ok(record) if record.seq != replay.expected => {
                if !recovery.have_checkpoint && !replay.had_records && record.seq != 1 {
                    return Err(corrupted());
                }
                Ok(replay.with_tail(page))
            }
            Ok(record) => {
                let payload = decode_payload(record.kind, record.payload)?;
                recovery.state.apply(payload, pages)?;
                Ok(replay.with_record(page))
            }
        }
    })?;
    replay
        .first_tail
        .filter(|_| !replay.blank_tail && !replay.journal_obsolete)
        .map_or(Ok(()), |tail| {
            check_no_record_after(ftl, layout.journal_segment, tail + 1, recovery.base_seq)
        })?;
    Ok(replay)
}

pub(crate) fn recover(ftl: &mut BlockFtl) -> Result<()> {
    let total = ftl.dev().nr_segments();
    let pages = ftl.pages_per_segment();
    let page_size = ftl.page_size();
    let layout = layout_for(total, pages, page_size).ok_or_else(invalid_format)?;
    ensure!(
        ftl.segments.len() == layout.user_segments,
        "block layout does not match the initialized state"
    );
    ensure!(
        (layout.user_segments..total).all(|segment| !ftl.dev().is_bad_segment(segment)),
        "journal or checkpoint segment is marked bad"
    );
    let selection = load_checkpoints(ftl, &layout)?;
    let invalid_checkpoint = selection.invalid;
    let mut recovery = RecoveryState::new(ftl, selection.selected)?;
    let replay = replay_records(ftl, &layout, &mut recovery)?;
    if !recovery.have_checkpoint && !replay.had_records {
        if let Some(err) = invalid_checkpoint {
            return Err(err);
        }
    }
    let resolve_needs_erase = replay.needs_erase(recovery.have_checkpoint);
    if resolve_needs_erase {
        storage_erase(ftl, layout.journal_segment)?;
        storage_flush(ftl)?;
    }
    validate_state(ftl, &recovery.state)?;
    let next_page = if resolve_needs_erase {
        0
    } else {
        replay.next_page(pages)
    };
    let journal = JournalState {
        checkpoint_slots: layout.checkpoint_slots,
        slot_segments: layout.slot_segments,
        journal_segment: layout.journal_segment,
        active_slot: recovery.active_slot,
        generation: recovery.generation,
        last_seq: replay.last_seq(recovery.base_seq),
        next_page,
        dirty: replay.had_records,
        broken: false,
    };
    apply_state(ftl, recovery.state);
    ftl.journal = Some(journal);

    let pending: Vec<u32> = ftl
        .segments
        .iter()
        .enumerate()
        .filter_map(|(segment, &kind)| (kind == SegmentKind::Pending).then_some(segment as u32))
        .collect();
    pending
        .into_iter()
        .try_for_each(|segment| resolve_pending(ftl, segment))?;
    Ok(())
}

fn resolve_pending(ftl: &mut BlockFtl, segment: u32) -> Result<()> {
    if let Err(err) = storage_erase(ftl, segment as usize) {
        pr_err!(
            "pending segment {} cannot be erased during recovery ({:#})",
            segment,
            err
        );
        let journal_result = append_quarantine(ftl, segment);
        block::map::quarantine_segment(ftl, segment);
        block::map::warn_quarantined(segment);
        return journal_result;
    }
    storage_flush(ftl)?;
    append_erase_done(ftl, segment)?;
    ftl.segments[segment as usize] = SegmentKind::Free;
    ftl.free_segments.push_back(segment);
    Ok(())
}

fn mark_broken(ftl: &mut BlockFtl) {
    if let Some(journal) = ftl.journal.as_mut() {
        journal.broken = true;
    }
}

fn compact_inner(ftl: &mut BlockFtl) -> Result<()> {
    let pages = ftl.pages_per_segment();
    let (checkpoint_slots, slot_segments, journal_segment, active_slot, generation, last_seq) = {
        let journal = ftl
            .journal
            .as_ref()
            .ok_or_else(|| block::os_error(libc::EIO))?;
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
    let next_generation = generation.wrapping_add(1);
    write_checkpoint(
        ftl,
        checkpoint_slots[slot],
        slot_segments,
        next_generation,
        last_seq,
    )?;
    let journal = ftl
        .journal
        .as_mut()
        .ok_or_else(|| block::os_error(libc::EIO))?;
    journal.active_slot = Some(slot);
    journal.generation = next_generation;
    let result = storage_erase(ftl, journal_segment).and_then(|()| storage_flush(ftl));
    let journal = ftl
        .journal
        .as_mut()
        .ok_or_else(|| block::os_error(libc::EIO))?;
    journal.next_page = if result.is_ok() { 0 } else { pages };
    journal.dirty = false;
    result.map_err(Into::into)
}

pub(crate) fn compact(ftl: &mut BlockFtl) -> Result<()> {
    if ftl.journal.is_none() {
        return Ok(());
    }
    let result = compact_inner(ftl);
    if result.is_err() {
        mark_broken(ftl);
    }
    result
}

pub(crate) fn flush_device(ftl: &mut BlockFtl) -> Result<()> {
    if ftl.journal.is_none() {
        return Ok(());
    }
    storage_flush(ftl).map_err(|err| {
        mark_broken(ftl);
        pr_err!("block journal flush failed ({})", err);
        err.into()
    })
}

fn append_inner(ftl: &mut BlockFtl, kind: u32, payload: &[u8]) -> Result<()> {
    let pages = ftl.pages_per_segment();
    let page_size = ftl.page_size();
    let needs_compact = {
        let journal = ftl
            .journal
            .as_ref()
            .ok_or_else(|| block::os_error(libc::EIO))?;
        if journal.broken {
            return Err(block::os_error(libc::EIO));
        }
        journal.next_page >= pages
    };
    if needs_compact {
        compact(ftl)?;
    }
    let (journal_segment, page, seq) = {
        let journal = ftl
            .journal
            .as_ref()
            .ok_or_else(|| block::os_error(libc::EIO))?;
        (
            journal.journal_segment,
            journal.next_page,
            journal.last_seq + 1,
        )
    };
    let record = encode_record(seq, kind, payload)?;
    let record_len = record.len();
    ensure!(record_len <= page_size, block::os_error(libc::EINVAL));
    let buffer = block::try_collect(
        page_size,
        record
            .into_iter()
            .chain(std::iter::repeat_n(0, page_size - record_len)),
    )?;
    storage_write(ftl, journal_segment, page, &buffer)?;
    storage_flush(ftl)?;
    let journal = ftl
        .journal
        .as_mut()
        .ok_or_else(|| block::os_error(libc::EIO))?;
    journal.next_page = page + 1;
    journal.last_seq = seq;
    journal.dirty = true;
    Ok(())
}

fn append(ftl: &mut BlockFtl, kind: u32, payload: &[u8]) -> Result<()> {
    if ftl.journal.is_none() {
        return Ok(());
    }
    let result = append_inner(ftl, kind, payload);
    if result.is_err() {
        mark_broken(ftl);
    }
    result
}

fn payload3(a: usize, b: usize, c: u32) -> Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(12);
    bytes.extend_from_slice(&u32_of(a)?.to_le_bytes());
    bytes.extend_from_slice(&u32_of(b)?.to_le_bytes());
    bytes.extend_from_slice(&c.to_le_bytes());
    Ok(bytes)
}

fn payload2(a: usize, b: u32) -> Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(8);
    bytes.extend_from_slice(&u32_of(a)?.to_le_bytes());
    bytes.extend_from_slice(&b.to_le_bytes());
    Ok(bytes)
}

pub(crate) fn append_log_activate(
    ftl: &mut BlockFtl,
    lbn: usize,
    log_block: usize,
    pbn: u32,
) -> Result<()> {
    append(ftl, KIND_LOG_ACTIVATE, &payload3(lbn, log_block, pbn)?)
}

pub(crate) fn append_log_claim(
    ftl: &mut BlockFtl,
    lbn: usize,
    offset: usize,
    page: u32,
) -> Result<()> {
    append(ftl, KIND_LOG_CLAIM, &payload3(lbn, offset, page)?)
}

pub(crate) fn append_log_commit(
    ftl: &mut BlockFtl,
    lbn: usize,
    offset: usize,
    page: u32,
) -> Result<()> {
    append(ftl, KIND_LOG_COMMIT, &payload3(lbn, offset, page)?)
}

pub(crate) fn append_merge_begin(ftl: &mut BlockFtl, lbn: usize, target: u32) -> Result<()> {
    append(ftl, KIND_MERGE_BEGIN, &payload2(lbn, target)?)
}

pub(crate) fn append_merge_commit(ftl: &mut BlockFtl, lbn: usize, target: u32) -> Result<()> {
    append(ftl, KIND_MERGE_COMMIT, &payload2(lbn, target)?)
}

pub(crate) fn append_erase_done(ftl: &mut BlockFtl, segment: u32) -> Result<()> {
    append(ftl, KIND_ERASE_DONE, &segment.to_le_bytes())
}

pub(crate) fn append_quarantine(ftl: &mut BlockFtl, segment: u32) -> Result<()> {
    append(ftl, KIND_QUARANTINE, &segment.to_le_bytes())
}
