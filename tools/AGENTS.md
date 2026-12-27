# tools/AGENTS.md

The rules for `ftl.yaml`, the source of truth the generator in this directory
reads. The root [AGENTS.md](../AGENTS.md) holds the project overview, the build
and check commands, the permissions and the writing rules. Build and test
details live in [docs/build-and-test.md](../docs/build-and-test.md), permissions
in [docs/permissions.md](../docs/permissions.md), and the orchestrator workflow
in [docs/orchestrator.md](../docs/orchestrator.md).

## ftl.yaml and its generated file

`ftl.yaml` holds the page FTL's GC tuning values, its clean read-cache
capacity (`cache_pages`, where zero disables the cache), backend options and
one geometry section per backend (`ramdisk`, `file`, `zone`, `bluedbm`,
`raspberry`). Values are integers, plain decimals or booleans (`true` and
`false`). `backend.file.direct` selects direct I/O for the file backend.
`make config` regenerates `src/ftl_config.rs`, which is committed so
`cargo build` needs no Python. `make check-config` fails with a diff when it is
stale and runs the generator's tests. A `USE_*_DEVICE` switch selects a section
along with its cargo feature. `PAGE_FTL_CACHE_SIZE` and
`PAGE_FTL_USE_GLOBAL_RWLOCK` are gone with the port and are not keys.
