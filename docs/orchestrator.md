# Orchestrator workflow

These govern the orchestrating agent alone. A sub agent follows the single
task brief it is handed, plus the rest of the root [AGENTS.md](../AGENTS.md)
and the `AGENTS.md` beside the code it touches. The orchestrator may commit,
push, create branches and worktrees and merge pull requests once the gates
below are met, without asking, as the one exception to `Ask before` in
[permissions.md](permissions.md).

## Work order

Land the open pull requests first, then take the rest in dependency order,
running issues that touch disjoint files in parallel, one worktree and one sub
agent each, so that no two agents edit the same file. Tell every agent still
working to rebase onto the new `main` when a pull request merges, and file an
issue the moment the work uncovers one.

## Per issue

The issue body is the binding spec, not a summary of it, so read it and read
the code it names. For a port, implement against the original and compare the
two behaviours before calling it done, down to return values, error codes,
ownership and free ordering, allocation failure paths, null and out of range
inputs, struct layout and counter updates. CI must pass. Line coverage of the
lines the pull request adds or changes must reach 90 per cent, measured by
intersecting `git diff <base>...HEAD` with the per line hits from `cargo
llvm-cov --all-targets --lcov`. Open the pull request with `Closes #N` and a
title naming the task, then review it with at least three agents, one axis
each: standards (`/skill:code-review` against the root file and the
per-directory `AGENTS.md` files), spec (the issue body against the diff) and
correctness and lean (`/skill:ponytail-review`). Fix what they find, repeat
until a round finds nothing meaningful, rejecting a finding that contradicts a
documented convention by quoting it. Squash-merge the pull request with
`gh pr merge --squash` once the checks are green, the findings are settled and
the coverage gate holds, so `main` keeps one commit per pull request and never
carries a merge commit.

## Standing rules

- The cutover is done: every implementation is Rust, and the C surface is the
  exported ABI headers in `include/`, whose rules are
  [include/AGENTS.md](../include/AGENTS.md). New C ABI symbols carry the
  `ffi_` prefix, dead C sources and the declarations of deleted symbols are
  deleted with them.
- Follow the writing rules in the root `AGENTS.md` for commit messages, issue
  bodies, pull request descriptions and comments.
- Do not hard wrap a pull request description or a comment. The only 80 column
  rule here is `clang-format`'s, for `include/*.h`, and GitHub soft wraps
  anyway, so a hard wrap only turns a one sentence edit into a diff of the
  whole block.
- Keep a pull request description under 1000 characters. If it needs more,
  write it up in `docs/`, add it to the README list, and link the file.
- Never force-push `main`, and never merge a pull request whose checks are
  red.
- Squash-merge every pull request. Use `gh pr merge --squash` so the branch
  commits fold into one commit on `main`, and never create a merge commit.
