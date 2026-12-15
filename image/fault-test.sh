#!/bin/bash
# Write files over NFS while a disk drops out, the power fails during the
# resilver onto its replacement, and the power fails again. Every file the host
# confirmed as written has to be intact, read from the replacement alone.
#
# Killing QEMU loses what the host hadn't written yet, but not what a real
# disk's own cache would lose.
# Usage: fault-test.sh BUILD-OUTPUT-DIR
set -euo pipefail
cd "$(dirname "$0")"
. ./lib.sh
image=$(image_in "$1")

mkdir "$work/nfs"
touch "$work/written"

mount_nfs() {
    sudo mount -t nfs4 -o port=2049,soft,timeo=100,retrans=2 127.0.0.1:/tank/media "$work/nfs"
}

# write_files PREFIX: write 1M files until one fails, noting each in
# $work/written once the host has confirmed it is on disk.
write_files() {
    local i=0 sum
    while :; do
        i=$((i + 1))
        head -c 1M /dev/urandom >"$work/block"
        sum=$(sha256sum <"$work/block" | cut -d' ' -f1)
        sudo dd if="$work/block" of="$work/nfs/$1-$i" bs=1M conv=fsync status=none || return 0
        echo "$sum  $1-$i" >>"$work/written"
        sleep 0.05
    done
}

# wait_written COUNT: until COUNT more files are written.
wait_written() {
    local target=$(($(wc -l <"$work/written") + $1)) deadline=$((SECONDS + 180))
    while [ "$(wc -l <"$work/written")" -lt "$target" ]; do
        [ "$SECONDS" -lt "$deadline" ] || { echo "writing stalled" >&2; return 1; }
        sleep 0.5
    done
}

# Cut the power under the writer, then stop it and unmount. With the host gone,
# anything that looks at the mount can block, so nothing here waits for it.
cut_power_mid_write() {
    kill -0 "$writer" || { echo "the writer stopped before the power cut" >&2; return 1; }
    cut_power
    while kill -0 "$writer" 2>/dev/null; do
        sudo pkill -KILL -f "of=$work/nfs/" || true
        sleep 0.5
    done
    wait "$writer"
    for _ in $(seq 1 10); do
        sudo timeout -k 5 15 umount -f "$work/nfs" || true
        grep -q " $work/nfs " /proc/mounts || return 0
        sleep 2
    done
    sudo umount -l "$work/nfs"
}

check_files() {
    mount_nfs
    (cd "$work/nfs" && sudo sha256sum --quiet -c "$work/written")
    echo "$(wc -l <"$work/written") files intact: $1"
}

disk "$image"
data_disks="0 1 2"
vm
up
mirror_config
cat >>"$work/tarn.yaml" <<'YAML'
shares:
  nfs:
    - { dataset: tank/media, clients: [ { hosts: 10.0.2.2, access: rw, squash: none, insecure: true } ] }
YAML
c apply -f "$work/tarn.yaml"
mount_nfs
write_files first &
writer=$!
wait_written 120

echo "--- a disk drops out"
monitor "device_del disk1"
wait_pool 'health: DEGRADED'
wait_written 10

echo "--- the power fails during the resilver"
# 4M/s, so the resilver is still running when the power goes.
monitor "block_set_io_throttle disk2 4194304 0 0 0 0 0"
swap_disk TARN1 TARN2
wait_pool 'scan:   resilver in progress' 60
wait_written 3
wait_pool 'scan:   resilver in progress' 1
cut_power_mid_write

data_disks="0 2"
vm
up
echo "--- the power is back"
wait_pool 'health: ONLINE' 300
# The helper scrubs after a resilver, so either can be the last scan.
grep -qE 'scan:   (resilvered|scrub) ' "$work/pools"
c plan -f "$work/tarn.yaml" | tee "$work/plan"
grep -q 'No changes' "$work/plan"
check_files "after the resilver"

echo "--- the power fails while writing"
write_files second &
writer=$!
wait_written 60
cut_power_mid_write

vm
up
echo "--- the power is back again"
# If no scrub has followed the resilver yet, the helper starts one now.
wait_pool 'scan:   scrub repaired 0B .* with 0 errors' 300
grep -q 'health: ONLINE' "$work/pools"
grep -q 'errors: No known data errors' "$work/pools"

echo "--- only the replacement is left"
# Nothing has been read since the boot, so the files can't come from memory.
monitor "device_del disk0"
wait_pool 'health: DEGRADED'
check_files "on the replacement alone"
sudo umount "$work/nfs"
echo "fault test passed"
