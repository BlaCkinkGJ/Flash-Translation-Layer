//! FUSE front end over the page FTL.
//!
//! Mounts a directory with one fixed-size regular file, [`FILE_NAME`], whose
//! bytes live in the page FTL. Reads and writes map byte offsets straight
//! into [`page_interface::ffi_flash_read`] and
//! [`page_interface::ffi_flash_write`], so FIO or ordinary file tools can
//! drive the FTL without a C consumer.
//!
//! Build with `cargo build --features fuse --bin fuse-ftl`. The FUSE mount
//! needs `fuse3` (`fusermount3`) on Linux or macFUSE with its `FSKit`
//! extension enabled on macOS.
//!
//! The file is fixed at the device capacity: a write past the end fails with
//! `EFBIG` instead of resizing it.

use core::ffi::{c_int, c_void};
use core::ptr;
use std::ffi::{CString, OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, SystemTime};

use ftl_rust::device::DeviceModule;
use ftl_rust::flash::flash_device;
use ftl_rust::ftl::{page_interface, PageFtl, PageFtlLock};
use ftl_rust::module::{self, PAGE_FTL_MODULE};
use fuser::{
    Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo,
    MountOption, OpenFlags, ReplyAttr, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry,
    ReplyOpen, ReplyStatfs, ReplyWrite, Request, Session, SetAttr,
};
use libc::{off_t, ssize_t};

/// Root directory inode.
const ROOT_INO: INodeNo = INodeNo::ROOT;
/// The single regular-file inode.
const FILE_INO: INodeNo = INodeNo(2);
/// Name of the regular file under the mount point.
const FILE_NAME: &str = "ftl";
/// Attribute and entry cache lifetime passed to the kernel.
const TTL: Duration = Duration::from_secs(1);
/// The page FTL open flags. `O_CREAT` is the FTL's expected flag pair.
const OPEN_FLAGS: c_int = libc::O_CREAT | libc::O_RDWR;

const USAGE: &str = "\
usage: fuse-ftl [-d <device>] [-n <name>] <mountpoint>

  -d <device>  device backend: ramdisk (default), bluedbm, zone or raspberry
  -n <name>    checkpoint path base passed to the FTL open
  -h           print this help";

/// A mounted FTL plus the geometry and owner its attributes report.
struct FuseFtl {
    flash: *mut flash_device,
    size: u64,
    page_size: u32,
    uid: u32,
    gid: u32,
}

// SAFETY: reads and writes pass through the FTL's own lock in
// `page_interface`. `Drop` runs after fuser stops dispatching requests and is
// the only place the handle is closed.
unsafe impl Send for FuseFtl {}
// SAFETY: same contract as `Send`. Concurrent callbacks only use the locked
// read and write entry points.
unsafe impl Sync for FuseFtl {}

impl FuseFtl {
    /// Bring the page FTL up over `device` and open it for read-write access.
    ///
    /// `checkpoint` is the optional name passed to the FTL open, which loads
    /// and saves `<name>.ckpt`.
    ///
    /// # Errors
    /// Returns the negated errno from module init or FTL open, or `EIO` when
    /// the opened FTL exposes no usable geometry.
    fn open(device: DeviceModule, checkpoint: Option<&CString>) -> Result<Self, Errno> {
        let mut flash: *mut flash_device = ptr::null_mut();
        // SAFETY: `flash` is a writable output slot and `device` is a device
        // module number.
        let ret = unsafe { module::ffi_module_init(PAGE_FTL_MODULE, &mut flash, device as u64) };
        if ret != 0 {
            return Err(ftl_errno(ret as ssize_t));
        }

        // SAFETY: `flash` is the live handle module init returned.
        if let Err(err) = unsafe { Self::open_ftl(flash, checkpoint) } {
            close_flash(flash);
            return Err(err);
        }

        // SAFETY: the FTL open succeeded on the live handle.
        let geometry = unsafe { Self::geometry(flash) };
        let (size, page_size) = match geometry {
            Ok(geometry) => geometry,
            Err(err) => {
                close_flash(flash);
                return Err(err);
            }
        };

        // SAFETY: geteuid and getegid take no arguments and have no
        // preconditions.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        Ok(Self {
            flash,
            size,
            page_size,
            uid,
            gid,
        })
    }

    /// Run the installed `f_op->open` hook on `flash`.
    ///
    /// # Safety
    /// `flash` is a live flash handle from `ffi_module_init`.
    unsafe fn open_ftl(
        flash: *mut flash_device,
        checkpoint: Option<&CString>,
    ) -> Result<(), Errno> {
        let Some(open) = (*flash).f_op.as_ref().and_then(|ops| ops.open) else {
            return Err(Errno::EINVAL);
        };
        let name = checkpoint.map_or(ptr::null(), |name| name.as_ptr());
        let ret = open(flash, name, OPEN_FLAGS);
        if ret == 0 {
            Ok(())
        } else {
            Err(ftl_errno(ret as ssize_t))
        }
    }

    /// Read the opened device's capacity and page size.
    ///
    /// # Safety
    /// `flash` is an initialized flash handle whose page FTL open succeeded.
    unsafe fn geometry(flash: *mut flash_device) -> Result<(u64, u32), Errno> {
        let pgftl = (*flash).f_private as *const PageFtl;
        let dev = pgftl
            .as_ref()
            .and_then(|pgftl| pgftl.dev.as_ref())
            .ok_or(Errno::EIO)?;
        let size = u64::try_from(dev.total_size()).map_err(|_| Errno::EFBIG)?;
        let page_size = u32::try_from(dev.page_size()).map_err(|_| Errno::EFBIG)?;
        if size == 0 || page_size == 0 {
            return Err(Errno::EIO);
        }
        Ok((size, page_size))
    }

    /// Attributes of `ino`, or `None` when no such inode exists.
    fn attr(&self, ino: INodeNo) -> Option<FileAttr> {
        let (kind, perm, nlink, size, blocks) = if ino == ROOT_INO {
            (FileType::Directory, 0o755, 2, 0, 0)
        } else if ino == FILE_INO {
            (
                FileType::RegularFile,
                0o644,
                1,
                self.size,
                self.size.div_ceil(512),
            )
        } else {
            return None;
        };
        let now = SystemTime::now();
        Some(FileAttr {
            ino,
            size,
            blocks,
            atime: now,
            mtime: now,
            ctime: now,
            crtime: now,
            kind,
            perm,
            nlink,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: self.page_size,
            flags: 0,
        })
    }

    /// Resolve a child of `parent`, the lookup callback's decision.
    fn lookup_entry(&self, parent: INodeNo, name: &OsStr) -> Result<FileAttr, Errno> {
        if parent != ROOT_INO {
            return Err(if parent == FILE_INO {
                Errno::ENOTDIR
            } else {
                Errno::ENOENT
            });
        }
        if name != OsStr::new(FILE_NAME) {
            return Err(Errno::ENOENT);
        }
        self.attr(FILE_INO).ok_or(Errno::ENOENT)
    }

    /// Free bytes the FTL allocator still has.
    fn free_bytes(&self) -> u64 {
        // SAFETY: `flash` is the live handle this struct owns.
        let pgftl = unsafe { (*self.flash).f_private as *mut PageFtl };
        if pgftl.is_null() {
            return 0;
        }
        // SAFETY: `pgftl` is the live FTL the handle owns and this thread holds
        // no other lock. The guard drops before this method returns.
        let mut lock = unsafe { PageFtlLock::acquire(pgftl) };
        let pages = lock.get().free_pages();
        (pages as u64).saturating_mul(u64::from(self.page_size))
    }

    /// Read up to `max` bytes at `offset`, clamped to the file size.
    ///
    /// # Errors
    /// Returns the underlying FTL read errno.
    fn read_at(&self, offset: u64, max: usize) -> Result<Vec<u8>, Errno> {
        if offset >= self.size || max == 0 {
            return Ok(Vec::new());
        }
        let len = usize::try_from((self.size - offset).min(max as u64)).unwrap_or(max);
        let mut buffer = vec![0u8; len];
        let offset = off_t::try_from(offset).map_err(|_| Errno::EINVAL)?;
        // SAFETY: `buffer` holds `len` writable bytes and the FTL handle is
        // live for the duration of the call.
        let ret = unsafe {
            page_interface::ffi_flash_read(
                self.flash,
                buffer.as_mut_ptr().cast::<c_void>(),
                len,
                offset,
            )
        };
        if ret < 0 {
            return Err(ftl_errno(ret));
        }
        let read = usize::try_from(ret).unwrap_or(0).min(len);
        buffer.truncate(read);
        Ok(buffer)
    }

    /// Write `data` at `offset`, rejecting any write past the fixed file size.
    ///
    /// # Errors
    /// Returns `EFBIG` past the end of the file, `EIO` when the FTL writes
    /// fewer bytes than requested, and the FTL write errno for a failed
    /// device write.
    fn write_at(&self, offset: u64, data: &[u8]) -> Result<usize, Errno> {
        let len = data.len();
        let end = offset
            .checked_add(u64::try_from(len).map_err(|_| Errno::EFBIG)?)
            .ok_or(Errno::EFBIG)?;
        if end > self.size {
            return Err(Errno::EFBIG);
        }
        if len == 0 {
            return Ok(0);
        }
        let offset = off_t::try_from(offset).map_err(|_| Errno::EFBIG)?;
        // The FTL entry point takes a mutable pointer even though the write
        // path only reads it, so hand it this copy rather than casting the
        // shared input slice.
        let mut buffer = data.to_vec();
        // SAFETY: `buffer` holds `len` writable bytes and the handle is live
        // for the call.
        let ret = unsafe {
            page_interface::ffi_flash_write(
                self.flash,
                buffer.as_mut_ptr().cast::<c_void>(),
                len,
                offset,
            )
        };
        if ret < 0 {
            return Err(ftl_errno(ret));
        }
        let written = usize::try_from(ret).unwrap_or(0);
        if written != len {
            return Err(Errno::EIO);
        }
        Ok(written)
    }
}

/// Release a flash handle from `ffi_module_init` and its page FTL module.
fn close_flash(flash: *mut flash_device) {
    // SAFETY: `flash` came from `ffi_module_init`, is still live, and no other
    // thread is using it.
    unsafe {
        let _ = module::ffi_module_exit(flash);
    }
}

impl Drop for FuseFtl {
    fn drop(&mut self) {
        // SAFETY: fuser runs filesystem drop after it stops dispatching
        // requests, so the handle is idle.
        close_flash(self.flash);
    }
}

impl Filesystem for FuseFtl {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        match self.lookup_entry(parent, name) {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(err) => reply.error(err),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.attr(ino) {
            Some(attr) => reply.attr(&TTL, &attr),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        if ino != ROOT_INO {
            reply.error(if ino == FILE_INO {
                Errno::ENOTDIR
            } else {
                Errno::ENOENT
            });
            return;
        }
        let entries = [
            (ROOT_INO, FileType::Directory, "."),
            (ROOT_INO, FileType::Directory, ".."),
            (FILE_INO, FileType::RegularFile, FILE_NAME),
        ];
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        for (index, (ino, kind, name)) in entries.iter().enumerate().skip(start) {
            if reply.add(*ino, (index + 1) as u64, *kind, *name) {
                break;
            }
        }
        reply.ok();
    }

    fn open(
        &self,
        _req: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        if let Err(err) = require_file(ino) {
            reply.error(err);
            return;
        }
        let flags = if wants_direct_io(flags) {
            FopenFlags::FOPEN_DIRECT_IO
        } else {
            FopenFlags::empty()
        };
        reply.opened(FileHandle(0), flags);
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<fuser::LockOwner>,
        reply: ReplyData,
    ) {
        if let Err(err) = require_file(ino) {
            reply.error(err);
            return;
        }
        match self.read_at(offset, size as usize) {
            Ok(data) => reply.data(&data),
            Err(err) => reply.error(err),
        }
    }

    fn write(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: fuser::WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<fuser::LockOwner>,
        reply: ReplyWrite,
    ) {
        if let Err(err) = require_file(ino) {
            reply.error(err);
            return;
        }
        match self.write_at(offset, data) {
            Ok(written) => match u32::try_from(written) {
                Ok(written) => reply.written(written),
                Err(_) => reply.error(Errno::EIO),
            },
            Err(err) => reply.error(err),
        }
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        changes: SetAttr,
        _fh: Option<FileHandle>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        if let Err(err) = require_file(ino) {
            reply.error(err);
            return;
        }
        if changes.size.is_some_and(|size| size != self.size) {
            reply.error(Errno::EINVAL);
            return;
        }
        match self.attr(ino) {
            Some(attr) => reply.attr(&TTL, &attr),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn flush(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        _lock_owner: fuser::LockOwner,
        reply: ReplyEmpty,
    ) {
        if let Err(err) = require_file(ino) {
            reply.error(err);
            return;
        }
        reply.ok();
    }

    fn fsync(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        if let Err(err) = require_file(ino) {
            reply.error(err);
            return;
        }
        reply.ok();
    }

    fn statfs(&self, _req: &Request, ino: INodeNo, reply: ReplyStatfs) {
        if self.attr(ino).is_none() {
            reply.error(Errno::ENOENT);
            return;
        }
        let bsize = self.page_size.max(512);
        let blocks = self.size / u64::from(bsize);
        let free = self.free_bytes() / u64::from(bsize);
        reply.statfs(blocks, free, free, 2, 1, bsize, 255, bsize);
    }
}

/// Whether the kernel opened the file with `O_DIRECT`.
fn wants_direct_io(flags: OpenFlags) -> bool {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        flags.0 & libc::O_DIRECT != 0
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = flags;
        false
    }
}

/// Map an FTL entry point's negative errno return into a `fuser::Errno`.
fn ftl_errno(ret: ssize_t) -> Errno {
    let code = ret
        .checked_neg()
        .and_then(|errno| i32::try_from(errno).ok())
        .filter(|errno| *errno > 0);
    code.map_or(Errno::EIO, Errno::from_i32)
}

/// Accept the single regular-file inode.
fn require_file(ino: INodeNo) -> Result<(), Errno> {
    if ino == FILE_INO {
        Ok(())
    } else if ino == ROOT_INO {
        Err(Errno::EISDIR)
    } else {
        Err(Errno::ENOENT)
    }
}

/// Parsed command line.
#[derive(Debug, PartialEq, Eq)]
enum Invocation {
    Help,
    Mount(Options),
}

/// Arguments of a mount invocation.
#[derive(Debug, PartialEq, Eq)]
struct Options {
    mountpoint: PathBuf,
    device: DeviceModule,
    checkpoint: Option<CString>,
}

/// Map a `-d` name onto the same device module number the benchmark uses.
fn device_from_name(name: &str) -> Option<DeviceModule> {
    match name {
        "ramdisk" => Some(DeviceModule::Ramdisk),
        "bluedbm" => Some(DeviceModule::Bluedbm),
        "zone" => Some(DeviceModule::Zone),
        "raspberry" => Some(DeviceModule::Raspberry),
        _ => None,
    }
}

/// Parse the command line.
fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Invocation, String> {
    let mut device = DeviceModule::Ramdisk;
    let mut checkpoint = None;
    let mut mountpoint = None;
    let mut positional_only = false;
    let mut args = args.into_iter();

    while let Some(arg) = args.next() {
        if !positional_only {
            match arg.to_str() {
                Some("-h" | "--help") => return Ok(Invocation::Help),
                Some("--") => {
                    positional_only = true;
                    continue;
                }
                Some("-d") => {
                    let value = args.next().ok_or("-d requires a device name")?;
                    let name = value.to_str().ok_or("device name is not valid UTF-8")?;
                    device =
                        device_from_name(name).ok_or_else(|| format!("unknown device: {name}"))?;
                    continue;
                }
                Some("-n") => {
                    let value = args.next().ok_or("-n requires a checkpoint name")?;
                    let name = CString::new(value.as_bytes())
                        .map_err(|_| "-n name must not contain NUL".to_string())?;
                    checkpoint = Some(name);
                    continue;
                }
                Some(option) if option.starts_with('-') && option != "-" => {
                    return Err(format!("unknown option: {option}"));
                }
                _ => {}
            }
        }
        if mountpoint.is_some() {
            return Err(format!("unexpected argument: {}", arg.to_string_lossy()));
        }
        mountpoint = Some(PathBuf::from(arg));
    }

    let mountpoint = mountpoint.ok_or("missing <mountpoint>")?;
    Ok(Invocation::Mount(Options {
        mountpoint,
        device,
        checkpoint,
    }))
}

fn main() -> ExitCode {
    let invocation = match parse_args(std::env::args_os().skip(1)) {
        Ok(invocation) => invocation,
        Err(err) => {
            eprintln!("fuse-ftl: {err}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let Invocation::Mount(options) = invocation else {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    };

    let fs = match FuseFtl::open(options.device, options.checkpoint.as_ref()) {
        Ok(fs) => fs,
        Err(err) => {
            eprintln!("fuse-ftl: cannot open FTL (errno {})", err.code());
            return ExitCode::from(1);
        }
    };
    let mut config = Config::default();
    // AutoUnmount is left out: fuser refuses it for a non-root mount on
    // fusermount3 older than 3.15, which Ubuntu still ships.
    config.mount_options = vec![
        MountOption::FSName("ftl".to_string()),
        MountOption::DefaultPermissions,
    ];
    let session = match Session::new(fs, &options.mountpoint, &config) {
        Ok(session) => session,
        Err(err) => {
            eprintln!(
                "fuse-ftl: mount {} failed: {err}",
                options.mountpoint.display()
            );
            return ExitCode::from(1);
        }
    };
    if let Err(err) = session.run() {
        eprintln!("fuse-ftl: session failed: {err}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_accepts_device_checkpoint_and_mountpoint() {
        let invocation = parse_args([
            OsString::from("-d"),
            OsString::from("zone"),
            OsString::from("-n"),
            OsString::from("/tmp/ftl-state"),
            OsString::from("/mnt/ftl"),
        ])
        .expect("valid arguments");
        assert_eq!(
            invocation,
            Invocation::Mount(Options {
                mountpoint: PathBuf::from("/mnt/ftl"),
                device: DeviceModule::Zone,
                checkpoint: Some(CString::new("/tmp/ftl-state").unwrap()),
            })
        );
        assert_eq!(parse_args([OsString::from("-h")]), Ok(Invocation::Help));
        assert_eq!(
            parse_args([OsString::from("--"), OsString::from("--dash")]),
            Ok(Invocation::Mount(Options {
                mountpoint: PathBuf::from("--dash"),
                device: DeviceModule::Ramdisk,
                checkpoint: None,
            }))
        );
    }

    #[test]
    fn parse_args_rejects_bad_options() {
        assert!(parse_args([]).unwrap_err().contains("mountpoint"));
        assert!(parse_args([OsString::from("-d"), OsString::from("nand")])
            .unwrap_err()
            .contains("unknown device"));
        assert!(parse_args([OsString::from("-d")])
            .unwrap_err()
            .contains("-d"));
        assert!(
            parse_args([OsString::from("-x"), OsString::from("/mnt/ftl")])
                .unwrap_err()
                .contains("unknown option")
        );
        assert!(
            parse_args([OsString::from("/mnt/ftl"), OsString::from("/mnt/two")])
                .unwrap_err()
                .contains("unexpected argument")
        );
    }

    #[test]
    fn fuse_file_maps_attributes_and_byte_ranges_to_the_ftl() {
        let base = format!(
            "{}/fuse-ftl-test-{}",
            std::env::temp_dir().display(),
            std::process::id()
        );
        let checkpoint_path = format!("{base}.ckpt");
        let _ = std::fs::remove_file(&checkpoint_path);
        let checkpoint = CString::new(base.as_bytes()).unwrap();

        let fs = FuseFtl::open(DeviceModule::Ramdisk, Some(&checkpoint)).expect("open ramdisk");
        assert_eq!(fs.size, 1 << 30);
        assert_eq!(fs.page_size, 8192);
        assert_eq!(fs.attr(FILE_INO).unwrap().size, 1 << 30);
        assert_eq!(fs.attr(FILE_INO).unwrap().kind, FileType::RegularFile);
        assert_eq!(fs.attr(ROOT_INO).unwrap().kind, FileType::Directory);
        assert!(fs.attr(INodeNo(99)).is_none());
        assert_eq!(
            fs.lookup_entry(ROOT_INO, OsStr::new(FILE_NAME))
                .unwrap()
                .ino,
            FILE_INO
        );
        assert_eq!(
            fs.lookup_entry(ROOT_INO, OsStr::new("missing")),
            Err(Errno::ENOENT)
        );
        assert_eq!(
            fs.lookup_entry(FILE_INO, OsStr::new(FILE_NAME)),
            Err(Errno::ENOTDIR)
        );
        assert_eq!(fs.read_at(0, 4).unwrap(), vec![0; 4]);
        assert_eq!(fs.free_bytes(), fs.size);

        let page_size = fs.page_size as u64;
        let offset = page_size - 92;
        let payload: Vec<u8> = (0..(92 + page_size + 580))
            .map(|i| ((i * 37 + 11) % 251) as u8)
            .collect();
        assert_eq!(fs.write_at(offset, &payload).unwrap(), payload.len());
        assert_eq!(fs.read_at(offset, payload.len()).unwrap(), payload);
        assert_eq!(fs.free_bytes(), fs.size - 3 * page_size);
        assert_eq!(fs.write_at(fs.size - 2, &[1, 2, 3, 4]), Err(Errno::EFBIG));
        assert_eq!(fs.write_at(u64::MAX, &[1]), Err(Errno::EFBIG));
        assert_eq!(fs.read_at(fs.size, 8).unwrap(), Vec::<u8>::new());
        assert_eq!(fs.read_at(fs.size - 4, 16).unwrap().len(), 4);

        drop(fs);
        let saved = std::fs::metadata(&checkpoint_path).expect("checkpoint saved on drop");
        assert!(saved.len() > 0);
        let _ = std::fs::remove_file(&checkpoint_path);
    }
}
