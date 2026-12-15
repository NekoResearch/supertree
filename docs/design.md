# supertree design

## Problem

A fresh worktree should be ready to work in for ~10 ms and cost almost no disk, even when
the repository has 100k installed dependency files that Git ignores.

## What clove does

Studied at `pierre-borckmans/clove` commit `c088e9d5` (v0.1.22). The relevant source files
are `crates/clove-core/src/backend/{mod,image,sys_macos,btrfs}.rs`, `ops/create.rs`,
`ops/golden.rs`, `ops/registration.rs`, `spare.rs`, and `docs/internals.md`.

macOS:

- The golden worktree lives inside an APFS volume stored in one disk image file
  (`.sparseimage` on macOS 15, ASIF on macOS 26+).
- A clone is a `clonefile(2)` copy of that single image file, then `hdiutil` or
  `diskutil image attach` mounts the copy as its own volume.
- A clone's worktree sits one level below the volume root so volume metadata files stay
  out of `git status`.
- One pre-cloned, pre-mounted spare is kept per repository. `clove new` claims it by
  renaming its image and its mount point, then refills the spare in the background.
- Git registration is written directly (`.git/worktrees/<admin>/{gitdir,commondir,HEAD,index,locked}`
  plus the worktree `.git` file), without running `git worktree add` or `git switch` when
  the new branch starts at the golden commit.

Linux:

- One btrfs image per repository is mounted once.
- Golden generations, clones, trash and checkpoints are subvolumes.
- A clone is a btrfs subvolume snapshot, measured at ~8 ms on a 185k-file golden.

The CoW primitive is one file clone plus a mount, or one subvolume snapshot. Everything else
is bookkeeping, setup steps, stale refreshes, trash, and UI.

## Alternative measured: directory-tree clonefile

Before adopting the image design, supertree measured recursive APFS `clonefile(2)` of a
plain directory tree on the same machine.

| Workload | `clonefile` directory | New disk per clone | First `git status` | `rm -rf` |
|---|---|---|---|---|
| 5,000 tracked + 20,000 ignored | 372-573 ms | 5.9-7.5 MiB | 237 ms (rehash), then 14 ms | 1,317 ms |
| 36,000 tracked + 100,000 ignored | 5.1-7.0 s | 39-45 MiB | 1,752 ms (rehash), then 55 ms | 13,374 ms |

Directory clones create new inodes and ctimes, so the golden index no longer matches and
Git rehashes tracked files on first status. Claiming by rename is 0.1-0.15 ms, but the
background clone itself costs seconds on big trees and recursive deletion costs seconds
more. The image-file clone measured 1.28 ms regardless of file count, and an image clone
keeps inode numbers and ctimes inside the volume, so Git does not rehash.

Directory CoW was rejected. The image primitive is the right CoW mechanism on APFS.

## supertree design

supertree keeps the image-file CoW primitive and changes what surrounds it.

```
<repo>/.git/supertree/                  state on the repo volume
  config                                base, image_size, pool depth, warm commands
  current                               current golden generation
  golden/gen-N/image.sparseimage        golden volume image
  golden/gen-N/{HEAD,index,meta}        snapshot matching the golden worktree
  pool/slot-<k>/{image.sparseimage,meta}
  clones/<name>/{image.sparseimage,meta}
  trash/<id>/{entry,clone/}             removed clone awaiting detach
  logs/{refill,reap}.log
  lock, refresh.lock, pool/lock         flock files

<repo parent>/<repo>.supertree/         clone root, same volume as the state
  <name>/                               mounted clone volume
    <repo>/                             git worktree
  .supertree-pool-<k>/                  pre-mounted, pre-cloned warm pool entry
  .supertree-trash-<id>/                renamed busy/removed mount, awaiting detach
```

Flow:

1. `init` creates the golden sparse image, mounts it, runs `git worktree add --detach`
   inside it, runs the user's `--warm` commands in order, refreshes and snapshots the
   index and HEAD, detaches, drops the golden registration, and fills the pool.
2. `new <branch>` atomically creates the branch with `git update-ref` using an
   all-zero old value (fails if the branch exists), reserves a clone slot, copies the
   golden index snapshot, and claims a ready pool slot with metadata renames. With no
   ready slot it `clonefile`s the golden image and attaches it. It then writes the Git
   worktree admin files and `.git` pointer directly, saves the clone meta, and spawns a
   detached `__refill`.
3. A pool slot is only claimable after `meta` exists. Publishing `meta` happens last, so
   an in-progress refill is invisible to `new`. A claiming slot holds a `claiming` marker
   and is ignored by refill cleanup, so claim and refill do not race on the same slot.
   Claim never takes the pool lock; refill does, and only one refill runs at a time.
4. `rm <name>` checks `git status --porcelain` (unless `--force`), then under the repo
   lock it writes a trash entry, renames the mount point to a hidden path in the same
   clone root, renames the clone state folder into trash, and deletes the Git admin
   registration. A detached `__reap` runs `hdiutil detach` and deletes the state and image.
   The caller does not wait for the detach.
5. `refresh` builds generation N+1 beside generation N, rewrites the warm image from
   scratch, swaps the current generation under the repo lock, removes generation N, and
   replaces stale pool slots. Existing clones are independent cloned images and are not
   touched.

### Why this beats clove

| Change | clove | supertree | Measured effect |
|---|---|---|---|
| Pool depth | one mounted spare per repo | up to 16, default 1 | parallel `new` calls do not all queue on one spare; 4 concurrent `new` with depth 2 took 420 ms wall, two from pool and two cold attaches in parallel |
| Hot path | spare claim, then `git branch` + `git symbolic-ref`, copy/env steps, bookkeeping | pool claim, one atomic `git update-ref`, direct admin files | `new` median 20.0 ms CLI wall vs clove 95.8 ms in-process on this machine |
| Cold path | mount + checkout + setup + other | clonefile + attach + direct admin files | cold `new` median 189.3 ms CLI wall vs clove 361.4 ms in-process |
| Removal | synchronous detach, move to trash, bookkeeping | clean check, rename to hidden mount, detach + delete in background | visible `rm` median 27.6 ms vs clove 534.3 ms; background detach still costs ~0.3 s |
| Dependencies | large Rust dependency set | none (std, `clonefile` and `flock` FFI, `hdiutil`, `git`) | binary builds in ~3 s; `supertree ls` is ~5 ms wall |

Clove's single spare and 60 ms of other work per `new` set its floor. supertree's pool claim
is metadata-only, its registration writes the same Git files without two extra Git
subprocesses, and `rm` returns before the slow unmount. Clove's synchronous `rm` pays the
unmount on every agent cleanup cycle.

### Honest limits of the win

- Removing a clone in 27 ms only hides and schedules the ~0.3 s unmount and image delete.
  If something holds the volume, the detached reaper fails, leaves the trash entry, and
  `supertree gc` retries later.
- `rm` does not wait for detach, so free disk space returns slightly after the command exits.
- clove's `new` includes ~3 ms of env setup and ~0.7 ms of file copies that supertree v0.1
  does not implement. On the other side, supertree numbers include CLI process startup and
  clove's bench numbers are in-process library timings. Both ran on the same machine with
  the same file counts, but clove's fixture generates different file sizes and tree shape.

## Benchmarks

Machine: Mac15,12, Apple M3, 8 GB, macOS 15.4.1, APFS. Clove `bench_new` built from commit
`c088e9d5` in release mode, 5000 tracked files + 20000 ignored files, 1 warm-up and 5 timed
iterations, both modes. supertree measured by a Python harness that creates a 5000 tracked
+ 20000 ignored fixture and times CLI wall clock for 8 pool cycles and 3 cold cycles.

| Metric | clove | supertree |
|---|---|---|
| init | 16,330 ms | 3,938 ms (different warm command; not apples-to-apples) |
| `new` with warm clone | 95.8 ms (spare) | 20.0 ms median (16.5-28.6) |
| `new` cold | 361.4 ms | 189.3 ms median (186.5-209.0) |
| `rm` visible | 534.3 ms | 27.6 ms median (23.5-35.1) |
| `git status` in a fresh clone | not reported by clove bench | 57.2 ms median |

Clove step breakdown on this machine: spare claim 0.3 ms, checkout 31.3 ms, copy files
0.7 ms, setup env 3.4 ms, other 59.7 ms. Removal: unmount 357.7 ms, move to trash 23.4 ms,
other 153.2 ms. Cold: mount 269.8 ms.

## Limits

| Resource | Fixed bound |
|---|---|
| Pool depth | 1 to 16, default 1, validated on read and write |
| Clone name | 64 bytes max, ASCII alphanumeric plus `.`, `_`, `-`, no leading `.` |
| Warm steps | 64 max, each at most 4096 bytes, no newlines |
| Config field | 4096 bytes max, no newlines |
| Pool cleanup slots | 256 max before `deinit` refuses |
| Image size | configured sparse image max, default 300G |
| Clone tree children | bounded by 16 pool slots per repository; one repo lock |
| Background processes | one refill active under `pool/lock`; one reaper per trash entry under `reap.lock` |
| Test sandbox walk | 10,000 directories |
| Subprocess waits | no explicit timeout in v0.1; `hdiutil`, `git`, and warm commands wait for exit |

## Fault model

- Process crash releases every `flock` lock.
- `init`/`refresh` warm failure detaches the golden image, drops any golden worktree
  registration, and removes the half-built generation. A failed refresh leaves the old
  generation current.
- `new` failure after branch creation restores state: detaches the mount, removes the
  registration, state folder, and mount point, and deletes the branch ref only if it still
  points at the created commit.
- A crash in the middle of `new` is not automatically collected in v0.1. It can leave an
  admin directory, a clone folder, or a branch ref; retrying the same name reports the
  leftover and asks for manual cleanup.
- `rm` on a dirty clone refuses unless `--force`. An unmounted clone refuses unless
  `--force`. If the background detach fails because a process holds the volume, the clone
  is already hidden and unregistered and the trash entry stays for `gc`.
- Reboot detaches clones and pool volumes. `ls` shows clones as `detached`; `mount` or
  `mount <name>` reattaches; a stale pool slot is never claimed and is replaced by the next
  refill.
- Disk full or `hdiutil` failure returns the underlying error and runs the same cleanup as
  warm failure or clone failure. No partial clone is registered in Git.
- Concurrency: `lock` serializes claim, registration reservation, trash moves, and
  generation swap; `pool/lock` serializes refills; `refresh.lock` serializes golden builds.
  Claim and refill coordinate through the slot `meta` file and `claiming` marker instead of
  blocking the hot path on the pool lock.

## Napkin math

- Golden image clonefile: 1.28 ms for a sparseimage; clove measured 0.2 ms for its image.
  Independent of file count.
- Mount: 140-560 ms observed for `hdiutil attach`, clove median 270 ms. Claiming a mounted
  pool slot is two renames, 0.1-0.3 ms.
- Detach: 237-1,009 ms observed for `hdiutil detach`; clove median 358 ms. Pushed off the
  caller's path by `rm`.
- Hot path `new`: ~1.5 ms process startup + 3.5 ms `git rev-parse` repo discovery +
  ~4.4 ms `git update-ref` + ~5-6 ms file metadata and spawn = ~16-24 ms.
- One mounted pool slot costs a mounted APFS volume and one sparseimage clone; disk delta is
  APFS metadata plus index changes, shared blocks are free until written.
- Directory clonefile cost scales with file count (373 ms at 25k files, 5.1 s at 136k) and
  breaks index stat matching; image clonefile is O(1).

## Interfaces

- `image`: `clonefile(2)` FFI, `hdiutil create/attach/detach`, mount detection by comparing
  `st_dev` with the parent directory.
- `git`: subprocess boundary for `rev-parse`, `update-ref`, `worktree add`, `branch -d`,
  `status --porcelain`, `update-index`; direct file writes for worktree registration.
- `lock`: `flock(2)` FFI wrapper with blocking and non-blocking acquisition.
- `repo`/`model`: canonical repository discovery, state paths, validated key-value records.
- `golden`, `pool`, `clone`, `trash`: state machines over generations, pool slots, clones,
  and trash entries.

## Roadmap after v0.1

- Multiple warm steps with input hashes to skip unchanged warm steps on refresh.
- Copy local ignored env files into clones (clove's `copy`).
- Linux backend: btrfs subvolume snapshots when the repo lives on btrfs, reflink/file copy
  fallback otherwise.
- Config file (`.supertree.toml`) and toolchain detection.
- Trash restore, fork from clone, checkpoints, disk usage accounting, stale-clone GC.
- macOS 26 ASIF attach path once testable.
- Subprocess timeouts and auto-cleanup of interrupted `new` state.
