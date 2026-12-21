# supertree design

## Problem

A fresh worktree should be ready to work in for ~10 ms and cost almost no disk, even when
the repository has 100k installed dependency files that Git ignores. The same tool should
run on macOS and Linux with shared Git, state, pool, and trash logic, and only the
copy-on-write storage layer differing per platform.

## Layered architecture (v0.1 alpha)

```
crates/supertree-core/      library, no platform storage calls
  repo.rs                   repository discovery and state paths
  model.rs                  Config, GoldenMeta, PoolMeta, CloneMeta, CreatingMeta, TrashEntry
  git.rs                    git subprocess boundary and worktree admin files
  backend.rs                Backend trait for storage and mount operations
  task.rs                   Tasks trait for background refill and reap spawning
  golden.rs                 golden build, refresh, deinit
  hooks.rs                  bounded agent context and Claude hook script/settings rendering
  pool.rs                   warm pool slots, refill, claim protocol
  clone.rs                  new, list, mount
  trash.rs                  deferred removal, gc, reaper
  local.rs                  configured local file/dir/glob copy from main checkout
  macos_image.rs            macOS ASIF/sparse format request parsing, probe tokens, selection
  tui.rs                    bounded terminal UI state machine and input decoding
  maintenance.rs            locked gc plus conditional golden refresh
  service.rs                LaunchAgent/systemd rendering and validation
  util.rs, lock.rs          atomic files, key-value records, flock

crates/supertree/           binary crate, platform selection and CLI
  platform/macos.rs         APFS disk image backend
  platform/linux.rs         btrfs image snapshot backend
  hooks.rs                  Claude Code hook install/status/uninstall and context command
  service.rs                user LaunchAgent / systemd unit installation
  tui.rs                    terminal runner, stty raw mode, actions, scripted input
  main.rs                   argument parsing, ProcessTasks, command dispatch
```

`supertree-core` contains all state machines and never calls `clonefile`, `hdiutil`,
`mount`, or `btrfs`. Platform code implements `Backend`:

- repo volume lifecycle: `prepare_volume`, `ensure_volume`, `volume_available`,
  `teardown_volume`
- golden storage: `golden_begin`, `golden_seal`, `golden_discard`, `golden_destroy`,
  `golden_cleanup_all`
- clone storage and mounts: `clone_create_cold`, `clone_activate`, `clone_mount`,
  `clone_attached`, `clone_abort`, `clone_relocate`, `trash_delete`
- pool storage: `pool_create`, `pool_slot_live`, `pool_claim`, `pool_cleanup`,
  `cleanup_pool_strays`

`Tasks` injects the two background process spawns (`__refill`, `__reap`). The CLI
implements process spawning; tests implement synchronous simulated tasks. This keeps
non-determinism injectable and makes the core state machine testable without mounts.

## Prior art

The design studied an earlier copy-on-write worktree tool's APFS image backend, btrfs
backend, golden creation, registration, spare pool, and internals notes.

macOS:

- The golden worktree lives inside an APFS volume in one disk image file.
- A clone is a `clonefile(2)` copy of that single image file, mounted as its own volume.
- One pre-mounted spare is claimed by renaming its image and mount point.
- Git worktree admin files are written directly without `git worktree add` or
  `git switch`.

Linux:

- One btrfs image per repository is mounted once.
- Golden generations, clones, and trash entries are subvolumes.
- A clone is a btrfs subvolume snapshot, measured at ~8 ms on a 185k-file golden.

## macOS backend

Same CoW primitive as the initial implementation. One image per golden generation
and per clone (ASIF when supported, else sparseimage), `clonefile(2)` for O(1)
image copies, `hdiutil`/`diskutil image` attach, `hdiutil detach` detach,
warm pool slots pre-mounted at hidden paths under `<repo>.supertree`, deferred unmount on
`rm`. Sparseimage attach falls back to a managed temp-directory symlink mountpoint when
`hdiutil` rejects the original path.

Directory-tree APFS `clonefile` was measured and rejected. On 5k tracked + 20k ignored
files it took 372-573 ms, cost 5.9-7.5 MiB of new metadata, forced a 237 ms `git status`
rehash, and `rm -rf` took 1.3 s. On 136k files it took 5.1-7.0 s, 39-45 MiB, a 1.75 s
rehash, and 13.4 s to delete. Image-file clonefile took 1.28 ms regardless of file count
and keeps inode numbers and ctimes inside the volume, so Git does not rehash.

## Linux backend

One btrfs image per repository:

```
<repo>/.git/supertree/pool.btrfs      sparse file formatted with mkfs.btrfs
<repo>/.git/supertree/...             state, meta, logs, locks
<repo>.supertree/                     btrfs image mounted once
  .supertree-golden/gen-<N>/<repo>/   golden worktree subvolume
  .supertree-pool-<k>/<repo>/         pre-snapshotted warm pool slot
  <name>/<repo>/                      clone subvolume snapshot
  .supertree-trash-<id>/              hidden removed clone subvolume
```

Flow:

1. `init` creates the sparse btrfs image in the repository state directory, formats it
   with an empty seed root so the mount root stays user-owned, and mounts it at
   `<repo>.supertree` with `loop,user_subvol_rm_allowed`. Mount tries direct `mount`,
   then `mount <clone_root>` through `/etc/fstab`, then `sudo -n mount`, and reports the
   exact command to run if all fail.
2. The golden worktree is created inside a btrfs subvolume at
   `.supertree-golden/gen-<N>/<repo>`. It is warmed and snapshotted exactly like macOS.
3. `new` cold snapshots the golden subvolume to `<clone_root>/<name>`. Warm pool claims
   rename `.supertree-pool-<k>` to `<clone_root>/<name>`. No per-clone mount exists.
4. `rm` renames the clone subvolume to a hidden trash path. The reaper deletes it with
   `btrfs subvolume delete`, falling back to making it writable and `remove_dir_all`.
5. `refresh` builds the next golden subvolume beside the old one, swaps generations,
   deletes the old subvolume, and replaces pool snapshots. Existing clones are independent
   snapshots.
6. `ls` reports all clones as `detached` when the single btrfs volume is not mounted;
   `mount` mounts the volume and all clones appear again.

Subvolume create, snapshot, rename, and delete work unprivileged when the filesystem is
mounted with `user_subvol_rm_allowed`. Mounting the loop image itself needs root once; an
`/etc/fstab` line with `user` makes later mounts unprivileged.

## Recent additions: OpenCode hooks, Linux teardown, benchmarks

- OpenCode hook target. `hooks` now accepts `--target claude|opencode` and scopes
  project/user. For OpenCode it renders a self-contained v2 plugin importing
  `Plugin` from `@opencode/plugin` and `execFile` from `node:child_process`: the
  `session.hook("context")` callback runs the quoted supertree binary `hook context`
  (2-second timeout, 8192-byte buffer, empty/error output ignored) and pushes non-empty
  bounded text into `event.system` as a text part. Project path is
  `.opencode/plugins/supertree.js`; user path honors `OPENCODE_CONFIG_DIR`, then
  `XDG_CONFIG_HOME/opencode`, then `~/.config/opencode`, under `plugins/supertree.js`.
- Install/status/uninstall share the same safe lifecycle as Claude: exact-content
  ownership, idempotent install, refusal to overwrite or remove modified files, atomic
  writes, mode 0644 for plugin, 0755 for shell script, script rollback on settings write
  failure. Limits: plugin 8192 bytes, path 4096 bytes, UTF-8/newline-free binary path.
- Tests: core property test covers deterministic OpenCode plugin rendering, escaping
  and invalid path/length errors; CLI e2e covers project/user OpenCode install, status,
  idempotent install, modified-plugin uninstall refusal, and uninstall cleanup on macOS
  and Linux.
- Unprivileged Linux btrfs teardown fix: `deinit` now uses `unmount_image`, which tries
  `umount` and falls back to `sudo -n umount` when the volume was mounted with `sudo -n`,
  instead of failing and leaving a deleted-but-mounted image behind. E2E test helpers also
  try `sudo -n umount` on Linux so the full suite passes as a normal user with
  passwordless sudo, not only as root in Docker.
- Benchmarks (`benchmarks/compare.py`, `benchmarks/README.md`, `benchmarks/results/*.json`):
  shared CLI harness on a 5,000-tracked / 20,000-ignored fixture with warm step, `.env`
  copy, clone readiness validation, 7 timed cycles after 1 warm-up, untimed refill/spare
  waits, visible `rm` vs untimed `trash empty`, free-space delta, machine metadata and
  binary hashes. Compared supertree v0.1 alpha with a reference copy-on-write tool on macOS 15.4.1 Apple M3
  APFS and a Lima Ubuntu 24.04 aarch64 VM (4 vCPU, 4 GiB, local ext4 with btrfs loop
  images).

## Agent hook context and Claude Code setup

- Agent hook context and Claude Code setup. `supertree hook context` discovers the repo
  from cwd, exits successfully and silently outside repos or before init, and otherwise
  renders a deterministic summary with repo name, golden generation, current checkout
  (main checkout or matching clone name/branch), concise supertree safety rules, and clone
  rows. The renderer greedily includes clone lines under a 2048-byte budget with 32 clone
  cap, 180-char line cap, and an omitted-count line, so output remains bounded for long
  paths. It does not mutate repo state or mount volumes.
- `supertree hooks install|status|uninstall --target claude --scope project|user`
  writes/validates a managed POSIX shell hook script (`#!/bin/sh`, marker
  `# supertree session hook v1`, `exec '<quoted supertree binary>' hook context`) and a
  Claude `SessionStart` settings JSON using exec-form `command: "/bin/sh"` plus verbatim
  `args: [script]`, avoiding shell quoting issues for paths with spaces. Project scope uses
  `.claude/hooks/supertree-context.sh` + `.claude/settings.local.json`; user scope uses
  `~/.claude/hooks/supertree-context.sh` + `~/.claude/settings.json`.
- Safety/bounds: install is idempotent when both files already match, refuses to overwrite
  any differing existing script or settings file, and rolls back a newly created script
  if settings write fails. Status reports installed/partial/modified/not installed.
  Uninstall refuses to remove modified files and removes only exact managed content.
  Shell quoting handles single quotes; JSON escaping handles quotes, backslashes, and
  control chars. Paths are UTF-8, newline-free, and at most 4096 bytes; scripts/settings
  capped at 8192 bytes.
- Tests: deterministic core property test covers context determinism/byte/line/clone bounds
  with long Unicode paths and omitted markers, exact clone/current/rules rendering, shell
  script quoting/marker/error cases, and JSON settings escaping/error cases. Real CLI e2e
  covers silent pre-init/outside context, initialized repo and clone context, project
  install/status/idempotence/script execution/refusal of modified settings and
  uninstall/uninstall refusal/cleanup, user-scope install/execute/uninstall with temp
  HOME, and invalid target refusal on macOS and Linux.

## macOS ASIF images

- macOS ASIF images with capability detection and fallback. `supertree-core::macos_image`
  defines `image.asif` and `image.sparseimage`, parses `SUPERTREE_MACOS_IMAGE`
  (`auto`/`asif`/`sparse`, case-insensitive, 4096-byte cap), tests ASIF capability by
  token-scanning `diskutil image create blank --help` output case-insensitively, and
  selects ASIF only when requested/auto and supported; explicit `sparse` skips probing,
  while explicit `asif` falls back to sparse when unsupported.
- macOS backend probes once per fresh golden creation (`LANG=C`/`LC_ALL=C`, bounded by
  command timeout), creates ASIF with `diskutil image create blank --fs APFS --format
  ASIF --size <size> --volumeName supertree <path>`, and attaches ASIF with
  `diskutil image attach --nobrowse --mountPoint <mountPoint> <image>`. Classic sparse
  continues to use `hdiutil create -type SPARSE -fs APFS` and `hdiutil attach`. All image
  paths detect their format from the existing `image.asif`/`image.sparseimage` filename,
  and derived golden clones, pool slots, forks, clones, and checkpoints preserve the
  source filename/format. Missing-image paths default to sparse for cleanup/bytes only;
  fresh creation writes an explicit target name. Checkpoint restore derives the live path
  from the saved checkpoint image name, and checkpoint deletion removes either format.
- Detach uses `hdiutil detach <mount>` or `hdiutil detach -force <mount>` for both
  formats. Sparseimage attach retries through a managed temp-directory symlink mountpoint
  when `hdiutil` rejects the original mountpoint. Stale managed links are cleared before
  attach, and cleanup refuses to delete mounted paths or targets.
- Tests: cross-platform core property test covers env request parsing/validation,
  case-insensitive ASIF help-token detection with false-positive fixtures, and all
  requested/support selection combinations; macOS unit tests lock the exact ASIF create,
  attach, and detach argument vectors, exercise asif/sparse existing-image discovery,
  format-from-filename, sibling target naming, and empty-dir sparse default, cover
  managed symlink mount paths, stale link recovery, and rejection of targets outside the
  managed temp root. Host e2e continues to verify real sparse fallback since macOS 15.4.1
  `diskutil ... --help` lacks ASIF.

## Bounded TUI

- Bounded TUI (`supertree tui`). `supertree-core::tui` owns a deterministic state machine:
  clone rows, selection, remove confirmation, action dispatch (`Mount`, `Refresh`,
  `Remove`, `Quit`), input decoding for `j`/`k`/arrows, `m`, `r`, `d`+`y`, `n`, `q`, and
  Ctrl-C, and fixed-width rendering. `TuiState::render` paginates at 12 rows, limits output
  to 80 columns per line, truncates long cells with `~`, and bounds total lines.
- The CLI runner loads clones via `clone::list`, prints a frame, applies actions through
  the same core `clone::mount` and `trash::remove(..., force=false, delete_branch=false)`
  methods as the CLI, and reloads rows after mount/remove/refresh. Action errors become
  status-line messages instead of terminating the UI; dirty/unmounted clones cannot be
  removed without the normal safety checks and there is no force or branch-delete shortcut.
- On a TTY the runner saves `stty -g`, sets bounded raw-ish input (`-echo -icanon -isig min
  1 time 0`), hides the cursor, redraws with ANSI clear/home, and restores settings plus
  cursor visibility in a Drop guard. Non-TTY stdin reads at most 512 bytes, decodes the
  same key script, prints plain frames without terminal escapes, and exits at EOF/`q`.
- Limits: 256 clones max (otherwise error), 12 visible rows per page, 80 columns, 512 input
  bytes, 10,000 action steps. `TUI_STEPS_MAX` bounds both scripted and raw loops; no new
  dependencies.
- Tests: deterministic core property test covers selection clamping/navigation, page
  window rendering, line/width bounds, mount/remove/confirm/cancel actions, empty state,
  clone-limit rejection, and key/arrow decoding; real CLI e2e pipes scripted keys to mount
  a detached clone, refresh, remove a clean clone after confirmation, refuse a dirty clone
  removal, and cleans up on macOS and Linux.

## Directory and glob copy

- Directory and glob `--copy`. Validation still requires relative normal components and
  now allows `*`/`?` path segments and `**`, rejects `.git` components, and bounds path
  depth to 64 components. `local::copy_local_files` resolves literal files, symlinks, or
  directories directly and expands wildcard patterns iteratively with a bounded stack and
  sorted directory reads. `**` matches zero or more real directories; wildcard segments
  match UTF-8 names without following symlinked directories; `.git` entries are skipped at
  every level. Matches are emitted in `BTreeSet` order, and copies inside an already copied
  matched directory are skipped.
- Directory copy uses an explicit stack (no recursion), preserves files, symlinks, empty
  directories, and merges into existing destination directories while refusing file/
  directory target type conflicts. Fresh main-checkout contents overwrite destination files
  as before. Fixed bounds: 4096 copied entries per `copy_local_files` call, 1024 matches
  per pattern, 65,536 pattern expansion entries/states, and 64 components deep.
- Tests: new deterministic property tests cover file globs, literal directory recursion
  with nested/empty dirs and symlink preservation, `**` zero/multi-level matches, missing
  patterns, `.git` exclusion, overwrite freshness, match/entry/depth bound failures, and
  glob validation/roundtrip; new real CLI e2e runs directory + glob patterns through init
  and two clones on macOS and Linux, verifying fresh updates and clean status.

## Orphan branch cleanup

- Orphan branch cleanup. `CreatingMeta { branch, head }` is saved atomically in
  `<clone state>/creating` after acquiring `creating.lock` and before creating the new
  branch for `new` and `fork`; none is written for `--existing` clones. Both paths
  pre-check that the branch does not already exist before touching state.
- `git::delete_created_branch` is now rollback-safe: it reads the current branch head and
  returns without deleting when the branch is absent or moved, refuses to delete a branch
  listed by any worktree, and deletes with `git update-ref -d <ref> <expected-commit>`
  compare-and-swap. Any git failure returns an error.
- `gc` cleans recorded orphan branches from stale clone state only after the bounded
  nonblocking creating-lock check confirms no create is active. It drops the orphan admin
  first, aborts storage/checkpoints, deletes the branch safely, and removes the state
  directory only after branch cleanup succeeds; on error the marker remains for retry.
  Malformed or missing markers leave the branch untouched and only remove stale state.
  Immediate failure rollback paths use the same safe deletion and retain marker state if
  git deletion fails.
- Tests: new property test covers stale branch deletion, active lock preservation, moved
  branch preservation, checked-out main branch preservation, malformed marker safety,
  deferred active cleanup after lock release, and existing branch refusal for new/fork;
  new real CLI e2e runs the same marker scenarios through `supertree gc` on macOS and
  Linux, including retained creating marker on a successful clone.
- Limits: creating marker branch at most 4096 bytes, head 40 or 64 hex chars; stale
  create detection uses the existing nonblocking creating lock with zero wait.

## Scheduled maintenance

- Scheduled maintenance. `maintenance::run` takes a nonblocking `maintain.lock` (skipping
  when another maintenance run is active), runs `gc`, and with refresh checks whether the
  configured base commit moved; only then does it run `golden::refresh`. It reports the GC
  counts, up-to-date state, and new golden generation.
- Cross-platform user service rendering in `supertree-core::service`: FNV-1a 64-bit repo
  key, LaunchAgent plist with XML escaping, systemd user service and timer with proper
  unit quoting and stdout/stderr append log path. Validation bounds interval to 5..10080
  minutes, rejects malformed keys, empty/newline paths and invalid log paths.
- CLI `maintain [--refresh]`, `service install [--interval <minutes>] [--no-refresh]`,
  `service status`, and `service uninstall`. macOS writes and bootstraps the plist under
  `~/Library/LaunchAgents`; Linux writes the service/timer under `$XDG_CONFIG_HOME/systemd/
  user`, reloads the user manager, and enables the timer. Tests drive a fake
  `launchctl`/`systemctl` and verify rendered unit contents, status, uninstall, and
  maintain refresh behavior.
- Limits: 5..10080 minute interval, one nonblocking maintain lock, service log under repo
  state, no new dependencies.
- FileLock releases flock explicitly with LOCK_UN in Drop before closing. This fixes a real
  macOS test flake where a concurrently forked child transiently inherited the maintenance
  lock fd (until exec closed CLOEXEC), keeping the lock alive after the parent dropped it
  and causing an immediate re-acquire to report a false overlap.

## Linux reflink fallback

- Linux directory fallback files now copy through `copy_file_cow_with`: open source and
  destination, attempt `ioctl(FICLONE)` sibling clone, and on success apply source
  permissions and access/modify times; on any reflink error remove the empty destination
  and fall back to `fs::copy`. `try_reflink` is injectable for tests; a property test
  loops random file contents through `copy_file_cow` and injects failure to cover the
  fallback path, and a reflink probe test asserts `FICLONE` succeeds when
  `SUPERTREE_REQUIRE_REFLINK=1` is set. Directory fallback e2e and Linux verification with
  `TMPDIR` on a mounted btrfs filesystem exercise real reflinks unprivileged.
- Limits remain bounded by the 1,000,000 entry copy-tree cap and one reflink attempt per
  file; no new dependencies.

## Checkpoints and rewind

- Checkpoints and rewind. `checkpoints.rs` stores per-clone `CheckpointMeta` (id, label,
  created_at, branch, head) plus copies of the live Git admin `HEAD` and `index` under
  `state/clones/<name>/checkpoints/<id>/`. Backend trait methods:
  `checkpoint_create`, `checkpoint_restore`, `checkpoint_delete`,
  `checkpoint_cleanup_clone`, `checkpoint_cleanup_all`.
  - macOS: flush mounted volume with `F_FULLFSYNC`, clonefile live image into checkpoint
    storage; restore detaches, swaps image via clonefile with aside rollback, reattaches.
  - Linux btrfs: subvolume snapshot at `<clone_root>/.supertree-checkpoints/<name>/<id>`;
    restore renames live subvolume aside, snapshots checkpoint to live path, deletes old
    with warning on cleanup failure; delete/cleanup remove hidden subvolumes and rewind
    strays.
  - Linux directory fallback and Sim: copy tree into checkpoint dir; restore moves live
    tree aside, copies checkpoint tree back top-level, removes old; delete removes tree.
- Core `rewind` validates clone mount, admin registration, branch match, snapshots old
  admin HEAD/index, updates checkpoint admin HEAD/index and branch ref atomically, calls
  backend restore, and rolls back ref/admin on any failure. Rewind refuses detached HEAD
  or branch switched since checkpoint. Branch ref moves back or forward to checkpoint
  head with old-value compare. Checkpoints remain reusable after rewind. After writing the
  restored index, rewind sets its file mtime to a nonzero old timestamp so Git treats
  entries as racily clean and rehashes content on next status; this fixes a real mac
  checkpoint bug where same-size, same-second writes were treated as clean because the
  restored image preserved seconds/inode/dev and Git trusted stale stat data.
- `rm` refuses while a clone has checkpoints unless `--force`; `--force` deletes all
  checkpoints first. `deinit` calls backend checkpoint cleanup; `gc` stale-clone cleanup
  removes per-clone checkpoint storage.
- Limits: max 64 checkpoints per clone, label at most 256 bytes.
- Tests: Sim property roundtrip including dirty files, ignored files, commits, reuse,
  restore-failure rollback, branch mismatch, drop failure, and racy index mtime assertion;
  real CLI e2e on macOS and Linux btrfs (including dirty same-size snapshot rewind); Linux
  directory fallback e2e includes checkpoint/rewind.

## Incremental warm steps and fallback

- Incremental warm steps and derived golden generations. `WarmStep` now carries a command
  and watch paths (`--watch` after `--warm`). `GoldenMeta` stores per-step fingerprints.
  On refresh, backend `golden_begin(..., fresh=false)` derives the next generation from
  the previous storage (macOS clonefile of previous image, Linux btrfs snapshot, directory
  copy fallback, Sim copy). Core registers a temporary golden admin from the previous
  HEAD/index snapshot, resets tracked files to the configured base while preserving
  ignored warm outputs, skips steps whose fingerprint and watch-path diff are unchanged,
  runs changed steps, and snapshots the new index/HEAD. `refresh --full` requests fresh
  storage and reruns every step. Old metadata without step hashes reruns all steps.
- Linux directory-copy fallback backend. `LinuxBackend` dispatches between btrfs and a
  directory backend stored in `.git/supertree/backend`. `prepare_volume` tries btrfs
  unless forced; on failure it cleans partial btrfs artifacts, writes `dir`, and uses
  plain directories for golden, pool, clones, trash, fork, and snapshots. Set
  `SUPERTREE_BACKEND=dir|btrfs` to force a mode. The fallback is correct on any
  filesystem including ext4/unprivileged hosts, but is not copy-on-write.
- Toolchain detection watch lists now include manifest and lockfile paths.
- Added tests for incremental skip/full refresh on Sim and real CLI (macOS and Linux
  btrfs), plus a Linux-only directory fallback lifecycle e2e test.

## Stability foundation

- Trash retention: `Config.trash_keep_days` defaults to 7 days (0 keeps forever, max
  3650). `gc` settles and purges expired entries; explicit `trash empty` still works.
- Maintenance GC (`gc::run`): besides trash settle/expiry, it cleans stale clone state
  directories and mounts without metadata unless a `creating.lock` is held, removes
  orphan `supertree-*` admin registrations whose state/meta is gone, and cleans stale
  pool slots (invalid meta, claiming markers older than 600 seconds, or incomplete slots
  older than 600 seconds) under repo and pool locks. Active creates hold `creating.lock`
  during `new`/`fork` finish and are left alone.
- Bounded command runner (`util::run_command`): every git, hdiutil, btrfs, mount, and
  umount subprocess now runs with a timeout (default 120 seconds, override with
  `SUPERTREE_COMMAND_TIMEOUT_SECS` from 1 to 3600) and capped stdout/stderr capture (8 MiB
  each) drained by threads so pipes cannot deadlock. Warm user commands keep inherited
  stdio and no imposed timeout.
- `du` command: reports per-clone storage and total. macOS uses clone image allocated
  blocks (`st_blocks * 512`); Linux walks the clone worktree for apparent bytes; sim
  backend walks the directory.
- Toolchain auto-detection at `init`: when `--warm` is omitted (and `--no-detect` is not
  set), common lockfiles plus an installed package manager produce an install step for
  pnpm, yarn, npm, bun, uv, poetry, bundle, Go, or Composer.
- Stability checklist lives in `docs/stability.md`.

## Trash restore, fork, and local copy

- Trash retention and restore. `rm` moves storage, clone state, and the Git worktree
  admin directory into `state/trash/<id>`, records the branch, head commit, original
  mount, hidden mount, and admin name, and spawns a settle task. macOS settle detaches the
  hidden mounted clone image but keeps the image in trash; Linux keeps the hidden
  subvolume. `restore <name|id>` moves admin, state, and storage back, recreates a deleted
  branch at the stored head when needed, rejects moved branches or name/mount conflicts,
  and rolls back on failure. `trash` lists entries, `trash empty` purges storage and
  entries, `deinit` refuses while trash exists. `rm` still returns before background
  settle.
- Fork. `fork <source> <branch>` copies the source clone's storage (macOS flush with
  `F_FULLFSYNC` then `clonefile` of the source image; Linux btrfs snapshot of the source
  subvolume), copies the source admin index, creates a new branch at the source HEAD, and
  registers a new admin. Commits, staged index, ignored files, and uncommitted changes are
  preserved; source must be mounted.
- Local file copy. `Config.copy_paths` stores up to 64 relative copy patterns
  (validated segments, no absolute paths, no `.`/`..`, files/symlinks/directories and globs).
  Golden build copies them before warm, and every new/forked clone receives
  fresh copies from the main checkout for new clones.
- New options. `new --base <ref>` creates a branch at another commit; `new --existing`
  checks out an existing branch not already checked out in a worktree. If the target
  commit differs from the golden commit, `git reset --hard` syncs tracked files and index
  while leaving ignored warm files.

## Warm pool and concurrency

macOS and Linux both keep pool depth 1..16, default 1. On Linux the snapshot is fast
(~8 ms) but the pool still removes snapshot work from `new` and gives the same claim
semantics on both platforms.

- A pool slot is claimable only when `meta` exists. Refill publishes `meta` last.
- A claiming slot has a `claiming` marker; refill cleanup skips it. Claim removes `meta`,
  marks the slot, then calls `backend.pool_claim`. A failed claim (`Ok(false)`) cleans the
  slot and falls back to the cold path.
- Claim does not take the pool lock. Refill takes `pool/lock`; `new` holds the repo lock
  only around branch creation, reservation, snapshot/copy, and claim.
- `rm` verifies cleanliness, then under the repo lock writes a trash entry, relocates the
  clone mount, moves clone state, removes registration, and spawns the reaper. The caller
  does not wait for detach or subvolume delete.

## Benchmarks (macOS)

Machine: Mac15,12, Apple M3, 8 GB, macOS 15.4.1, APFS. Reference copy-on-write worktree
tool built in release mode, 5000 tracked + 20000 ignored files, 1 warm-up and 5 timed
iterations. supertree measured by a Python harness on a same-count fixture, 8 pool cycles
and 3 cold cycles, CLI wall time.

| Metric | Reference tool | supertree |
|---|---|---|
| `new` with warm clone | 95.8 ms (spare) | 20.0 ms median |
| `new` cold | 361.4 ms | 189.3 ms median |
| `rm` visible | 534.3 ms | 27.6 ms median |
| `git status` in a fresh clone | not reported | 57.2 ms median |

Reference tool spare breakdown: claim 0.3 ms, checkout 31.3 ms, copy 0.7 ms, setup
3.4 ms, other 59.7 ms. Removal: unmount 357.7 ms, move to trash 23.4 ms, other 153.2 ms.
Cold mount 269.8 ms. The backend refactor keeps the macOS storage flow unchanged; Linux
performance is not benchmarked here, only verified functionally.

## Verification and property tests

- macOS host: `cargo test --release` runs the CLI lifecycle E2E test and `supertree-core`
  property tests with a simulated backend and simulated synchronous tasks.
- Linux: privileged Docker container with `rust:1.99`, `git`, `btrfs-progs`, and
  `util-linux` runs the same workspace tests, including the btrfs backend E2E lifecycle,
  size parser property tests, and the core property tests.
- Deterministic PRNG properties cover config/meta roundtrips, key-value rejection rules,
  name sanitize/validate invariants, Linux size parsing, and randomized stateful operation
  sequences checking clone registration, clean worktrees, pool slot validity, no claiming
  markers, and empty trash after synchronous tasks.
- Regression properties exist for bugs found during development: pool claim failure
  fallback, trash relocate rollback preserving the clone, activation failure rolling back
  `new`, failed warm init rollback, failed refresh preserving the old generation and
  clones, Linux size parser rejecting `1 G`, background refill/reap skipping while the
  refresh lock is held or storage is unmounted, background tasks never recreating state
  after deinit, `rm --force` / `mount` ensuring the Linux volume is mounted first, TUI
  bounded navigation/confirmation/removal safety, agent hook context bounds/shell/JSON
  rendering, macOS ASIF probe/selection/fallback and command vectors, copy
  path validation rejecting `a/./b` and `.git`, directory/glob copy bounds and safety,
  restore roundtrip preserving dirty state and
  recreating deleted branches, copy freshness from main, base/existing new modes, and fork
  preserving commits and dirty state.

## Limits

| Resource | Fixed bound |
|---|---|
| Pool depth | 1 to 16, default 1, validated on read and write |
| Clone name | 64 bytes max, ASCII alphanumeric plus `.`, `_`, `-`, no leading `.` |
| Warm steps | 64 max, each at most 4096 bytes, no newlines |
| Copy paths | 64 max, relative normal segments only, each at most 4096 bytes, depth 64 components; directory/glob expansion 4096 copied entries per run, 1024 matches per pattern, 65,536 expansion entries/states |
| TUI | 256 clones max, 12 rows per page, 80 columns per line, 512 input bytes, 10,000 action steps |
| Agent hooks | Context 2048 bytes, 32 clone lines, 180 chars/line; hook paths 4096 bytes, script/settings/OpenCode plugin 8192 bytes each; OpenCode subprocess timeout 2000 ms |
| Checkpoints | 64 max per clone, label 256 bytes max |
| Maintenance interval | 5 to 10080 minutes, default 60 |
| Service identifiers | 16 hex-char repo key; one maintain lock per repo |
| Trash keep days | 0 to 3650, default 7, 0 keeps forever |
| Subprocess timeout | default 120 s, override 1 to 3600 s, output cap 8 MiB per stream |
| Stale pool slot age | 600 s for claiming markers and incomplete slot folders |
| Config field | 4096 bytes max, no newlines |
| Pool cleanup slots | 256 max before `deinit` refuses |
| Image size | configured max, default 300G; Linux parses K/M/G/T binary units up to 1 EiB |
| macOS image format | `auto`/`asif`/`sparse` request max 4096 bytes; ASIF only if bounded `diskutil` help probe lists it; fallback sparse otherwise |
| Sim tree copy | 10,000 directory entries max |
| Test cleanup walk | 10,000 directories max |
| Background tasks | one refill under `pool/lock`; one reaper per trash entry under `reap.lock`; refresh-lock guard waits at most 1000 ms |
| Subprocess waits | bounded for platform and git commands; warm commands inherit stdio |

## Fault model

- Process crash releases every `flock` lock.
- Warm/init failure detaches/discards golden storage, drops registration, removes the
  half-built generation or full init state, unmounts any Linux volume, and leaves the repo
  clean for retry.
- Refresh failure leaves the old generation current and existing clones untouched.
- `new` failure restores branch, registration, clone state, storage, and mount. Cold path
  failures and activation failures are both covered by property tests.
- `rm` failure before the trash entry completes relocates the clone back and leaves it
  registered; a failed relocate is covered by a property test.
- Restore validates target paths, branch state, admin and clone storage before moving;
  failures roll back admin, state, and recreated branch.
- Checkpoint creation cleans partial metadata/storage on failure. Rewind snapshots old
  admin HEAD/index and branch head, rolls back ref/admin if backend restore fails, and
  backend restores roll back storage swaps on failure. Checkpoint deletion leaves metadata
  deleted only after backend storage deletion succeeds.
- Busy macOS volumes leave trash entries for `gc`; trash empty surfaces errors for entries
  that could not be purged.
- Reboot detaches macOS clone volumes and the Linux btrfs volume. `ls` shows clones
  detached; `mount` reattaches. On Linux mounting needs the configured privilege path.
- Disk full or platform command failure returns the underlying error and runs cleanup.
- Crash in the middle of `new`/`fork` leaves a creating marker; the next `gc` cleans
  clone state, mount, admin, storage, and any recorded unchanged un-checked-out orphan
  branch. Branches moved, checked out, or from creates without a marker are preserved.

## Roadmap

- Directory-level CoW snapshots on unprivileged Linux (no mounted btrfs image).
- Live validation of macOS 26 ASIF creation/attach on a macOS 26+ host.
- Desktop app and hook installers for additional agents/editors beyond Claude Code and OpenCode.
