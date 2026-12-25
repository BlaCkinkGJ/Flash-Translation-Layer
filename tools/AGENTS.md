# tools/AGENTS.md

The rules for `ftl.yaml`, the source of truth the generator in this directory
reads. The root [AGENTS.md](../AGENTS.md) holds the project overview, the build
and check commands, the permissions and the writing rules. Build and test
details live in [docs/build-and-test.md](../docs/build-and-test.md), permissions
in [docs/permissions.md](../docs/permissions.md), and the orchestrator workflow
in [docs/orchestrator.md](../docs/orchestrator.md).

## ftl.yaml and its two generated files

`ftl.yaml` layers its tuning into `tuning.global` for settings shared by FTL
modules and `tuning.page_ftl` for the page FTL's GC values. `global.cache_pages`
is the read-cache capacity and zero disables the cache. One geometry section
per backend (`ramdisk`, `zone`, `bluedbm`, `raspberry`, `default`) follows.
`make config` regenerates `src/ftl_config.rs` and `include/ftl-config.h`, both
committed so `cargo build` needs no Python. `make check-config` fails with a
diff when either is stale and runs the generator's tests. A `USE_*_DEVICE`
switch selects a section along with its cargo feature. For a C consumer the
Makefile passes one `-DFTL_BACKEND_<NAME>`, and an explicit `-DDEVICE_NR_*`
still wins. `PAGE_FTL_CACHE_SIZE` and `PAGE_FTL_USE_GLOBAL_RWLOCK` are gone
with the port and are not keys. Cache capacity is `tuning.global.cache_pages`.
