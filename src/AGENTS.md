# src/AGENTS.md

The Rust rules for the crate: `src/`, `benchmark.rs`, `integration-test.rs`,
`example/` and `tests/`. The root [AGENTS.md](../AGENTS.md) still governs the
build commands, the permissions and the orchestrator workflow, and its layout
and snapshot sections describe where this code sits.

## Rust

- `src/lib.rs` is the crate root, built as `staticlib` (what C links) and
  `rlib` (what `tests/` link). Edition 2021. Dependencies: `log`, `env_logger`
  (wrapped by `src/log.rs`) and `libc` for the C ABI types. `RUST_LOG` filters.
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

## Adding a new device backend

Implement it in `src/device/<name>.rs`, add a `USE_<NAME>_DEVICE` switch, a
geometry section in `ftl.yaml` (whose rules are `tools/AGENTS.md`, then run
`make config`), a `DEVICE_LIBS` entry (the library the backend binds) and a
cargo feature mirroring the existing ones, wire the entry into the table in
`src/device/mod.rs`, declare its `ffi_` pair in a header under `include/`
(whose rules are `include/AGENTS.md`), and add a Rust test beside the backend.

## Adding a new FTL policy

New module under `src/ftl/`, declared in `src/ftl/mod.rs`. Register its C ABI
entry point in `src/ftl/page_interface.rs` and declare it in `include/page.h`
when C calls it. Keep allocation, GC ownership and locking in one place, with
Rust owning the FTL state and the device IO.

## Mixing Rust

New Rust modules go in `src/`, re-exported from `src/lib.rs`. A C caller
reaches them through `extern "C"` declarations in a header under `include/`,
which stays the ABI contract: Rust owns the logic and the IO. That header
follows `include/AGENTS.md`, the `ffi_` prefix, the wrapper and the layout
assertions both sides, and a Rust-only type carries no repr at all.
