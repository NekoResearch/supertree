# supertree

Instant copy-on-write Git worktrees on macOS.

`supertree` keeps a warmed golden worktree inside an APFS disk image. A new worktree is a
`clonefile` copy of that one image, mounted as its own volume and registered as a normal
Git worktree. Dependencies and ignored build output that were warmed into the golden image
come along for free. A pre-mounted pool of warm clones makes `supertree new` a metadata
rename instead of a mount, and `supertree rm` hides the clone and detaches it in the
background.

Design and benchmarks against clove: [docs/design.md](docs/design.md).

## Requirements

- macOS with `hdiutil` (tested on macOS 15.4, APFS)
- `git` 2.31 or newer (`rev-parse --path-format=absolute`)
- Rust 1.88+ to build (no third-party crates)

## Build and install

```sh
cargo build --release
install -m 755 target/release/supertree ~/.local/bin/supertree
```

## Quick start

```sh
cd ~/code/myapp
supertree init --base main --size 300G --pool 1 --warm "pnpm install"
wt="$(supertree new feature/login)"
cd "$wt"
```

`new` prints only the worktree path on stdout, so it works in command substitution.

## Commands

```
supertree init [--base <ref>] [--size <size>] [--pool <n>] [--warm <cmd>]...
supertree new <branch> [--name <name>]
supertree ls
supertree rm <name> [--force] [--delete-branch]
supertree mount [name]
supertree refresh [--base <ref>] [--size <size>] [--pool <n>] [--warm <cmd>]...
supertree gc
supertree deinit
```

- `init` builds golden generation 1: detached worktree at the base branch inside a new
  sparse APFS image, then each `--warm` command in order. Without `--base`, the base is
  `origin/HEAD` if present, else `main`, `master`, or the current branch. `--pool` is the
  number of mounted warm clones kept ahead, 1 to 16, default 1. `--size` defaults to `300G`.
- `new <branch>` creates a **new** branch at the golden commit (fails if the branch exists)
  and a clone named after the branch, or `--name`. Each `new` claims a warm pool slot when
  one is ready, otherwise clones and mounts the golden image directly. A detached refill
  restores the pool in the background.
- `ls` lists clones with branch, mount state, and worktree path.
- `rm <name>` refuses if the clone is unmounted or has uncommitted changes, unless
  `--force`. It deletes the worktree registration and returns after moving the clone to the
  hidden trash path; a detached reaper detaches the volume and deletes its files.
  `--delete-branch` runs `git branch -d`; the branch is kept with a warning if Git refuses.
- `mount [name]` reattaches one or all unmounted clones after a reboot.
- `refresh` rebuilds the golden image as the next generation from the stored config, runs
  all warm steps again, swaps the current generation, drops the old generation and replaces
  stale pool slots. Existing clones are untouched.
- `gc` retries trash entries whose background detach failed because the volume was busy.
- `deinit` removes state, pool slots, and the empty clone root. It refuses while clones or
  unfinished trash entries exist.

Everything works from inside any supertree clone too; state resolves through Git's common
directory.

## Layout

```
<repo>/.git/supertree/            state
<repo>.supertree/<name>/<repo>    worktree (mounted clone volume)
```

Clones are locked Git worktrees (`git worktree list` shows `locked`) so `git worktree
remove` cannot bypass supertree's volume handling.

## Measured

Mac15,12, Apple M3, 8 GB, macOS 15.4.1, APFS, 5000 tracked files + 20000 ignored files.
clove v0.1.22 (`c088e9d5`) `bench_new` release example, in-process timings. supertree CLI
wall clock, same machine and file counts; fixture shape differs slightly.

| | clove | supertree |
|---|---|---|
| `new` with warm clone | 95.8 ms | 20.0 ms median |
| `new` cold | 361.4 ms | 189.3 ms median |
| `rm` visible | 534.3 ms | 27.6 ms median |
| first `git status` in new clone | not reported | 57.2 ms median |

`rm` returns before the background unmount, which still takes roughly 0.3 s off the
caller's path. See [docs/design.md](docs/design.md) for cold-step breakdowns, the rejected
directory-clonefile design, limits, and the fault model.

## Tests

```sh
cargo test --release
```

Integration tests in `tests/e2e.rs` mount real sparse images, exercise a full
init/new/dirty-rm/force-rm/refresh/mount/deinit lifecycle, check failure rollback, and
clean up every attachment they create.

## Limitations in 0.1

- macOS only.
- `new` creates new branches only; existing branch checkout and detached clones are not
  supported.
- Warm commands rerun in full on `refresh`; there is no toolchain detection, incremental
  input hashing, or copying of local env files.
- No submodule or LFS special handling; whatever `git worktree add` and your warm commands
  do is what the golden image contains.
- No trash restore, checkpoints, fork, disk usage reporting, TUI, or agent harness setup.
- A clone is a mounted sparseimage volume, so it appears in `hdiutil info`; mounts live
  under `<repo>.supertree` rather than `/Volumes`. The golden image defaults to a 300G
  sparse maximum and has no resize command yet.
- A crash in the middle of `new` can leave an admin directory or partial clone that needs
  manual cleanup; there is no automatic interrupted-create GC yet.
