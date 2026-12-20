#!/usr/bin/env python3
"""Sample a running Thurn desktop process and its descendants on Linux."""
import argparse
import csv
import math
import os
from pathlib import Path
import sys
import time

PROC = Path("/proc")
TICKS = os.sysconf("SC_CLK_TCK")


def stat(path):
    # comm can contain spaces or parentheses. The remaining fields start at 3.
    fields = (path / "stat").read_bytes().rsplit(b") ", 1)[1].split()
    return int(fields[19]), int(fields[11]) + int(fields[12]), fields[0]


def counters(path, names):
    try:
        with path.open() as stream:
            return {k: int(v.split()[0]) for line in stream
                    for k, _, v in [line.partition(":")] if k in names}
    except OSError:
        return {}


def find_clients(names=(b"thurn\n",)):
    for path in PROC.glob("[0-9]*"):
        try:
            if path.stat().st_uid == os.getuid() and (path / "comm").read_bytes() in names:
                yield int(path.name)
        except OSError:
            continue


def sample(pid):
    pending = [pid]
    seen = set()
    ticks = {}
    pss = 0
    web_pss = 0
    renderers = 0
    while pending:
        child = pending.pop()
        if child in seen:
            continue
        seen.add(child)
        path = PROC / str(child)
        try:
            start, cpu, state = stat(path)
            # Exited launch helpers have no address space or smaps_rollup.
            if state in (b"Z", b"X"):
                if child == pid:
                    return None
                continue
            if child == pid:
                main = stat(path / "task" / str(pid))[1]
                identity = start
                io = counters(path / "io", {"read_bytes", "write_bytes"})
                mem = counters(path / "status", {"VmRSS", "RssAnon", "Threads"})
            size = counters(path / "smaps_rollup", {"Pss"}).get("Pss")
            if child == pid:
                app_pss = size
            else:
                if (path / "cmdline").read_bytes().split(b"\0")[1:2] == [b"--blitz-worker"]:
                    renderers += 1
                    web_pss = web_pss + size if web_pss is not None and size is not None else None
            ticks[child, start] = cpu
            pss = pss + size if pss is not None and size is not None else None
            for children in (path / "task").glob("*/children"):
                try:
                    pending.extend(map(int, children.read_bytes().split()))
                except OSError:
                    pass  # a thread may have exited
        except (OSError, IndexError, ValueError):
            if child == pid:
                return None
    return identity, ticks, main, io, mem, pss, app_pss, web_pss, renderers


def positive(value):
    number = float(value)
    if not math.isfinite(number) or number <= 0:
        raise argparse.ArgumentTypeError("expected a positive duration in seconds")
    return number


def metrics(pid, previous, current, seconds):
    start, ticks, main, io, mem, pss, app_pss, web_pss, renderers = current
    _, old_ticks, old_main, old_io, *_ = previous
    factor = 100 / (seconds * TICKS)
    tree = sum(cpu - old_ticks.get(key, cpu) for key, cpu in ticks.items())

    def disk(key):
        if key in io and key in old_io:
            return round((io[key] - old_io[key]) / 1048576, 3)

    def mib(kib):
        return round(kib / 1024, 2) if kib is not None else None

    return [round((ticks[pid, start] - old_ticks[pid, start]) * factor, 2),
            round((main - old_main) * factor, 2), round(tree * factor, 2),
            mib(mem.get("VmRSS")), mib(mem.get("RssAnon")), mib(pss),
            len(ticks), mem.get("Threads"), disk("read_bytes"), disk("write_bytes"),
            mib(app_pss), mib(web_pss), renderers]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pid", type=int, help="Thurn PID (defaults to the only running instance)")
    parser.add_argument("--thunderbird", type=int, metavar="PID",
                        help="sample Thunderbird over the same intervals and append its CSV columns")
    parser.add_argument("--seconds", type=positive, default=30, help="sampling duration (default 30)")
    parser.add_argument("--interval", type=positive, default=2, help="sample period (default 2)")
    args = parser.parse_args()
    pids = list(find_clients())
    if args.pid is None and len(pids) != 1:
        parser.error(f"found {len(pids)} Thurn processes, specify a running instance with --pid")
    pid = args.pid if args.pid is not None else pids[0]
    if pid not in pids:
        parser.error("expected a running Thurn desktop process owned by this user")
    clients = {"Thurn": pid}
    if args.thunderbird is not None:
        if args.thunderbird not in find_clients((b"thunderbird\n", b"thunderbird-bin\n")):
            parser.error("expected a Thunderbird process owned by this user")
        clients["Thunderbird"] = args.thunderbird
    previous = {name: sample(p) for name, p in clients.items()}
    for name, value in previous.items():
        if not value:
            parser.error(f"cannot read the {name} process")
    writer = csv.writer(sys.stdout, lineterminator="\n")
    columns = ["app_cpu_pct", "main_cpu_pct", "tree_cpu_pct", "app_rss_mib", "app_anon_mib",
               "tree_pss_mib", "processes", "app_threads", "app_read_mib", "app_write_mib",
               "app_pss_mib", "blitz_pss_mib", "blitz_renderers"]
    header = ["seconds", *columns]
    if args.thunderbird is not None:
        header.extend("thunderbird_" + col for col in columns[:-2])
    writer.writerow(header)
    first = last = time.monotonic()
    while last - first < args.seconds:
        time.sleep(max(0, min(last + args.interval, first + args.seconds) - time.monotonic()))
        current = {name: sample(p) for name, p in clients.items()}
        now = time.monotonic()
        row = [round(now - first, 3)]
        for name, p in clients.items():
            if not current[name] or current[name][0] != previous[name][0]:
                sys.exit(f"{name} exited")
            values = metrics(p, previous[name], current[name], now - last)
            row.extend(values if name == "Thurn" else values[:-2])
        writer.writerow(row)
        sys.stdout.flush()
        previous, last = current, now


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        pass
