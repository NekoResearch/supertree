# supertree benchmark

Reproducible CLI benchmark for supertree on a fixed fixture. Raw results are in
[`results/`](results/), and [`compare.py`](compare.py) is the runner. Results include a
side-by-side comparison against a reference copy-on-write worktree tool on the same
fixture and machines.

## Method

- Fixture: a bare `origin` + checkout with **5,000 tracked files** under `src/dXX/` and a
  **20,000-file ignored `node_modules` template** (about 102.4 MB apparent worktree size),
  plus an ignored `.env` copied from the main checkout and a `package-lock.json` watch
  path. Both tools run the same warm step (`cp -R node_modules-template node_modules`)
  during init; the reference tool's watch path means its setup step is skipped in clones.
- supertree: `supertree init --base origin/main --size 4G --pool 1 --warm <same command> --copy .env`
  and `supertree new <branch>`. Warm pool depth 1 (default).
- Reference tool: official release binary configured with a 4G image, auto-refresh
  disabled, and the same warm/setup/watch step. Isolated state directories were used and
  its background spare clone was enabled on macOS. Background spare fill (macOS) / pool
  refill (supertree) is waited for untimed after each timed `new`, so every timed `new`
  has a warm spare or pool slot ready.
- Same machine, one process at a time, 1 warm-up cycle excluded and **7 timed cycles**.
  Each cycle times `new`, then validates the clone (warm sample and last ignored file,
  `.env` copy, clean `git status`, branch and HEAD), times the first `git status
  --porcelain` in the clone, measures worktree `du -sk`, then times `rm` (supertree
  `rm <name> --delete-branch`) and the untimed cleanup `trash empty`. `rm + purge` is
  reported because supertree's `rm` defers detachment/cleanup while the reference tool's
  `rm` does more work before returning.
- `disk delta` is the work-volume free-space drop across `new` plus validation, measured
  after `sync`, after the background refill/spare has settled relative to the pre-`new`
  state with a ready spare/pool. It is useful as an order-of-magnitude check (APFS free
  space and btrfs metadata are noisy at the low-MB scale); apparent `du` of the worktree
  was 102,420,480 bytes for every clone in every run.
- supertree is v0.1 alpha; the reference tool is its official release. Both binaries'
  SHA-256 hashes and full machine metadata are in each result JSON.

## Machines

- **macOS**: Apple M3, 8 CPUs, 8 GB RAM, macOS 15.4.1, APFS work directory (host machine;
  the Linux VM was stopped during this run). An unrelated shared-host workload was
  present at times; medians and quartiles are in the JSON results.
- **Linux VM**: Lima `dhv-linux`, Ubuntu 24.04.5 LTS, kernel 6.8.0-151-generic aarch64,
  4 vCPUs, 4 GiB RAM, local ext4 root. Both tools create a btrfs loop image per repo
  (`subvolume snapshot` for clones), mounting via `sudo -n`.

## Results (median of 7 timed cycles)

### macOS 15.4.1, Apple M3, APFS

| Operation | supertree v0.1 alpha | Reference tool | Comparison |
|---|---:|---:|---|
| init (one-time) | 18,521.8 ms | 18,452.2 ms | ~equal |
| `new` (warm pool / warm spare) | 52.10 ms | 112.87 ms | supertree 2.2x faster |
| first `git status` in clone | 43.56 ms | 37.78 ms | reference ~13% faster |
| `rm` (visible command) | 61.05 ms | 466.81 ms | supertree 7.6x faster (deferred cleanup) |
| `trash empty` (untimed cleanup) | 318.55 ms | 21.96 ms | reference faster |
| `rm` + `trash empty` | 379.60 ms | 488.77 ms | supertree ~1.3x faster |
| spare/pool refill wait after `new` | 360.23 ms | 284.12 ms | reference ~21% faster |
| clone disk delta (free-space, noisy) | 454,656 B | 475,136 B | ~0.45 MB each |

### Linux VM (Lima Ubuntu 24.04.5, 4 vCPU, 4 GiB, local ext4, btrfs loop image)

| Operation | supertree v0.1 alpha | Reference tool | Comparison |
|---|---:|---:|---|
| init (one-time) | 1,062.9 ms | 1,010.2 ms | ~equal |
| `new` (pool / direct btrfs snapshot) | 33.03 ms | 21.06 ms | reference 1.6x faster |
| first `git status` in clone | 7.69 ms | 6.93 ms | ~equal |
| `rm` (visible command) | 43.14 ms | 16.93 ms | reference 2.5x faster |
| `trash empty` (untimed cleanup) | 32.15 ms | 19.22 ms | reference 1.7x faster |
| `rm` + `trash empty` | 75.29 ms | 36.15 ms | reference 2.1x faster |
| clone disk delta (free-space, noisy) | 6,922,240 B | 4,710,400 B | ~6.9 MB vs ~4.7 MB |

## Notes

- Both tools produce a clean Git worktree at the same base HEAD with the warmed ignored
  files and `.env`; the apparent worktree size is identical (102,420,480 bytes).
- On macOS supertree claims a pre-mounted pool image and returns before deferred detach/
  cleanup, which is why its visible `rm` is much lower and its untimed `trash empty` is
  higher; the combined `rm + trash empty` row is the more direct comparison.
- On Linux the reference tool has no spare (btrfs clone is a direct snapshot), while
  supertree keeps a depth-1 pool slot; the untimed refill wait after supertree `new` is
  30.9 ms.
- The same fixture and harness can be rerun with:

  ```sh
  python3 benchmarks/compare.py --bin /path/to/supertree \
    --work /tmp/supertree-bench --out /tmp/supertree.json
  ```

- While running this benchmark, the unprivileged Linux VM exposed a real bug in
  supertree's btrfs teardown: `deinit` called bare `umount` even when the volume was
  mounted with `sudo -n`, leaving the image mounted after a failed cleanup. supertree now
  uses the same `sudo -n` fallback for unmount and updates the e2e test helper so the Linux
  suite passes as a normal user with passwordless sudo, not just as root in Docker.
