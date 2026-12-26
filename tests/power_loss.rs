//! Process-kill recovery tests over a file-backed persistent flash.
//!
//! The parent test spawns this test binary as a child worker. The worker
//! installs [`FileFlash`] over a formatted file, drives Page FTL writes and GC,
//! and the backend kills the process with `SIGKILL` at one exact mutating
//! device operation boundary. The parent then spawns a verifier worker over
//! the same file and checks every acknowledged page byte for byte.
#![cfg(all(unix, not(feature = "no-journal")))]

use core::ffi::{c_char, c_int, c_void};
use core::mem::MaybeUninit;
use core::slice;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{self, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ftl_rust::device::{
    device, device_address, device_request, DeviceDirection, DeviceOperations, Request,
    DEVICE_PAGE_SIZE, PADDR_EMPTY,
};
use ftl_rust::ftl::page::{
    gc as page_gc, page_core, read as page_read, write as page_write, PageFtl,
};

const NR_USER_SEGMENTS: usize = 12;
const NR_SEGMENTS: usize = NR_USER_SEGMENTS + 3;
const PAGES_PER_SEGMENT: usize = 4;
const FLAGS: c_int = libc::O_CREAT | libc::O_RDWR;

const HEADER_BYTES: usize = 4096;
const MAGIC: u64 = 0x4654_4c50_4f57_4552;
const OFFSET_MAGIC: u64 = 0;
const OFFSET_SEGMENTS: u64 = 8;
const OFFSET_PAGES_PER_SEGMENT: u64 = 16;
const OFFSET_PAGE_SIZE: u64 = 24;
const OFFSET_DOUBLE_PROGRAMS: u64 = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CrashMode {
    Dropped,
    Partial,
}

#[derive(Clone, Copy, Debug)]
struct Fault {
    crash_at: usize,
    mode: CrashMode,
}

#[derive(Default)]
struct Stats {
    ops: AtomicUsize,
}

struct FileFlashState {
    file: File,
    pages: Vec<u8>,
    programmed: Vec<u8>,
    dirty_pages: Vec<bool>,
    meta_dirty: bool,
    double_programs: u64,
    ops: usize,
    fault: Option<Fault>,
    crashed: bool,
    data_offset: u64,
    nr_segments: usize,
    pages_per_segment: usize,
    page_size: usize,
}

impl FileFlashState {
    fn index(&self, segment: usize, page: usize) -> usize {
        segment * self.pages_per_segment + page
    }
}

struct FileFlash {
    state: Mutex<FileFlashState>,
    stats: Arc<Stats>,
}

fn write_u64(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn align_up(value: usize, align: usize) -> usize {
    value.div_ceil(align) * align
}

fn format_flash(
    path: &Path,
    nr_segments: usize,
    pages_per_segment: usize,
    page_size: usize,
) -> io::Result<()> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    let mut header = vec![0u8; HEADER_BYTES];
    write_u64(&mut header, OFFSET_MAGIC as usize, MAGIC);
    write_u64(&mut header, OFFSET_SEGMENTS as usize, nr_segments as u64);
    write_u64(
        &mut header,
        OFFSET_PAGES_PER_SEGMENT as usize,
        pages_per_segment as u64,
    );
    write_u64(&mut header, OFFSET_PAGE_SIZE as usize, page_size as u64);
    file.write_all_at(&header, 0)?;
    let page_count = nr_segments * pages_per_segment;
    let data_offset = align_up(HEADER_BYTES + page_count, 4096);
    let total = data_offset + page_count * page_size;
    file.set_len(total as u64)?;
    file.sync_all()?;
    Ok(())
}

fn read_double_programs(path: &Path) -> u64 {
    let file = File::open(path).expect("open flash header");
    let mut bytes = [0u8; 8];
    file.read_exact_at(&mut bytes, OFFSET_DOUBLE_PROGRAMS)
        .expect("read double-program counter");
    u64::from_le_bytes(bytes)
}

impl FileFlash {
    fn new(path: &Path, fault: Option<Fault>, stats: Arc<Stats>) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let mut header = vec![0u8; HEADER_BYTES];
        file.read_exact_at(&mut header, 0)?;
        if read_u64(&header, OFFSET_MAGIC as usize) != MAGIC {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad magic"));
        }
        let nr_segments = read_u64(&header, OFFSET_SEGMENTS as usize) as usize;
        let pages_per_segment = read_u64(&header, OFFSET_PAGES_PER_SEGMENT as usize) as usize;
        let page_size = read_u64(&header, OFFSET_PAGE_SIZE as usize) as usize;
        let double_programs = read_u64(&header, OFFSET_DOUBLE_PROGRAMS as usize);
        if nr_segments == 0 || pages_per_segment == 0 || page_size != DEVICE_PAGE_SIZE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad geometry"));
        }
        let page_count = nr_segments * pages_per_segment;
        let data_offset = align_up(HEADER_BYTES + page_count, 4096) as u64;
        let mut programmed = vec![0u8; page_count];
        file.read_exact_at(&mut programmed, HEADER_BYTES as u64)?;
        let mut pages = vec![0u8; page_count * page_size];
        file.read_exact_at(&mut pages, data_offset)?;
        Ok(Self {
            state: Mutex::new(FileFlashState {
                file,
                pages,
                programmed,
                dirty_pages: vec![false; page_count],
                meta_dirty: false,
                double_programs,
                ops: 0,
                fault,
                crashed: false,
                data_offset,
                nr_segments,
                pages_per_segment,
                page_size,
            }),
            stats,
        })
    }
}

fn kill_now() -> ! {
    // SAFETY: `getpid` and `kill` take plain integer arguments and SIGKILL
    // cannot be ignored, so this process exits here.
    unsafe {
        libc::kill(libc::getpid(), libc::SIGKILL);
    }
    loop {
        std::thread::park();
    }
}

fn fault_fires(state: &mut FileFlashState, stats: &Stats) -> Option<CrashMode> {
    if state.crashed {
        return Some(CrashMode::Dropped);
    }
    state.ops += 1;
    stats.ops.store(state.ops, Ordering::SeqCst);
    let fault = state.fault?;
    if state.ops == fault.crash_at {
        state.crashed = true;
        Some(fault.mode)
    } else {
        None
    }
}

fn locate(state: &FileFlashState, paddr: device_address) -> Option<(usize, usize)> {
    if paddr.lpn == PADDR_EMPTY {
        return None;
    }
    let segment = paddr.block() as usize;
    let page = paddr.segment_page() as usize;
    if segment >= state.nr_segments || page >= state.pages_per_segment {
        return None;
    }
    Some((segment, page))
}

fn persist_dirty(state: &mut FileFlashState) -> io::Result<()> {
    if state.meta_dirty {
        state
            .file
            .write_all_at(&state.programmed, HEADER_BYTES as u64)?;
        state.meta_dirty = false;
    }
    let page_size = state.page_size;
    for index in 0..state.dirty_pages.len() {
        if !state.dirty_pages[index] {
            continue;
        }
        let start = index * page_size;
        let offset = state.data_offset + start as u64;
        state
            .file
            .write_all_at(&state.pages[start..start + page_size], offset)?;
        state.dirty_pages[index] = false;
    }
    state.file.sync_data()?;
    Ok(())
}

fn persist_double_program(state: &mut FileFlashState) {
    state.double_programs += 1;
    let _ = state
        .file
        .write_all_at(&state.double_programs.to_le_bytes(), OFFSET_DOUBLE_PROGRAMS);
    let _ = state.file.sync_data();
}

fn persist_partial_write(state: &mut FileFlashState, index: usize, source: &[u8]) {
    let page_size = state.page_size;
    let offset = state.data_offset + (index * page_size) as u64;
    let mut page = vec![0u8; page_size];
    let _ = state.file.read_exact_at(&mut page, offset);
    let half = page_size / 2;
    page[..half].copy_from_slice(&source[..half]);
    let _ = state.file.write_all_at(&page, offset);
    let programmed = [1u8];
    let _ = state
        .file
        .write_all_at(&programmed, HEADER_BYTES as u64 + index as u64);
    let _ = state.file.sync_data();
}

fn persist_partial_erase(state: &mut FileFlashState, segment: usize) {
    let page_size = state.page_size;
    let zeros = vec![0u8; page_size];
    for page in 0..state.pages_per_segment / 2 {
        let index = state.index(segment, page);
        let offset = state.data_offset + (index * page_size) as u64;
        let _ = state.file.write_all_at(&zeros, offset);
        let cleared = [0u8];
        let _ = state
            .file
            .write_all_at(&cleared, HEADER_BYTES as u64 + index as u64);
    }
    let _ = state.file.sync_data();
}

impl DeviceOperations for FileFlash {
    unsafe fn open(&self, dev: *mut device, _name: *const c_char, _flags: c_int) -> c_int {
        let state = self.state.lock().expect("file flash state lock");
        // SAFETY: `dev` is the live device this backend was installed into.
        unsafe {
            (*dev).info.nr_bus = 1;
            (*dev).info.nr_chips = 1;
            (*dev).info.package.block.nr_pages = state.pages_per_segment;
            (*dev).info.package.block.page.size = state.page_size;
            (*dev).info.package.nr_blocks = state.nr_segments;
            (*dev).badseg_bitmap = core::ptr::null_mut();
        }
        0
    }

    unsafe fn write(&self, _dev: *mut device, request: *mut device_request) -> isize {
        let mut state = self.state.lock().expect("file flash state lock");
        // SAFETY: `request` is a live request for this call.
        let request = unsafe { &mut *request };
        if request.data.is_null() || request.direction() != Some(DeviceDirection::Write) {
            return -(libc::EINVAL as isize);
        }
        if request.data_len != state.page_size {
            return -(libc::EINVAL as isize);
        }
        let Some((segment, page)) = locate(&state, request.paddr) else {
            return -(libc::EINVAL as isize);
        };
        let page_size = state.page_size;
        // SAFETY: the request contract gives `data` `data_len` readable bytes.
        let source = unsafe { slice::from_raw_parts(request.data as *const u8, page_size) };
        let index = state.index(segment, page);
        if state.programmed[index] != 0 {
            persist_double_program(&mut state);
            return -(libc::EINVAL as isize);
        }
        if let Some(mode) = fault_fires(&mut state, &self.stats) {
            if mode == CrashMode::Partial {
                persist_partial_write(&mut state, index, source);
            }
            kill_now();
        }
        state.programmed[index] = 1;
        state.meta_dirty = true;
        state.pages[index * page_size..(index + 1) * page_size].copy_from_slice(source);
        state.dirty_pages[index] = true;
        // SAFETY: `request` is live and its callback, when present, is valid.
        if let Some(end_rq) = request.end_rq {
            unsafe { end_rq(request) };
        }
        page_size as isize
    }

    unsafe fn read(&self, _dev: *mut device, request: *mut device_request) -> isize {
        let state = self.state.lock().expect("file flash state lock");
        // SAFETY: `request` is a live request for this call.
        let request = unsafe { &mut *request };
        if request.data.is_null() || request.direction() != Some(DeviceDirection::Read) {
            return -(libc::EINVAL as isize);
        }
        if request.data_len != state.page_size {
            return -(libc::EINVAL as isize);
        }
        let Some((segment, page)) = locate(&state, request.paddr) else {
            return -(libc::EINVAL as isize);
        };
        let page_size = state.page_size;
        let index = state.index(segment, page);
        // SAFETY: the request contract gives `data` `data_len` writable bytes.
        let destination = unsafe { slice::from_raw_parts_mut(request.data as *mut u8, page_size) };
        destination.copy_from_slice(&state.pages[index * page_size..(index + 1) * page_size]);
        // SAFETY: `request` is live and its callback, when present, is valid.
        if let Some(end_rq) = request.end_rq {
            unsafe { end_rq(request) };
        }
        page_size as isize
    }

    unsafe fn erase(&self, _dev: *mut device, request: *mut device_request) -> c_int {
        let mut state = self.state.lock().expect("file flash state lock");
        // SAFETY: `request` is a live request for this call.
        let request = unsafe { &mut *request };
        if request.direction() != Some(DeviceDirection::Erase) {
            return -libc::EINVAL;
        }
        let segment = request.paddr.block() as usize;
        if segment >= state.nr_segments {
            return -libc::EINVAL;
        }
        if let Some(mode) = fault_fires(&mut state, &self.stats) {
            if mode == CrashMode::Partial {
                persist_partial_erase(&mut state, segment);
            }
            kill_now();
        }
        let page_size = state.page_size;
        for page in 0..state.pages_per_segment {
            let index = state.index(segment, page);
            state.programmed[index] = 0;
            state.pages[index * page_size..(index + 1) * page_size].fill(0);
            state.dirty_pages[index] = true;
        }
        state.meta_dirty = true;
        // SAFETY: `request` is live and its callback, when present, is valid.
        if let Some(end_rq) = request.end_rq {
            unsafe { end_rq(request) };
        }
        0
    }

    unsafe fn close(&self, _dev: *mut device) -> c_int {
        0
    }

    unsafe fn flush(&self, _dev: *mut device) -> c_int {
        let mut state = self.state.lock().expect("file flash state lock");
        if let Some(mode) = fault_fires(&mut state, &self.stats) {
            if mode == CrashMode::Partial {
                let _ = persist_dirty(&mut state);
            }
            kill_now();
        }
        match persist_dirty(&mut state) {
            Ok(()) => 0,
            Err(_) => -libc::EIO,
        }
    }
}

fn test_device(path: &Path, fault: Option<Fault>, stats: Arc<Stats>) -> *mut device {
    let backend = FileFlash::new(path, fault, stats).expect("open file flash");
    let mut dev = Box::new(unsafe { MaybeUninit::<device>::zeroed().assume_init() });
    // SAFETY: `dev` is a fresh zeroed device with no backend installed yet.
    unsafe { dev.install_backend(backend) };
    Box::into_raw(dev)
}

struct Ftl {
    pgftl: Box<PageFtl>,
}

impl Ftl {
    fn open(path: &Path, fault: Option<Fault>, stats: Arc<Stats>) -> Self {
        let dev = test_device(path, fault, stats);
        let mut pgftl = Box::new(PageFtl::new());
        pgftl.dev = dev;
        // SAFETY: `pgftl` is live and unmoved for the call.
        let ret =
            unsafe { page_core::open(core::ptr::addr_of_mut!(*pgftl), core::ptr::null(), FLAGS) };
        assert_eq!(ret, 0, "page FTL open");
        Self { pgftl }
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
        let mut request = Request::new().expect("allocate read request");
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
}

fn side_path(flash: &Path, suffix: &str) -> PathBuf {
    let mut value = flash.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

struct Tracker {
    flash: PathBuf,
}

impl Tracker {
    fn new(flash: &Path) -> Self {
        let tracker = Self {
            flash: flash.to_path_buf(),
        };
        tracker.idle();
        tracker
    }

    fn idle(&self) {
        fs::write(side_path(&self.flash, ".progress"), "none\n").expect("write progress");
    }

    fn begin(&self, lpn: usize, old: Option<u8>, new: u8) {
        let old = old.map_or_else(|| "-1".to_string(), |byte| byte.to_string());
        fs::write(
            side_path(&self.flash, ".progress"),
            format!("{lpn} {old} {new}\n"),
        )
        .expect("write inflight progress");
    }

    fn acked(&self, lpn: usize, byte: u8) {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(side_path(&self.flash, ".ack"))
            .expect("open ack file");
        writeln!(file, "{lpn} {byte}").expect("write ack");
        self.idle();
    }
}

fn run_scenario(h: &mut Ftl, tracker: Option<&Tracker>) {
    let mut acked: Vec<Option<u8>> = vec![None; 16];
    let writes = [(0usize, 0x10u8), (1, 0x11), (2, 0x12), (3, 0x13), (0, 0x20)];
    for (lpn, value) in writes {
        if let Some(tracker) = tracker {
            tracker.begin(lpn, acked[lpn], value);
        }
        h.write_byte(lpn, value).expect("write page");
        acked[lpn] = Some(value);
        if let Some(tracker) = tracker {
            tracker.acked(lpn, value);
        }
    }
    h.do_gc().expect("garbage collect");
    if let Some(tracker) = tracker {
        tracker.begin(4, None, 0x30);
    }
    h.write_byte(4, 0x30).expect("write after gc");
    if let Some(tracker) = tracker {
        tracker.acked(4, 0x30);
    }
}

fn verify_after_crash(h: &mut Ftl, flash: &Path) {
    let acks = fs::read_to_string(side_path(flash, ".ack")).unwrap_or_default();
    let mut acked: BTreeMap<usize, u8> = BTreeMap::new();
    for line in acks.lines() {
        let mut fields = line.split_whitespace();
        let lpn: usize = fields
            .next()
            .expect("ack lpn")
            .parse()
            .expect("ack lpn int");
        let byte: u8 = fields
            .next()
            .expect("ack byte")
            .parse()
            .expect("ack byte int");
        acked.insert(lpn, byte);
    }
    let progress = fs::read_to_string(side_path(flash, ".progress")).expect("progress file");
    let fields: Vec<&str> = progress.split_whitespace().collect();
    let inflight = if fields.first() == Some(&"none") {
        None
    } else {
        let lpn: usize = fields[0].parse().expect("inflight lpn");
        let old = match fields[1] {
            "-1" => None,
            value => Some(value.parse::<u8>().expect("inflight old byte")),
        };
        let new: u8 = fields[2].parse().expect("inflight new byte");
        Some((lpn, old, new))
    };
    let inflight_lpn = inflight.map(|(lpn, _, _)| lpn);
    for (lpn, byte) in acked {
        if Some(lpn) == inflight_lpn {
            continue;
        }
        let page = h.read_page(lpn);
        assert!(
            page.iter().all(|&value| value == byte),
            "acked lpn {lpn} expected byte {byte:#x}"
        );
    }
    if let Some((lpn, old, new)) = inflight {
        let page = h.read_page(lpn);
        let old_ok = match old {
            Some(byte) => page.iter().all(|&value| value == byte),
            None => page.iter().all(|&value| value == 0),
        };
        let new_ok = page.iter().all(|&value| value == new);
        assert!(
            old_ok || new_ok,
            "inflight lpn {lpn} tore (old {old:?}, new {new:#x})"
        );
    }
}

fn spawn_child(role: &str, flash: &Path, fault: Option<(usize, CrashMode)>) -> Output {
    let exe = std::env::current_exe().expect("current test executable");
    let mut command = Command::new(exe);
    command
        .arg("child_worker")
        .arg("--exact")
        .arg("--nocapture")
        .env("FTL_POWER_LOSS_CHILD", role)
        .env("FTL_POWER_LOSS_FLASH", flash)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some((crash_at, mode)) = fault {
        command
            .env("FTL_POWER_LOSS_CRASH_AT", crash_at.to_string())
            .env(
                "FTL_POWER_LOSS_MODE",
                match mode {
                    CrashMode::Dropped => "dropped",
                    CrashMode::Partial => "partial",
                },
            );
    }
    command.output().expect("spawn child worker")
}

fn output_text(output: &Output) -> String {
    format!(
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn unique_temp_dir() -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("time")
        .as_nanos();
    std::env::temp_dir().join(format!("ftl-power-loss-{}-{nanos}", process::id()))
}

#[test]
fn process_kill_matrix_preserves_acknowledged_pages() {
    if std::env::var_os("FTL_POWER_LOSS_CHILD").is_some() {
        return;
    }
    let dir = unique_temp_dir();
    fs::create_dir_all(&dir).expect("create temp dir");
    let flash = dir.join("flash.bin");

    format_flash(&flash, NR_SEGMENTS, PAGES_PER_SEGMENT, DEVICE_PAGE_SIZE).expect("format flash");
    let baseline = spawn_child("baseline", &flash, None);
    assert!(
        baseline.status.success(),
        "baseline failed: {}",
        output_text(&baseline)
    );
    let ops: usize = fs::read_to_string(side_path(&flash, ".result"))
        .expect("read op count")
        .trim()
        .parse()
        .expect("op count integer");
    assert!(ops > 20, "scenario needs real crash coverage, got {ops}");

    for mode in [CrashMode::Dropped, CrashMode::Partial] {
        for crash_at in 1..=ops {
            format_flash(&flash, NR_SEGMENTS, PAGES_PER_SEGMENT, DEVICE_PAGE_SIZE)
                .expect("format flash");
            let _ = fs::remove_file(side_path(&flash, ".ack"));
            let _ = fs::remove_file(side_path(&flash, ".progress"));
            let run = spawn_child("run", &flash, Some((crash_at, mode)));
            assert_eq!(
                run.status.signal(),
                Some(libc::SIGKILL),
                "crash_at {crash_at} mode {mode:?} did not die by SIGKILL: {}",
                output_text(&run)
            );
            let verify = spawn_child("verify", &flash, None);
            assert!(
                verify.status.success(),
                "crash_at {crash_at} mode {mode:?} verifier failed: {}",
                output_text(&verify)
            );
        }
    }
    fs::remove_dir_all(&dir).expect("remove temp dir");
}

#[test]
fn child_worker() {
    let Ok(role) = std::env::var("FTL_POWER_LOSS_CHILD") else {
        return;
    };
    let flash = PathBuf::from(std::env::var_os("FTL_POWER_LOSS_FLASH").expect("child flash path"));
    let stats = Arc::new(Stats::default());
    match role.as_str() {
        "baseline" => {
            let mut h = Ftl::open(&flash, None, stats.clone());
            run_scenario(&mut h, None);
            fs::write(
                side_path(&flash, ".result"),
                format!("{}\n", stats.ops.load(Ordering::SeqCst)),
            )
            .expect("write op count");
            process::exit(0);
        }
        "run" => {
            let crash_at: usize = std::env::var("FTL_POWER_LOSS_CRASH_AT")
                .expect("crash_at")
                .parse()
                .expect("crash_at int");
            let mode = match std::env::var("FTL_POWER_LOSS_MODE")
                .expect("crash mode")
                .as_str()
            {
                "dropped" => CrashMode::Dropped,
                "partial" => CrashMode::Partial,
                other => panic!("unknown crash mode {other}"),
            };
            let tracker = Tracker::new(&flash);
            let mut h = Ftl::open(&flash, Some(Fault { crash_at, mode }), stats);
            run_scenario(&mut h, Some(&tracker));
            process::exit(0);
        }
        "verify" => {
            let mut h = Ftl::open(&flash, None, stats);
            verify_after_crash(&mut h, &flash);
            let double_programs = read_double_programs(&flash);
            assert_eq!(double_programs, 0, "double program observed");
            h.write_byte(10, 0x77).expect("post-recovery write");
            let page = h.read_page(10);
            assert!(
                page.iter().all(|&value| value == 0x77),
                "post-recovery read back"
            );
            process::exit(0);
        }
        other => panic!("unknown child role {other}"),
    }
}
