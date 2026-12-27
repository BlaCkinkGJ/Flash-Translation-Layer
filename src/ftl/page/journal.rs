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
//! erase and validates the rebuilt mapping before [`crate::ftl::page::core`]
//! returns from open. [`append`] writes one record with a device flush after
//! it. Multi-page writes and GC copies use claim and commit batch records so one
//! record page can carry many entries. [`compact`] writes a new checkpoint to
//! the inactive slot, flushes it, then erases and resets the journal.
//!
//! With the `no-journal` feature, the module keeps the same entry points and
//! returns success without reserving segments, reading state or writing
//! records.

use std::io;

use crate::device::device_address;
use crate::ftl::page::PageFtl;
use crate::pr_err;

mod codec;
mod layout;
mod recovery;
mod storage;
mod write;

/// Minimum reserved segments for a geometry whose checkpoint fits one segment.
#[cfg(test)]
pub(crate) const RESERVED_SEGMENTS: usize = 3;

const CRC32_INIT: u32 = 0xFFFF_FFFF;
const RECORD_MAGIC: u32 = 0x5046_4a31;
const RECORD_VERSION: u32 = 2;
const RECORD_HEADER_BYTES: usize = 28;

const KIND_CLAIM: u32 = 1;
const KIND_COMMIT: u32 = 2;
const KIND_ERASE_BEGIN: u32 = 3;
const KIND_ERASE_DONE: u32 = 4;
const KIND_CLAIM_BATCH: u32 = 5;
const KIND_COMMIT_BATCH: u32 = 6;

const CHECKPOINT_MAGIC: u32 = 0x5046_434b;
const CHECKPOINT_VERSION: u32 = 1;
const CHECKPOINT_HEADER_BYTES: usize = 72;

/// One commit batch entry pairing an LPN with its physical address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CommitEntry {
    pub(super) lpn: usize,
    pub(super) paddr: u32,
}

impl CommitEntry {
    #[must_use]
    pub(super) const fn new(lpn: usize, paddr: u32) -> Self {
        Self { lpn, paddr }
    }
}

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
    /// Reusable page buffer for encoding and writing one journal record.
    pub(crate) scratch: Vec<u8>,
}

/// Mark the attached journal unusable for further mutation.
pub(crate) fn mark_broken(pgftl: &mut PageFtl) {
    if let Some(journal) = pgftl.journal.as_mut() {
        journal.broken = true;
    }
}

/// Flush the attached journal and mark it broken when the device flush fails.
/// A directly built test FTL without a journal treats this as a no-op.
///
/// # Errors
/// Returns the backend's flush error or `EIO` when the device is not open.
pub(crate) fn flush_journal(pgftl: &mut PageFtl) -> io::Result<()> {
    if pgftl.journal.is_none() {
        return Ok(());
    }
    storage::flush_device(pgftl).map_err(|err| {
        mark_broken(pgftl);
        pr_err!("journal flush failed ({})", err);
        err
    })
}

/// Reserve the segments needed for journal and checkpoint slots.
pub(crate) fn reserved_segments(
    total_segments: usize,
    pages_per_segment: usize,
    page_size: usize,
) -> Option<usize> {
    layout::reserved_segments(total_segments, pages_per_segment, page_size)
}

/// Load the newest valid checkpoint, replay the journal and rebuild segment
/// metadata. Returns the journal state to attach to `pgftl`.
///
/// # Errors
/// `EINVAL` for unsupported format or geometry and `EIO` for a failed device
/// read or corrupt durable state. A fresh erased device opens empty.
pub(crate) fn recover(pgftl: &mut PageFtl) -> io::Result<Option<JournalState>> {
    recovery::recover(pgftl).map(Some)
}

/// Write a checkpoint covering the current in-memory state to the inactive
/// slot, then erase and reset the journal.
pub(crate) fn compact(pgftl: &mut PageFtl) -> io::Result<()> {
    let result = write::compact_inner(pgftl);
    if result.is_err() {
        mark_broken(pgftl);
    }
    result
}

/// Append one journal record and flush it. A failure marks the journal broken
/// so an in-memory state with an unknown durable tail is not used again. A
/// directly built test FTL without a journal treats this as a no-op.
pub(crate) fn append(pgftl: &mut PageFtl, kind: u32, payload: &[u8]) -> io::Result<()> {
    append_with(pgftl, kind, |area| {
        if payload.len() > area.len() {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        area[..payload.len()].copy_from_slice(payload);
        Ok(payload.len())
    })
}

/// Maximum pages one claim and commit batch pair can carry for `page_size`.
#[must_use]
pub(crate) fn batch_capacity(page_size: usize) -> usize {
    codec::commit_batch_capacity(page_size).min(codec::claim_batch_capacity(page_size))
}

/// Append one claim batch for `paddrs` and flush it.
///
/// # Errors
/// Returns `EINVAL` when the batch is empty or exceeds one page, or a journal
/// append or checkpoint error.
pub(crate) fn append_claim_batch(pgftl: &mut PageFtl, paddrs: &[u32]) -> io::Result<()> {
    write::append_claim_batch(pgftl, paddrs)
}

/// Append one commit batch mapping each entry and flush it.
///
/// # Errors
/// Returns `EINVAL` when the batch is empty or exceeds one page, when an LPN
/// does not fit `u32`, or a journal append error.
pub(crate) fn append_commit_batch(pgftl: &mut PageFtl, entries: &[CommitEntry]) -> io::Result<()> {
    write::append_commit_batch(pgftl, entries)
}

/// Append a claim record before programming `paddr`.
///
/// # Errors
/// Returns a journal append or checkpoint error.
pub(crate) fn append_claim(pgftl: &mut PageFtl, paddr: device_address) -> io::Result<()> {
    write::append_claim(pgftl, paddr)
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
    write::append_commit(pgftl, lpn, paddr)
}

/// Append the record written before erasing `segnum`.
///
/// # Errors
/// Returns `EINVAL` when the segment does not fit `u32`, or a journal append
/// error.
pub(crate) fn append_erase_begin(pgftl: &mut PageFtl, segnum: usize) -> io::Result<()> {
    write::append_erase_begin(pgftl, segnum)
}

/// Append the record written after erasing and resetting `segnum`.
///
/// # Errors
/// Returns `EINVAL` when the segment does not fit `u32`, or a journal append
/// error.
pub(crate) fn append_erase_done(pgftl: &mut PageFtl, segnum: usize) -> io::Result<()> {
    write::append_erase_done(pgftl, segnum)
}

/// Append a record whose payload `fill_payload` writes into the page buffer
/// and returns as a byte count. A failure marks the journal broken. A
/// directly built test FTL without a journal treats this as a no-op.
fn append_with(
    pgftl: &mut PageFtl,
    kind: u32,
    fill_payload: impl FnOnce(&mut [u8]) -> io::Result<usize>,
) -> io::Result<()> {
    if pgftl.journal.is_none() {
        return Ok(());
    }
    let mut scratch = pgftl
        .journal
        .as_mut()
        .map(|journal| core::mem::take(&mut journal.scratch))
        .unwrap_or_default();
    let result = write::append_inner(pgftl, kind, &mut scratch, fill_payload);
    if let Some(journal) = pgftl.journal.as_mut() {
        journal.scratch = scratch;
    }
    if result.is_err() {
        mark_broken(pgftl);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::codec::{ParseRecordError, RecordPayload};
    use super::*;
    use crate::device::test_flash::{CrashMode, Fault, TestFlash, TestFlashState};
    use crate::device::{device_address, Device, DeviceDirection, DEVICE_PAGE_SIZE};
    use crate::ftl::page;
    use crate::ftl::page::PageRequest;
    use crate::ftl::Ftl;
    use core::ffi::c_int;
    use std::sync::{Arc, Mutex};

    const NR_USER_SEGMENTS: usize = 12;
    const NR_SEGMENTS: usize = NR_USER_SEGMENTS + RESERVED_SEGMENTS;
    const PAGES_PER_SEGMENT: usize = 4;
    const FLAGS: c_int = libc::O_CREAT | libc::O_RDWR;

    struct Harness {
        pgftl: Box<PageFtl>,
    }

    impl Harness {
        fn try_open(state: Arc<Mutex<TestFlashState>>) -> Result<Self, c_int> {
            let mut pgftl = Box::new(PageFtl::new());
            pgftl.install_device(Device::new(TestFlash::new(state)));
            let ret = page::core::open_without_collector(&mut pgftl, None, FLAGS);
            (ret == 0).then_some(Self { pgftl }).ok_or(ret)
        }

        fn open_expect(state: Arc<Mutex<TestFlashState>>) -> Self {
            Self::try_open(state).expect("page FTL open")
        }

        fn write_byte(&mut self, lpn: usize, byte: u8) -> io::Result<()> {
            let mut data = vec![byte; DEVICE_PAGE_SIZE];
            let mut request =
                PageRequest::new(DeviceDirection::Write, lpn * DEVICE_PAGE_SIZE, &mut data);
            page::write::write_page(&mut self.pgftl, &mut request).map(|_| ())
        }

        fn write_buffer(&mut self, offset: usize, data: &mut [u8]) -> isize {
            Ftl::write(self.pgftl.as_mut(), data, offset)
        }

        fn read_page(&mut self, lpn: usize) -> Vec<u8> {
            let mut data = vec![0u8; DEVICE_PAGE_SIZE];
            let mut request =
                PageRequest::new(DeviceDirection::Read, lpn * DEVICE_PAGE_SIZE, &mut data);
            page::read::read_page(&self.pgftl, &mut request, true).expect("read page");
            data
        }

        fn do_gc(&mut self) -> io::Result<()> {
            page::gc::do_gc(&mut self.pgftl)
        }

        fn close(self) {
            let Self { mut pgftl } = self;
            let ret = page::core::close(&mut pgftl);
            assert_eq!(ret, 0);
        }

        fn abandon(self) {
            drop(self.pgftl);
        }
    }

    fn state_with(user_segments: usize, pages_per_segment: usize) -> Arc<Mutex<TestFlashState>> {
        Arc::new(Mutex::new(TestFlashState::new(
            user_segments + RESERVED_SEGMENTS,
            pages_per_segment,
        )))
    }

    fn fresh_state() -> Arc<Mutex<TestFlashState>> {
        state_with(NR_USER_SEGMENTS, PAGES_PER_SEGMENT)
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
            let layout = layout::layout_for(total, pages, page_size).expect("layout");
            let needed =
                layout::checkpoint_pages(layout.user_segments, pages, page_size).expect("pages");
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
        // Journal segment is the last reserved segment. Page 0 is the claim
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

    #[test]
    fn multi_page_write_batches_claim_and_commit_with_three_flushes() {
        let state = state_with(32, PAGES_PER_SEGMENT);
        let mut h = Harness::open_expect(state.clone());
        let mut data = vec![0x5au8; 128 * DEVICE_PAGE_SIZE];
        assert_eq!(
            h.write_buffer(0, &mut data),
            (128 * DEVICE_PAGE_SIZE) as isize
        );

        {
            let state = state.lock().expect("state lock");
            assert_eq!(state.writes, 128 + 2, "data pages and two batch records");
            assert_eq!(state.flushes, 3, "claim, data and commit phases");
            let journal_segment = state.nr_segments - 1;
            let claim =
                codec::parse_record(state.page(journal_segment, 0)).expect("claim batch record");
            assert_eq!(claim.seq, 1);
            let paddrs = match claim.payload().expect("claim batch payload") {
                RecordPayload::ClaimBatch { paddrs } => paddrs,
                _ => panic!("expected a claim batch"),
            };
            assert_eq!(paddrs.len(), 128);

            let commit =
                codec::parse_record(state.page(journal_segment, 1)).expect("commit batch record");
            assert_eq!(commit.seq, 2);
            let entries = match commit.payload().expect("commit batch payload") {
                RecordPayload::CommitBatch { entries } => entries,
                _ => panic!("expected a commit batch"),
            };
            assert_eq!(entries.len(), 128);
            assert!(entries
                .iter()
                .enumerate()
                .all(|(lpn, entry)| entry.lpn == lpn && entry.paddr == paddrs[lpn]));
            assert!(matches!(
                codec::parse_record(state.page(journal_segment, 2)),
                Err(ParseRecordError::Blank)
            ));
        }
        h.abandon();
    }

    #[test]
    fn gc_copy_batches_claim_and_commit_with_three_flushes() {
        let state = state_with(12, 8);
        let mut h = Harness::open_expect(state.clone());
        let mut data = vec![0x5au8; 8 * DEVICE_PAGE_SIZE];
        assert_eq!(
            h.write_buffer(0, &mut data),
            (8 * DEVICE_PAGE_SIZE) as isize
        );
        h.write_byte(0, 0xaa).expect("overwrite queues the segment");
        {
            let mut inner = state.lock().expect("state lock");
            inner.ops = 0;
            inner.writes = 0;
            inner.flushes = 0;
        }

        h.do_gc().expect("garbage collect");
        {
            let state = state.lock().expect("state lock");
            assert_eq!(state.flushes, 6, "three copy phases and three erase phases");
            assert_eq!(state.writes, 7 + 4, "seven data copies and four records");
            let journal_segment = state.nr_segments - 1;
            let claim =
                codec::parse_record(state.page(journal_segment, 4)).expect("claim batch record");
            let paddrs = match claim.payload().expect("claim batch payload") {
                RecordPayload::ClaimBatch { paddrs } => paddrs,
                _ => panic!("expected a claim batch"),
            };
            assert_eq!(paddrs.len(), 7);

            let commit =
                codec::parse_record(state.page(journal_segment, 5)).expect("commit batch record");
            let entries = match commit.payload().expect("commit batch payload") {
                RecordPayload::CommitBatch { entries } => entries,
                _ => panic!("expected a commit batch"),
            };
            assert_eq!(entries.len(), 7);
            assert!(entries
                .iter()
                .enumerate()
                .all(|(index, entry)| entry.lpn == 7 - index && entry.paddr == paddrs[index]));

            let erase_begin =
                codec::parse_record(state.page(journal_segment, 6)).expect("erase begin record");
            assert!(matches!(
                erase_begin.payload().expect("erase begin payload"),
                RecordPayload::EraseBegin { segnum: 0 }
            ));
            let erase_done =
                codec::parse_record(state.page(journal_segment, 7)).expect("erase done record");
            assert!(matches!(
                erase_done.payload().expect("erase done payload"),
                RecordPayload::EraseDone { segnum: 0 }
            ));
        }
        h.abandon();
    }

    #[test]
    fn single_page_write_uses_two_record_pages_and_three_flushes() {
        let state = fresh_state();
        let mut h = Harness::open_expect(state.clone());
        {
            let mut inner = state.lock().expect("state lock");
            inner.writes = 0;
            inner.flushes = 0;
        }
        h.write_byte(0, 0x42).expect("single page write");
        {
            let state = state.lock().expect("state lock");
            assert_eq!(state.writes, 1 + 2, "data page and two record pages");
            assert_eq!(state.flushes, 3, "claim, data and commit flushes");
            let journal_segment = state.nr_segments - 1;
            let claim = codec::parse_record(state.page(journal_segment, 0)).expect("claim record");
            assert!(matches!(
                claim.payload().expect("claim payload"),
                RecordPayload::Claim { .. }
            ));
            let commit =
                codec::parse_record(state.page(journal_segment, 1)).expect("commit record");
            assert!(matches!(
                commit.payload().expect("commit payload"),
                RecordPayload::Commit { lpn: 0, .. }
            ));
            assert!(matches!(
                codec::parse_record(state.page(journal_segment, 2)),
                Err(ParseRecordError::Blank)
            ));
        }
        h.abandon();
    }

    #[test]
    fn multi_page_write_larger_than_one_batch_splits_into_chunks() {
        let state = state_with(61, 34);
        let mut h = Harness::open_expect(state.clone());
        let limit = batch_capacity(DEVICE_PAGE_SIZE);
        assert_eq!(limit, 1020);
        let page_count = limit + 1;
        let mut data: Vec<u8> = (0..page_count)
            .flat_map(|lpn| {
                (0..DEVICE_PAGE_SIZE).map(move |offset| (lpn.wrapping_add(offset)) as u8)
            })
            .collect();
        {
            let mut inner = state.lock().expect("state lock");
            inner.writes = 0;
            inner.flushes = 0;
        }
        assert_eq!(
            h.write_buffer(0, &mut data),
            (page_count * DEVICE_PAGE_SIZE) as isize
        );
        {
            let state = state.lock().expect("state lock");
            assert_eq!(state.writes, page_count + 4, "data pages and four records");
            assert_eq!(state.flushes, 6, "three flushes per chunk");
            let journal_segment = state.nr_segments - 1;
            let first_claim =
                codec::parse_record(state.page(journal_segment, 0)).expect("first claim");
            let first_paddrs = match first_claim.payload().expect("first claim payload") {
                RecordPayload::ClaimBatch { paddrs } => paddrs,
                _ => panic!("expected a claim batch"),
            };
            assert_eq!(first_paddrs.len(), limit);
            let first_commit =
                codec::parse_record(state.page(journal_segment, 1)).expect("first commit");
            let first_entries = match first_commit.payload().expect("first commit payload") {
                RecordPayload::CommitBatch { entries } => entries,
                _ => panic!("expected a commit batch"),
            };
            assert_eq!(first_entries.len(), limit);
            assert!(first_entries
                .iter()
                .enumerate()
                .all(|(lpn, entry)| entry.lpn == lpn && entry.paddr == first_paddrs[lpn]));

            let second_claim =
                codec::parse_record(state.page(journal_segment, 2)).expect("second claim");
            let second_paddrs = match second_claim.payload().expect("second claim payload") {
                RecordPayload::ClaimBatch { paddrs } => paddrs,
                _ => panic!("expected a claim batch"),
            };
            assert_eq!(second_paddrs.len(), 1);
            let second_commit =
                codec::parse_record(state.page(journal_segment, 3)).expect("second commit");
            let second_entries = match second_commit.payload().expect("second commit payload") {
                RecordPayload::CommitBatch { entries } => entries,
                _ => panic!("expected a commit batch"),
            };
            assert_eq!(
                second_entries,
                vec![CommitEntry::new(limit, second_paddrs[0])]
            );
            assert!(matches!(
                codec::parse_record(state.page(journal_segment, 4)),
                Err(ParseRecordError::Blank)
            ));
        }
        h.abandon();

        let mut h = Harness::open_expect(state.clone());
        (0..page_count).for_each(|lpn| {
            let start = lpn * DEVICE_PAGE_SIZE;
            let page = h.read_page(lpn);
            assert_eq!(
                page.as_slice(),
                &data[start..start + DEVICE_PAGE_SIZE],
                "lpn {lpn}"
            );
        });
        h.close();
        assert_eq!(state.lock().expect("state lock").double_programs, 0);
    }

    #[test]
    fn compaction_between_batch_claim_and_commit_replays_cleanly() {
        let state = state_with(12, 5);
        let mut h = Harness::open_expect(state.clone());
        [0x11u8, 0x22, 0x33]
            .into_iter()
            .enumerate()
            .for_each(|(batch, byte)| {
                let mut data = vec![byte; 4 * DEVICE_PAGE_SIZE];
                let offset = batch * 4 * DEVICE_PAGE_SIZE;
                assert_eq!(
                    h.write_buffer(offset, &mut data),
                    (4 * DEVICE_PAGE_SIZE) as isize
                );
            });
        {
            let journal = h.pgftl.journal.as_ref().expect("attached journal");
            assert_eq!(journal.active_slot, Some(0), "compaction ran mid-batch");
            assert_eq!(journal.next_page, 1, "commit batch follows the checkpoint");
            let state = state.lock().expect("state lock");
            let journal_segment = state.nr_segments - 1;
            let commit = codec::parse_record(state.page(journal_segment, 0))
                .expect("commit batch after compaction");
            assert_eq!(commit.seq, 6);
            assert!(matches!(
                commit.payload().expect("commit payload"),
                RecordPayload::CommitBatch { entries } if entries.len() == 4
            ));
            assert!(matches!(
                codec::parse_record(state.page(journal_segment, 1)),
                Err(ParseRecordError::Blank)
            ));
        }
        h.abandon();

        let mut h = Harness::open_expect(state.clone());
        (0..12).for_each(|lpn| {
            let byte = match lpn / 4 {
                0 => 0x11,
                1 => 0x22,
                _ => 0x33,
            };
            verify_page(&mut h, lpn, byte);
        });
        h.write_byte(20, 0x44).expect("post-recovery write");
        verify_page(&mut h, 20, 0x44);
        h.close();

        let mut h = Harness::open_expect(state.clone());
        (0..12).for_each(|lpn| {
            let byte = match lpn / 4 {
                0 => 0x11,
                1 => 0x22,
                _ => 0x33,
            };
            verify_page(&mut h, lpn, byte);
        });
        verify_page(&mut h, 20, 0x44);
        h.close();
        assert_eq!(state.lock().expect("state lock").double_programs, 0);
    }

    #[test]
    fn partial_batch_failure_commits_prefix_and_requeues_remaining_pages() {
        let state = fresh_state();
        let mut h = Harness::open_expect(state.clone());
        let mut baseline = vec![0x77u8; 4 * DEVICE_PAGE_SIZE];
        assert_eq!(
            h.write_buffer(8 * DEVICE_PAGE_SIZE, &mut baseline),
            (4 * DEVICE_PAGE_SIZE) as isize
        );
        let failed_paddr = device_address::from_segment_page(1, 1).lpn;
        state.lock().expect("state lock").fail_write_once = Some(failed_paddr);
        let mut update = vec![0x11u8; 4 * DEVICE_PAGE_SIZE];
        assert_eq!(
            h.write_buffer(0, &mut update),
            DEVICE_PAGE_SIZE as isize,
            "only the programmed prefix is acknowledged"
        );
        verify_page(&mut h, 0, 0x11);
        (1..4).for_each(|lpn| {
            verify_page(&mut h, lpn, 0x00);
            assert_eq!(h.pgftl.trans_map[lpn], crate::device::PADDR_EMPTY);
        });
        assert_eq!(h.pgftl.segments[1].free_pages(), 0);
        assert_eq!(h.pgftl.segments[1].lpn_list.len(), 1);
        assert_eq!(h.pgftl.segments[1].use_bits[0] & 0xf, 0xf);
        assert!(h.pgftl.gc_list.contains(&1));
        assert!(crate::bits::get_bit(&h.pgftl.gc_seg_bits, 1));
        assert_eq!(state.lock().expect("state lock").fail_write_once, None);
        h.abandon();
        restore_power(&state);

        let mut h = Harness::open_expect(state.clone());
        verify_page(&mut h, 0, 0x11);
        (1..4).for_each(|lpn| verify_page(&mut h, lpn, 0x00));
        assert_eq!(h.pgftl.segments[1].free_pages(), 0);
        assert!(h.pgftl.gc_list.contains(&1));
        h.do_gc().expect("gc reclaims the unmapped suffix");
        assert_eq!(h.pgftl.segments[1].free_pages(), PAGES_PER_SEGMENT as i32);
        verify_page(&mut h, 0, 0x11);
        h.write_byte(20, 0x33).expect("post-recovery write");
        verify_page(&mut h, 20, 0x33);
        h.close();

        let mut h = Harness::open_expect(state.clone());
        verify_page(&mut h, 0, 0x11);
        (1..4).for_each(|lpn| verify_page(&mut h, lpn, 0x00));
        verify_page(&mut h, 20, 0x33);
        h.close();
        assert_eq!(state.lock().expect("state lock").double_programs, 0);
    }

    #[test]
    fn crash_during_batched_write_recovers_claim_without_commit_as_unmapped() {
        let cases = [(CrashMode::Dropped, 8), (CrashMode::Partial, 8)];
        for (mode, last_crash) in cases {
            for crash_at in 1..=last_crash {
                let state = fresh_state();
                let mut h = Harness::open_expect(state.clone());
                let mut baseline = vec![0x77u8; 4 * DEVICE_PAGE_SIZE];
                assert_eq!(
                    h.write_buffer(8 * DEVICE_PAGE_SIZE, &mut baseline),
                    (4 * DEVICE_PAGE_SIZE) as isize
                );
                {
                    let mut inner = state.lock().expect("state lock");
                    inner.ops = 0;
                    inner.fault = Some(Fault { crash_at, mode });
                }
                let mut update = vec![0x11u8; 4 * DEVICE_PAGE_SIZE];
                let _ = h.write_buffer(0, &mut update);
                h.abandon();
                restore_power(&state);

                let mut h = Harness::open_expect(state.clone());
                for lpn in 8..12 {
                    verify_page(&mut h, lpn, 0x77);
                }
                let first_page = h.read_page(0);
                let new_batch = first_page.iter().all(|&byte| byte == 0x11);
                let old_batch = first_page.iter().all(|&byte| byte == 0x00);
                assert!(
                    old_batch || new_batch,
                    "crash_at {crash_at} mode {mode:?} tore the batch"
                );
                if crash_at < 8 {
                    assert!(old_batch, "crash_at {crash_at} mode {mode:?} committed");
                }
                let expected_batch = if new_batch { 0x11 } else { 0x00 };
                for lpn in 0..4 {
                    verify_page(&mut h, lpn, expected_batch);
                }
                let free_pages = h.pgftl.segments[1].free_pages();
                assert!(
                    free_pages == 0 || free_pages == PAGES_PER_SEGMENT as i32,
                    "crash_at {crash_at} mode {mode:?} claimed pages: {free_pages}"
                );
                if old_batch && free_pages == 0 {
                    assert!(
                        h.pgftl.gc_list.contains(&1),
                        "crash_at {crash_at} mode {mode:?} queued"
                    );
                    assert!(crate::bits::get_bit(&h.pgftl.gc_seg_bits, 1));
                    h.do_gc().expect("reclaim the claimed segment");
                    assert_eq!(h.pgftl.segments[1].free_pages(), PAGES_PER_SEGMENT as i32);
                }
                if new_batch {
                    assert!(!h.pgftl.gc_list.contains(&1));
                }
                h.write_byte(20, 0x33).expect("post-recovery write");
                verify_page(&mut h, 20, 0x33);
                h.close();

                let mut h = Harness::open_expect(state.clone());
                for lpn in 8..12 {
                    verify_page(&mut h, lpn, 0x77);
                }
                for lpn in 0..4 {
                    verify_page(&mut h, lpn, expected_batch);
                }
                verify_page(&mut h, 20, 0x33);
                h.close();
                assert_eq!(
                    state.lock().expect("state lock").double_programs,
                    0,
                    "crash_at {crash_at} mode {mode:?}"
                );
            }
        }
    }

    #[test]
    fn torn_commit_batch_is_discarded_and_claimed_segments_are_queued() {
        let user_segments = 61;
        let pages_per_segment = 34;
        let state = state_with(user_segments, pages_per_segment);
        let mut h = Harness::open_expect(state.clone());
        let page_count = batch_capacity(DEVICE_PAGE_SIZE);
        let mut data = vec![0x5au8; page_count * DEVICE_PAGE_SIZE];
        {
            let mut inner = state.lock().expect("state lock");
            inner.ops = 0;
            inner.fault = Some(Fault {
                crash_at: page_count + 4,
                mode: CrashMode::Partial,
            });
        }
        assert_eq!(h.write_buffer(0, &mut data), 0);
        h.abandon();
        restore_power(&state);

        let mut h = Harness::open_expect(state.clone());
        verify_page(&mut h, 0, 0x00);
        let free_before = user_segments * pages_per_segment - page_count;
        assert_eq!(h.pgftl.free_pages(), free_before);
        assert_eq!(h.pgftl.gc_list.len(), page_count / pages_per_segment);
        h.do_gc().expect("gc reclaims a claimed segment");
        assert_eq!(h.pgftl.free_pages(), free_before + pages_per_segment);
        h.write_byte(0, 0x33).expect("post-recovery write");
        verify_page(&mut h, 0, 0x33);
        h.close();

        let mut h = Harness::open_expect(state.clone());
        verify_page(&mut h, 0, 0x33);
        verify_page(&mut h, 1, 0x00);
        h.close();
        assert_eq!(state.lock().expect("state lock").double_programs, 0);
    }

    #[test]
    fn commit_flush_crash_keeps_one_complete_batch_state() {
        let state = fresh_state();
        let mut h = Harness::open_expect(state.clone());
        let mut baseline = vec![0x77u8; 4 * DEVICE_PAGE_SIZE];
        assert_eq!(
            h.write_buffer(8 * DEVICE_PAGE_SIZE, &mut baseline),
            (4 * DEVICE_PAGE_SIZE) as isize
        );
        {
            let mut inner = state.lock().expect("state lock");
            inner.ops = 0;
            inner.fault = Some(Fault {
                crash_at: 9,
                mode: CrashMode::Dropped,
            });
        }
        let mut update = vec![0x11u8; 4 * DEVICE_PAGE_SIZE];
        assert_eq!(h.write_buffer(0, &mut update), 0);
        h.abandon();
        restore_power(&state);

        let mut h = Harness::open_expect(state.clone());
        for lpn in 8..12 {
            verify_page(&mut h, lpn, 0x77);
        }
        let pages: Vec<Vec<u8>> = (0..4).map(|lpn| h.read_page(lpn)).collect();
        let committed = pages
            .iter()
            .all(|page| page.iter().all(|&byte| byte == 0x11));
        let old = pages
            .iter()
            .all(|page| page.iter().all(|&byte| byte == 0x00));
        assert!(
            old || committed,
            "commit flush crash must keep one batch state"
        );
        h.write_byte(20, 0x33).expect("post-recovery write");
        verify_page(&mut h, 20, 0x33);
        h.close();

        let mut h = Harness::open_expect(state.clone());
        for lpn in 8..12 {
            verify_page(&mut h, lpn, 0x77);
        }
        (0..4).for_each(|lpn| {
            let page = h.read_page(lpn);
            let expected = if committed { 0x11 } else { 0x00 };
            assert!(
                page.iter().all(|&byte| byte == expected),
                "lpn {lpn} after second reopen"
            );
        });
        verify_page(&mut h, 20, 0x33);
        h.close();
        assert_eq!(state.lock().expect("state lock").double_programs, 0);
    }

    #[cfg(feature = "file")]
    mod file_backend {
        use super::*;
        use crate::device::file::FileDevice;
        use crate::device::{Device, DeviceDirection, DEVICE_PAGE_SIZE};
        use crate::ftl::page::{self, PageFtl, PageRequest};
        use std::ffi::CString;
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicUsize, Ordering};

        const OPEN_FLAGS: c_int = libc::O_CREAT | libc::O_RDWR;

        struct TempPath(PathBuf);

        impl TempPath {
            fn new(tag: &str) -> Self {
                static NEXT: AtomicUsize = AtomicUsize::new(0);
                let path = std::env::temp_dir().join(format!(
                    "ftl-journal-file-{}-{}-{}",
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

        fn open_file(name: &CString) -> Box<PageFtl> {
            let mut pgftl = Box::new(PageFtl::new());
            pgftl.install_device(Device::new(FileDevice::new()));
            assert_eq!(
                page::core::open_without_collector(&mut pgftl, Some(name.as_c_str()), OPEN_FLAGS,),
                0
            );
            pgftl
        }

        #[test]
        fn page_ftl_recovers_over_file_device() {
            let path = TempPath::new("ftl-recover");
            let name = path.cstring();

            let mut pgftl = open_file(&name);
            (0..2).for_each(|lpn| {
                let mut data = vec![0x20 + lpn as u8; DEVICE_PAGE_SIZE];
                let mut request =
                    PageRequest::new(DeviceDirection::Write, lpn * DEVICE_PAGE_SIZE, &mut data);
                assert_eq!(
                    page::write::write_page(&mut pgftl, &mut request).expect("write page"),
                    DEVICE_PAGE_SIZE
                );
            });
            // Abandon without the page FTL close: the journal alone must
            // recover.
            drop(pgftl);

            let mut pgftl = open_file(&name);
            (0..2).for_each(|lpn| {
                let mut data = vec![0u8; DEVICE_PAGE_SIZE];
                let mut request =
                    PageRequest::new(DeviceDirection::Read, lpn * DEVICE_PAGE_SIZE, &mut data);
                assert_eq!(
                    page::read::read_page(&pgftl, &mut request, true).expect("read page"),
                    DEVICE_PAGE_SIZE
                );
                assert!(data.iter().all(|&byte| byte == 0x20 + lpn as u8));
            });
            // Clean close writes a checkpoint and erases the journal.
            assert_eq!(page::core::close(&mut pgftl), 0);

            let mut pgftl = open_file(&name);
            (0..2).for_each(|lpn| {
                let mut data = vec![0u8; DEVICE_PAGE_SIZE];
                let mut request =
                    PageRequest::new(DeviceDirection::Read, lpn * DEVICE_PAGE_SIZE, &mut data);
                assert_eq!(
                    page::read::read_page(&pgftl, &mut request, true).expect("read page"),
                    DEVICE_PAGE_SIZE
                );
                assert!(data.iter().all(|&byte| byte == 0x20 + lpn as u8));
            });
            assert_eq!(page::core::close(&mut pgftl), 0);
        }
    }
}
