# include/AGENTS.md

The rules for the C ABI surface: the headers under `include/` and the Rust that
exports or mirrors them. Every rule below guards a C or C++ consumer. The root
[AGENTS.md](../AGENTS.md) holds the project overview, the build and check
commands, the permissions and the writing rules. Build and test details live in
[docs/build-and-test.md](../docs/build-and-test.md), permissions in
[docs/permissions.md](../docs/permissions.md), and the orchestrator workflow in
[docs/orchestrator.md](../docs/orchestrator.md).

## C headers (`include/*.h`, Linux-kernel style, see `.clang-format`)

- Tabs, width 8, column limit 80. Allman braces for functions, K&R-like for
  control flow. Pointer alignment right (`int *p`). `make format` runs
  clang-format against `.clang-format` over `include/*.h`.
- A header declares only what `libftl_rust.a` exports or what a C consumer
  needs to read it, and a declaration goes in the same change that deletes its
  implementation.
- Every `.h` carries the doxygen `@file @brief @author @version @date` block, a
  `#ifndef FOO_H` guard, and `extern "C"` around public declarations, so a C++
  consumer links them. No C++ source lives here, so the build needs no `g++`.
- Every exported symbol carries the `ffi_` prefix. `crc32` (`src/crc32.rs`,
  `include/crc32.h`) predates the migration and keeps its plain name.
- A struct both sides see stays `#[repr(C)]` with its offsets asserted on both
  sides: `include/flash.h`, `include/list.h` and `include/lru.h` against
  `src/flash.rs`, `src/list.rs` and `src/lru.rs`. Drift breaks a build, not
  memory at runtime. Internal FTL and device types stay plain Rust.
- Logging: one JSON object per line from the Rust side (`src/log.rs`), silenced
  by `USE_LOG_SILENT=1`. `include/log.h` is what a C consumer uses.
- Warnings: every header line has to keep `make consumer-check`'s
  `-Wall -Wextra -Werror` clean. The C boundary is only the module and flash
  entry points plus the utility headers. Device backends and the page FTL have
  no C declarations.
