//! NBD block device front end over the page FTL.
//!
//! Attaches an FTL-backed block device to `/dev/nbdN` through the Linux NBD
//! ioctl interface, so standard filesystems and FIO can drive the FTL. Reads,
//! writes and flushes translate into the page FTL read and write entry points.
//!
//! Build with `cargo build --features nbd --bin nbd-ftl`. Attaching needs
//! Linux with the NBD driver and an open `/dev/nbdN`, normally as root.
//! The FTL open name (`-n`) names the backend storage. A zone backend needs
//! its device node and the file backend needs its backing file path. Recovery
//! uses the on-device journal and checkpoint slots, so persistence across runs
//! needs a persistent backend such as file or zone.

use core::ffi::c_int;
use core::ptr;
use std::ffi::{CString, OsString};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use ftl_rust::device::DeviceModule;
use ftl_rust::flash::FlashHandle;
use ftl_rust::module::{self, PAGE_FTL_MODULE};
use libc::{c_ulong, ssize_t};

/// Logical block size reported to the block layer.
const BLOCK_SIZE: u32 = 4096;
/// NBD request header size, from `linux/nbd.h`.
const REQUEST_BYTES: usize = 28;
/// NBD reply header size, from `linux/nbd.h`.
const REPLY_BYTES: usize = 16;
/// Request magic from `linux/nbd.h`.
const REQUEST_MAGIC: u32 = 0x2560_9513;
/// Reply magic from `linux/nbd.h`.
const REPLY_MAGIC: u32 = 0x6744_6698;
/// Largest single NBD payload this front end buffers.
const MAX_REQUEST_BYTES: usize = 64 * 1024 * 1024;
/// How long a blocked socket read waits before rechecking the stop flag.
const READ_TIMEOUT: Duration = Duration::from_millis(100);

/// NBD commands from `linux/nbd.h`.
const NBD_CMD_READ: u32 = 0;
const NBD_CMD_WRITE: u32 = 1;
const NBD_CMD_DISC: u32 = 2;
const NBD_CMD_FLUSH: u32 = 3;
const NBD_CMD_TRIM: u32 = 4;
const NBD_CMD_WRITE_ZEROES: u32 = 6;

/// NBD flags from `linux/nbd.h`.
const NBD_FLAG_HAS_FLAGS: u64 = 1 << 0;
const NBD_FLAG_SEND_FLUSH: u64 = 1 << 2;
const NBD_FLAG_SEND_FUA: u64 = 1 << 3;

/// Force unit access in the upper half of an NBD request type word.
const NBD_CMD_FLAG_FUA: u32 = 1 << 16;

/// NBD ioctl numbers from `linux/nbd.h`.
const NBD_SET_SOCK: c_ulong = 0xab00;
const NBD_SET_BLKSIZE: c_ulong = 0xab01;
const NBD_DO_IT: c_ulong = 0xab03;
const NBD_CLEAR_SOCK: c_ulong = 0xab04;
const NBD_CLEAR_QUE: c_ulong = 0xab05;
const NBD_SET_SIZE_BLOCKS: c_ulong = 0xab07;
const NBD_DISCONNECT: c_ulong = 0xab08;
const NBD_SET_FLAGS: c_ulong = 0xab0a;

const USAGE: &str = "\
usage: nbd-ftl [-d <device>] [-n <name>] <nbd-device>

  -d <device>  device backend: ramdisk (default), file, bluedbm, zone or raspberry
  -n <name>    FTL open name (zone device node or file backend path)
  -h           print this help";

/// Set by the SIGINT/SIGTERM handler and polled by the request loop.
static STOP: AtomicBool = AtomicBool::new(false);

/// The opened page FTL and the device capacity the block layer sees.
struct Ftl {
    flash: FlashHandle,
    size: u64,
}

impl Ftl {
    /// Bring the page FTL up over `device` and open it with `name`.
    fn open(device: DeviceModule, name: Option<&CString>) -> Result<Self, i32> {
        let mut flash = module::init(PAGE_FTL_MODULE, device as u64)
            .map_err(|err| ftl_errno(err as ssize_t))?;
        let ret = flash.open(
            name.map(|name| name.as_c_str()),
            libc::O_CREAT | libc::O_RDWR,
        );
        if ret != 0 {
            return Err(ftl_errno(ret as ssize_t));
        }

        let size = flash
            .total_size()
            .and_then(|size| u64::try_from(size).ok())
            .and_then(usable_capacity)
            .ok_or(libc::EIO)?;
        Ok(Self { flash, size })
    }
}

/// Operations the NBD server needs from the opened FTL.
trait BlockDevice {
    /// Whether `[offset, offset + len)` lies inside the device.
    fn range_valid(&self, offset: u64, len: u64) -> bool;

    /// Fill `buffer` from the FTL at `offset`.
    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<(), i32>;

    /// Write `buffer` to the FTL at `offset`.
    fn write_at(&self, offset: u64, buffer: &mut [u8]) -> Result<(), i32>;

    /// Flush pending writes through the FTL.
    fn flush(&self) -> Result<(), i32>;
}

impl BlockDevice for Ftl {
    /// Whether `[offset, offset + len)` lies inside the file.
    fn range_valid(&self, offset: u64, len: u64) -> bool {
        offset.checked_add(len).is_some_and(|end| end <= self.size)
    }

    /// Fill `buffer` from the FTL at `offset`.
    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<(), i32> {
        let len = buffer.len();
        if !self.range_valid(offset, len as u64) {
            return Err(libc::EINVAL);
        }
        if len == 0 {
            return Ok(());
        }
        let offset = usize::try_from(offset).map_err(|_| libc::EINVAL)?;
        let ret = self.flash.read(buffer, offset);
        if ret < 0 {
            return Err(ftl_errno(ret));
        }
        if usize::try_from(ret).unwrap_or(0) != len {
            return Err(libc::EIO);
        }
        Ok(())
    }

    /// Write `buffer` to the FTL at `offset`.
    fn write_at(&self, offset: u64, buffer: &mut [u8]) -> Result<(), i32> {
        let len = buffer.len();
        if !self.range_valid(offset, len as u64) {
            return Err(libc::EINVAL);
        }
        if len == 0 {
            return Ok(());
        }
        let offset = usize::try_from(offset).map_err(|_| libc::EINVAL)?;
        let ret = self.flash.write(buffer, offset);
        if ret < 0 {
            return Err(ftl_errno(ret));
        }
        if usize::try_from(ret).unwrap_or(0) != len {
            return Err(libc::EIO);
        }
        Ok(())
    }

    /// Flush pending writes through the FTL.
    fn flush(&self) -> Result<(), i32> {
        match self.flash.flush() {
            0 => Ok(()),
            ret => Err(ftl_errno(ret as ssize_t)),
        }
    }
}

impl Drop for Ftl {
    fn drop(&mut self) {
        let _ = self.flash.teardown();
    }
}

/// Cap the block device at four fifths of the physical page store.
fn usable_capacity(total: u64) -> Option<u64> {
    let usable = total.checked_sub(total / 5)?;
    let capacity = (usable / u64::from(BLOCK_SIZE)) * u64::from(BLOCK_SIZE);
    (capacity > 0).then_some(capacity)
}

/// Map a negative FTL errno return into a positive errno value.
fn ftl_errno(ret: ssize_t) -> i32 {
    ret.checked_neg()
        .and_then(|errno| i32::try_from(errno).ok())
        .filter(|errno| *errno > 0)
        .unwrap_or(libc::EIO)
}

/// An attached `/dev/nbdN` and the thread running its `NBD_DO_IT` ioctl.
struct KernelNbd {
    file: File,
    server: UnixStream,
    do_it: Option<JoinHandle<io::Result<()>>>,
    disconnected: bool,
}

impl KernelNbd {
    /// Configure `path` with `size` bytes and start its NBD kernel thread.
    fn attach(path: &Path, size: u64) -> io::Result<Self> {
        if size == 0 || !size.is_multiple_of(u64::from(BLOCK_SIZE)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("FTL size {size} is not a multiple of {BLOCK_SIZE}"),
            ));
        }
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let fd = file.as_raw_fd();

        ioctl_nbd(fd, NBD_CLEAR_SOCK, 0)?;
        ioctl_nbd(fd, NBD_SET_BLKSIZE, c_ulong::from(BLOCK_SIZE))?;
        ioctl_nbd(
            fd,
            NBD_SET_SIZE_BLOCKS,
            c_ulong::try_from(size / u64::from(BLOCK_SIZE)).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "FTL size overflows block count",
                )
            })?,
        )?;

        let (server, kernel_sock) = UnixStream::pair()?;
        ioctl_nbd(fd, NBD_SET_SOCK, kernel_sock.as_raw_fd() as c_ulong)?;
        let flags = NBD_FLAG_HAS_FLAGS | NBD_FLAG_SEND_FLUSH | NBD_FLAG_SEND_FUA;
        ioctl_nbd(fd, NBD_SET_FLAGS, flags)?;

        let thread_file = file.try_clone()?;
        let do_it = thread::Builder::new()
            .name("nbd-do-it".to_string())
            .spawn(move || {
                let result = ioctl_nbd(thread_file.as_raw_fd(), NBD_DO_IT, 0);
                let _ = ioctl_nbd(thread_file.as_raw_fd(), NBD_CLEAR_SOCK, 0);
                let _ = ioctl_nbd(thread_file.as_raw_fd(), NBD_CLEAR_QUE, 0);
                drop(kernel_sock);
                result
            })?;

        Ok(Self {
            file,
            server,
            do_it: Some(do_it),
            disconnected: false,
        })
    }

    /// The userspace end of the kernel socket.
    fn server(&mut self) -> &mut UnixStream {
        &mut self.server
    }

    /// Disconnect the block device and wait for the `NBD_DO_IT` thread.
    fn stop(&mut self) -> io::Result<()> {
        if !self.disconnected {
            self.disconnected = true;
            let _ = self.server.shutdown(Shutdown::Both);
            let _ = ioctl_nbd(self.file.as_raw_fd(), NBD_DISCONNECT, 0);
        }
        let Some(handle) = self.do_it.take() else {
            return Ok(());
        };
        match handle.join() {
            Ok(result) => result,
            Err(_) => Err(io::Error::other("NBD do_it thread panicked")),
        }
    }
}

impl Drop for KernelNbd {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// Issue one NBD ioctl whose argument is an unsigned long.
fn ioctl_nbd(fd: c_int, request: c_ulong, arg: c_ulong) -> io::Result<()> {
    // SAFETY: `fd` is open and `request` and `arg` follow the Linux NBD ioctl
    // contract.
    let ret = unsafe { libc::ioctl(fd, request, arg) };
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// One parsed NBD request header.
#[derive(Debug, PartialEq, Eq)]
struct Request {
    command: u32,
    fua: bool,
    handle: u64,
    offset: u64,
    len: u32,
}

/// Parse an NBD request header.
fn parse_request(raw: &[u8; REQUEST_BYTES]) -> io::Result<Request> {
    let magic = u32::from_be_bytes(raw[0..4].try_into().expect("4 bytes"));
    if magic != REQUEST_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid NBD request magic {magic:#x}"),
        ));
    }
    let kind = u32::from_be_bytes(raw[4..8].try_into().expect("4 bytes"));
    Ok(Request {
        command: kind & 0xffff,
        fua: kind & NBD_CMD_FLAG_FUA != 0,
        handle: u64::from_be_bytes(raw[8..16].try_into().expect("8 bytes")),
        offset: u64::from_be_bytes(raw[16..24].try_into().expect("8 bytes")),
        len: u32::from_be_bytes(raw[24..28].try_into().expect("4 bytes")),
    })
}

/// Encode an NBD reply header.
fn reply_header(handle: u64, error: u32) -> [u8; REPLY_BYTES] {
    let mut reply = [0u8; REPLY_BYTES];
    reply[0..4].copy_from_slice(&REPLY_MAGIC.to_be_bytes());
    reply[4..8].copy_from_slice(&error.to_be_bytes());
    reply[8..16].copy_from_slice(&handle.to_be_bytes());
    reply
}

/// Encode a request header for tests.
#[cfg(test)]
fn request_header(request: &Request) -> [u8; REQUEST_BYTES] {
    let mut raw = [0u8; REQUEST_BYTES];
    let kind = (request.command & 0xffff) | if request.fua { NBD_CMD_FLAG_FUA } else { 0 };
    raw[0..4].copy_from_slice(&REQUEST_MAGIC.to_be_bytes());
    raw[4..8].copy_from_slice(&kind.to_be_bytes());
    raw[8..16].copy_from_slice(&request.handle.to_be_bytes());
    raw[16..24].copy_from_slice(&request.offset.to_be_bytes());
    raw[24..28].copy_from_slice(&request.len.to_be_bytes());
    raw
}

/// Read exactly `buffer.len()` bytes, returning `false` on EOF or a stop
/// signal while waiting for a new request.
fn read_full(stream: &mut UnixStream, buffer: &mut [u8], stop_on_idle: bool) -> io::Result<bool> {
    let mut filled = 0;
    while filled < buffer.len() {
        if stop_on_idle && filled == 0 && STOP.load(Ordering::SeqCst) {
            return Ok(false);
        }
        match stream.read(&mut buffer[filled..]) {
            Ok(0) => return Ok(false),
            Ok(read) => filled += read,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(err) => return Err(err),
        }
    }
    Ok(true)
}

/// Write one reply header and its optional read payload.
fn write_reply(
    stream: &mut UnixStream,
    handle: u64,
    error: u32,
    data: Option<&[u8]>,
) -> io::Result<()> {
    stream.write_all(&reply_header(handle, error))?;
    if let Some(data) = data {
        stream.write_all(data)?;
    }
    Ok(())
}

/// Accept commands from the kernel until EOF, disconnect or a stop signal.
fn serve(ftl: &impl BlockDevice, stream: &mut UnixStream) -> io::Result<()> {
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    let mut raw = [0u8; REQUEST_BYTES];
    let mut buffer = Vec::new();
    loop {
        if !read_full(stream, &mut raw, true)? {
            return Ok(());
        }
        let request = parse_request(&raw)?;
        match request.command {
            NBD_CMD_DISC => return Ok(()),
            NBD_CMD_READ => {
                let len = usize::try_from(request.len).unwrap_or(usize::MAX);
                if len > MAX_REQUEST_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "NBD read request exceeds the payload limit",
                    ));
                }
                if !ftl.range_valid(request.offset, u64::from(request.len)) {
                    write_reply(stream, request.handle, libc::EINVAL as u32, None)?;
                    continue;
                }
                buffer.resize(len, 0);
                match ftl.read_at(request.offset, &mut buffer) {
                    Ok(()) => write_reply(stream, request.handle, 0, Some(&buffer))?,
                    Err(errno) => write_reply(stream, request.handle, errno as u32, None)?,
                }
            }
            NBD_CMD_WRITE => {
                let len = usize::try_from(request.len).unwrap_or(usize::MAX);
                if len > MAX_REQUEST_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "NBD write request exceeds the payload limit",
                    ));
                }
                buffer.resize(len, 0);
                if !read_full(stream, &mut buffer, false)? {
                    return Ok(());
                }
                let result = ftl.write_at(request.offset, &mut buffer).and_then(|()| {
                    if request.fua {
                        ftl.flush()
                    } else {
                        Ok(())
                    }
                });
                match result {
                    Ok(()) => write_reply(stream, request.handle, 0, None)?,
                    Err(errno) => write_reply(stream, request.handle, errno as u32, None)?,
                }
            }
            NBD_CMD_FLUSH => match ftl.flush() {
                Ok(()) => write_reply(stream, request.handle, 0, None)?,
                Err(errno) => write_reply(stream, request.handle, errno as u32, None)?,
            },
            NBD_CMD_TRIM | NBD_CMD_WRITE_ZEROES => {
                write_reply(stream, request.handle, libc::EOPNOTSUPP as u32, None)?
            }
            _ => write_reply(stream, request.handle, libc::EINVAL as u32, None)?,
        }
    }
}

/// Install SIGINT and SIGTERM handlers that set [`STOP`].
fn install_stop_handler() -> io::Result<()> {
    STOP.store(false, Ordering::SeqCst);
    // SAFETY: a zeroed `sigaction` is valid storage until its fields are set
    // below and it is installed.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = stop_signal as *const () as usize;
    action.sa_flags = 0;
    // SAFETY: `action.sa_mask` is a valid sigset and SIGINT/SIGTERM are valid
    // signal numbers.
    unsafe {
        libc::sigemptyset(&mut action.sa_mask);
        for signal in [libc::SIGINT, libc::SIGTERM] {
            if libc::sigaction(signal, &action, ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

extern "C" fn stop_signal(_signal: c_int) {
    STOP.store(true, Ordering::SeqCst);
}

/// Parsed command line.
#[derive(Debug, PartialEq, Eq)]
enum Invocation {
    Help,
    Run(Options),
}

/// Arguments of a run invocation.
#[derive(Debug, PartialEq, Eq)]
struct Options {
    nbd_device: PathBuf,
    device: DeviceModule,
    name: Option<CString>,
}

/// Map a `-d` name onto the same device module number the benchmark uses.
fn device_from_name(name: &str) -> Option<DeviceModule> {
    match name {
        "ramdisk" => Some(DeviceModule::Ramdisk),
        "file" => Some(DeviceModule::File),
        "bluedbm" => Some(DeviceModule::Bluedbm),
        "zone" => Some(DeviceModule::Zone),
        "raspberry" => Some(DeviceModule::Raspberry),
        _ => None,
    }
}

/// Parse the command line.
fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Invocation, String> {
    let mut device = DeviceModule::Ramdisk;
    let mut ftl_name = None;
    let mut nbd_device = None;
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
                    let value = args.next().ok_or("-n requires a name")?;
                    ftl_name = Some(
                        CString::new(value.as_bytes())
                            .map_err(|_| "-n name must not contain NUL".to_string())?,
                    );
                    continue;
                }
                Some(option) if option.starts_with('-') && option != "-" => {
                    return Err(format!("unknown option: {option}"));
                }
                _ => {}
            }
        }
        if nbd_device.is_some() {
            return Err(format!("unexpected argument: {}", arg.to_string_lossy()));
        }
        nbd_device = Some(PathBuf::from(arg));
    }

    let nbd_device = nbd_device.ok_or("missing <nbd-device>")?;
    Ok(Invocation::Run(Options {
        nbd_device,
        device,
        name: ftl_name,
    }))
}

/// Run the front end for parsed `options`.
fn run(options: Options) -> Result<(), String> {
    let ftl = Ftl::open(options.device, options.name.as_ref())
        .map_err(|errno| format!("cannot open FTL (errno {errno})"))?;
    install_stop_handler().map_err(|err| format!("cannot install signal handler: {err}"))?;
    let mut nbd = KernelNbd::attach(&options.nbd_device, ftl.size).map_err(|err| {
        format!(
            "cannot attach NBD device {}: {err}",
            options.nbd_device.display()
        )
    })?;

    let serve_result = serve(&ftl, nbd.server());
    let stop_result = nbd.stop();
    serve_result.map_err(|err| format!("NBD server failed: {err}"))?;
    stop_result.map_err(|err| format!("NBD detach failed: {err}"))?;
    Ok(())
}

fn main() -> ExitCode {
    let invocation = match parse_args(std::env::args_os().skip(1)) {
        Ok(invocation) => invocation,
        Err(err) => {
            eprintln!("nbd-ftl: {err}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let Invocation::Run(options) = invocation else {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    };
    match run(options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("nbd-ftl: {err}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI32, AtomicUsize};
    use std::sync::Arc;

    fn parse_ok(args: &[&str]) -> Invocation {
        parse_args(args.iter().map(OsString::from)).expect("valid arguments")
    }

    #[test]
    fn parse_args_accepts_device_name_and_nbd_device() {
        assert_eq!(
            parse_ok(&["-d", "zone", "-n", "/dev/nullb0", "/dev/nbd0"]),
            Invocation::Run(Options {
                nbd_device: PathBuf::from("/dev/nbd0"),
                device: DeviceModule::Zone,
                name: Some(CString::new("/dev/nullb0").unwrap()),
            })
        );
        assert_eq!(parse_ok(&["-h"]), Invocation::Help);
        assert_eq!(
            parse_ok(&["-d", "file", "-n", "/tmp/ftl-state", "/dev/nbd0"]),
            Invocation::Run(Options {
                nbd_device: PathBuf::from("/dev/nbd0"),
                device: DeviceModule::File,
                name: Some(CString::new("/tmp/ftl-state").unwrap()),
            })
        );
        assert_eq!(
            parse_ok(&["--", "--nbd"]),
            Invocation::Run(Options {
                nbd_device: PathBuf::from("--nbd"),
                device: DeviceModule::Ramdisk,
                name: None,
            })
        );
    }

    #[test]
    fn parse_args_rejects_bad_options() {
        assert!(parse_args([]).unwrap_err().contains("nbd-device"));
        assert!(parse_args([OsString::from("-d"), OsString::from("nand")])
            .unwrap_err()
            .contains("unknown device"));
        assert!(parse_args([OsString::from("-d")])
            .unwrap_err()
            .contains("-d"));
        assert!(parse_args([OsString::from("-n")])
            .unwrap_err()
            .contains("-n"));
        assert!(
            parse_args([OsString::from("-x"), OsString::from("/dev/nbd0")])
                .unwrap_err()
                .contains("unknown option")
        );
        assert!(
            parse_args([OsString::from("/dev/nbd0"), OsString::from("/dev/nbd1")])
                .unwrap_err()
                .contains("unexpected argument")
        );
    }

    fn read_reply(stream: &mut UnixStream) -> (u32, u64) {
        let mut raw = [0u8; REPLY_BYTES];
        stream.read_exact(&mut raw).expect("reply header");
        assert_eq!(
            u32::from_be_bytes(raw[0..4].try_into().unwrap()),
            REPLY_MAGIC
        );
        (
            u32::from_be_bytes(raw[4..8].try_into().unwrap()),
            u64::from_be_bytes(raw[8..16].try_into().unwrap()),
        )
    }

    fn send_request(stream: &mut UnixStream, command: u32, handle: u64, offset: u64, len: u32) {
        let raw = request_header(&Request {
            command,
            fua: false,
            handle,
            offset,
            len,
        });
        stream.write_all(&raw).expect("request header");
    }

    #[test]
    fn protocol_round_trip_maps_commands_and_rejects_out_of_range() {
        let base = format!(
            "{}/nbd-ftl-test-{}",
            std::env::temp_dir().display(),
            std::process::id()
        );
        let name = CString::new(base.as_bytes()).unwrap();

        let ftl = Ftl::open(DeviceModule::Ramdisk, Some(&name)).expect("open ramdisk");
        let size = ftl.size;
        assert_eq!(size, usable_capacity(1 << 30).unwrap());
        assert!(size < 1 << 30);
        assert!(size.is_multiple_of(u64::from(BLOCK_SIZE)));
        let (server_sock, mut client_sock) = UnixStream::pair().expect("socket pair");
        let server = thread::spawn(move || {
            let mut server_sock = server_sock;
            let result = serve(&ftl, &mut server_sock);
            drop(ftl);
            result
        });

        let offset = 3 * u64::from(BLOCK_SIZE);
        let payload: Vec<u8> = (0..2 * u64::from(BLOCK_SIZE))
            .map(|i| ((i * 37 + 11) % 251) as u8)
            .collect();
        send_request(
            &mut client_sock,
            NBD_CMD_WRITE,
            7,
            offset,
            payload.len() as u32,
        );
        client_sock.write_all(&payload).expect("write payload");
        assert_eq!(read_reply(&mut client_sock), (0, 7));

        send_request(
            &mut client_sock,
            NBD_CMD_READ,
            8,
            offset,
            payload.len() as u32,
        );
        assert_eq!(read_reply(&mut client_sock), (0, 8));
        let mut read_back = vec![0u8; payload.len()];
        client_sock
            .read_exact(&mut read_back)
            .expect("read payload");
        assert_eq!(read_back, payload);

        send_request(&mut client_sock, NBD_CMD_FLUSH, 9, 0, 0);
        assert_eq!(read_reply(&mut client_sock), (0, 9));

        send_request(&mut client_sock, NBD_CMD_TRIM, 10, 0, BLOCK_SIZE);
        assert_eq!(read_reply(&mut client_sock), (libc::EOPNOTSUPP as u32, 10));

        send_request(&mut client_sock, NBD_CMD_READ, 11, size - 4, 8);
        assert_eq!(read_reply(&mut client_sock), (libc::EINVAL as u32, 11));

        send_request(&mut client_sock, NBD_CMD_WRITE, 12, size - 4, 8);
        client_sock
            .write_all(&[1; 8])
            .expect("invalid write payload");
        assert_eq!(read_reply(&mut client_sock), (libc::EINVAL as u32, 12));
        // The rejected write still consumed its payload, so the next command
        // starts on a request boundary.
        send_request(&mut client_sock, NBD_CMD_FLUSH, 13, 0, 0);
        assert_eq!(read_reply(&mut client_sock), (0, 13));

        send_request(&mut client_sock, NBD_CMD_WRITE_ZEROES, 14, 0, BLOCK_SIZE);
        assert_eq!(read_reply(&mut client_sock), (libc::EOPNOTSUPP as u32, 14));

        send_request(&mut client_sock, 9, 15, 0, 0);
        assert_eq!(read_reply(&mut client_sock), (libc::EINVAL as u32, 15));

        let valid = request_header(&Request {
            command: NBD_CMD_READ,
            fua: false,
            handle: 1,
            offset: 0,
            len: 0,
        });
        assert_eq!(parse_request(&valid).unwrap().command, NBD_CMD_READ);
        let fua = request_header(&Request {
            command: NBD_CMD_WRITE,
            fua: true,
            handle: 2,
            offset: 0,
            len: 4,
        });
        assert!(parse_request(&fua).unwrap().fua);
        let mut bad = valid;
        bad[0] ^= 0xff;
        assert!(parse_request(&bad).is_err());

        send_request(&mut client_sock, NBD_CMD_DISC, 16, 0, 0);
        drop(client_sock);
        server
            .join()
            .expect("server thread")
            .expect("server result");
    }

    struct MockFtl {
        size: u64,
        writes: AtomicUsize,
        flushes: AtomicUsize,
        flush_error: AtomicI32,
    }

    impl MockFtl {
        fn new(size: u64) -> Self {
            Self {
                size,
                writes: AtomicUsize::new(0),
                flushes: AtomicUsize::new(0),
                flush_error: AtomicI32::new(0),
            }
        }
    }

    impl BlockDevice for MockFtl {
        fn range_valid(&self, offset: u64, len: u64) -> bool {
            offset.checked_add(len).is_some_and(|end| end <= self.size)
        }

        fn read_at(&self, _offset: u64, buffer: &mut [u8]) -> Result<(), i32> {
            buffer.fill(0);
            Ok(())
        }

        fn write_at(&self, _offset: u64, _buffer: &mut [u8]) -> Result<(), i32> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn flush(&self) -> Result<(), i32> {
            self.flushes.fetch_add(1, Ordering::SeqCst);
            match self.flush_error.load(Ordering::SeqCst) {
                0 => Ok(()),
                errno => Err(errno),
            }
        }
    }

    #[test]
    fn flush_reaches_the_ftl_and_failures_become_replies() {
        let ftl = Arc::new(MockFtl::new(4096));
        let (server_sock, mut client_sock) = UnixStream::pair().expect("socket pair");
        let server_ftl = Arc::clone(&ftl);
        let server = thread::spawn(move || {
            let mut server_sock = server_sock;
            serve(&*server_ftl, &mut server_sock)
        });

        send_request(&mut client_sock, NBD_CMD_FLUSH, 1, 0, 0);
        assert_eq!(read_reply(&mut client_sock), (0, 1));
        assert_eq!(ftl.flushes.load(Ordering::SeqCst), 1);

        ftl.flush_error.store(libc::EIO, Ordering::SeqCst);
        send_request(&mut client_sock, NBD_CMD_FLUSH, 2, 0, 0);
        assert_eq!(
            read_reply(&mut client_sock),
            (libc::EIO as u32, 2),
            "a failed FTL flush is reported through the NBD error field"
        );
        assert_eq!(ftl.flushes.load(Ordering::SeqCst), 2);

        ftl.flush_error.store(0, Ordering::SeqCst);
        send_request(&mut client_sock, NBD_CMD_WRITE, 3, 0, 4);
        client_sock.write_all(&[0u8; 4]).expect("write payload");
        assert_eq!(read_reply(&mut client_sock), (0, 3));
        assert_eq!(ftl.flushes.load(Ordering::SeqCst), 2);

        let fua = request_header(&Request {
            command: NBD_CMD_WRITE,
            fua: true,
            handle: 4,
            offset: 0,
            len: 4,
        });
        client_sock.write_all(&fua).expect("FUA request header");
        client_sock.write_all(&[0u8; 4]).expect("FUA payload");
        assert_eq!(read_reply(&mut client_sock), (0, 4));
        assert_eq!(ftl.flushes.load(Ordering::SeqCst), 3);
        assert_eq!(ftl.writes.load(Ordering::SeqCst), 2);

        send_request(&mut client_sock, NBD_CMD_DISC, 5, 0, 0);
        drop(client_sock);
        server
            .join()
            .expect("server thread")
            .expect("server result");
    }
}
