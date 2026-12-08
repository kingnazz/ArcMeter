#!/usr/bin/env python3
"""Counts syscalls per benchmark phase from an `strace -f` log. Phases are delimited
by the harness's marker stats of /__arcmeter_bench__/{begin,end}-<phase>."""
import collections
import re
import sys

MARKER = re.compile(r'"/__arcmeter_bench__/(begin|end)-([^"]+)"')
CALL = re.compile(r"^(?:\d+\s+)?(?:<\.\.\. )?(\w+)")
INTERESTING = ("statx", "newfstatat", "stat", "lstat", "openat", "read", "pread64",
               "getdents64", "write", "pwrite64", "fsync", "fdatasync")

phase, order, counts = None, [], collections.defaultdict(collections.Counter)
with open(sys.argv[1], errors="replace") as handle:
    for line in handle:
        marker = MARKER.search(line)
        if marker:
            kind, name = marker.groups()
            phase = name if kind == "begin" else None
            if kind == "begin":
                order.append(name)
            continue
        if phase is None or "resumed>" in line:
            continue
        call = CALL.match(line)
        if call and call.group(1) in INTERESTING:
            counts[phase][call.group(1)] += 1
for name in order:
    row = counts[name]
    stats = sum(row[key] for key in ("statx", "newfstatat", "stat", "lstat"))
    print(f"SYSCALLS phase={name} stat={stats} openat={row['openat']} read={row['read'] + row['pread64']} "
          f"getdents64={row['getdents64']} write={row['write'] + row['pwrite64']} fsync={row['fsync'] + row['fdatasync']}")
