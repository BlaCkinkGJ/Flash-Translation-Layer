use core::sync::atomic::Ordering;
use std::collections::HashSet;
use std::io;

use crate::bits;
use crate::device::PADDR_EMPTY;
use crate::ftl::page;
use crate::ftl::page::PageFtl;

use super::codec::{self, CheckpointBody, CheckpointHeader, ParseRecordError, RecordPayload};
use super::layout::{self, Layout};
use super::storage;
use super::JournalState;

/// Rebuild journal state from the newest valid checkpoint and the journal
/// prefix that follows it.
pub(super) fn recover(pgftl: &mut PageFtl) -> io::Result<JournalState> {
    let pages = pgftl.dev().pages_per_segment();
    let layout = layout::layout_for(pgftl.dev().nr_segments(), pages, pgftl.dev().page_size())
        .ok_or_else(codec::invalid_format)?;
    let CheckpointSelection { selected, invalid } = load_checkpoints(pgftl, &layout)?;
    let mut recovery =
        RecoveryState::new(selected, pgftl.map_entries(), layout.user_segments, pages);
    let replay = replay_records(pgftl, &layout, &mut recovery)?;

    if !replay.had_records && !recovery.have_checkpoint {
        invalid.map_or(Ok(()), Err)?;
    }

    recovery.resolve_pending_erases(pgftl)?;
    recovery.install_into(pgftl)?;
    let next_page = replay.next_page(pages);

    // With no records above the checkpoint, the journal is either stale, a
    // torn tail or a partially interrupted erase. Erase it so no programmed
    // page can sit below the next append. A fresh device with no checkpoint
    // and an erased first page needs no erase.
    replay
        .needs_erase(recovery.have_checkpoint)
        .then(|| {
            storage::erase_segment(pgftl, layout.journal_segment)
                .and_then(|()| storage::flush_device(pgftl))
        })
        .transpose()?;

    Ok(JournalState {
        checkpoint_slots: layout.checkpoint_slots,
        slot_segments: layout.slot_segments,
        journal_segment: layout.journal_segment,
        active_slot: recovery.active_slot,
        generation: recovery.generation,
        last_seq: replay.last_seq(recovery.base_seq),
        next_page,
        dirty: replay.had_records,
        broken: false,
        scratch: Vec::new(),
    })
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

/// Re-read pages after a corrupt tail and reject a valid newer record behind
/// it. That separates an incomplete tail from corruption in the middle of the
/// journal.
fn check_no_record_after(
    pgftl: &mut PageFtl,
    segment: usize,
    start: usize,
    base_seq: u64,
) -> io::Result<()> {
    let page_size = pgftl.dev().page_size();
    let pages = pgftl.dev().pages_per_segment();
    let mut buf = vec![0u8; page_size];
    (start..pages).try_fold(false, |done, page| {
        if done {
            return Ok(true);
        }
        storage::read_page(pgftl, segment, page, &mut buf)?;
        match codec::parse_record(&buf) {
            Err(ParseRecordError::Blank) => Ok(true),
            Err(ParseRecordError::UnsupportedVersion) => Err(codec::invalid_format()),
            Err(ParseRecordError::Invalid) => Ok(false),
            Ok(record) if record.seq > base_seq => Err(codec::corrupted()),
            Ok(_) => Ok(false),
        }
    })?;
    Ok(())
}

fn read_checkpoint_body(
    pgftl: &mut PageFtl,
    slot_start: usize,
    slot_segments: usize,
    pages: usize,
    page_size: usize,
    body_len: usize,
) -> io::Result<Option<Vec<u8>>> {
    let body_pages = body_len.div_ceil(page_size);
    if 1 + body_pages > slot_segments * pages {
        return Ok(None);
    }
    let (body, _) = (0..body_pages).try_fold(
        (Vec::with_capacity(body_len), vec![0u8; page_size]),
        |(mut body, mut page), index| -> io::Result<(Vec<u8>, Vec<u8>)> {
            let Some((segment, page_index)) =
                layout::slot_location(slot_start, slot_segments, pages, index + 1)
            else {
                return Ok((body, page));
            };
            storage::read_page(pgftl, segment, page_index, &mut page)?;
            let take = (body_len - body.len()).min(page_size);
            body.extend_from_slice(&page[..take]);
            Ok((body, page))
        },
    )?;
    Ok((body.len() == body_len).then_some(body))
}

fn read_checkpoint(
    pgftl: &mut PageFtl,
    slot: usize,
    slot_start: usize,
    slot_segments: usize,
) -> io::Result<SlotCheck> {
    let page_size = pgftl.dev().page_size();
    let pages = pgftl.dev().pages_per_segment();
    let mut header_page = vec![0u8; page_size];
    let Some((header_segment, header_index)) =
        layout::slot_location(slot_start, slot_segments, pages, 0)
    else {
        return Ok(SlotCheck::Invalid(codec::invalid_format()));
    };
    storage::read_page(pgftl, header_segment, header_index, &mut header_page)?;
    let header = match CheckpointHeader::decode(&header_page) {
        Ok(Some(header)) => header,
        Ok(None) => return Ok(SlotCheck::Empty),
        Err(err) => return Ok(SlotCheck::Invalid(err)),
    };

    let user = pgftl.user_segments();
    let pages = pgftl.dev().pages_per_segment();
    let entries = pgftl.map_entries();
    if header.nr_segments != pgftl.dev().nr_segments() as u64
        || header.user_segments != user as u64
        || header.pages_per_segment != pages as u64
        || header.entry_count != entries as u64
    {
        return Ok(SlotCheck::Invalid(codec::invalid_format()));
    }
    let expected_body = entries
        .checked_mul(4)
        .and_then(|value| value.checked_add(user * 4))
        .ok_or_else(codec::corrupted)?;
    if header.body_len != expected_body || header.alloc_segnum >= user as u64 {
        return Ok(SlotCheck::Invalid(codec::corrupted()));
    }
    let body = match read_checkpoint_body(
        pgftl,
        slot_start,
        slot_segments,
        pages,
        page_size,
        header.body_len,
    )? {
        Some(body) => body,
        None => return Ok(SlotCheck::Invalid(codec::corrupted())),
    };
    if !header.checksum_matches(&header_page, &body) {
        return Ok(SlotCheck::Invalid(codec::corrupted()));
    }
    let body = match CheckpointBody::decode(&body, entries, user, pages) {
        Ok(body) => body,
        Err(err) => return Ok(SlotCheck::Invalid(err)),
    };
    if let Err(err) = body.validate(user, pages) {
        return Ok(SlotCheck::Invalid(err));
    }

    Ok(SlotCheck::Valid(Checkpoint {
        slot,
        generation: header.generation,
        end_seq: header.end_seq,
        alloc_segnum: header.alloc_segnum,
        trans_map: body.trans_map,
        free_pages: body.free_pages,
    }))
}

struct CheckpointSelection {
    selected: Option<Checkpoint>,
    invalid: Option<io::Error>,
}

fn load_checkpoints(pgftl: &mut PageFtl, layout: &Layout) -> io::Result<CheckpointSelection> {
    layout.checkpoint_slots.iter().enumerate().try_fold(
        CheckpointSelection {
            selected: None,
            invalid: None,
        },
        |result, (slot, &slot_start)| {
            let check = read_checkpoint(pgftl, slot, slot_start, layout.slot_segments)?;
            Ok(match check {
                SlotCheck::Empty => result,
                SlotCheck::Invalid(err) => CheckpointSelection {
                    selected: result.selected,
                    invalid: result.invalid.or(Some(err)),
                },
                SlotCheck::Valid(checkpoint) => {
                    let replace = match &result.selected {
                        None => true,
                        Some(current) => {
                            checkpoint.generation > current.generation
                                || (checkpoint.generation == current.generation
                                    && checkpoint.slot > current.slot)
                        }
                    };
                    CheckpointSelection {
                        selected: replace.then_some(checkpoint).or(result.selected),
                        invalid: result.invalid,
                    }
                }
            })
        },
    )
}

struct RecoveryState {
    trans_map: Vec<u32>,
    used: Vec<usize>,
    pending: Vec<bool>,
    alloc: u64,
    base_seq: u64,
    generation: u64,
    active_slot: Option<usize>,
    have_checkpoint: bool,
    pages: usize,
}

impl RecoveryState {
    fn new(checkpoint: Option<Checkpoint>, entries: usize, user: usize, pages: usize) -> Self {
        match checkpoint {
            None => Self {
                trans_map: vec![PADDR_EMPTY; entries],
                used: vec![0; user],
                pending: vec![false; user],
                alloc: 0,
                base_seq: 0,
                generation: 0,
                active_slot: None,
                have_checkpoint: false,
                pages,
            },
            Some(checkpoint) => Self {
                used: checkpoint
                    .free_pages
                    .iter()
                    .map(|&free| pages - free as usize)
                    .collect(),
                trans_map: checkpoint.trans_map,
                pending: vec![false; user],
                alloc: checkpoint.alloc_segnum,
                base_seq: checkpoint.end_seq,
                generation: checkpoint.generation,
                active_slot: Some(checkpoint.slot),
                have_checkpoint: true,
                pages,
            },
        }
    }

    fn apply_record(&mut self, payload: RecordPayload) -> io::Result<()> {
        let user = self.used.len();
        match payload {
            RecordPayload::Claim { paddr } => self.apply_claim(paddr, user),
            RecordPayload::Commit { lpn, paddr } => self.apply_commit(lpn, paddr, user),
            RecordPayload::ClaimBatch { paddrs } => paddrs
                .into_iter()
                .try_for_each(|paddr| self.apply_claim(paddr, user)),
            RecordPayload::CommitBatch { entries } => entries
                .into_iter()
                .try_for_each(|entry| self.apply_commit(entry.lpn, entry.paddr, user)),
            RecordPayload::EraseBegin { segnum } => self
                .pending
                .get_mut(segnum)
                .map(|pending| *pending = true)
                .ok_or_else(codec::corrupted),
            RecordPayload::EraseDone { segnum } => self
                .pending
                .get_mut(segnum)
                .map(|pending| *pending = false)
                .ok_or_else(codec::corrupted)
                .inspect(|()| {
                    self.used[segnum] = 0;
                }),
        }
    }

    fn apply_claim(&mut self, paddr: u32, user: usize) -> io::Result<()> {
        let (segnum, pagenum) = codec::paddr_parts(paddr);
        if segnum >= user || pagenum >= self.pages {
            return Err(codec::corrupted());
        }
        let used = self.used[segnum];
        if pagenum > used {
            return Err(codec::corrupted());
        }
        if pagenum == used {
            self.used[segnum] += 1;
        }
        self.alloc = segnum as u64;
        Ok(())
    }

    fn apply_commit(&mut self, lpn: usize, paddr: u32, user: usize) -> io::Result<()> {
        if lpn >= self.trans_map.len() {
            return Err(codec::corrupted());
        }
        let (segnum, pagenum) = codec::paddr_parts(paddr);
        if segnum >= user || pagenum >= self.used[segnum] {
            return Err(codec::corrupted());
        }
        self.trans_map[lpn] = paddr;
        Ok(())
    }

    fn resolve_pending_erases(&mut self, pgftl: &mut PageFtl) -> io::Result<()> {
        let pending: Vec<usize> = self
            .pending
            .iter()
            .enumerate()
            .filter_map(|(segnum, &is_pending)| is_pending.then_some(segnum))
            .collect();
        pending.into_iter().try_for_each(|segnum| {
            let live = self
                .trans_map
                .iter()
                .any(|&paddr| paddr != PADDR_EMPTY && codec::paddr_parts(paddr).0 == segnum);
            if live {
                return Err(codec::corrupted());
            }
            storage::erase_segment(pgftl, segnum)?;
            storage::flush_device(pgftl)?;
            self.used[segnum] = 0;
            Ok(())
        })
    }

    fn install_into(&mut self, pgftl: &mut PageFtl) -> io::Result<()> {
        let user = self.used.len();
        let pages = self.pages;
        pgftl.trans_map = core::mem::take(&mut self.trans_map);
        self.used
            .iter()
            .enumerate()
            .for_each(|(segnum, &used_slots)| {
                page::core::segment_data_init(pgftl, segnum);
                let segment = &mut pgftl.segments[segnum];
                segment
                    .nr_free_pages
                    .store((pages - used_slots) as i32, Ordering::SeqCst);
                (0..used_slots).for_each(|page| {
                    bits::set_bit(&mut segment.use_bits, page as u64);
                });
            });
        let mapped: Vec<(usize, u32)> = pgftl
            .trans_map
            .iter()
            .copied()
            .enumerate()
            .filter(|&(_, paddr)| paddr != PADDR_EMPTY)
            .collect();
        let unique: HashSet<u32> = mapped.iter().map(|&(_, paddr)| paddr).collect();
        if unique.len() != mapped.len() {
            return Err(codec::corrupted());
        }
        mapped.iter().try_for_each(|&(_, paddr)| {
            let (segnum, pagenum) = codec::paddr_parts(paddr);
            if segnum >= user || pagenum >= pages || pagenum >= self.used[segnum] {
                return Err(codec::corrupted());
            }
            Ok(())
        })?;
        mapped.into_iter().for_each(|(lpn, paddr)| {
            let (segnum, _) = codec::paddr_parts(paddr);
            let segment = &mut pgftl.segments[segnum];
            segment.nr_valid_pages.fetch_add(1, Ordering::SeqCst);
            segment.lpn_list.push(lpn);
        });
        pgftl.alloc_segnum = self.alloc;
        pgftl.gc_list.clear();
        pgftl.gc_seg_bits.fill(0);
        pgftl.segments[..user]
            .iter()
            .enumerate()
            .filter_map(|(segnum, segment)| {
                let valid = segment.nr_valid_pages.load(Ordering::SeqCst);
                (segment.free_pages() == 0 && valid < pages as i32).then_some(segnum)
            })
            .collect::<Vec<_>>()
            .into_iter()
            .for_each(|segnum| {
                pgftl.gc_list.push(segnum);
                bits::set_bit(&mut pgftl.gc_seg_bits, segnum as u64);
            });
        Ok(())
    }
}

struct ReplayResult {
    expected: u64,
    last_valid: Option<usize>,
    had_records: bool,
    first_tail: Option<usize>,
    blank_tail: bool,
    journal_obsolete: bool,
    finished: bool,
}

impl ReplayResult {
    fn new(base_seq: u64) -> Self {
        Self {
            expected: base_seq + 1,
            last_valid: None,
            had_records: false,
            first_tail: None,
            blank_tail: false,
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
        let tail_is_programmed = match self.first_tail {
            None => false,
            Some(tail) => tail == last + 1 && !self.blank_tail,
        };
        (last + 1 + usize::from(tail_is_programmed)).min(pages)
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

fn replay_records(
    pgftl: &mut PageFtl,
    layout: &Layout,
    recovery: &mut RecoveryState,
) -> io::Result<ReplayResult> {
    let pages = pgftl.dev().pages_per_segment();
    let mut buf = vec![0u8; pgftl.dev().page_size()];
    let replay = (0..pages).try_fold(ReplayResult::new(recovery.base_seq), |replay, page| {
        if replay.finished {
            return Ok(replay);
        }
        storage::read_page(pgftl, layout.journal_segment, page, &mut buf)?;
        match codec::parse_record(&buf) {
            Err(ParseRecordError::Blank) => Ok(replay.with_blank_tail(page)),
            Err(ParseRecordError::UnsupportedVersion) => Err(codec::invalid_format()),
            Err(ParseRecordError::Invalid) => Ok(replay.with_tail(page)),
            Ok(record) if record.seq <= recovery.base_seq && recovery.have_checkpoint => {
                Ok(replay.with_obsolete_journal(page))
            }
            Ok(record) if record.seq != replay.expected => {
                if !recovery.have_checkpoint && !replay.had_records && record.seq != 1 {
                    return Err(codec::corrupted());
                }
                Ok(replay.with_tail(page))
            }
            Ok(record) => {
                recovery.apply_record(record.payload()?)?;
                Ok(replay.with_record(page))
            }
        }
    })?;
    replay
        .first_tail
        .filter(|_| !replay.blank_tail && !replay.journal_obsolete)
        .map_or(Ok(()), |tail| {
            check_no_record_after(pgftl, layout.journal_segment, tail + 1, recovery.base_seq)
        })?;
    Ok(replay)
}
