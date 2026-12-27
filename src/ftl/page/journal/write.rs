use std::io;

use crate::device::device_address;
use crate::ftl::page::PageFtl;

use super::codec::{self, CheckpointBody, CheckpointHeader};
use super::layout;
use super::storage;
use super::{
    CHECKPOINT_HEADER_BYTES, KIND_CLAIM, KIND_CLAIM_BATCH, KIND_COMMIT, KIND_COMMIT_BATCH,
    KIND_ERASE_BEGIN, KIND_ERASE_DONE, RECORD_HEADER_BYTES,
};

fn write_checkpoint(
    pgftl: &mut PageFtl,
    slot_start: usize,
    slot_segments: usize,
    generation: u64,
    end_seq: u64,
) -> io::Result<()> {
    let page_size = pgftl.dev().page_size();
    let pages = pgftl.dev().pages_per_segment();
    let user = pgftl.user_segments();
    let body = CheckpointBody {
        trans_map: pgftl.trans_map[..pgftl.map_entries()].to_vec(),
        free_pages: pgftl.segments[..user]
            .iter()
            .map(|segment| segment.free_pages().clamp(0, pages as i32) as u32)
            .collect(),
    }
    .encode();
    let body_pages = body.len().div_ceil(page_size);
    if 1 + body_pages > slot_segments * pages {
        return Err(io::Error::from_raw_os_error(libc::ENOSPC));
    }
    let header = CheckpointHeader::new(pgftl, generation, end_seq, body.len()).encode(&body);

    (slot_start..slot_start + slot_segments)
        .try_for_each(|segment| storage::erase_segment(pgftl, segment))?;
    storage::flush_device(pgftl)?;
    body.chunks(page_size)
        .enumerate()
        .try_for_each(|(index, chunk)| {
            let Some((segment, page_index)) =
                layout::slot_location(slot_start, slot_segments, pages, index + 1)
            else {
                return Err(io::Error::from_raw_os_error(libc::ENOSPC));
            };
            let page_buffer: Vec<u8> = chunk
                .iter()
                .copied()
                .chain(std::iter::repeat_n(0, page_size - chunk.len()))
                .collect();
            storage::write_page(pgftl, segment, page_index, &page_buffer)
        })?;
    storage::flush_device(pgftl)?;
    let header_page: Vec<u8> = header
        .into_iter()
        .chain(std::iter::repeat_n(0, page_size - CHECKPOINT_HEADER_BYTES))
        .collect();
    let Some((segment, page_index)) = layout::slot_location(slot_start, slot_segments, pages, 0)
    else {
        return Err(io::Error::from_raw_os_error(libc::ENOSPC));
    };
    storage::write_page(pgftl, segment, page_index, &header_page)?;
    storage::flush_device(pgftl)?;
    Ok(())
}

pub(super) fn compact_inner(pgftl: &mut PageFtl) -> io::Result<()> {
    let pages = pgftl.dev().pages_per_segment();
    let (checkpoint_slots, slot_segments, journal_segment, active_slot, generation, last_seq) = {
        let journal = pgftl
            .journal
            .as_ref()
            .expect("journal state stays attached during compaction");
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

    let result =
        storage::erase_segment(pgftl, journal_segment).and_then(|()| storage::flush_device(pgftl));
    let journal = pgftl
        .journal
        .as_mut()
        .expect("journal state stays attached during compaction");
    journal.next_page = if result.is_ok() { 0 } else { pages };
    journal.dirty = false;
    result
}

pub(super) fn append_inner<F>(
    pgftl: &mut PageFtl,
    kind: u32,
    scratch: &mut Vec<u8>,
    fill_payload: F,
) -> io::Result<()>
where
    F: FnOnce(&mut [u8]) -> io::Result<usize>,
{
    let pages = pgftl.dev().pages_per_segment();
    let page_size = pgftl.dev().page_size();
    let needs_compact = {
        let journal = pgftl
            .journal
            .as_ref()
            .expect("journal state stays attached during append");
        if journal.broken {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        journal.next_page >= pages
    };
    if needs_compact {
        super::compact(pgftl)?;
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
    if scratch.len() != page_size {
        scratch.resize(page_size, 0);
    }
    let payload_len = fill_payload(&mut scratch[RECORD_HEADER_BYTES..])?;
    codec::finish_record(scratch, seq, kind, payload_len)?;
    storage::write_page(pgftl, journal_segment, page, scratch)?;
    storage::flush_device(pgftl)?;
    let journal = pgftl
        .journal
        .as_mut()
        .expect("journal state stays attached during append");
    journal.next_page = page + 1;
    journal.last_seq = seq;
    journal.dirty = true;
    Ok(())
}

pub(super) fn append_claim(pgftl: &mut PageFtl, paddr: device_address) -> io::Result<()> {
    super::append(pgftl, KIND_CLAIM, &paddr.lpn.to_le_bytes())
}

pub(super) fn append_commit(
    pgftl: &mut PageFtl,
    lpn: usize,
    paddr: device_address,
) -> io::Result<()> {
    let lpn = u32::try_from(lpn).map_err(|_| codec::invalid_format())?;
    let mut payload = [0u8; 8];
    payload[..4].copy_from_slice(&lpn.to_le_bytes());
    payload[4..].copy_from_slice(&paddr.lpn.to_le_bytes());
    super::append(pgftl, KIND_COMMIT, &payload)
}

pub(super) fn append_claim_batch(pgftl: &mut PageFtl, paddrs: &[u32]) -> io::Result<()> {
    super::append_with(pgftl, KIND_CLAIM_BATCH, |payload| {
        codec::encode_claim_batch_payload(payload, paddrs)
    })
}

pub(super) fn append_commit_batch(
    pgftl: &mut PageFtl,
    lpns: &[usize],
    paddrs: &[u32],
) -> io::Result<()> {
    super::append_with(pgftl, KIND_COMMIT_BATCH, |payload| {
        codec::encode_commit_batch_payload(payload, lpns, paddrs)
    })
}

pub(super) fn append_erase_begin(pgftl: &mut PageFtl, segnum: usize) -> io::Result<()> {
    let segnum = u32::try_from(segnum).map_err(|_| codec::invalid_format())?;
    super::append(pgftl, KIND_ERASE_BEGIN, &segnum.to_le_bytes())
}

pub(super) fn append_erase_done(pgftl: &mut PageFtl, segnum: usize) -> io::Result<()> {
    let segnum = u32::try_from(segnum).map_err(|_| codec::invalid_format())?;
    super::append(pgftl, KIND_ERASE_DONE, &segnum.to_le_bytes())
}
