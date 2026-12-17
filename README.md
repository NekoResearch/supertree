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
supertree init [--base <ref>] [--size <size>] [--pool <n>] [--warm <cmd>]...
supertree new <branch> [--name <name>]
supertree ls
supertree rm <name> [--force] [--delete-branch]
supertree mount [name]
supertree refresh [--base <ref>] [--size <size>] [--pool <n>] [--warm <cmd>]...
supertree gc
supertree deinit
```

- `init` builds golden generation 1: detached worktree at the base branch inside new
  copy-on-write storage, then each `--warm` command in order. Without `--base`, the base
  is `origin/HEAD` if present, else `main`, `master`, or the current branch. `--pool` is
  the number of warm clones kept ahead, 1 to 16, default 1. `--size` defaults to `300G`.
- `new <branch>` creates a new branch at the golden commit (fails if it exists) and a
  clone named after the branch, or `--name`. Each `new` claims a warm pool slot when one
  is ready, otherwise clones the golden storage directly. A detached refill restores the
  pool in the background.
- `ls` lists clones with branch, mount state, and worktree path.
- `rm <name>` refuses if the clone is unmounted or has uncommitted changes, unless
  `--force`. It deletes the worktree registration and returns after moving the clone to
  the hidden trash path; a detached reaper unmounts and deletes its storage.
  `--delete-branch` runs `git branch -d`; the branch is kept with a warning if Git refuses.
- `mount [name]` reattaches one macOS clone or remounts the Linux repo volume so clones
  are visible again after a reboot.
- `refresh` rebuilds the golden storage as the next generation from stored config, runs
  all warm steps again, swaps the current generation, removes the old one, and replaces
  stale pool slots. Existing clones are untouched.
- `gc` retries trash entries whose background deletion failed because storage was busy.
- `deinit` removes state, pool slots, and the empty clone root. It refuses while clones or
  unfinished trash entries exist.

Everything works from inside any supertree clone too; state resolves through Git's common
directory.

## Layout

```
<repo>/.git/supertree/            state, config, metas, locks, logs
<repo>.supertree/<name>/<repo>    worktree

macOS: <name> is a mounted sparseimage volume, cached pool slots are mounted ahead.
Linux: <repo>.git/supertree/pool.btrfs is mounted once at <repo>.supertree;
       golden, pool slots, clones, and hidden trash are btrfs subvolumes in it.
```

Clones are locked Git worktrees (`git worktree list` shows `locked`) so `git worktree
remove` cannot bypass supertree's storage handling.

## Measured (macOS 0.1 backend, unchanged in 0.2)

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

- `crates/supertree/tests/e2e.rs`: real CLI lifecycle, mount detach/remount, refresh
  generation swap, warm failure rollback, and cleanup, run on the host platform.
- `crates/supertree-core/tests/properties.rs`: deterministic property tests for config/meta
  roundtrips, key-value validation, name sanitization, randomized stateful
  new/rm/refresh/refill sequences with a simulated backend and synchronous tasks, and
  regression properties for claim failure fallback, trash rollback, activation failure
  cleanup, failed init rollback, failed refresh preservation, background task lock and
  deletion races, and volume ensure on force rm and mount.
- `platform/linux.rs` unit property tests for image size parsing.

Linux in Docker (privileged for btrfs loop mounts):

```sh
docker run --rm --privileged -v "$PWD":/work -w /work \
  -e CARGO_TARGET_DIR=/tmp/target rust:1.99 bash -c \
  'apt-get update -qq && apt-get install -y -qq git btrfs-progs util-linux && \
   cargo test --workspace --release --locked'
```

## Limitations in 0.2

- Linux needs `btrfs-progs` plus permission to mount the per-repo btrfs image once
  (root, fstab, or `sudo -n`). There is no unprivileged ext4 fallback.
- macOS 26 ASIF images are not used; macOS uses classic sparseimages.
- `new` creates new branches only; existing branch checkout and detached clones are not
  supported.
- Warm commands rerun in full on `refresh`; no toolchain detection, incremental input
  hashing, or copying local env files.
- No submodule or LFS special handling beyond what `git worktree add` and warm commands do.
- No trash restore, checkpoints, fork, disk usage reporting, TUI, or agent harness setup.
- A crash in the middle of `new` can leave partial state needing manual cleanup; there is
  no automatic interrupted-create GC yet.
