#!/usr/bin/env python3
"""Output parity, then warm-cache speed and memory: Go vs the Rust variants.

    python3 scripts/bench-rust.py [name=binary ...]

Extra binaries are compared next to the Go build and to the glibc and musl
release binaries of this machine (see build-rust-release.sh). Everything is
written under rust/target/bench: the generated tree (about 204,000 entries),
the Go binary, and runs.csv with every single run.

Order: A B C / C B A, repeated, with one discarded run at each turn so that a
binary never runs twice in a row.
"""
import csv
import os
import platform
import random
import re
import resource
import statistics
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT = os.path.join(ROOT, "rust/target/bench")
TREE = os.path.join(OUT, "tree")
ENTRIES = 203_702
CYCLES = 12  # one cycle = forward + backward = 2 runs per binary


def make_tree():
    """Same tree every time: mixed name lengths and sizes, links, odd names."""
    if os.path.exists(TREE + ".done"):
        return
    if os.path.exists(TREE):
        sys.exit(f"{TREE} is incomplete: remove it and retry")
    rnd = random.Random(1231)
    os.makedirs(TREE)
    dirs, count = [TREE], 1
    while len(dirs) < 14_000:
        parent = dirs[rnd.randrange(max(1, len(dirs) // 2))]
        path = os.path.join(parent, f"dir-{len(dirs)}" + "x" * rnd.randrange(12))
        os.mkdir(path)
        dirs.append(path)
        count += 1
    last, block = None, b"d" * 4096
    while count < ENTRIES:
        n = count
        path = os.path.join(dirs[rnd.randrange(len(dirs))], f"file-{n}" + "y" * rnd.randrange(20))
        if n % 997 == 0:
            os.symlink("missing" if n % 2 else "..", path)
        elif n % 499 == 0:
            os.link(last, path)
        else:
            path += (".log", ".é à", ".tar.gz", "")[n % 4]
            with open(path, "wb") as f:
                if n % 4 == 0:
                    f.write(block[: rnd.randrange(1, 4096)])
                if n % 5000 == 0:
                    f.write(block * rnd.randrange(16, 256))
            last = path
        count += 1
    os.sync()
    open(TREE + ".done", "w").close()


def normalise(text):
    """Drop what legitimately differs between two runs."""
    # Clock, version, and free space of the live filesystem.
    text = re.sub(rb'("(?:time|timestamp|progver|de_fs_used|de_fs_avail)":\s*)("[^"]*"|[0-9]+)', rb"\1X", text)
    text = re.sub(rb"(?m)^(RAPPORT DISQUE - ).*$", rb"\1X", text)
    return re.sub(rb"(?m)^(disk_explorer_scan_timestamp_seconds\S*) .*$", rb"\1 X", text)


def parity(binaries):
    modes = {
        "summary": ["--summary"],
        "json": ["--json"],
        "tree": ["--tree"],
        "ncdu": ["--export", "-"],
        "prom": ["--prom", os.path.join(OUT, "metrics.prom")],
    }
    failed = False
    for mode, args in modes.items():
        results = {}
        for name, path in binaries.items():
            p = subprocess.run([path, "--no-snapshot", *args, TREE], capture_output=True)
            out = p.stdout
            if mode == "prom":
                with open(args[1], "rb") as f:
                    out = f.read()
                os.remove(args[1])
            results[name] = (p.returncode, normalise(out))
        ref = results["go"]
        for name, res in results.items():
            same = res == ref and ref[1]
            print(f"parity {mode:8} {name:14} {'identical' if same else 'DIFFERENT'} (exit {res[0]}, {len(res[1])} bytes)")
            if not same:
                failed = True
                for a, b in zip(ref[1].splitlines(), res[1].splitlines()):
                    if a != b:
                        print(f"  go:   {a[:200]!r}\n  rust: {b[:200]!r}")
                        break
    return not failed


def run(path):
    start = time.perf_counter()
    pid = os.posix_spawn(path, [path, "--summary", "--no-snapshot", TREE], os.environ, file_actions=[
        (os.POSIX_SPAWN_OPEN, 1, "/dev/null", os.O_WRONLY, 0),
    ])
    _, status, usage = os.wait4(pid, 0)
    wall = (time.perf_counter() - start) * 1000
    if status:
        sys.exit(f"{path}: status {status}")
    return wall, (usage.ru_utime + usage.ru_stime) * 1000, usage.ru_maxrss / 1024


def main():
    os.makedirs(OUT, exist_ok=True)
    arch = platform.machine()
    go = os.path.join(OUT, "go")
    subprocess.run(["go", "build", "-ldflags", "-s -w", "-o", go, "./cmd/disk-explorer"],
                   cwd=ROOT, check=True, env={**os.environ, "CGO_ENABLED": "0"})
    binaries = {"go": go}
    for libc in ("gnu", "musl"):
        binaries["rust-" + libc] = f"{ROOT}/rust/target/{arch}-unknown-linux-{libc}/release/disk-explorer"
    binaries.update(a.split("=", 1) for a in sys.argv[1:])
    # In a child process: a spawned binary inherits the peak RSS of its parent,
    # so this one must stay small.
    pid = os.fork()
    if pid == 0:
        make_tree()
        same = parity(binaries)
        sys.stdout.flush()
        os._exit(0 if same else 1)
    ok = os.waitpid(pid, 0)[1] == 0

    names = list(binaries)
    for _ in range(3):
        for n in names:
            run(binaries[n])
    rows = []
    for turn in range(CYCLES * 2):
        order = names if turn % 2 == 0 else names[::-1]
        for n in order:
            rows.append([len(rows), turn, n, "kept", *run(binaries[n]), os.getloadavg()[0]])
        spare = next(n for n in names if n != order[-1])
        rows.append([len(rows), turn, spare, "discarded", *run(binaries[spare]), os.getloadavg()[0]])
    with open(os.path.join(OUT, "runs.csv"), "w", newline="") as f:
        w = csv.writer(f)
        w.writerow(["run", "turn", "binary", "status", "wall_ms", "cpu_ms", "maxrss_mib", "load1"])
        w.writerows(rows)

    print("order:", " ".join(r[2] + ("*" if r[3] == "discarded" else "") for r in rows[: 2 * len(names) + 2]), "... (* discarded)")
    print(f"cpus={os.cpu_count()} load1 {rows[0][7]:.2f} -> {rows[-1][7]:.2f}, "
          f"own RSS {resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / 1024:.0f} MiB")
    print(f"{'binary':16}{'runs':>5}{'median ms':>11}{'q1':>8}{'q3':>8}{'min':>8}{'max':>8}{'cpu ms':>8}{'max RSS MiB':>13}{'size KiB':>10}")
    for n in names:
        kept = [r for r in rows if r[2] == n and r[3] == "kept"]
        wall = [r[4] for r in kept]
        q1, med, q3 = statistics.quantiles(wall, n=4)
        print(f"{n:16}{len(wall):5}{med:11.1f}{q1:8.1f}{q3:8.1f}{min(wall):8.1f}{max(wall):8.1f}"
              f"{statistics.median(r[5] for r in kept):8.0f}{max(r[6] for r in kept):13.1f}{os.path.getsize(binaries[n]) / 1024:10.0f}")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
