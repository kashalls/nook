#!/bin/bash
# Use a volume that a host offers over NVMe/TCP on this machine's port 4420, as
# another machine would: not without its key or with a wrong one, while it grows,
# and not any longer once the key is gone.
# CONFIG is applied already, and shares the volume NAME, of 64M, with HOST.
# Usage: nvme.sh CONFIG NAME HOST NOOKCTL [ARG...]
# Needs nvme-cli, the modules nvme-tcp and nvme-fabrics, and sudo.
set -euo pipefail
config=$1 volume=$2 host=$3
shift 3
nookctl=("$@")
nqn=$("${nookctl[@]}" nvme | awk -v v="$volume" '$1 == v {print $3}')
[ -n "$nqn" ]
sudo modprobe -a nvme-fabrics nvme-tcp

fail() {
    echo "$1" >&2
    "${nookctl[@]}" nvme >&2
    sudo nvme list-subsys >&2
    sudo dmesg | tail -n 30 >&2
    exit 1
}
connect() {
    sudo timeout 30 nvme connect --transport=tcp --traddr=127.0.0.1 --trsvcid=4420 --nqn="$nqn" \
        --hostnqn="$host" --hostid=5d1c8a52-6f0e-4a3b-9f35-0d6f0a7c2b11 \
        --ctrl-loss-tmo=20 --reconnect-delay=2 "$@"
}
# The disk that came of it, by the serial number that only it has.
disk() {
    local s
    for s in /sys/class/nvme-subsystem/*; do
        [ "$(cat "$s/subsysnqn" 2>/dev/null)" = "$nqn" ] || continue
        find "$s/" -maxdepth 1 -regex '.*/nvme[0-9]+n[0-9]+' -printf '/dev/%f\n'
    done
}
until_disk() {
    for _ in $(seq 30); do
        dev=$(disk)
        if [ -n "$dev" ] && [ "$(sudo blockdev --getsize64 "$dev")" = "$1" ]; then return; fi
        sleep 1
    done
    fail "no disk of $1 bytes"
}

if connect 2>/dev/null; then fail "connected before there was a key"; fi
key=$("${nookctl[@]}" nvme-key "$host")
"${nookctl[@]}" nvme | grep -E "^$volume +yes "
if connect 2>/dev/null; then fail "connected without the key"; fi
wrong=$(sudo nvme gen-dhchap-key --hmac=0 | tail -n 1)
if connect --dhchap-secret="$wrong" 2>/dev/null; then fail "connected with a wrong key"; fi

connect --dhchap-secret="$key"
until_disk $((64 << 20))
head -c 8M /dev/urandom >/tmp/nook-nvme.in
sudo dd if=/tmp/nook-nvme.in of="$dev" bs=1M oflag=direct status=none
sudo dd if="$dev" bs=1M count=8 iflag=direct status=none | cmp - /tmp/nook-nvme.in
sudo mkfs.ext4 -q "$dev"

sed -i "/name: ${volume//\//\\/},/s/size: 64M/size: 128M/" "$config"
"${nookctl[@]}" apply -f "$config"
until_disk $((128 << 20))
sudo e2fsck -fn "$dev"

# The connection ends at once, and can't come back.
"${nookctl[@]}" nvme-key --remove "$host"
"${nookctl[@]}" nvme | grep -E "^$volume +no "
for _ in $(seq 60); do
    [ -n "$(disk)" ] || break
    sleep 1
done
[ -z "$(disk)" ] || fail "the disk is still there without a key"
if connect --dhchap-secret="$key" 2>/dev/null; then fail "connected with a removed key"; fi
echo "NVMe test passed"
