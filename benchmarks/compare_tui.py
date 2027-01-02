#!/usr/bin/env python3
"""Time and peak memory until the browser is on screen: disk-explorer vs ncdu.

    python3 benchmarks/compare_tui.py DIR name=command ...

Each command gets DIR as its last argument and runs in its own terminal. The
clock stops when the finished scan is displayed, then `q` is sent. Unlike
`ncdu -o /dev/null`, which streams entries and forgets them, this measures the
tree that both tools keep in memory. Example:

    python3 benchmarks/compare_tui.py /usr \\
        "ncdu=ncdu --ignore-config -0" \\
        "ncdu-t4=ncdu --ignore-config -0 -t4" \\
        "disk-explorer=./disk-explorer --no-snapshot"
"""
import argparse
import fcntl
import os
import pty
import random
import re
import select
import shlex
import statistics
import struct
import sys
import termios
import time

# ncdu's status bar, then the header of our own browser.
READY = re.compile(rb"Total (?:disk usage|items)|\d+ fichiers")
TIMEOUT = 300


def run(argv):
    start = time.perf_counter()
    pid, fd = pty.fork()
    if pid == 0:
        os.environ.update(TERM="xterm", DISK_EXPLORER_NO_UPDATE="1")
        try:
            os.execvp(argv[0], argv)
        finally:
            os._exit(127)
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))
    out, wall = b"", None
    while True:
        if not select.select([fd], [], [], TIMEOUT)[0]:
            os.kill(pid, 9)
            os.waitpid(pid, 0)
            sys.exit(f"{argv[0]}: timeout")
        try:
            data = os.read(fd, 65536)
        except OSError:  # the terminal is closed when the program exits
            break
        if not data:
            break
        if wall is None:
            out += data
            if READY.search(out):
                wall = (time.perf_counter() - start) * 1000
                os.write(fd, b"q")
    _, status, usage = os.wait4(pid, 0)
    os.close(fd)
    if status or wall is None:
        sys.exit(f"{' '.join(argv)}: status {status}, no browser\n{out[-500:]!r}")
    return wall, (usage.ru_utime + usage.ru_stime) * 1000, usage.ru_maxrss / 1024


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("path")
    p.add_argument("commands", nargs="+", metavar="name=command")
    p.add_argument("--rounds", type=int, default=10)
    a = p.parse_args()
    cmds = {n: shlex.split(c) + [os.path.abspath(a.path)] for n, c in (x.split("=", 1) for x in a.commands)}
    for c in cmds.values():  # warm the caches
        run(c)
    res = {n: [] for n in cmds}
    for i in range(a.rounds):
        order = list(cmds)
        random.Random(i).shuffle(order)
        for n in order:
            res[n].append(run(cmds[n]))
    print(f"{'':20}{'median ms':>10}{'min ms':>9}{'cpu ms':>9}{'peak MiB':>10}")
    for n, r in res.items():
        print(f"{n:20}{statistics.median(x[0] for x in r):10.1f}{min(x[0] for x in r):9.1f}"
              f"{statistics.median(x[1] for x in r):9.0f}{statistics.median(x[2] for x in r):10.1f}")


if __name__ == "__main__":
    main()
