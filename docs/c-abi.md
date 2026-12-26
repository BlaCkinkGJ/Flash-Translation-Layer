# The C ABI

Every implementation in this tree is Rust. The archive the build produces is
`libftl_rust.a`, and the C surface is the nine headers under `include/`.
This document explains that boundary, what a consumer can call, and how the
tree proves it still works.

## What remains in the C ABI

The C surface is the flash module boundary plus the independent utility
headers:

- `include/module.h`: `ffi_module_init` and `ffi_module_exit`.
- `include/flash.h`: `struct flash_device`, `struct flash_operations`,
  `ffi_flash_module_init` and `ffi_flash_module_exit`.
- `include/page.h`: `PAGE_FTL_IOCTL_TRIM`, used with `flash->f_op->ioctl`.
- `include/bits.h`, `include/crc32.h`, `include/list.h`, `include/lru.h`,
  `include/log.h` and `include/ftl-config.h`: bitmap, checksum, container,
  logging and generated-geometry helpers.

The internal `device.h`, backend headers and module entry points for the FTL
and device layers were removed in issue #182. C consumers reach the page FTL
only through `flash->f_op`, and device backends are selected at compile time
and initialized inside `ffi_module_init`.

## Why the headers still say `extern "C"`

The headers are the contract a C or C++ consumer compiles against. `extern "C"`
keeps C++ from mangling the names. The check is mechanical:

```text
$ g++ -std=c++17 -Iinclude -c probe.cpp -o probe.o
$ nm -g probe.o | grep ffi_module_init
                 U _ffi_module_init
```

The Rust side defines the same symbol with `#[no_mangle]` and `extern "C"` in
`src/module.rs`.

## The `ffi_` naming rule

Every symbol the archive exports carries the `ffi_` prefix except `crc32`,
which predates the migration and keeps its plain name (`include/crc32.h`,
`src/crc32.rs`).

The tree exports 20 unmangled functions. All 20 are declared in the headers:
the module pair, the flash pair, five bitmap functions, four list helpers,
four LRU helpers and `crc32`. There are no exported symbols without a header
declaration and no declared symbol missing from the archive.

## The types the ABI passes

A struct both sides read by offset stays `#[repr(C)]` and has its offsets
asserted on both sides:

| Type | Header | Rust |
| --- | --- | --- |
| `flash_device` | `include/flash.h` | `src/flash.rs` |
| `flash_operations` | `include/flash.h` | `src/flash.rs` |
| `list_node_t` | `include/list.h` | `src/list.rs` |
| `lru_node` | `include/lru.h` | `src/lru.rs` |
| `lru_cache` | `include/lru.h` | `src/lru.rs` |

`FLASH_STATIC_ASSERT`, `LIST_STATIC_ASSERT` and `LRU_STATIC_ASSERT` pin the C
layouts. The Rust layout tests live beside the mirrors in `src/flash.rs`,
`src/list.rs` and `src/lru.rs`, and run under `make test`.

Everything below the flash handle is a Rust type: `FlashHandle`, `Ftl`,
`PageFtl<B>`, `Device<B>`, `Board`, `DeviceBackend`, `PageRequest` and the
backend structs. They carry no `repr(C)` and cross no C prototype.

## Ownership and lifetime

- The module handle comes from `ffi_module_init` and goes back to
  `ffi_module_exit`. `ffi_module_exit` calls `Ftl::teardown` under the handle
  lock. A non-zero teardown result leaves the handle live for a retry, and a
  successful teardown drops the flash allocation.
- `ffi_flash_module_init` allocates an empty `flash_device` handle and
  `ffi_flash_module_exit` releases it. A `NULL` handle is a logged no-op for
  both exit functions.
- `FlashHandle` owns the boxed flash allocation. Its first field is the
  `#[repr(C)] flash_device` C consumers receive. The allocation also owns the
  shared `Arc<Mutex<()>>` and the optional boxed `Ftl`.
- `PageFtl<B>` owns `Device<B>`, which owns `Board` and one `DeviceBackend`.
  Dropping the FTL drops the backend and its buffers. No C request type exists
  between the FTL and the backend.
- A list is released by `ffi_list_free`. The node's `data` pointer belongs to
  the caller. An LRU cache is created by `ffi_lru_init` and released by
  `ffi_lru_free`. Its C size is smaller than the Rust value, so only the
  initializer allocates one.

## The call boundary

```mermaid
flowchart LR
    A["C or C++ consumer"] --> B["include/*.h<br/>extern C declarations"]
    B --> C["libftl_rust.a"]
    C --> D["ffi_module_init / exit<br/>and flash.h layout"]
    D --> E["FlashHandle<br/>flash boundary shims"]
    E --> F["Ftl trait<br/>PageFtl over a backend"]
    F --> G["Device wrapper<br/>DeviceBackend trait"]
    G --> H["ramdisk, bluedbm, zone or raspberry"]
```

Only the first arrow into `libftl_rust.a` is a C ABI crossing. The arrow from
`FlashHandle` to `Ftl` is a Rust trait call under the handle lock. The arrow
from `Device<B>` to the backend is another Rust trait call. See
[docs/architecture.md](architecture.md) section 4 for the complete boundary
inventory.

## How the ABI is proven

`make consumer-check` installs the library and headers into a staging prefix,
compiles a C consumer with `-Wall -Wextra -Werror`, links it against
`libftl_rust.a`, and runs it. The consumer calls `ffi_module_init` with
`PAGE_FTL_MODULE` and `RAMDISK_MODULE`, calls `flash->f_op->open`, writes,
reads, verifies the bytes, closes and calls `ffi_module_exit`.

CI runs `make consumer-check` and also compiles all headers with the
`make check` static-analysis tools. The Rust half is covered by
`cargo clippy --all-targets -- -D warnings`, `cargo fmt --check`,
`cargo doc` with `-D warnings`, and the unit and feature test suites.
