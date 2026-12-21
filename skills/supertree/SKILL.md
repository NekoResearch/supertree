---
name: supertree
description: Create, use, and clean up fast copy-on-write Git worktrees with the supertree CLI on macOS and Linux. Use when the user asks for parallel worktrees, isolated branches for multiple coding agents, warm dependency clones, a fast copy-on-write worktree workflow, or mentions supertree, supertree new/init/ls/rm/refresh/mount/gc/deinit, or creating or removing a Git worktree that needs dependencies already installed.
---

# supertree

`supertree` makes a warmed Git repository clone into a new worktree in milliseconds.
A golden worktree is built once from a base branch with dependencies installed. New
worktrees are copy-on-write copies of that golden state, each on a new branch, and each
is a real Git worktree.

Use this skill when a task needs one or more isolated worktrees in a repository whose
setup (for example `pnpm install`, `cargo build`, codegen) is expensive, or when several
agents need separate branches from one repo at once.

## Install the skill

Install with the `skills` CLI:

```sh
npx skills add NekoResearch/supertree --skill supertree --global
```

Add `--agent claude-code` or `--agent opencode` to target a specific agent. To copy
manually from a checkout instead:

```sh
mkdir -p ~/.claude/skills
cp -R skills/supertree ~/.claude/skills/supertree
```

For OpenCode:

```sh
mkdir -p ~/.config/opencode/skills
cp -R skills/supertree ~/.config/opencode/skills/supertree
```

For a project-scoped skill, copy it to `.claude/skills/supertree` or
`.opencode/skills/supertree` inside the repository. Restart or reload the agent session
after installing.

The `supertree` binary must also be on `PATH`. Check with `supertree version`; if missing,
build it from the supertree repository with `cargo build --release` and install
`target/release/supertree`.

## Quick start

Run inside the Git repository:

```sh
supertree init --base main --pool 2 --warm "pnpm install"
wt="$(supertree new feature/login)"
cd "$wt"
```

`new` prints only the worktree path on stdout, so `wt="$(supertree new <branch>)"` is the
reliable way to capture it. Pass `--name <name>` when the branch name contains characters
that do not make a good directory name.

## Commands

```text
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

- `init`: create golden generation 1. `--base` defaults to `origin/HEAD`, then `main`,
  `master`, or the current branch. `--warm` runs once in order inside the golden
  worktree; repeat the flag for multiple commands. Without `--warm`, common lockfiles and
  installed package managers (pnpm, yarn, npm, bun, uv, poetry, bundle, go, composer) are
  detected and their install step runs automatically; `--no-detect` disables detection.
  `--pool` is the number of warm clones kept ready ahead (1 to 16, default 1). `--size`
  is the sparse image maximum (default `300G`). `--copy` lists relative local files,
  symlinks, directories, or glob patterns (`*`, `?`, `**`) copied fresh from the main
  checkout into new clones; directories copy recursively, `.git` is skipped, and patterns
  are bounded to 4096 entries/1024 matches/64 components deep.
  `--trash-keep-days` controls trash expiry (default 7, `0` keeps forever).
- `new <branch>`: create a new branch at the golden commit and a worktree for it. `--base
  <ref>` starts from another commit. `--existing` checks out an existing branch not active
  in another worktree. Each clone is named after the branch unless `--name` is given.
  A warm pool slot is claimed in O(1); without one, the golden storage is copied directly.
  A background task refills the pool.
- `fork <source> <branch>`: create a clone and new branch from another mounted clone's
  live state, including its commits, index, ignored files, and uncommitted changes.
- `ls`: table of clones with name, branch, mounted/detached state, and path.
- `hook context`: prints a bounded summary (repo, golden generation, current checkout,
  clone list, supertree rules) for agent/editor session-start hooks and exits silently
  outside initialized repos. `hooks install|status|uninstall [--target claude]
  [--scope project|user]` manages a Claude Code `SessionStart` hook script + settings JSON
  under `.claude/` (project) or `~/.claude/` (user); install refuses to overwrite
  differing existing files and uninstall refuses modified files.
- `tui`: bounded terminal interface for clone status and actions. `j`/`k` or arrows move,
  `m` mounts the selected clone, `r` refreshes, `d` then `y` removes the selected clean
  clone to trash, and `q`/Ctrl-C quits. Non-TTY stdin accepts the same keys as a script.
  Removal refuses dirty/unmounted clones and never forces or deletes branches.
- `du`: per-clone storage usage and total (allocated image bytes on macOS, apparent
  worktree bytes on Linux).
- `rm <name>`: removes a clean clone into retained trash. Refuses if the clone is
  unmounted, has uncommitted changes, or has checkpoints unless `--force` (`--force` drops
  checkpoints first). The worktree disappears immediately; `--delete-branch` also deletes
  the branch with `git branch -d` and warns if Git keeps it.
- `trash`: list retained removed clones with id, name, and path. `trash empty` purges all
  trash storage.
- `restore <name|id>`: restore a trashed clone with its admin registration, branch (recreated
  if deleted), and any uncommitted changes. Use the id when names collide.
- `checkpoint <clone> [--label <text>]` snapshots the clone's live files, ignored state,
  index, branch, and head commit and prints an id. `checkpoints <clone>` lists them.
  `rewind <clone> <id>` restores that state and moves the branch ref to the checkpoint
  head; checkpoints stay reusable. `--force` force-detaches a busy macOS clone volume.
  `checkpoint-drop <clone> <id>` frees a checkpoint.
- `mount [name]`: reattach detached clones after a reboot. On Linux this mounts the
  per-repo btrfs image; on macOS it attaches the clone image.
- `refresh`: derive the next golden generation from the previous storage, reset tracked
  files to the base while preserving ignored warm outputs, skip warm steps whose `--watch`
  paths did not change since the previous golden commit, swap generations, and replace
  pool entries. `--full` builds fresh storage and reruns every warm step. Existing clones
  are untouched. Run it after the base branch moves if new worktrees should start from the
  new commit.
- `gc`: settle/retry trash, purge trash older than `trash_keep_days`, clean interrupted
  new/fork leftovers (stale state, admin, mounts, and recorded unchanged orphan branches
  not checked out), clean stale pool slots, and retry busy macOS detach.
- `maintain [--refresh]`: run locked GC and, with `--refresh`, refresh the golden only if
  the configured base commit moved. Skips cleanly if another maintenance run holds the lock.
- `service install [--interval <minutes>] [--no-refresh]`: install a per-repository
  LaunchAgent (macOS) or systemd user service/timer (Linux) that runs maintenance every
  5 to 10080 minutes (default 60). `service status` reports installed unit files;
  `service uninstall` stops and removes the job. Logs go to
  `.git/supertree/logs/maintain.log`.
- `deinit`: remove state, pool entries, and the empty clone root. Refuses while clones or
  retained trash entries exist; run `supertree trash empty` first.

## Agent workflow rules

- Before creating worktrees, check whether the repo is initialized:
  `test -f .git/supertree/current`. If not, inspect the repo for package files and run
  `supertree init` with the right base and warm command.
- Create one worktree per independent task on its own new branch:
  `wt="$(supertree new task/$(date +%s) --name task-<slug>)"`. Run the task inside `$wt`
  with normal `git` commands. Commit there.
- Never run `git worktree remove` on a supertree clone. Clones are locked Git worktrees
  and their storage is managed by supertree; use `supertree rm`.
- Never delete `.git/supertree`, `.supertree-pool-*`, or `.supertree-trash-*` by hand.
- Before a risky operation in a clone, create a checkpoint with
  `supertree checkpoint <clone> --label <why>` so it can be restored with `rewind`.
  Rewind discards current clone state and moves the branch ref back to the checkpoint
  head; do not rewind after switching the clone to another branch or detaching HEAD.
- If `supertree new` fails because the branch exists, use `--existing` only when that
  branch is not active in another worktree, or choose a fresh branch name. Detached HEAD
  clones are not supported.
- Removing a clone keeps it in trash. Use `supertree restore <name|id>` to recover it,
  and `supertree trash empty` before `deinit` or when cleanup is wanted.
- Do not carry uncommitted changes into a new worktree through supertree. Commit them or
  copy them explicitly after creating the clone.
- When a task is done and its changes are merged or preserved, clean up with
  `supertree rm <name> --delete-branch` (drop `--delete-branch` if the branch has
  unmerged commits that must be kept). Use `--force` only when the user explicitly agrees
  to discard uncommitted changes in that clone.
- Run `supertree rm <name> --force` only after confirming the user wants to lose the
  clone's uncommitted changes.
- If the user wants worktrees based on a newer `main`, run `supertree refresh` first, or
  `git -C "$wt" rebase main` inside existing clones. Supertree clones do not auto-track
  upstream.
- `supertree ls` reports `detached` after a reboot or manual unmount; run
  `supertree mount` or `supertree mount <name>` before using those clones.
- On Linux, `supertree` prefers btrfs with mount permission (root, `/etc/fstab`, or
  `sudo -n`). If btrfs is unavailable it falls back to directory copies automatically
  (`SUPERTREE_BACKEND=dir` forces that mode); on btrfs/XFS those copies use per-file
  reflinks, on other filesystems byte copies. If a mount fails while forcing btrfs, report
  the command supertree prints rather than rewriting storage logic.

## Platform notes

- macOS uses APFS images and a pre-mounted warm pool with deferred detach on removal.
  macOS 26+ selects ASIF via `diskutil image` when capability probing confirms support;
  otherwise it falls back to classic sparseimages via `hdiutil`. Override with
  `SUPERTREE_MACOS_IMAGE=auto|asif|sparse` (explicit `asif` still falls back if
  unsupported; `sparse` forces classic). Sparseimage attach falls back through a managed
  temp-directory symlink mountpoint when `hdiutil` rejects the repository path. Detach
  uses `hdiutil detach`.
- Linux uses one btrfs image per repo at `<repo>/.git/supertree/pool.btrfs` mounted at
  `<repo>.supertree`; golden, pool slots, clones, and hidden trash are btrfs subvolumes.
  Clones are available whenever the one repo volume is mounted. Without btrfs access,
  Linux falls back to directory copies recorded in `.git/supertree/backend`; on btrfs/XFS
  those copies use per-file FICLONE reflinks, on other filesystems byte copies.
- State lives in `<repo>/.git/supertree/`. Worktrees live at
  `<repo>.supertree/<name>/<repo>`.
- `supertree new` works from inside an existing supertree clone as well as from the main
  checkout; state resolves through Git's common directory.

## Troubleshooting

- `run supertree init`: the repo has no golden generation yet.
- `branch <name> already exists`: choose a new branch name, or pass `--existing` if it is
  not checked out in another worktree.
- `clone is not mounted` on rm: run `supertree mount <name>` first, or use `--force` if
  the user accepts discarding the clone.
- `has uncommitted changes`: commit, stash, or copy the changes before removing, unless
  the user explicitly wants them discarded.
- `trash holds removed clones; run supertree trash empty first`: run `supertree trash
  empty` (or `supertree gc` first if an entry reports busy storage), then retry `deinit`.
- `clone is not mounted` on fork: run `supertree mount <source>` first.
- `missing btrfs-progs` or mount permission error on Linux: install `btrfs-progs` and
  use root/sudo or an `/etc/fstab` entry as described in the project README.

## Limits

- macOS and Linux only; no Windows backend.
- New branches and `--existing` branches only; no detached HEAD checkout.
- Incremental warm skipping depends on configured `--watch` paths; steps without watches
  always rerun. Init auto-detects common lockfiles and their watch paths.
- `--copy` supports `*`, `?`, and `**` only (no bracket classes or braces), skips `.git`,
  and fails when expansion exceeds 4096 copied entries, 1024 matches per pattern, or 64
  components deep.
- Trash expires on `supertree gc` or the installed per-repository `supertree service`
  maintenance job; run `supertree trash empty` for immediate cleanup.
- No submodule/LFS handling beyond what `git worktree add` and warm commands do.
- Checkpoints require the clone to be mounted, cap at 64 per clone, and rewind only works
  on the same branch.
- The TUI covers clone status, mount, refresh, and confirmed clean removal only (bounded
  to 256 clones, 80 columns, 512 input bytes). Hook setup covers Claude Code and OpenCode;
  other agents/editors can call `supertree hook context` or use this skill. No desktop app.
- A crash during `new`/`fork` leaves partial state that `supertree gc` cleans, including
  unchanged un-checked-out orphan branches recorded by current creates; older unmarked
  orphan branches require manual cleanup.
