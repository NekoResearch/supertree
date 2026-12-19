# supertree

[Website](https://nekoresearch.com/supertree) · [Source](https://github.com/NekoResearch/supertree)

Supertree makes copy-on-write Git worktrees instant on macOS and Linux. It warms a golden checkout once, then creates each new branch as a real Git worktree in milliseconds with dependencies and ignored build output already present.

Setting up a fresh worktree normally means reinstalling dependencies and rebuilding caches for every branch. supertree keeps one golden worktree in copy-on-write storage and clones it in O(1), so parallel branches are ready immediately and share disk space.

## Install

Requirements: macOS APFS (`hdiutil`) or Linux with `btrfs-progs` and loop-mount permissions (directory-copy fallback is automatic), Git 2.31+, and Rust 1.88+ to build. No third-party crates.

```sh
git clone https://github.com/NekoResearch/supertree.git
cd supertree
cargo build --release
install -m 755 target/release/supertree ~/.local/bin/supertree
supertree version
```

Quick start inside a repository:

```sh
cd ~/code/myapp
supertree init --base main --pool 2 --warm "pnpm install"
wt="$(supertree new feature/login)"
cd "$wt"
```

Install the agent skill for Claude Code or OpenCode:

```sh
npx skills add NekoResearch/supertree --skill supertree --global
```

## Features

- **Instant worktrees:** claim a pre-warmed clone in O(1), with background refill.
- **Real Git worktrees:** every clone is a locked worktree on its own branch; Git owns branches, HEAD, index, and status.
- **Warm once:** `init` runs setup commands or auto-detects common package managers and copies local files.
- **Incremental refresh:** derive the next golden generation and rerun only changed `--watch` steps.
- **Reversible removal:** `rm` moves clones to trash; `restore` brings back files, branch, and uncommitted changes.
- **Checkpoints:** snapshot and rewind live files, ignored state, index, and branch.
- **Forking:** `fork` clones another mounted clone with commits, staged changes, and ignored files.
- **Agent workflow:** bundled skill, Claude Code and OpenCode hooks, bounded context, plus `tui`, `du`, `gc`, and scheduled maintenance.

## Benchmarks

Fixture: 5,000 tracked files and 20,000 ignored files, median of 7 timed cycles. Compared against another copy-on-write worktree tool on the same machines.

| Operation | Linux VM | macOS APFS |
| --- | ---: | ---: |
| `new` (warm) | 2.66 ms | 17.49 ms |
| `rm` + `trash empty` | 23.67 ms | 284.91 ms |
| `init` (one-time) | 0.96–1.09 s | 16.72 s |

Methodology and raw results: [benchmarks/README.md](benchmarks/README.md).

## Current Limitations

- macOS and Linux only; Windows is unsupported.
- New branches and existing inactive branches only; detached HEAD clones are unsupported.
- Linux directory fallback copies files individually (reflinks on btrfs/XFS, byte copies on ext4). The mounted btrfs backend is faster for large repositories.
- macOS 26 ASIF create/attach is selected by capability probe and covered by selection tests, but the live path was not exercised on the macOS 15.4 verification host.
- Refresh steps without `--watch` always rerun, and package-manager auto-detection only runs during `init`.
- `--copy` supports `*`, `?`, and `**` only (no bracket classes or braces); there is no special submodule/LFS handling.
- Checkpoints require a mounted clone, are capped at 64 per clone, and rewind requires the original branch.
- Automatic trash expiry and refresh rely on the per-repo `supertree service` job, not a system daemon. `deinit` requires all clones and trash to be removed.
- No desktop app; the TUI and agent hooks are terminal-based and bounded. Concurrency is single-user and disk usage reporting is approximate.

Licensed under the [MIT License](LICENSE).
