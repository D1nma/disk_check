#!/usr/bin/env python3
"""Parity and sanitizer test suite: Go reference vs C/C++ candidate."""
import json
import os
import shutil
import stat
import subprocess
import sys
import tempfile

GO_BIN = sys.argv[1]
CAND_BIN = sys.argv[2]
LABEL = sys.argv[3] if len(sys.argv) > 3 else "C"

def run(bin_path, args, stdin_data=None):
    return subprocess.run(
        [bin_path] + args,
        input=stdin_data,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )

def strip_time_lines(text):
    out = []
    for line in text.splitlines():
        if line.startswith("RAPPORT DISQUE - "):
            out.append("RAPPORT DISQUE - <TS>")
        elif line.startswith("Disque  :") or line.startswith("Libre   :") or line.startswith("Part de ce dossier"):
            out.append(line.split(":")[0] + ": <DISK>")
        else:
            out.append(line)
    return "\n".join(out)

def norm_json(raw):
    d = json.loads(raw)
    d.pop("time", None)
    d.pop("disk", None)
    # Sort top_dirs and top_files by (-bytes, path) for tie-break stability
    for key in ("top_dirs", "top_files"):
        if key in d and isinstance(d[key], list):
            d[key] = sorted(d[key], key=lambda x: (-x["bytes"], x["path"]))
    return d

failures = []
results = []

def check(name, cond, detail=""):
    status = "PASS" if cond else "FAIL"
    results.append((name, status, detail))
    if not cond:
        failures.append(f"{name}: {detail}")

base = tempfile.mkdtemp(prefix="disk_check_parity_")
try:
    # 1. Small tree + hardlinks
    small = os.path.join(base, "small")
    os.makedirs(os.path.join(small, "a", "sub"))
    os.makedirs(os.path.join(small, "b"))
    with open(os.path.join(small, "a", "big.bin"), "wb") as f:
        f.write(b"x" * 65536)
    with open(os.path.join(small, "a", "sub", "mid.bin"), "wb") as f:
        f.write(b"y" * 16384)
    os.link(os.path.join(small, "a", "big.bin"), os.path.join(small, "b", "hardlink.bin"))
    with open(os.path.join(small, "b", "tiny.txt"), "wb") as f:
        f.write(b"hello\n")

    for mode_name, extra in [
        ("small --json (hardlinks)", ["--no-snapshot", "--json", small]),
        ("small --exclude --json", ["--no-snapshot", "--exclude", os.path.join(small, "b"), "--json", small]),
        ("small --mode partition --json", ["--no-snapshot", "--mode", "partition", "--json", small]),
    ]:
        rg = run(GO_BIN, extra)
        rc = run(CAND_BIN, extra)
        ok = (rg.returncode == rc.returncode == 0) and (norm_json(rg.stdout) == norm_json(rc.stdout))
        detail = "" if ok else f"rc=({rg.returncode},{rc.returncode}) go={norm_json(rg.stdout) if rg.returncode==0 else rg.stderr} cand={norm_json(rc.stdout) if rc.returncode==0 else rc.stderr}"
        check(mode_name, ok, detail)

    # Summary & Tree parity on small
    rg = run(GO_BIN, ["--no-snapshot", "--summary", small])
    rc = run(CAND_BIN, ["--no-snapshot", "--summary", small])
    sg, sc = strip_time_lines(rg.stdout.decode()), strip_time_lines(rc.stdout.decode())
    check("small --summary", rg.returncode == rc.returncode == 0 and sg == sc,
          "" if sg == sc else f"DIFF:\nGO:\n{sg}\nCAND:\n{sc}")

    rg = run(GO_BIN, ["--no-snapshot", "--tree", "--tree-depth", "3", small])
    rc = run(CAND_BIN, ["--no-snapshot", "--tree", "--tree-depth", "3", small])
    check("small --tree", rg.returncode == rc.returncode == 0 and rg.stdout == rc.stdout,
          "" if rg.stdout == rc.stdout else f"GO:\n{rg.stdout.decode()}\nCAND:\n{rc.stdout.decode()}")

    # 2. Symlinks (broken, loop, dir symlink, root symlink)
    syms = os.path.join(base, "symlinks")
    os.makedirs(os.path.join(syms, "real"))
    with open(os.path.join(syms, "real", "f.txt"), "wb") as f:
        f.write(b"a" * 4096)
    os.symlink(os.path.join(syms, "does_not_exist"), os.path.join(syms, "broken"))
    os.symlink(syms, os.path.join(syms, "real", "loop_to_root"))
    os.symlink(os.path.join(syms, "real"), os.path.join(syms, "dir_link"))
    rg = run(GO_BIN, ["--no-snapshot", "--json", syms])
    rc = run(CAND_BIN, ["--no-snapshot", "--json", syms])
    ok = (rg.returncode == rc.returncode == 0) and (norm_json(rg.stdout) == norm_json(rc.stdout))
    check("symlinks (broken/loop/dir)", ok, "" if ok else f"go={rg.stdout} cand={rc.stdout}")

    # Root is a symlink
    root_link = os.path.join(base, "root_link")
    os.symlink(os.path.join(syms, "real"), root_link)
    rg = run(GO_BIN, ["--no-snapshot", "--json", root_link])
    rc = run(CAND_BIN, ["--no-snapshot", "--json", root_link])
    ok = (rg.returncode == rc.returncode == 0) and (norm_json(rg.stdout) == norm_json(rc.stdout))
    check("symlink as root", ok, "" if ok else f"go={rg.stdout} cand={rc.stdout}")

    # 3. Permission denied (chmod 000)
    perms = os.path.join(base, "perms")
    os.makedirs(os.path.join(perms, "ok"))
    os.makedirs(os.path.join(perms, "secret"))
    with open(os.path.join(perms, "ok", "file.bin"), "wb") as f:
        f.write(b"z" * 8192)
    with open(os.path.join(perms, "secret", "hidden.bin"), "wb") as f:
        f.write(b"h" * 8192)
    os.chmod(os.path.join(perms, "secret"), 0o000)
    try:
        rg = run(GO_BIN, ["--no-snapshot", "--json", perms])
        rc = run(CAND_BIN, ["--no-snapshot", "--json", perms])
        ok = (rg.returncode == 2 and rc.returncode == 2 and norm_json(rg.stdout) == norm_json(rc.stdout))
        check("permission denied (--json, exit 2)", ok,
              "" if ok else f"rc=({rg.returncode},{rc.returncode}) go={rg.stdout.decode()} cand={rc.stdout.decode()}")

        rg2 = run(GO_BIN, ["--no-snapshot", "--tree", perms])
        rc2 = run(CAND_BIN, ["--no-snapshot", "--tree", perms])
        ok2 = (rg2.returncode == 2 and rc2.returncode == 2 and rg2.stdout == rc2.stdout and rg2.stderr == rc2.stderr)
        check("permission denied (--tree, exit 2)", ok2,
              "" if ok2 else f"rc=({rg2.returncode},{rc2.returncode})\nGO:\n{rg2.stdout.decode()}{rg2.stderr.decode()}\nCAND:\n{rc2.stdout.decode()}{rc2.stderr.decode()}")
    finally:
        os.chmod(os.path.join(perms, "secret"), 0o755)

    # 4. Non-UTF-8 filenames + control chars
    nonutf = os.path.join(base, "nonutf8")
    os.makedirs(nonutf)
    raw_name = os.fsencode(nonutf) + b"/bad_\xff\xfe_name.bin"
    with open(raw_name, "wb") as f:
        f.write(b"n" * 4096)
    ctrl_name = os.path.join(nonutf, "ctrl_\t_\n_file.bin")
    with open(ctrl_name, "wb") as f:
        f.write(b"c" * 8192)
    rg = run(GO_BIN, ["--no-snapshot", "--json", nonutf])
    rc = run(CAND_BIN, ["--no-snapshot", "--json", nonutf])
    ok = (rg.returncode == rc.returncode == 0) and (norm_json(rg.stdout) == norm_json(rc.stdout))
    check("non-UTF-8 & control chars (--json)", ok, "" if ok else f"go={rg.stdout} cand={rc.stdout}")

    rg2 = run(GO_BIN, ["--no-snapshot", "--tree", nonutf])
    rc2 = run(CAND_BIN, ["--no-snapshot", "--tree", nonutf])
    ok2 = (rg2.returncode == rc2.returncode == 0) and (rg2.stdout == rc2.stdout)
    check("non-UTF-8 & control chars (--tree)", ok2,
          "" if ok2 else f"GO:\n{rg2.stdout!r}\nCAND:\n{rc2.stdout!r}")

    # 5. ncdu export / import round-trip & truncated ncdu
    exp_go = os.path.join(base, "go.ncdu")
    exp_cand = os.path.join(base, "cand.ncdu")
    r1 = run(GO_BIN, ["--no-snapshot", "--export", exp_go, small])
    r2 = run(CAND_BIN, ["--no-snapshot", "--export", exp_cand, small])
    # Cross-import: Cand imports Go's ncdu, Go imports Cand's ncdu
    rc_imp = run(CAND_BIN, ["--no-snapshot", "--import", exp_go, "--json"])
    rg_imp = run(GO_BIN, ["--no-snapshot", "--import", exp_cand, "--json"])
    rg_ref = run(GO_BIN, ["--no-snapshot", "--import", exp_go, "--json"])
    ok_rt = (r1.returncode == 0 and r2.returncode == 0 and rc_imp.returncode == 0 and rg_imp.returncode == 0
             and norm_json(rc_imp.stdout) == norm_json(rg_ref.stdout)
             and norm_json(rg_imp.stdout) == norm_json(rg_ref.stdout))
    check("ncdu export/import round-trip", ok_rt,
          "" if ok_rt else f"rcs=({r1.returncode},{r2.returncode},{rc_imp.returncode},{rg_imp.returncode})\nref={rg_ref.stdout}\ncand_imp={rc_imp.stdout}\ngo_imp={rg_imp.stdout}")

    # Truncated ncdu import
    with open(exp_go, "rb") as f:
        data = f.read()
    trunc = os.path.join(base, "trunc.ncdu")
    with open(trunc, "wb") as f:
        f.write(data[:len(data)//2])
    rg_t = run(GO_BIN, ["--no-snapshot", "--import", trunc, "--json"])
    rc_t = run(CAND_BIN, ["--no-snapshot", "--import", trunc, "--json"])
    check("ncdu truncated import (exit 1)", rg_t.returncode == 1 and rc_t.returncode == 1 and len(rc_t.stderr) > 0,
          f"rc=({rg_t.returncode},{rc_t.returncode}) cand_err={rc_t.stderr.decode(errors='replace').strip()}")

    # 6. Prometheus export
    prom_go = os.path.join(base, "go.prom")
    prom_cand = os.path.join(base, "cand.prom")
    r1 = run(GO_BIN, ["--no-snapshot", "--prom", prom_go, small])
    r2 = run(CAND_BIN, ["--no-snapshot", "--prom", prom_cand, small])
    def norm_prom(p):
        lines = [l for l in open(p).read().splitlines() if not l.startswith("disk_explorer_scan_timestamp_seconds")]
        return lines
    ok_p = (r1.returncode == 0 and r2.returncode == 0 and norm_prom(prom_go) == norm_prom(prom_cand))
    check("prometheus export (--prom)", ok_p, "" if ok_p else f"go={norm_prom(prom_go)}\ncand={norm_prom(prom_cand)}")

    # 7. --report
    rep_dir = os.path.join(base, "reports")
    r_rep = run(CAND_BIN, ["--no-snapshot", "--report", "--report-dir", rep_dir, small])
    rep_files = os.listdir(rep_dir) if os.path.isdir(rep_dir) else []
    check("--report atomic file creation", r_rep.returncode == 0 and len(rep_files) == 1,
          f"rc={r_rep.returncode} files={rep_files}")

    # 8. Large tree (5,000 files, 100 dirs, parallel workers)
    large = os.path.join(base, "large")
    for d in range(100):
        dp = os.path.join(large, f"d{d:03d}")
        os.makedirs(dp)
        for j in range(50):
            with open(os.path.join(dp, f"f{j:03d}.dat"), "wb") as f:
                f.write(b"0" * ((d * 7 + j * 13) % 4096 + 1))
    rg = run(GO_BIN, ["--no-snapshot", "--json", large])
    rc = run(CAND_BIN, ["--no-snapshot", "--json", large])
    ok_l = (rg.returncode == 0 and rc.returncode == 0 and norm_json(rg.stdout) == norm_json(rc.stdout))
    check("large tree (5000 files, 100 dirs, parallel)", ok_l,
          "" if ok_l else f"rc=({rg.returncode},{rc.returncode})")

    # 9. CLI usage errors
    for desc, args, exp_rc in [
        ("CLI --mode invalid (exit 64)", ["--mode", "bogus", small], 64),
        ("CLI --top 0 (exit 64)", ["--top", "0", small], 64),
        ("CLI --export - --json (exit 64)", ["--export", "-", "--json", small], 64),
        ("CLI nonexistent path (exit 1)", ["--no-snapshot", "--json", os.path.join(base, "nope")], 1),
    ]:
        rg = run(GO_BIN, args)
        rc = run(CAND_BIN, args)
        check(desc, rg.returncode == exp_rc and rc.returncode == exp_rc,
              f"rc=({rg.returncode},{rc.returncode}) expected={exp_rc}")

finally:
    shutil.rmtree(base, ignore_errors=True)

print(f"=== PARITY SUITE ({LABEL}) ===")
for name, status, detail in results:
    print(f"  [{status}] {name}" + (f" -- {detail}" if detail and status == "FAIL" else ""))
print(f"Total: {len(results) - len(failures)}/{len(results)} passed")
sys.exit(1 if failures else 0)
