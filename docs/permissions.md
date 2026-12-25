# Permissions and maintenance

What an agent may do without asking, what needs approval, and how these
documents stay current. The orchestrating agent has one extra allowance, in
[orchestrator.md](orchestrator.md).

## Allowed without prompting

Reading any file, compiling one Rust source with the project flags, `cargo
build` / `check` / `test`, editing sources, headers, manifests and tests, `make
check` / `flow` over the headers, `make consumer-check`, and `clang-format -i`
on touched files.

## Ask before

`make install` (writes to `/usr/local`), a full `make clean && make test` /
`integration-test` / `benchmark.out` (slow), `git commit`, `git push`, branch,
force-push or history rewrites, modifying `Makefile`, `Cargo.toml`,
`.clang-format`, `Doxyfile` or the CI workflow, adding or removing
dependencies, deleting files or directories, and anything that touches the
real hardware backends (zoned / bluedbm / raspberry).

## Never

Commit secrets or user-specific paths, commit build artifacts (`*.o`, `*.out`,
`*.a`, `target/`, `doxygen/`), bypass `-Werror` (clippy `-D warnings` or the
consumer check's flags), or hand-edit generated files. One focused, formatted
change per pull request.

This is a local userspace library with no credentials and no network IO. Never
commit device paths from the maintainer's environment: backend configuration
is a build-time concern (`USE_*_DEVICE` flags), not data. `make check`
(cppcheck, flawfinder, lizard) is the first line of review.

## Maintenance

- These files are living documentation. Update the one that owns the rule in
  the same PR that changes a build flag, target, test, or convention.
- Keep the root `AGENTS.md` under ~200 lines. A rule that belongs to one
  directory goes in that directory's `AGENTS.md` (`src/`, `include/`, `tools/`
  today) rather than in the root file. Test the files: ask an AI assistant to
  do a common task using only them, and fix what it gets wrong.
