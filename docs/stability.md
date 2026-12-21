# Stability status (v0.1 alpha)

This is the stability checklist for using supertree on a personal macOS/Linux machine.

## Covered and verified

- Layered core library independent of macOS and Linux storage backends.
- Deterministic property tests with a simulated backend and synchronous tasks, plus
  real CLI end-to-end tests on macOS and in a privileged Linux Docker container with
  btrfs-progs.
- Golden build failure rollback, refresh failure preservation, new/fork failure rollback,
  trash relocation rollback, restore conflict checks and rollback.
- Trash retention with configurable expiry (`trash_keep_days`, default 7 days, `0` keeps
  forever), settle/retry, restore, purge, and deinit refusal with live trash.
- `gc` cleanup of expired trash, interrupted creates (creating lock respected), orphan
  admin registrations, recorded orphan branches deleted only when unchanged and not
  checked out, and stale pool slots/claiming markers with age thresholds.
- Bounded external command runner (default 120 seconds, override with
  `SUPERTREE_COMMAND_TIMEOUT_SECS` between 1 and 3600) with capped output capture, applied
  to git and platform commands. Warm commands intentionally have no imposed timeout.
- Background refill and trash settle skip during refresh/deinit locks or unavailable
  storage and never recreate removed state.
- Toolchain warm-step auto-detection for common JavaScript, Python, Ruby, Go, and PHP
  lockfiles when `--warm` is not provided, with `--no-detect` opt-out.
- Incremental refresh with `--watch` paths and derived golden storage; `--full` forces
  fresh storage and reruns all steps. Linux falls back to directory copies on any
  filesystem when btrfs is unavailable, using per-file FICLONE reflinks on btrfs/XFS and
  byte copies elsewhere.
- Checkpoints and rewind with rollback on restore failure, reusable checkpoints, branch
  mismatch refusal, cleanup on rm/force/gc/deinit, and racy restored-index marking so Git
  rechecks content regardless of same-second/same-size timestamps (regression property and
  macOS e2e cover the dirty snapshot case).
- Directory and glob `--copy`: relative literal files, symlinks, and directories copy
  recursively (empty dirs and symlinks preserved); `*`, `?`, and `**` patterns expand
  deterministically sorted, skip `.git`, and are bounded to 4096 entries, 1024 matches per
  pattern, 65,536 expansion states, and 64 components deep. Property tests cover matching,
  recursion, freshness, safety, and bounds; CLI e2e covers directories and globs on macOS
  and Linux.
- macOS ASIF capability detection with sparseimage fallback: `diskutil image create blank
  --help` probe token check, `SUPERTREE_MACOS_IMAGE=auto|asif|sparse` override, exact
  create/attach/detach argument unit tests, format-preserving image paths for golden,
  pool, clone, fork, and checkpoints, managed symlink fallback with stale-link recovery
  and mounted-path removal guards, and `hdiutil detach` verified by host sparse e2e.
  ASIF selection/fallback is deterministic property-tested on macOS and Linux.
- Bounded TUI (`supertree tui`): fixed 80-column/12-row paged clone view with selection
  navigation, mount, refresh, confirmed clean-only removal, error messages in the status
  line, scripted non-TTY input for tests, and TTY raw-mode stty settings restored by a
  guard. Property tests cover state/render/input bounds; CLI e2e exercises mount, refresh,
  confirmed removal, dirty-removal refusal, and cleanup on macOS and Linux.
- Agent hook setup: `supertree hook context` bounded deterministic context (2048 bytes,
  32 clones, 180 chars/line) silent outside repos/pre-init; `supertree hooks
  install/status/uninstall --target claude|opencode --scope project|user` writes/quotes a
  managed shell hook + Claude SessionStart JSON or a self-contained OpenCode v2
  session-context plugin (2s timeout/8192-byte buffer), is idempotent, refuses
  overwriting differing existing files, refuses removing modified files, and rolls back
  script creation on settings write failure. Property tests cover bounds/escaping/error
  cases; CLI e2e covers project/user install, script execution, refusal paths, OpenCode
  plugin lifecycle, and cleanup on macOS and Linux.
- Linux unprivileged btrfs teardown: `deinit` falls back to `sudo -n umount` when `umount`
  needs root, and the e2e suite passes as a normal user with passwordless sudo in the Lima
  VM (4 unit tests, 11 e2e tests, 28 property tests), not only as root in Docker.
- Reproducible comparison benchmark (`benchmarks/compare.py`, `benchmarks/README.md`,
  raw JSON in `benchmarks/results/`): 5,000 tracked + 20,000 ignored files, warm step,
  `.env`, clean `git status` validation, 7 timed cycles after warm-up, separate visible
  `rm` and untimed cleanup, disk delta, machine/binary metadata. Results cover Apple M3
  macOS 15.4.1 APFS and Lima Ubuntu 24.04 aarch64 4 vCPU/4 GiB btrfs loop images against
  a reference copy-on-write worktree tool.
- Scheduled maintenance service: `maintain` runs locked GC plus conditional refresh when
  the configured base commit moves; `service install/status/uninstall` manages per-repo
  LaunchAgent jobs on macOS and systemd user service/timer units on Linux with validated
  5..10080 minute intervals and rendered unit property tests plus fake-tool CLI e2e.
- Single-user concurrency: repo, pool, refresh, per-entry reap and creation locks guard
  state transitions; parallel `new` stress passed in tests.

## Known gaps that are not blockers for personal use

- Steps without `--watch` rerun in full on `refresh`. The Linux directory fallback uses
  per-file reflinks on btrfs/XFS but still walks files per entry and copies bytes on ext4.
- No desktop app. Hook setup supports Claude Code `SessionStart` hooks and an OpenCode v2
  session-context plugin; other agents/editors can call `supertree hook context` from their
  own hook config or use the bundled skill.
  Existing differing Claude settings are not merged automatically (install refuses).
  The TUI is terminal/line based and covers clone status, mount, refresh, and confirmed
  removal only.
- Linux btrfs remains the recommended backend for large repos; the directory fallback
  reflinks on btrfs/XFS and copies bytes on ext4, but still walks files per entry.
- macOS 26 ASIF live creation/attach could not be run on the macOS 15.4.1 verification
  host; probe selection, command vectors, and sparse fallback are tested, and sparse
  create/attach/detach runs in host e2e.
- `du` reports allocated image blocks on macOS and apparent worktree bytes on Linux.
- In-flight `new`/`fork` are protected by creating locks; if a process crashes, the
  next `gc` deletes the recorded branch only when it is unchanged and not checked out.
  Older orphans without a creating marker are left untouched for manual cleanup.
- `--copy` supports `*`, `?`, and `**` without bracket classes or brace expansion, and
  fails rather than silently truncating when expansion exceeds its bounds.
- External command timeouts kill the direct child; warm commands and their process trees
  are user-managed.

## When to call it stable

For personal use on macOS APFS, or Linux on btrfs with working loop-image mount
permissions, v0.1 alpha covers the init/new/ls/rm/restore/trash/fork/refresh/gc/
checkpoint/rewind/maintain/service/deinit workflow when the repository is not relying on
the known gaps above. Treat Windows, directory-level unprivileged Linux CoW snapshots,
additional agent/editor hook targets, and a desktop app as future work.
