#!/usr/bin/env python3
import argparse
import hashlib
import json
import os
import platform
import shutil
import statistics
import subprocess
import sys
import time
from pathlib import Path

DEFAULT_FILES = 5000
DEFAULT_IGNORED = 20000
DEFAULT_RUNS = 7
DEFAULT_WARMUP = 1
STATE_PREFIX = "st-bench-"


def cmd(cwd, argv, env, check=True, timeout=600):
    started = time.perf_counter()
    proc = subprocess.run(
        argv,
        cwd=str(cwd),
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        timeout=timeout,
    )
    elapsed_ms = (time.perf_counter() - started) * 1000.0
    if check and proc.returncode != 0:
        raise RuntimeError(
            f"command failed ({proc.returncode}): {' '.join(map(str, argv))}\n"
            f"stdout:\n{proc.stdout[-4000:]}\nstderr:\n{proc.stderr[-4000:]}"
        )
    return elapsed_ms, proc


def summary(values):
    values = sorted(float(v) for v in values)
    if not values:
        return None
    n = len(values)
    median = (values[(n - 1) // 2] + values[n // 2]) / 2.0
    def percentile(p):
        idx = (n - 1) * p
        lo = int(idx)
        hi = min(lo + 1, n - 1)
        frac = idx - lo
        return values[lo] * (1.0 - frac) + values[hi] * frac
    return {
        "n": n,
        "median": median,
        "p25": percentile(0.25),
        "p75": percentile(0.75),
        "min": values[0],
        "max": values[-1],
    }


def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def write_tree(root, count, ext, body_prefix):
    root.mkdir(parents=True, exist_ok=True)
    for i in range(count):
        d = root / f"d{i % 64:02d}"
        if i < 64:
            d.mkdir(parents=True, exist_ok=True)
        payload = f"// {body_prefix} {i}\n" + ("x" * (i % 512)) + "\n"
        (d / f"f{i:06d}.{ext}").write_text(payload)


def make_fixture(work, files, ignored):
    if work.exists():
        shutil.rmtree(work)
    work.mkdir(parents=True)
    home = work / "home"
    home.mkdir()
    template = work / "node_modules-template"
    write_tree(template, ignored, "js", "ignored")
    env = dict(os.environ)
    env.update(
        {
            "HOME": str(home),
            "GIT_CONFIG_GLOBAL": "/dev/null",
            "GIT_CONFIG_SYSTEM": "/dev/null",
            "GIT_AUTHOR_NAME": "bench",
            "GIT_AUTHOR_EMAIL": "bench@localhost",
            "GIT_COMMITTER_NAME": "bench",
            "GIT_COMMITTER_EMAIL": "bench@localhost",
            "CLOVE_HOME": str(work / "clove-state"),
            "CLOVE_CLONE_ROOT": str(work / "clones"),
            "CLOVE_CONFIG": str(work / "clove-user-config.toml"),
            "CLOVE_NO_AGENT_HOOKS": "1",
            "CLOVE_NO_AGENT_UPDATE": "1",
        }
    )
    env.pop("CLOVE_NO_SERVICE", None)
    for key in ["SUPERTREE_BACKEND", "SUPERTREE_MACOS_IMAGE"]:
        env.pop(key, None)
    remote = work / "remote.git"
    cmd(work, ["git", "init", "-q", "--bare", "-b", "main", str(remote)], env)
    seed = work / "seed"
    cmd(work, ["git", "clone", "-q", str(remote), str(seed)], env)
    (seed / ".gitignore").write_text("node_modules/\n.env\n.bench-env\n")
    (seed / "package-lock.json").write_text("{}\n")
    config = (
        'base = "origin/main"\n'
        'image_size = "4G"\n'
        "[refresh]\n"
        "auto = false\n"
        "[[step]]\n"
        'name = "deps"\n'
        f"warm = {json.dumps('cp -R ' + str(template) + ' node_modules')}\n"
        f"setup = {json.dumps('rm -rf node_modules && cp -R ' + str(template) + ' node_modules')}\n"
        'watch = ["package-lock.json"]\n'
    )
    (seed / ".clove.toml").write_text(config)
    write_tree(seed / "src", files, "ts", "tracked")
    cmd(seed, ["git", "add", "-A"], env)
    cmd(seed, ["git", "commit", "-qm", "init"], env)
    cmd(seed, ["git", "push", "-q", "origin", "main"], env)
    app = work / "app"
    cmd(work, ["git", "clone", "-q", str(remote), str(app)], env)
    (app / ".env").write_text("SECRET=1\n")
    return app, template, env


def wait_supertree_pool(app, timeout=120):
    slot_meta = app / ".git/supertree/pool/slot-1/meta"
    deadline = time.monotonic() + timeout
    started = time.perf_counter()
    while not slot_meta.is_file():
        if time.monotonic() > deadline:
            raise RuntimeError(f"timed out waiting for supertree pool slot: {slot_meta}")
        time.sleep(0.01)
    return (time.perf_counter() - started) * 1000.0


def wait_clove_spare(work, timeout=120):
    if platform.system() != "Darwin":
        return 0.0
    spare_mount = work / "clones" / ".clove-spare"
    state_root = work / "clove-state"
    deadline = time.monotonic() + timeout
    started = time.perf_counter()
    while True:
        ready = False
        if spare_mount.is_mount():
            for meta in state_root.glob("repos/*/spare/spare.json"):
                try:
                    data = json.loads(meta.read_text())
                    if data.get("generation") == 1:
                        ready = True
                        break
                except Exception:
                    pass
        if ready:
            return (time.perf_counter() - started) * 1000.0
        if time.monotonic() > deadline:
            raise RuntimeError("timed out waiting for clove spare")
        time.sleep(0.01)


def free_bytes(path):
    subprocess.run(["sync"], check=True)
    st = os.statvfs(path)
    return st.f_bavail * st.f_frsize


def git_out(path, args, env):
    _, proc = cmd(path, ["git", "-C", str(path)] + args, env)
    return proc.stdout.strip()


def validate_clone(clone_path, app, branch, env, template, ignored):
    assert clone_path.is_dir(), f"clone path missing: {clone_path}"
    sample = clone_path / "node_modules" / "d00" / "f000000.js"
    assert sample.is_file(), f"warm node_modules missing: {sample}"
    expected = (template / "d00" / "f000000.js").read_text()
    assert sample.read_text() == expected, "warm node_modules content mismatch"
    last_index = ignored - 1
    last = clone_path / "node_modules" / f"d{last_index % 64:02d}" / f"f{last_index:06d}.js"
    assert last.is_file(), f"last ignored file missing: {last}"
    assert (clone_path / ".env").read_text() == "SECRET=1\n", ".env copy mismatch"
    current = git_out(clone_path, ["branch", "--show-current"], env)
    assert current == branch, f"branch mismatch: {current!r} != {branch!r}"
    base = git_out(app, ["rev-parse", "origin/main"], env)
    head = git_out(clone_path, ["rev-parse", "HEAD"], env)
    assert head == base, f"head mismatch: {head} != {base}"
    status_ms, status = cmd(clone_path, ["git", "status", "--porcelain"], env)
    assert status.stdout == "", f"dirty worktree:\n{status.stdout[:2000]}"
    return status_ms


def du_kib(path, env):
    _, proc = cmd(path.parent, ["du", "-sk", str(path)], env)
    return int(proc.stdout.split()[0]) * 1024


def machine_info(work):
    info = {
        "platform": platform.platform(),
        "system": platform.system(),
        "release": platform.release(),
        "machine": platform.machine(),
        "python": platform.python_version(),
        "cpu_count": os.cpu_count(),
    }
    if platform.system() == "Darwin":
        try:
            info["cpu"] = subprocess.check_output(
                ["sysctl", "-n", "machdep.cpu.brand_string"], text=True
            ).strip()
            mem = int(subprocess.check_output(["sysctl", "-n", "hw.memsize"], text=True).strip())
            info["memory_bytes"] = mem
            info["os"] = subprocess.check_output(["sw_vers", "-productVersion"], text=True).strip()
        except Exception:
            pass
    elif platform.system() == "Linux":
        try:
            for line in Path("/etc/os-release").read_text().splitlines():
                if line.startswith("PRETTY_NAME="):
                    info["os"] = line.split("=", 1)[1].strip().strip('"')
            for line in Path("/proc/cpuinfo").read_text().splitlines():
                if line.lower().startswith("model name"):
                    info["cpu"] = line.split(":", 1)[1].strip()
                    break
            mem = 0
            for line in Path("/proc/meminfo").read_text().splitlines():
                if line.startswith("MemTotal:"):
                    mem = int(line.split()[1]) * 1024
                    break
            info["memory_bytes"] = mem
            info["kernel"] = platform.release()
        except Exception:
            pass
    try:
        fs = subprocess.check_output(
            ["df", "-PT", str(work)], text=True
        ).splitlines()[1].split()
        info["work_fs"] = fs[1]
    except Exception:
        pass
    info["work_dir"] = str(work)
    return info


def tool_version(tool, binary, env, work):
    if tool == "supertree":
        _, p = cmd(work, [str(binary), "version"], env)
        return p.stdout.strip()
    _, p = cmd(work, [str(binary), "--version"], env)
    return (p.stdout or p.stderr).strip()


def init_tool(tool, binary, app, template, env, work):
    if tool == "supertree":
        warm = "cp -R " + str(template) + " node_modules"
        argv = [
            str(binary), "init", "--base", "origin/main", "--size", "4G",
            "--pool", "1", "--warm", warm, "--copy", ".env",
        ]
        return cmd(app, argv, env)
    argv = [str(binary), "init", "-y"]
    return cmd(app, argv, env)


def new_tool(tool, binary, app, branch, env):
    if tool == "supertree":
        ms, proc = cmd(app, [str(binary), "new", branch], env)
        path = Path(proc.stdout.strip().splitlines()[-1])
        name = branch
        return ms, path, name
    ms, proc = cmd(app, [str(binary), "new", branch, "--no-fetch", "--json"], env)
    data = json.loads(proc.stdout)
    path = Path(data["path"])
    name = data.get("name", branch)
    return ms, path, name


def rm_tool(tool, binary, app, name, env):
    if tool == "supertree":
        return cmd(app, [str(binary), "rm", name, "--delete-branch"], env)
    return cmd(app, [str(binary), "rm", name], env)


def purge_tool(tool, binary, app, env):
    if tool == "supertree":
        return cmd(app, [str(binary), "trash", "empty"], env)
    return cmd(app, [str(binary), "trash", "empty"], env)


def wait_ready(tool, app, work):
    if tool == "supertree":
        return wait_supertree_pool(app)
    return wait_clove_spare(work)


def cleanup_tool(tool, binary, app, env):
    if tool == "supertree":
        return cmd(app, [str(binary), "deinit"], env, check=False)
    return cmd(app, [str(binary), "deinit", "--all", "--force"], env, check=False)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--tool", choices=["supertree", "clove"], required=True)
    parser.add_argument("--bin", required=True)
    parser.add_argument("--work", required=True)
    parser.add_argument("--files", type=int, default=DEFAULT_FILES)
    parser.add_argument("--ignored", type=int, default=DEFAULT_IGNORED)
    parser.add_argument("--runs", type=int, default=DEFAULT_RUNS)
    parser.add_argument("--warmup", type=int, default=DEFAULT_WARMUP)
    parser.add_argument("--out", required=True)
    parser.add_argument("--label", default="")
    parser.add_argument("--keep-work", action="store_true")
    args = parser.parse_args()

    tool = args.tool
    binary = Path(args.bin).resolve()
    work = Path(args.work).resolve()
    out = Path(args.out).resolve()
    assert binary.is_file(), f"binary missing: {binary}"
    for p in work.parents:
        pass
    app, template, env = make_fixture(work, args.files, args.ignored)
    machine = machine_info(work)
    version = tool_version(tool, binary, env, work)

    init_ms, init_proc = init_tool(tool, binary, app, template, env, work)
    init_refill_wait_ms = wait_ready(tool, app, work)

    warmup_runs = []
    timed_runs = []
    total = args.warmup + args.runs
    for i in range(total):
        branch = f"bench-{i}"
        refill_before_ms = wait_ready(tool, app, work)
        free_before = free_bytes(work)
        new_ms, clone_path, name = new_tool(tool, binary, app, branch, env)
        refill_after_ms = wait_ready(tool, app, work)
        status_ms = validate_clone(
            clone_path, app, branch, env, template, args.ignored
        )
        wt_bytes = du_kib(clone_path, env)
        free_after = free_bytes(work)
        disk_delta = free_before - free_after
        rm_ms, _ = rm_tool(tool, binary, app, name, env)
        purge_ms, _ = purge_tool(tool, binary, app, env)
        assert not clone_path.exists(), f"clone path still exists after rm: {clone_path}"
        run = {
            "iteration": i + 1,
            "warmup": i < args.warmup,
            "branch": branch,
            "clone_name": name,
            "new_ms": new_ms,
            "refill_wait_before_ms": refill_before_ms,
            "refill_wait_after_ms": refill_after_ms,
            "status_ms": status_ms,
            "rm_ms": rm_ms,
            "purge_ms": purge_ms,
            "worktree_du_bytes": wt_bytes,
            "disk_delta_bytes": disk_delta,
            "clone_path": str(clone_path),
        }
        if run["warmup"]:
            warmup_runs.append(run)
        else:
            timed_runs.append(run)

    cleanup_ms, cleanup_proc = cleanup_tool(tool, binary, app, env)
    if not args.keep_work:
        shutil.rmtree(work, ignore_errors=True)

    summaries = {}
    for key in ["new_ms", "status_ms", "rm_ms", "purge_ms", "worktree_du_bytes", "disk_delta_bytes", "refill_wait_after_ms"]:
        summaries[key] = summary([r[key] for r in timed_runs])
    result = {
        "label": args.label,
        "tool": tool,
        "binary": str(binary),
        "binary_sha256": sha256_file(binary),
        "version": version,
        "machine": machine,
        "fixture": {
            "tracked_files": args.files,
            "ignored_files": args.ignored,
            "warm_command": "cp -R node_modules-template node_modules",
            "watched": ["package-lock.json"],
            "local_files": [".env"],
        },
        "method": {
            "warmup": args.warmup,
            "timed_runs": args.runs,
            "refill_waited_untimed": True,
            "init_ms": init_ms,
            "init_refill_wait_ms": init_refill_wait_ms,
        },
        "warmup_runs": warmup_runs,
        "runs": timed_runs,
        "summary": summaries,
        "init_ms": init_ms,
        "cleanup_ms": cleanup_ms,
        "cleanup_returncode": cleanup_proc.returncode,
    }
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(result, indent=2) + "\n")
    shown_version = version if version.startswith(tool) else f"{tool} {version}"
    print(f"{shown_version} [{args.label}]")
    print(f"  init: {init_ms:.1f} ms (refill wait {init_refill_wait_ms:.1f} ms)")
    print(f"  cleanup: {cleanup_ms:.1f} ms (rc {cleanup_proc.returncode})")
    for key in ["new_ms", "status_ms", "rm_ms", "purge_ms", "refill_wait_after_ms"]:
        s = summaries[key]
        print(f"  {key:<22} median {s['median']:.2f} ms  p25 {s['p25']:.2f}  p75 {s['p75']:.2f}  min {s['min']:.2f}  max {s['max']:.2f}")
    for key in ["worktree_du_bytes", "disk_delta_bytes"]:
        s = summaries[key]
        print(f"  {key:<22} median {s['median']:.0f}  p25 {s['p25']:.0f}  p75 {s['p75']:.0f}  min {s['min']:.0f}  max {s['max']:.0f}")


if __name__ == "__main__":
    main()
