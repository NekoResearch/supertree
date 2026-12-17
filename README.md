# supertree

Instant copy-on-write Git worktrees on macOS and Linux.

`supertree` keeps a warmed golden worktree inside copy-on-write storage. A new worktree is
an O(1) clone of that golden state, registered as a normal Git worktree. Dependencies and
ignored build output warmed into the golden image come along for free.

- macOS: APFS disk image, `clonefile(2)`, `hdiutil`, pre-mounted warm pool slots.
- Linux: one btrfs image per repository mounted once, subvolume snapshots for golden,
  pool slots, and clones.

Core logic lives in `crates/supertree-core`. Platform storage backends live in
`crates/supertree/src/platform/{macos,linux}.rs` behind a `Backend` trait.
Design, benchmarks, fault model, and property tests: [docs/design.md](docs/design.md).

## Requirements

- macOS with `hdiutil` and APFS (tested on macOS 15.4), or Linux with `btrfs-progs`
  (`btrfs`, `mkfs.btrfs`) and mounting support.
- Linux mounts one btrfs loop image per repo at `<repo>.supertree`. The first mount needs
  root through direct `mount`, an `/etc/fstab` entry with `user`, or `sudo -n`. See
  [docs/design.md](docs/design.md#linux-backend).
- `git` 2.31 or newer (`rev-parse --path-format=absolute`)
- Rust 1.88+ to build (no third-party crates)

## Build and install

```sh
cargo build --release
install -m 755 target/release/supertree ~/.local/bin/supertree
```

Build for Linux natively in a Linux container or VM with `cargo build --release`, or
cross-check with `cargo check --target aarch64-unknown-linux-gnu`.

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
supertree init [--base <ref>] [--size <size>] [--pool <n>] [--warm <cmd>]... [--copy <path>]...
supertree new <branch> [--name <name>] [--base <ref>] [--existing]
supertree fork <source> <branch> [--name <name>]
supertree ls
supertree rm <name> [--force] [--delete-branch]
supertree trash [empty]
supertree restore <name|id>
supertree mount [name]
supertree refresh [--base <ref>] [--size <size>] [--pool <n>] [--warm <cmd>]... [--copy <path>]...
supertree gc
supertree deinit
```

- `init` builds golden generation 1: detached worktree at the base branch inside new
  copy-on-write storage, copies configured local `--copy` files if present, then runs
  each `--warm` command in order. Without `--base`, the base is `origin/HEAD` if present,
  else `main`, `master`, or the current branch. `--pool` is the number of warm clones kept
  ahead, 1 to 16, default 1. `--size` defaults to `300G`. `--copy` accepts repeatable
  relative file or symlink paths (for example `.env.local`) and copies their current main
  checkout contents into the golden worktree and fresh into every new clone.
- `new <branch>` creates a new branch at the golden commit (fails if it exists) and a
  clone named after the branch, or `--name`. `--base <ref>` starts the new branch at
  another commit. `--existing` checks out an existing branch that is not already checked
  out in another worktree. When the target commit differs from the golden commit, tracked
  files are reset to it while ignored warm files remain. Each new clone copies configured
  local files fresh from the main checkout. Pool slots are claimed in O(1); a detached
  refill restores the pool.
- `fork <source> <branch>` creates a new clone and branch from another clone's live
  storage, preserving its commits, staged index, ignored files, and uncommitted changes.
  The source clone must be mounted. `--name` overrides the clone directory name.
- `ls` lists clones with branch, mount state, and worktree path.
- `rm <name>` refuses if the clone is unmounted or has uncommitted changes, unless
  `--force`. It moves the clone storage, state, and Git admin registration into retained
  trash and returns immediately; `--delete-branch` also runs `git branch -d`. Trashed
  clones can be restored later.
- `trash` lists retained clones with id, name, and original path. `trash empty` purges
  all trash entries and frees their storage. `gc` retries background settle (macOS
  detach) for busy trash entries.
- `restore <name|id>` restores a trashed clone, its worktree registration, and its branch
  if it was deleted. Uncommitted changes and dirty index state from before removal are
  preserved. If multiple trashed clones share a name, pass the id from `supertree trash`.
- `mount [name]` reattaches one macOS clone or remounts the Linux repo volume so clones
  are visible again after a reboot.
- `refresh` rebuilds the golden storage as the next generation from stored config, runs
  all warm steps again, swaps the current generation, removes the old one, and replaces
  stale pool slots. Existing clones are untouched.
- `deinit` removes state, pool slots, and the empty clone root. It refuses while clones or
  retained trash entries exist; run `supertree trash empty` first.

Everything works from inside any supertree clone too; state resolves through Git's common
directory.

## Layout

```
<repo>/.git/supertree/            state, config, metas, locks, logs, trash
<repo>.supertree/<name>/<repo>    worktree

macOS: <name> is a mounted sparseimage volume, cached pool slots are mounted ahead.
Linux: <repo>/.git/supertree/pool.btrfs is mounted once at <repo>.supertree;
       golden, pool slots, clones, and hidden trash are btrfs subvolumes in it.
```

Clones are locked Git worktrees (`git worktree list` shows `locked`) so `git worktree
remove` cannot bypass supertree's storage handling.

## Measured (macOS backend, unchanged in 0.3)

Mac15,12, Apple M3, 8 GB, macOS 15.4.1, APFS, 5000 tracked files + 20000 ignored files.
clove v0.1.22 (`c088e9d5`) `bench_new` release example, in-process timings. supertree CLI
wall clock, same machine and file counts; fixture shape differs slightly.

| | clove | supertree |
|---|---|---|
| `new` with warm clone | 95.8 ms | 20.0 ms median |
| `new` cold | 361.4 ms | 189.3 ms median |
| `rm` visible | 534.3 ms | 27.6 ms median |
| first `git status` in new clone | not reported | 57.2 ms median |

Linux is functionally verified in a privileged Docker container, not benchmarked yet.

## Tests

```sh
cargo test --release
```

- `crates/supertree/tests/e2e.rs`: real CLI lifecycle with trash/restore, mount
  detach/remount, refresh generation swap, warm failure rollback, copy paths, existing
  branch, base commit, fork, restore by id, and cleanup, run on the host platform.
- `crates/supertree-core/tests/properties.rs`: deterministic property tests for config,
  metadata, copy paths, name sanitization, randomized stateful
  new/rm/refresh/refill sequences, restore roundtrip and conflict cases, copy freshness,
  new base/existing modes, fork preservation, and regression properties for claim failure
  fallback, trash rollback, activation failure cleanup, failed init rollback, failed
  refresh preservation, background task lock/volume races, and volume ensure on force rm
  and mount.
- `platform/linux.rs` unit property tests for image size parsing.

Linux in Docker (privileged for btrfs loop mounts):

```sh
docker run --rm --privileged -v "$PWD":/work -w /work \
  -e CARGO_TARGET_DIR=/tmp/target rust:1.99 bash -c \
  'apt-get update -qq && apt-get install -y -qq git btrfs-progs util-linux && \
   cargo test --workspace --release --locked'
```

## Agent skill

A ready-to-install Agent Skill lives in `skills/supertree/SKILL.md`. Copy it into the
skills directory your agent reads:

```sh
# Claude Code
mkdir -p ~/.claude/skills && cp -R skills/supertree ~/.claude/skills/supertree

# OpenCode
mkdir -p ~/.config/opencode/skills && cp -R skills/supertree ~/.config/opencode/skills/supertree
```

Project-scoped installs go in `.claude/skills/supertree` or `.opencode/skills/supertree`.

## Limitations in 0.3

- Linux needs `btrfs-progs` plus permission to mount the per-repo btrfs image once
  (root, fstab, or `sudo -n`). There is no unprivileged ext4 fallback.
- macOS 26 ASIF images are not used; macOS uses classic sparseimages.
- `--existing` cannot check out a branch already active in another worktree; detached
  clones are not supported.
- Warm commands rerun in full on `refresh`; no automatic toolchain detection or
  incremental warm input hashing.
- `--copy` handles files and symlinks only, not directories or glob patterns.
- Trash entries do not auto-expire; run `supertree trash empty` to purge them.
- Fork requires the source clone to be mounted.
- No submodule/LFS special handling beyond what `git worktree add` and warm commands do.
- No checkpoints, disk usage reporting, TUI, desktop app, or agent harness setup.
- A crash in the middle of `new` can leave partial state needing manual cleanup; there is
  no automatic interrupted-create GC yet.
