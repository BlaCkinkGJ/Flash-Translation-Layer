# src/AGENTS.md

The Rust rules for the crate: `src/`, `benchmark.rs`, `integration-test.rs`,
`nbd-ftl.rs`, `example/` and `tests/`. The root
[AGENTS.md](../AGENTS.md) holds the project overview, the build and check
commands, the permissions and the writing rules.
Build and test details live in
[docs/build-and-test.md](../docs/build-and-test.md), permissions in
[docs/permissions.md](../docs/permissions.md), and the orchestrator workflow in
[docs/orchestrator.md](../docs/orchestrator.md).

## Rust

- `src/lib.rs` is the crate root, built as `staticlib` (what C links) and
  `rlib` (what `tests/` link). Edition 2021. Dependencies: `log`, `env_logger`
  (wrapped by `src/log.rs`), `anyhow` for internal error context and `libc`
  for the C ABI types. `RUST_LOG` filters.
- `cargo clippy --all-targets -- -D warnings` is a build blocker and is the
  `-Werror` policy now that no C source is compiled here.
- Every C-visible symbol sits in an `extern "C"` function beside the native code
  it wraps, and documents its safety contract.
- The C ABI rules bind the Rust side too, and `include/AGENTS.md` holds them:
  the `ffi_` prefix, `#[repr(C)]` with its offsets asserted on both sides, the
  one JSON object per line in the log, and the `pthread` fields in
  `struct device` and `struct device_request`.
- Rust formatting is rustfmt's, at its default width of 100 columns.
  `make cargo-fmt` runs `cargo fmt --all -- --check` and is a build blocker, so
  run `cargo fmt --all` instead of wrapping by hand.
- A test too slow for the Miri interpreter shrinks its workload under
  `#[cfg(miri)]`, so `make cargo-miri` stays inside the CI budget. The
  `#[cfg(not(miri))]` branch keeps the full workload and the `#[cfg(miri)]`
  branch the smallest one that still exercises the same path. A test that
  trips a Miri abort on purpose keeps running normally and carries
  `#[cfg_attr(miri, ignore = "...")]` with the reason.
- A test fixture that hands a pointer to code under test takes it from a raw
  place (`ptr::addr_of_mut!(*f.pgftl)`) or owns the allocation raw
  (`Box::into_raw` with a `Drop` that frees it), so a later write through the
  owning `Box` never invalidates a delivered pointer. Only Miri sees it.
- A test-only variant of a production entry point lives beside it under
  `#[cfg(test)]` and is named in the `docs/guards.md` seams section.

## Rust Style Guide

The crate follows the [Google Rust Style
Guide](https://google.github.io/styleguide/rustguide.html) and the file layout
from [Newspaper Code
Structure](https://kentcdodds.com/blog/newspaper-code-structure).

- Keep the public surface at the top of a file. `//!` module docs name the
  public entry points, public types and entry points follow, private helpers
  sit below them, and `mod tests` stays at the bottom. C-flow helpers may stay
  beside their caller when moving them would break the port's order.
- Import types and traits unqualified and import their module
  (`use crate::bits`). Qualify calls to free functions with the module name
  (`bits::set_bit`, `map::get_free_page`, `module::ffi_module_init`). Keep
  one module per `use` statement. Glob imports are limited to `use super::*` in
  inline test modules.
- Document every public item. Add `# Errors`, `# Panics` and `# Safety`
  sections wherever they apply. Mark pure getters and constructors
  `#[must_use]`. Constructors use `new` or `try_new`, and a type with a natural
  empty value implements `Default`.
- Put `SAFETY:` above every `unsafe` block and `unsafe impl`. A safe function
  that relies on raw pointer preconditions is `unsafe`, and its `# Safety`
  section states the contract. The non-test build denies
  `clippy::undocumented_unsafe_blocks`.
- The lints in `[lints.rust]` and `[lints.clippy]` in `Cargo.toml` are part of
  `make cargo-clippy`. Fix the code when a lint fires. An unavoidable
  `#[allow]` carries a comment naming why. `cognitive_complexity` holds each
  production function at clippy's default threshold of 25 and is relaxed
  under `cfg(test)` because assertion macros count as branches.
- Prefer functional Rust where it stays clear: iterator adapters, chained
  expressions and pure helpers instead of mutable loops and temporary state.
  Keep mutation local where a state machine or device side effect needs it.
  New and refactored FTL paths return `anyhow::Result`. Convert errors to
  errno only at the C ABI boundary.

## Adding a new device backend

Implement it in `src/device/<name>.rs`, add a `USE_<NAME>_DEVICE` switch, a
geometry section in `ftl.yaml` (whose rules are `tools/AGENTS.md`, then run
`make config`), a `DEVICE_LIBS` entry (the library the backend binds) and a
cargo feature mirroring the existing ones, wire the entry into the table in
`src/device/mod.rs`, declare its `ffi_` pair in a header under `include/`
(whose rules are `include/AGENTS.md`), and add a Rust test beside the backend.

## Adding a new FTL policy

The page FTL lives under `src/ftl/page/` and the block FTL under
`src/ftl/block/`. Declare a new module in that directory's `mod.rs`. Register
its C ABI entry point in `src/ftl/page/interface.rs` or
`src/ftl/block/interface.rs` and declare it in `include/page.h` or
`include/block.h` when C calls it. Shared lock policy lives in
`src/ftl/lock.rs` and the shared module root is `src/ftl/mod.rs`. Keep
allocation, GC or merge ownership and locking in one place, with Rust owning
the FTL state and the device IO.

## Mixing Rust

New Rust modules go in `src/`, re-exported from `src/lib.rs`. A C caller
reaches them through `extern "C"` declarations in a header under `include/`,
which stays the ABI contract: Rust owns the logic and the IO. That header
follows `include/AGENTS.md`, the `ffi_` prefix, the wrapper and the layout
assertions both sides, and a Rust-only type carries no repr at all.
