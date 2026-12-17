---
name: supertree
description: Create, use, and clean up fast copy-on-write Git worktrees with the supertree CLI on macOS and Linux. Use when the user asks for parallel worktrees, isolated branches for multiple coding agents, warm dependency clones, a clove.fast-style workflow, or mentions supertree, supertree new/init/ls/rm/refresh/mount/gc/deinit, or creating or removing a Git worktree that needs dependencies already installed.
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

Copy this directory into the skills directory your agent reads:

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
supertree init [--base <ref>] [--size <size>] [--pool <n>] [--warm <cmd>]...
supertree new <branch> [--name <name>]
supertree ls
supertree rm <name> [--force] [--delete-branch]
supertree mount [name]
supertree refresh [--base <ref>] [--size <size>] [--pool <n>] [--warm <cmd>]...
supertree gc
supertree deinit
```

- `init`: create golden generation 1. `--base` defaults to `origin/HEAD`, then `main`,
  `master`, or the current branch. `--warm` runs once in order inside the golden
  worktree; repeat the flag for multiple commands. `--pool` is the number of warm clones
  kept ready ahead (1 to 16, default 1). `--size` is the sparse image maximum (default
  `300G`).
- `new <branch>`: create a new branch at the golden commit and a worktree for it. It
  fails if the branch exists. Each clone is named after the branch unless `--name` is
  given. A warm pool slot is claimed in O(1); without one, the golden storage is copied
  directly. A background task refills the pool.
- `ls`: table of clones with name, branch, mounted/detached state, and path.
- `rm <name>`: removes a clean clone. Refuses if the clone is unmounted or has
  uncommitted changes unless `--force`. The worktree disappears immediately; a detached
  reaper frees storage. `--delete-branch` also deletes the branch with `git branch -d`
  and warns if Git keeps it.
- `mount [name]`: reattach detached clones after a reboot. On Linux this mounts the
  per-repo btrfs image; on macOS it attaches the clone image.
- `refresh`: rebuild the golden storage from the stored config, rerun all warm commands,
  swap generations, and replace pool entries. Existing clones are untouched. Run it after
  the base branch moves if new worktrees should start from the new commit.
- `gc`: retry trash entries whose background cleanup failed because storage was busy.
- `deinit`: remove state, pool entries, and the empty clone root. Refuses while clones or
  unfinished trash entries exist.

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
- If `supertree new` fails because the branch exists, choose a fresh branch name or use
  plain Git if the user really wants to check out an existing branch. Supertree 0.2 only
  creates new branches and cannot check out an existing branch or detached HEAD.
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
- On Linux, `supertree` needs `btrfs-progs` and permission to mount the per-repo btrfs
  image at `<repo>.supertree` (root, `/etc/fstab` entry, or `sudo -n`). If mount fails,
  report the command supertree prints rather than rewriting storage logic.

## Platform notes

- macOS uses APFS sparseimages, `hdiutil`, and a pre-mounted warm pool, with deferred
  detach on removal.
- Linux uses one btrfs image per repo at `<repo>/.git/supertree/pool.btrfs` mounted at
  `<repo>.supertree`; golden, pool slots, clones, and hidden trash are btrfs subvolumes.
  Clones are available whenever the one repo volume is mounted.
- State lives in `<repo>/.git/supertree/`. Worktrees live at
  `<repo>.supertree/<name>/<repo>`.
- `supertree new` works from inside an existing supertree clone as well as from the main
  checkout; state resolves through Git's common directory.

## Troubleshooting

- `run supertree init`: the repo has no golden generation yet.
- `branch <name> already exists`: choose a new branch name; existing-branch checkout is
  not supported in 0.2.
- `clone is not mounted` on rm: run `supertree mount <name>` first, or use `--force` if
  the user accepts discarding the clone.
- `has uncommitted changes`: commit, stash, or copy the changes before removing, unless
  the user explicitly wants them discarded.
- `trash entries are still detaching; run supertree gc and retry`: wait briefly, run
  `supertree gc`, then retry `deinit`.
- `missing btrfs-progs` or mount permission error on Linux: install `btrfs-progs` and
  use root/sudo or an `/etc/fstab` entry as described in the project README.

## Limits

- macOS and Linux only; no Windows backend.
- New branches only; no existing-branch or detached checkout.
- Warm steps rerun fully on `refresh`; no automatic toolchain detection or env-file copy.
- No submodule/LFS handling beyond what `git worktree add` and warm commands do.
- No trash restore, checkpoints, fork, disk usage reporting, or TUI.
- A crash during `new` can leave partial state requiring manual cleanup.
