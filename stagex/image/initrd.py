"""Build the initrd tree from the image's root: only what finds, verifies and
mounts /usr and creates the root partition, plus every library those programs
link or that systemd loads with dlopen.

Usage: initrd.py ROOT DEST
"""

import fnmatch
import json
import os
import re
import shutil
import struct
import subprocess
import sys

ROOT, DEST = sys.argv[1], sys.argv[2]

# Programs by name, found in whichever bin directory their package uses. Each
# must exist, so a renamed program fails the build rather than the boot.
NAMES = [
    "systemctl", "journalctl", "udevadm", "systemd-tmpfiles", "systemd-repart",
    "systemd-escape", "systemd-ask-password", "systemd-tty-ask-password-agent",
    "systemd-creds", "kmod", "modprobe", "busybox", "sh", "mount", "umount",
    "sulogin", "fsck", "mke2fs", "mkfs.ext4", "e2fsck", "fsck.ext4", "dmsetup",
]
BIN_DIRS = ["usr/bin", "usr/sbin", "bin", "sbin"]

# Globs relative to the root; each must match something.
GLOBS = [
    "usr/lib/systemd/systemd",
    "usr/lib/systemd/systemd-*",
    "usr/lib/systemd/system-generators/systemd-*",
    "usr/lib/systemd/libsystemd-*.so",
    "usr/lib/udev/*",
    # tpm2-tss loads its device driver itself, not through systemd.
    "usr/lib/libtss2-tcti-device.so*",
]

# Parts of the image the initrd never runs: networking, updates, the boot
# loader (already in the UKI and the ESP), the user manager, Tarn, ZFS and NFS
# with their udev rules, and the hardware database.
SKIP = [
    "usr/lib/systemd/boot",
    "usr/lib/systemd/network",
    "usr/lib/systemd/user*",
    "usr/lib/systemd/systemd-networkd*",
    "usr/lib/systemd/systemd-network-generator",
    "usr/lib/systemd/systemd-resolved",
    "usr/lib/systemd/systemd-timesyncd",
    "usr/lib/systemd/systemd-sysupdate*",
    "usr/lib/systemd/systemd-import*",
    "usr/lib/systemd/systemd-pull",
    "usr/lib/systemd/systemd-export",
    "usr/lib/systemd/systemd-bless-boot",
    "usr/lib/systemd/systemd-boot-*",
    "usr/lib/systemd/system/*tarn*",
    "usr/lib/systemd/system/*zfs*",
    "usr/lib/udev/rules.d/90-zfs.rules",
    "usr/lib/udev/rules.d/*-nfs.rules",
    "usr/lib/udev/hwdb*",
]

# Unit files, rules and settings, whole.
TREES = [
    "etc",
    "usr/lib/systemd/system",
    "usr/lib/systemd/system.conf.d",
    "usr/lib/udev/rules.d",
    "usr/lib/modprobe.d",
    "usr/lib/sysctl.d",
    "usr/lib/sysusers.d",
    "usr/lib/tmpfiles.d",
    "usr/lib/repart.d",
    "usr/lib/os-release",
    "usr/share/factory",
]

# Libraries systemd can dlopen that only programs left out here use: curl for
# importd and sysupdate, gcrypt for gpg.
SKIP_DLOPEN = ["libcurl.so*", "libgcrypt.so*"]
SHT_NOTE = 7
DLOPEN_NOTE = 0x407C0C0A

LOADER = "/lib/ld-musl-x86_64.so.1"
LISTED = re.compile(r"^\s*(?:\S+\s+=>\s+)?(/\S+)\s+\(0x[0-9a-f]+\)\s*$")

elves = []


def skipped(rel):
    return any(fnmatch.fnmatch(rel, p) for p in SKIP)


def add(rel):
    """Copy ROOT/rel to DEST/rel, recreating every symlink on the way and
    following it, so the copy resolves the same way inside the initrd."""
    parts = rel.strip("/").split("/")
    for i in range(len(parts)):
        cur = "/".join(parts[: i + 1])
        src, dst = os.path.join(ROOT, cur), os.path.join(DEST, cur)
        if os.path.islink(src):
            if not os.path.lexists(dst):
                os.makedirs(os.path.dirname(dst), exist_ok=True)
                os.symlink(os.readlink(src), dst)
            target = os.readlink(src)
            if not target.startswith("/"):
                target = os.path.join("/" + os.path.dirname(cur), target)
            rest = "/".join(parts[i + 1 :])
            add(os.path.normpath(os.path.join(target, rest)).lstrip("/"))
            return
        if os.path.isdir(src):
            if not os.path.isdir(dst):
                os.makedirs(dst)
                shutil.copystat(src, dst)
        elif i == len(parts) - 1 and not os.path.exists(dst):
            # A link that dangles in the image, like the factory /etc's
            # relative os-release, dangles in the initrd too.
            if not os.path.lexists(src):
                return
            shutil.copy2(src, dst)
            with open(src, "rb") as f:
                if f.read(4) == b"\x7fELF":
                    elves.append(cur)


def add_tree(rel):
    src = os.path.join(ROOT, rel)
    if not os.path.lexists(src):
        return
    if not os.path.isdir(src) or os.path.islink(src):
        add(rel)
        return
    for d, dirs, files in os.walk(src):
        dirs[:] = [x for x in dirs if not skipped(os.path.relpath(os.path.join(d, x), ROOT))]
        for name in dirs + files:
            p = os.path.relpath(os.path.join(d, name), ROOT)
            if not skipped(p):
                add(p)


def matches(pattern):
    d, base = os.path.split(pattern)
    try:
        names = os.listdir(os.path.join(ROOT, d))
    except FileNotFoundError:
        return []
    return sorted(os.path.join(d, n) for n in names if fnmatch.fnmatch(n, base))


def needed(rel):
    """Libraries rel links, as root-relative paths, from the musl loader."""
    out = subprocess.run(
        [LOADER, "--list", os.path.join(ROOT, rel)],
        capture_output=True, text=True,
        env={"LD_LIBRARY_PATH": "/usr/lib/systemd"},
    )
    # A library can rely on symbols its programs bring; finalize.sh checks those.
    fatal = "Error loading shared library" if ".so" in rel else "Error"
    libs = []
    for line in (out.stdout + out.stderr).splitlines():
        if fatal in line:
            sys.exit(f"{rel}: {line.strip()}")
        m = LISTED.match(line)
        if m:
            libs.append(m.group(1).lstrip("/"))
    return libs


def dlopened(rel):
    """Sonames systemd's .note.dlopen says rel may load. The notes are read
    here because systemd-analyze needs elfutils, which this systemd lacks."""
    with open(os.path.join(ROOT, rel), "rb") as f:
        elf = f.read()
    if elf[:4] != b"\x7fELF" or elf[4] != 2 or elf[5] != 1:
        sys.exit(f"{rel} is not a 64-bit little-endian ELF")
    shoff, = struct.unpack_from("<Q", elf, 0x28)
    shentsize, shnum = struct.unpack_from("<HH", elf, 0x3A)
    sonames = []
    for i in range(shnum):
        sh_type, = struct.unpack_from("<I", elf, shoff + i * shentsize + 4)
        if sh_type != SHT_NOTE:
            continue
        off, size = struct.unpack_from("<QQ", elf, shoff + i * shentsize + 0x18)
        pos, end = off, off + size
        while pos + 12 <= end:
            namesz, descsz, ntype = struct.unpack_from("<III", elf, pos)
            name = pos + 12
            desc = name + (namesz + 3) // 4 * 4
            pos = desc + (descsz + 3) // 4 * 4
            if ntype == DLOPEN_NOTE and elf[name:name + namesz] == b"FDO\0":
                for entry in json.loads(elf[desc:desc + descsz].rstrip(b"\0")):
                    sonames += entry["soname"]
    return sonames


def find_lib(soname):
    for d in ("usr/lib", "usr/lib/systemd", "lib"):
        if os.path.lexists(os.path.join(ROOT, d, soname)):
            return os.path.join(d, soname)
    return None


def udev_programs():
    """Programs the udev rules run, as root-relative paths."""
    progs = set()
    rules = os.path.join(DEST, "usr/lib/udev/rules.d")
    for name in sorted(os.listdir(rules)):
        with open(os.path.join(rules, name), errors="replace") as f:
            for line in f:
                if line.lstrip().startswith("#"):
                    continue
                for cmd in re.findall(r'(?:PROGRAM|IMPORT\{program\}|RUN\{program\}|RUN)\+?="([^"]*)"', line):
                    prog = cmd.split()[0] if cmd.split() else ""
                    if prog and not prog.startswith("/"):
                        prog = "/usr/lib/udev/" + prog
                    if prog.startswith("/"):
                        progs.add(prog.lstrip("/"))
    return progs


os.makedirs(DEST, exist_ok=True)
for name in sorted(os.listdir(ROOT)):
    if os.path.islink(os.path.join(ROOT, name)):
        add(name)
for name in ("dev", "proc", "sys", "run", "tmp", "var", "root", "sysroot", "sysusr"):
    os.makedirs(os.path.join(DEST, name), exist_ok=True)

for name in NAMES:
    found = [os.path.join(d, name) for d in BIN_DIRS if os.path.lexists(os.path.join(ROOT, d, name))]
    if not found:
        sys.exit(f"no {name} in the image")
    add(found[0])
for pattern in GLOBS:
    found = [p for p in matches(pattern) if not skipped(p)]
    if not found:
        sys.exit(f"nothing matches {pattern}")
    for p in found:
        add(p)
# busybox's applets are links to it.
for d in BIN_DIRS:
    full = os.path.join(ROOT, d)
    if os.path.isdir(full) and not os.path.islink(full):
        for n in os.listdir(full):
            p = os.path.join(full, n)
            if os.path.islink(p) and os.path.basename(os.readlink(p)) == "busybox":
                add(os.path.join(d, n))
for t in TREES:
    add_tree(t)

done = set()
while elves:
    rel = elves.pop()
    if rel in done:
        continue
    done.add(rel)
    for lib in needed(rel):
        add(lib)
    for soname in dlopened(rel):
        if any(fnmatch.fnmatch(soname, p) for p in SKIP_DLOPEN):
            continue
        lib = find_lib(soname)
        if lib:
            add(lib)

# A rule whose program was left out fails quietly at boot, as busybox's blkid
# did, so a program the image has must be here too.
dropped = sorted(p for p in udev_programs()
                 if os.path.lexists(os.path.join(ROOT, p)) and not os.path.lexists(os.path.join(DEST, p)))
if dropped:
    sys.exit("udev rules run programs the initrd lacks: " + ", ".join(dropped))
