# The C ABI

Every implementation in this tree is Rust. The archive the build produces is
`libftl_rust.a`, and the C surface is the four headers under `include/`.
This document explains that boundary, what a consumer can call, and how the
tree proves it still works.

## What remains in the C ABI

The C surface is the flash module boundary:

- `include/module.h`: `ffi_module_init`, `ffi_module_exit`,
  `PAGE_FTL_MODULE` and `BLOCK_FTL_MODULE`.
- `include/flash.h`: `struct flash_device`, `struct flash_operations`
  (`open`, `write`, `read`, `ioctl`, `close` and `flush`), and
  `ffi_flash_module_init` and `ffi_flash_module_exit`.
- `include/page.h`: `PAGE_FTL_IOCTL_TRIM`, used with `flash->f_op->ioctl`.
- `include/block.h`: `BLOCK_FTL_IOCTL_TRIM`, used with `flash->f_op->ioctl`.

The internal `device.h`, `file.h`, backend headers, utility headers, generated
geometry header and module entry points for the FTL and device layers were
removed in issue #182. C consumers reach the page and block FTLs only through
`flash->f_op`, and device backends are selected by the flags passed to
`ffi_module_init` (`module.h` defines the non-default flags, including
`FILE_MODULE`). `BLOCK_FTL_MODULE` selects the block mapping module while
`PAGE_FTL_MODULE` remains the default. Rust callers use `module::init` and the
safe `FlashHandle` methods. The C module and flash shims remain for
compatibility.

## Why the headers still say `extern "C"`

The headers are the contract a C or C++ consumer compiles against. `extern "C"`
keeps C++ from mangling the names. The check is mechanical:

```text
$ g++ -std=c++17 -Iinclude -c probe.cpp -o probe.o
$ nm -g probe.o | grep ffi_module_init
                 U _ffi_module_init
```

The Rust side defines the same symbol with `#[no_mangle]` and `extern "C"` in
`src/ffi_module.rs`.

## The `ffi_` naming rule

Every symbol the archive exports carries the `ffi_` prefix.

The tree exports four unmangled functions, all declared in the headers: the
module pair and the flash pair. There are no exported symbols without a header
declaration and no declared symbol missing from the archive.

## The types the ABI passes

A struct both sides read by offset stays `#[repr(C)]` and has its offsets
asserted on both sides:

| Type | Header | Rust |
| --- | --- | --- |
| `flash_device` | `include/flash.h` | `src/ffi_flash.rs` |
| `flash_operations` | `include/flash.h` | `src/ffi_flash.rs` |

`FLASH_STATIC_ASSERT` pins the C layouts. The Rust layout tests live beside the
mirrors in `src/ffi_flash.rs` and run under `make test`.

Everything below the flash handle is a Rust type: `FlashHandle`, `Ftl`,
`PageFtl`, `BlockFtl`, `Device`, `Board`, `DeviceBackend`, `PageRequest`,
`FileDevice`, the journal state and the backend structs. They carry no
`repr(C)` and cross no C prototype. Journal and checkpoint persistence stays on
the device, so it adds no host checkpoint path and no C symbol.

## Ownership and lifetime

- The module handle comes from `ffi_module_init` and goes back to
  `ffi_module_exit`. `ffi_module_exit` calls `Ftl::teardown` with exclusive
  access. A non-zero teardown result leaves the handle live for a retry, and a
  successful teardown drops the flash allocation.
- `ffi_flash_module_init` allocates an empty `flash_device` handle and
  `ffi_flash_module_exit` releases it. A `NULL` handle is a logged no-op for
  both exit functions.
- `FlashHandle` owns the shared `Arc<Mutex<()>>` and the optional boxed `Ftl`
  without any C layout. `ffi_flash::FfiFlash` wraps it for C, with
  `#[repr(C)] flash_device` first.
- `PageFtlHandle` owns `Arc<Mutex<PageFtl>>` and a collector stop flag. Its
  `Ftl` methods lock the state mutex, so the collector and callers share the
  FTL without raw pointers. `BlockFtl` implements `Ftl` directly because it
  has no background thread. Both own `Device`, which owns `Board` and one
  boxed `DeviceBackend`. Dropping the FTL drops the backend and its buffers.
  No C request type exists between the FTL and the backend.

## The call boundary

```mermaid
flowchart LR
    A["C or C++ consumer"] --> B["include/*.h<br/>extern C declarations"]
    B --> C["libftl_rust.a"]
    C --> D["ffi_module_init / exit<br/>and flash.h layout"]
    D --> E["FlashHandle<br/>flash boundary shims"]
    E --> F["Ftl trait<br/>PageFtl over a backend"]
    F --> G["Device wrapper<br/>DeviceBackend trait"]
    G --> H["ramdisk, file, bluedbm, zone or raspberry"]
```

Only the first arrow into `libftl_rust.a` is a C ABI crossing. The arrow from
`FlashHandle` to `Ftl` is a Rust trait call under the handle lock. The arrow
from `Device` to the backend is another Rust trait call. See
[docs/architecture.md](architecture.md) section 4 for the complete boundary
inventory.

## How the ABI is proven

`make consumer-check` installs the library and headers into a staging prefix,
compiles a C consumer with `-Wall -Wextra -Werror`, links it against
`libftl_rust.a`, and runs it. The consumer calls `ffi_module_init` with
`PAGE_FTL_MODULE` and `RAMDISK_MODULE`, calls `flash->f_op->open`, writes,
reads, verifies the bytes, closes and calls `ffi_module_exit`. It then opens
`BLOCK_FTL_MODULE`, issues `BLOCK_FTL_IOCTL_TRIM`, closes and exits.
`flash->f_op->flush` returns 0 after persisting pending writes or a negated
errno. The `ffi_flash` unit tests exercise the shim and its NULL-handle
rejection.

CI runs `make consumer-check` and also compiles all headers with the
`make check` static-analysis tools. The Rust half is covered by
`cargo clippy --all-targets -- -D warnings`, `cargo fmt --check`,
`cargo doc` with `-D warnings`, and the unit and feature test suites.
