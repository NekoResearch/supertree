# supertree

Instant copy-on-write Git worktrees on macOS and Linux.

`supertree` keeps a warmed golden worktree inside copy-on-write storage. A new worktree is
an O(1) clone of that golden state, registered as a normal Git worktree. Dependencies and
ignored build output warmed into the golden image come along for free.

- macOS: APFS disk image, `clonefile(2)`, pre-mounted warm pool slots. macOS 26+ uses
  ASIF (`diskutil image create blank --format ASIF`, `diskutil image attach`) when
  capability probing finds ASIF in `diskutil image create blank --help`; otherwise it
  falls back to classic sparseimages through `hdiutil`. Set
  `SUPERTREE_MACOS_IMAGE=auto|asif|sparse` (default `auto`) to override; `asif` still
  falls back when ASIF is unavailable, and `sparse` forces sparseimages. Detach uses
  `diskutil eject` (`force` when requested).
- Linux: one btrfs image per repository mounted once, subvolume snapshots for golden,
  pool slots, and clones.

Core logic lives in `crates/supertree-core`. Platform storage backends live in
`crates/supertree/src/platform/{macos,linux}.rs` behind a `Backend` trait.
Design, benchmarks, fault model, and property tests: [docs/design.md](docs/design.md).

## Requirements

- macOS with APFS and `hdiutil` (macOS 15.4 tested; `diskutil image` on macOS 26+ for ASIF), or Linux with `btrfs-progs`
  (`btrfs`, `mkfs.btrfs`) and mounting support.
- Linux prefers one btrfs loop image per repo at `<repo>.supertree`. The first mount needs
  root through direct `mount`, an `/etc/fstab` entry with `user`, or `sudo -n`. If btrfs
  tools or mount permissions are unavailable, supertree automatically falls back to a
  directory backend on any filesystem with no privileges. On btrfs or XFS that fallback
  uses per-file `FICLONE` reflinks so copies are copy-on-write on disk; on ext4 or other
  filesystems it falls back to byte copies. Force a mode with `SUPERTREE_BACKEND=dir` or
  `SUPERTREE_BACKEND=btrfs`. See [docs/design.md](docs/design.md#linux-backend).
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
supertree init [--base <ref>] [--size <size>] [--pool <n>] [--warm <cmd>]... [--watch <path>]...
              [--copy <path>]... [--trash-keep-days <n>] [--no-detect]
supertree new <branch> [--name <name>] [--base <ref>] [--existing]
supertree fork <source> <branch> [--name <name>]
supertree ls
supertree tui
supertree hook context
supertree hooks install [--target claude|opencode] [--scope project|user]
supertree hooks status [--target claude|opencode] [--scope project|user]
supertree hooks uninstall [--target claude|opencode] [--scope project|user]
supertree du
supertree rm <name> [--force] [--delete-branch]
supertree trash [empty]
supertree restore <name|id>
supertree checkpoint <clone> [--label <text>]
supertree checkpoints <clone>
supertree rewind <clone> <id> [--force]
supertree checkpoint-drop <clone> <id>
supertree mount [name]
supertree refresh [--base <ref>] [--size <size>] [--pool <n>] [--warm <cmd>]... [--watch <path>]...
                 [--copy <path>]... [--trash-keep-days <n>] [--full]
supertree gc
supertree maintain [--refresh]
supertree service install [--interval <minutes>] [--no-refresh]
supertree service status
supertree service uninstall
supertree deinit
```

- `init` builds golden generation 1: detached worktree at the base branch inside new
  copy-on-write storage, copies configured local `--copy` files if present, then runs
  each `--warm` command in order. `--watch <path>` after a `--warm` step records git
  paths used to skip that step on incremental refreshes. Without `--warm`, supertree
  detects common lockfiles
  and installed package managers (`pnpm`, `yarn`, `npm`, `bun`, `uv`, `poetry`, `bundle`,
  `go`, `composer`) and adds their install step; pass `--no-detect` to disable that.
  Without `--base`, the base is `origin/HEAD` if present, else `main`, `master`, or the
  current branch. `--pool` is the number of warm clones kept ahead, 1 to 16, default 1.
  `--size` defaults to `300G`. `--copy` accepts repeatable relative files, symlinks,
  directories, and glob patterns (`*` and `?` within a component, `**` for zero or more
  directories) and copies their current main checkout contents into the golden worktree
  and fresh into every new clone. Directories copy recursively (including empty
  directories and symlinks), matches are sorted, `.git` is skipped, and unmatched patterns
  are no-ops. `--trash-keep-days` sets trash expiry in days, default 7, `0` keeps trash
  forever.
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
- `tui` opens a bounded terminal interface over the clone list: `j`/`k` or arrow keys
  move, `m` mounts the selected clone, `r` refreshes, `d` then `y` removes the selected
  clean clone to trash, and `q` or Ctrl-C quits. Raw single-key input is used on a TTY;
  piped stdin runs the same keys as a script and prints frames without clearing the
  screen. Failures such as dirty-clone removal stay in the status line; there is no force
  removal from the TUI.
- `du` reports storage bytes per clone and a total. On macOS it uses the clone image's
  allocated blocks; on Linux it reports the apparent size of the clone worktree. Trash and
  golden/pool storage are not included.
- `rm <name>` refuses if the clone is unmounted, has uncommitted changes, or has
  checkpoints, unless `--force`. It moves the clone storage, state, and Git admin
  registration into retained trash and returns immediately; `--force` drops checkpoints
  first; `--delete-branch` also runs `git branch -d`. Trashed clones can be restored later.
- `trash` lists retained clones with id, name, and original path. `trash empty` purges
  all trash entries and frees their storage. `gc` keeps trash tidy: it retries background
  settle (macOS detach), purges entries older than `trash_keep_days`, cleans interrupted
  `new`/`fork` leftovers (stale clone state, orphan admin registrations, mounts, and
  branches recorded before creation) and stale pool slots (old claiming markers or
  incomplete refills older than 10 minutes), while leaving active creates and active
  claims alone. A stale branch is deleted only when the creating lock is no longer held,
  the branch still points at the recorded commit, and no worktree checks it out.
- `restore <name|id>` restores a trashed clone, its worktree registration, and its branch
  if it was deleted. Uncommitted changes and dirty index state from before removal are
  preserved. If multiple trashed clones share a name, pass the id from `supertree trash`.
- `checkpoint <clone> [--label <text>]` snapshots a mounted clone's live storage, admin
  index/HEAD, branch, and head commit, and prints the checkpoint id. `checkpoints <clone>`
  lists retained checkpoints newest first. `rewind <clone> <id>` restores the clone's
  worktree files, ignored state, Git index, branch ref, and HEAD to that checkpoint and
  moves the branch ref back/forward; the checkpoint itself remains reusable. `--force`
  lets macOS force-detach a busy clone volume. `checkpoint-drop <clone> <id>` deletes a
  checkpoint and its storage. A clone keeps at most 64 checkpoints.
- `mount [name]` reattaches one macOS clone or remounts the Linux repo volume so clones
  are visible again after a reboot.
- `refresh` derives the next golden generation from the previous golden storage, resets
  the tracked worktree to the configured base while preserving ignored warm outputs, and
  runs only warm steps whose watch paths changed since the previous golden commit (or
  whose definition changed). Steps without `--watch` always rerun. `--full` builds a
  fresh golden storage and reruns every warm step. The swap is atomic, old storage is
  removed, and stale pool slots are replaced. Existing clones are untouched.
- `hook context` prints a compact, bounded repository/clone/rules summary when run inside
  an initialized supertree repo or clone, and exits silently with no output outside or
  before init. It is intended for agent or editor session-start hooks.
- `hooks install|status|uninstall [--target claude|opencode] [--scope project|user]`
  manages agent hooks that run `supertree hook context`. For `claude`, project scope
  writes `.claude/hooks/supertree-context.sh` + `.claude/settings.local.json` and user
  scope writes `~/.claude/hooks/supertree-context.sh` + `~/.claude/settings.json`; install
  refuses differing existing files. For `opencode`, it writes a bounded OpenCode v2
  plugin (session `context` hook with a 2s execFile timeout and 8192-byte buffer) to
  `.opencode/plugins/supertree.js` (project) or `$OPENCODE_CONFIG_DIR` /
  `$XDG_CONFIG_HOME/opencode` / `~/.config/opencode` `plugins/supertree.js` (user).
  Install is idempotent and refuses differing files; status reports
  installed/partial/modified/not installed; uninstall refuses modified files. The context
  output is bounded to 2048 bytes, 32 clone entries, and 180 characters per line.
- `maintain [--refresh]` runs `gc` under a nonblocking maintenance lock (skipping if another
  maintenance run is active), then with `--refresh` checks whether the configured base
  moved and runs `refresh` only when it did.
- `service install [--interval <minutes>] [--no-refresh]` installs a per-repository
  user-level scheduled maintenance job: a LaunchAgent on macOS or a systemd user
  service/timer on Linux. The interval defaults to 60 minutes and must be 5 to 10080
  (7 days). With refresh enabled the job runs `maintain --refresh`; `--no-refresh` runs
  `gc` only. Logs go to `.git/supertree/logs/maintain.log`. `service status` reports
  whether the unit files exist; `service uninstall` stops and removes the job.
- `deinit` removes state, pool slots, and the empty clone root. It refuses while clones or
  retained trash entries exist; run `supertree trash empty` first.

Everything works from inside any supertree clone too; state resolves through Git's common
directory.

## Layout

```
<repo>/.git/supertree/            state, config, metas, locks, logs, trash
<repo>.supertree/<name>/<repo>    worktree

macOS: <name> is a mounted APFS image volume (ASIF or sparseimage), cached pool slots are mounted ahead.
Linux: <repo>/.git/supertree/pool.btrfs is mounted once at <repo>.supertree;
       golden, pool slots, clones, and hidden trash are btrfs subvolumes in it.
```

Clones are locked Git worktrees (`git worktree list` shows `locked`) so `git worktree
remove` cannot bypass supertree's storage handling.

## Measured (macOS backend)

Mac15,12, Apple M3, 8 GB, macOS 15.4.1, APFS, 5000 tracked files + 20000 ignored files.
Compared with a reference copy-on-write worktree tool on the same machine and file counts;
fixture shape differs slightly. supertree CLI wall clock.

| | Reference tool | supertree |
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
  detach/remount, refresh generation swap, warm failure rollback, incremental/full
  refresh, checkpoints/rewind, copy paths, existing branch, base commit, fork, restore by
  id, Linux directory fallback, and cleanup, run on the host platform.
- `crates/supertree-core/tests/properties.rs`: deterministic property tests for config,
  metadata, copy paths, name sanitization, randomized stateful
  new/rm/refresh/refill sequences, restore roundtrip and conflict cases, copy freshness,
  new base/existing modes, fork preservation, incremental refresh skip/full, checkpoint
  rewind roundtrip/rollback and branch mismatch, and regression properties for claim
  failure fallback, trash rollback, activation failure cleanup, failed init rollback,
  failed refresh preservation, background task lock/volume races, and volume ensure on
  force rm and mount.
- `platform/linux.rs` unit property tests for image size parsing.
- Core properties also cover bounded subprocess timeouts, GC expiry/stale artifact
  cleanup, toolchain detection, and command output capture.

Linux in Docker (privileged for btrfs loop mounts):

```sh
docker run --rm --privileged -v "$PWD":/work -w /work \
  -e CARGO_TARGET_DIR=/tmp/target rust:1.99 bash -c \
  'apt-get update -qq && apt-get install -y -qq git btrfs-progs util-linux && \
   cargo test --workspace --release --locked'
```

## Agent skill

A ready-to-install Agent Skill lives in `skills/supertree/SKILL.md`. Install it with the
`skills` CLI:

```sh
npx skills add swaingotnochill/supertree --skill supertree --global
```

It auto-detects installed agents such as Claude Code and OpenCode. Add `--agent
claude-code` or `--agent opencode` to target one explicitly. You can also paste this
prompt into an agent:

```text
Install the supertree agent skill for me:

npx skills add \
  swaingotnochill/supertree \
  --skill supertree \
  --global --yes

Confirm the skill is installed.
```

Manual copy from a checkout still works:

```sh
# Claude Code
mkdir -p ~/.claude/skills && cp -R skills/supertree ~/.claude/skills/supertree

# OpenCode
mkdir -p ~/.config/opencode/skills && cp -R skills/supertree ~/.config/opencode/skills/supertree
```

Project-scoped installs go in `.claude/skills/supertree` or `.opencode/skills/supertree`.

For Claude Code, `supertree hooks install --target claude [--scope project|user]` also
installs a managed `SessionStart` hook script that runs `supertree hook context`, giving
each new/resumed/cleared/compacted/forked session bounded clone and safety context. It
never merges into an existing differing settings file; remove or reconcile the file first,
then re-run install. `hooks status` and `hooks uninstall` inspect/remove only unmodified
managed files. For OpenCode, `supertree hooks install --target opencode [--scope
project|user]` installs a v2 plugin in `.opencode/plugins/supertree.js` or the OpenCode
config directory that runs `supertree hook context` inside a session `context` hook,
with a 2s subprocess timeout and 8192-byte buffer; it is self-contained and touches no
existing OpenCode config file.

## Incremental refresh and fallback

`refresh` derives from the previous golden storage (macOS clonefile image, Linux btrfs
snapshot, or directory copy fallback), resets the worktree to the configured base, and
skips `--warm` steps whose watch paths are unchanged between the two golden commits.
`refresh --full` builds fresh storage and reruns all steps. On Linux, if btrfs cannot be
prepared, supertree stores `dir` in `.git/supertree/backend` and uses directory copies.

## Checkpoints and rewind

`checkpoint` captures the live clone storage (macOS flush + image clonefile, Linux btrfs
snapshot, directory tree copy), plus the Git admin index/HEAD and branch/head commit.
`rewind` restores storage and admin metadata and moves the branch ref back or forward
atomically with rollback on failure. `checkpoint-drop` frees storage. `rm` refuses while
checkpoints exist unless `--force` is used.

## Linux reflink fallback

When the Linux directory backend is active and the repository filesystem supports
reflinks (btrfs or XFS), every file copy in golden, pool, clone, fork, checkpoint, restore,
and restore-swap paths uses the `FICLONE` ioctl through `copy_file_cow`, keeping shared
extents and preserving permissions and timestamps. If `FICLONE` returns any error (for
example on ext4), it transparently falls back to a regular byte copy. Tests inject clone
failure to cover fallback, and Linux verification runs the probe with
`SUPERTREE_REQUIRE_REFLINK=1` on a mounted btrfs filesystem.

## Benchmarks

See [benchmarks/README.md](benchmarks/README.md) for the reproducible CLI benchmark
harness and raw JSON results comparing supertree v0.1 alpha with a reference copy-on-write tool on an Apple M3
macOS 15.4.1 host and a Lima Ubuntu 24.04 VM (4 vCPU, 4 GiB, btrfs loop images), using a
5,000-tracked / 20,000-ignored-file fixture with warm steps, `.env` copy, clean-worktree
validation, 7 timed cycles, and separate visible `rm` and untimed cleanup timings.

## Stability

See [docs/stability.md](docs/stability.md) for the stability checklist and known gaps.

## Scheduled maintenance

`supertree service install` creates a per-repository background job keyed by a hash of
the canonical repository path, so multiple repositories can each have their own schedule
and log. On macOS it writes `~/Library/LaunchAgents/com.supertree.maintain.<key>.plist`
and bootstraps it into `gui/<uid>` with `launchctl`. On Linux it writes
`$XDG_CONFIG_HOME/systemd/user/supertree-maintain-<key>.{service,timer}` (default
`~/.config/systemd/user`), reloads the user manager, and enables the timer.
`maintain` takes a nonblocking `maintain.lock`; if a run overlaps another maintenance
run it exits successfully without work. The service runs as the logged-in user, so Linux
btrfs mounts must be reachable through the configured user/fstab/sudo path.

## Limitations in v0.1 alpha

- Linux directory fallback uses per-file `FICLONE` reflinks on btrfs/XFS but still copies
  per inode (not an O(1) snapshot), and falls back to byte copies on ext4. For large repos
  on btrfs, the mounted btrfs backend is much faster.
- macOS 26 ASIF image creation/attach is selected by capability probe and covered by
  command/selection tests, but the real ASIF path could not be exercised on the macOS
  15.4.1 verification host; classic sparseimage create/attach/detach is covered by host
  e2e.
- Disk usage is approximate and backend-specific (`du` above).
- `--existing` cannot check out a branch already active in another worktree; detached
  clones are not supported.
- Incremental refresh relies on git path diffs of configured `--watch` paths; steps
  without watches always rerun. Auto-detection only runs at `init`.
- `--copy` glob syntax supports `*`, `?`, and `**` only (no bracket classes or brace
  expansion). Expansion is bounded to 4096 entries per run, 1024 matches per pattern, and
  64 path components deep.
- Automatic refresh and trash expiry run through the per-user `supertree service` job
  (LaunchAgent/systemd user timer), not a system daemon; the service must be installed per
  repository. `maintain --refresh` only refreshes when the configured base commit moved.
- Fork requires the source clone to be mounted.
- No submodule/LFS special handling beyond what `git worktree add` and warm commands do.
- Checkpoints require the clone to be mounted and are capped at 64 per clone; rewind
  refuses if the clone switched to a different branch since the checkpoint.
- No desktop app. Agent hook setup supports Claude Code `SessionStart` hooks and an
  OpenCode v2 session-context plugin; other editors can call `supertree hook context` from
  their own hook config or use the bundled skill. The TUI is line/terminal based and
  bounded to 256 clones, 12 rows per page, 80 columns, 512 input bytes, and 10,000 actions.
- `gc` cleans stale interrupted creates, including recorded orphan branches only when
  unchanged and not checked out. Older leftover branches without a creating marker are
  left untouched because they cannot be distinguished safely from user branches.
