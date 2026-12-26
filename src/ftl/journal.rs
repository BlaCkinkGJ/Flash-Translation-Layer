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
//! erase and validates the rebuilt mapping before [`crate::ftl::page::page_core`]
//! returns from open. [`append`] writes one record with a device flush after
//! it. [`compact`] writes a new checkpoint to the inactive slot, flushes it,
//! then erases and resets the journal.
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
const RECORD_VERSION: u32 = 1;
const RECORD_HEADER_BYTES: usize = 28;

const KIND_CLAIM: u32 = 1;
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
    if pgftl.journal.is_none() {
        return Ok(());
    }
    let result = write::append_inner(pgftl, kind, payload);
    if result.is_err() {
        mark_broken(pgftl);
    }
    result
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::test_flash::{self, CrashMode, Fault, TestFlashState};
    use crate::device::{device, DeviceDirection, Request, DEVICE_PAGE_SIZE};
    use crate::ftl::page::gc as page_gc;
    use crate::ftl::page::page_core;
    use crate::ftl::page::read as page_read;
    use crate::ftl::page::write as page_write;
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

    #[cfg(feature = "file")]
    mod file_backend {
        use super::*;
        use crate::device::{
            device, ffi_device_module_exit, ffi_device_module_init, DeviceDirection, DeviceModule,
            Request, DEVICE_PAGE_SIZE,
        };
        use crate::ftl::page::{page_core, read as page_read, write as page_write, PageFtl};
        use core::ffi::c_void;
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

        fn init_device() -> *mut device {
            let mut dev: *mut device = core::ptr::null_mut();
            // SAFETY: `dev` is a writable out parameter and File names this
            // backend.
            let ret = unsafe { ffi_device_module_init(DeviceModule::File as u64, &mut dev, 0) };
            assert_eq!(ret, 0, "file device module init");
            assert!(!dev.is_null());
            dev
        }

        fn ftl_request(direction: DeviceDirection, sector: usize, data: &mut [u8]) -> Request {
            let mut request = Request::new().expect("allocate request");
            request.flag = direction.into();
            request.sector = sector;
            request.data_len = data.len();
            request.data = data.as_mut_ptr().cast::<c_void>();
            request.end_rq = None;
            request
        }

        #[test]
        fn page_ftl_recovers_over_file_device() {
            let path = TempPath::new("ftl-recover");
            let name = path.cstring();

            let dev = init_device();
            let mut pgftl = Box::new(PageFtl::new());
            pgftl.dev = dev;
            // SAFETY: `pgftl` is live and unmoved for the call, and `name` is
            // a C string.
            assert_eq!(
                unsafe {
                    page_core::open_without_collector(
                        core::ptr::addr_of_mut!(*pgftl),
                        name.as_ptr(),
                        OPEN_FLAGS,
                    )
                },
                0
            );
            for lpn in 0..2 {
                let mut data = vec![0x20 + lpn as u8; DEVICE_PAGE_SIZE];
                let mut request =
                    ftl_request(DeviceDirection::Write, lpn * DEVICE_PAGE_SIZE, &mut data);
                assert_eq!(
                    page_write::write_page(&mut pgftl, &mut request).expect("write page"),
                    DEVICE_PAGE_SIZE
                );
            }
            // Abandon without the page FTL close: the journal alone must
            // recover.
            drop(pgftl);
            // SAFETY: no FTL uses the device now.
            assert_eq!(unsafe { ffi_device_module_exit(dev) }, 0);

            let dev = init_device();
            let mut pgftl = Box::new(PageFtl::new());
            pgftl.dev = dev;
            // SAFETY: `pgftl` is live and unmoved for the call, and `name` is
            // a C string.
            assert_eq!(
                unsafe {
                    page_core::open_without_collector(
                        core::ptr::addr_of_mut!(*pgftl),
                        name.as_ptr(),
                        OPEN_FLAGS,
                    )
                },
                0
            );
            for lpn in 0..2 {
                let mut data = vec![0u8; DEVICE_PAGE_SIZE];
                let mut request =
                    ftl_request(DeviceDirection::Read, lpn * DEVICE_PAGE_SIZE, &mut data);
                assert_eq!(
                    page_read::read_page(&mut pgftl, &mut request).expect("read page"),
                    DEVICE_PAGE_SIZE
                );
                assert!(data.iter().all(|&byte| byte == 0x20 + lpn as u8));
            }
            // Clean close writes a checkpoint and erases the journal.
            // SAFETY: `pgftl` is live and no collector thread exists.
            assert_eq!(
                unsafe { page_core::close(core::ptr::addr_of_mut!(*pgftl)) },
                0
            );
            // SAFETY: the FTL closed the device and no request is in flight.
            assert_eq!(unsafe { ffi_device_module_exit(dev) }, 0);

            let dev = init_device();
            let mut pgftl = Box::new(PageFtl::new());
            pgftl.dev = dev;
            // SAFETY: `pgftl` is live and unmoved for the call, and `name` is
            // a C string.
            assert_eq!(
                unsafe {
                    page_core::open_without_collector(
                        core::ptr::addr_of_mut!(*pgftl),
                        name.as_ptr(),
                        OPEN_FLAGS,
                    )
                },
                0
            );
            for lpn in 0..2 {
                let mut data = vec![0u8; DEVICE_PAGE_SIZE];
                let mut request =
                    ftl_request(DeviceDirection::Read, lpn * DEVICE_PAGE_SIZE, &mut data);
                assert_eq!(
                    page_read::read_page(&mut pgftl, &mut request).expect("read page"),
                    DEVICE_PAGE_SIZE
                );
                assert!(data.iter().all(|&byte| byte == 0x20 + lpn as u8));
            }
            // SAFETY: `pgftl` is live and no collector thread exists.
            assert_eq!(
                unsafe { page_core::close(core::ptr::addr_of_mut!(*pgftl)) },
                0
            );
            // SAFETY: the FTL closed the device and no request is in flight.
            assert_eq!(unsafe { ffi_device_module_exit(dev) }, 0);
        }
    }
}
