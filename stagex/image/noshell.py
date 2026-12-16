#!/usr/bin/env python3
"""Take BusyBox and every script out of the image's root, and check that
nothing left in it runs one.

Usage: noshell.py ROOT
"""
import fnmatch
import os
import re
import sys

ROOT = sys.argv[1]
BIN_DIRS = ["usr/bin", "usr/sbin"]
UNIT_DIR = "usr/lib/systemd/system"
RULE_DIR = "usr/lib/udev/rules.d"

# Units and udev rules that only run a shell or a script, none of which Nook
# uses. Each must match something.
DROP = [
    f"{UNIT_DIR}/debug-shell.service",
    f"{UNIT_DIR}/breakpoint-*.service",
    f"{UNIT_DIR}/zfs-scrub@.service",
    f"{UNIT_DIR}/zfs-scrub-*@.timer",
    f"{UNIT_DIR}/zfs-trim@.service",
    f"{UNIT_DIR}/zfs-trim-*@.timer",
    f"{UNIT_DIR}/zfs-volume-wait.service",
    f"{UNIT_DIR}/zfs-volumes.target",
    # Runs /bin/true, so that restarting it by hand restarts the NFS daemons.
    f"{UNIT_DIR}/nfs-utils.service",
    # Disk aliases from vdev_id.conf.
    f"{RULE_DIR}/69-vdev.rules",
]

# What Nook's binaries, sysupdate and libzfs run, which no unit names.
NEEDED = [
    "bootctl", "crun", "exportfs", "gpg", "ip", "journalctl", "mke2fs",
    "mkfs.erofs", "modprobe", "mount", "nft", "smartctl", "systemctl",
    "systemd-analyze", "systemd-creds", "systemd-run", "umount", "zfs", "zpool",
]


def path(rel):
    return os.path.join(ROOT, rel)


def target(rel):
    """Where a symlink points, relative to the root."""
    to = os.readlink(path(rel))
    return os.path.normpath(to.lstrip("/") if to.startswith("/")
                            else os.path.join(os.path.dirname(rel), to))


def is_script(rel):
    with open(path(rel), "rb") as f:
        return f.read(2) == b"#!"


def files(top):
    for d, _, names in os.walk(path(top)):
        for n in sorted(names):
            yield os.path.relpath(os.path.join(d, n), ROOT)


removed = []


def remove(rel):
    os.remove(path(rel))
    removed.append(rel)


for pattern in DROP:
    d, base = os.path.split(pattern)
    found = fnmatch.filter(os.listdir(path(d)), base)
    if not found:
        sys.exit(f"nothing matches {pattern}")
    for n in found:
        os.remove(path(os.path.join(d, n)))

for rel in list(files("usr")):
    if not os.path.islink(path(rel)) and os.path.isfile(path(rel)):
        if os.path.basename(rel) == "busybox" or is_script(rel):
            remove(rel)

# BusyBox's applets, and other names for the scripts.
before = -1
while before != len(removed):
    before = len(removed)
    gone = {os.path.basename(r) for r in removed}
    for d in BIN_DIRS:
        for n in sorted(os.listdir(path(d))):
            rel = os.path.join(d, n)
            if os.path.islink(path(rel)) and not os.path.lexists(path(target(rel))) \
                    and os.path.basename(target(rel)) in gone:
                remove(rel)

print(f"removed {len(removed)} scripts and BusyBox applets")


def exists(program):
    """Whether a unit or rule can run `program`, a bare name or a full path."""
    name = os.path.basename(program)
    if "/" not in program or re.match(r"^/(usr/)?s?bin/", program):
        return any(os.path.lexists(path(os.path.join(d, name))) for d in BIN_DIRS)
    return os.path.lexists(path(program.lstrip("/")))


# Distributions' units name programs no Nook image has, so only a program
# removed here is an error.
names = {os.path.basename(r) for r in removed}
errors = []


def check(where, program):
    if os.path.basename(program) in names and not exists(program):
        errors.append(f"{where} runs {program}")


for rel in files(UNIT_DIR):
    if not os.path.isfile(path(rel)):
        continue
    with open(path(rel), errors="replace") as f:
        for m in re.finditer(r"^Exec\w+=[-@:+!|]*(\S+)", f.read(), re.M):
            check(rel, m.group(1).strip("\"'"))
for rel in files(RULE_DIR):
    with open(path(rel), errors="replace") as f:
        for line in f:
            if line.lstrip().startswith("#"):
                continue
            for m in re.finditer(r'(?:PROGRAM|IMPORT\{program\}|RUN\{program\}|RUN)\+?=+"([^"\s]+)', line):
                prog = m.group(1)
                check(rel, prog if prog.startswith("/") else "/usr/lib/udev/" + prog)
# modprobe runs these lines with a shell.
for rel in files("usr/lib/modprobe.d"):
    with open(path(rel), errors="replace") as f:
        if re.search(r"^\s*(install|remove)\s", f.read(), re.M):
            errors.append(f"{rel} has commands for a shell")
for name in NEEDED:
    if not exists(name):
        errors.append(f"no {name}")
for name in ("sh", "ash", "bash", "busybox"):
    if exists(name):
        errors.append(f"{name} is still here")
if errors:
    sys.exit("\n".join(errors))
