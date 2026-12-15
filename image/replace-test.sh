#!/bin/bash
# Pull a disk out of a running mirror and replace it by naming the new disk in
# the config.
# Usage: replace-test.sh BUILD-OUTPUT-DIR
set -euo pipefail
cd "$(dirname "$0")"
. ./lib.sh
image=$(image_in "$1")

# wait_health STATE: until the pool is in STATE, for at most two minutes.
wait_health() {
    for _ in $(seq 1 60); do
        c pools >"$work/pools"
        grep -q "health: $1" "$work/pools" && return 0
        sleep 2
    done
    echo "the pool never became $1:" >&2
    cat "$work/pools" >&2
    return 1
}

disk "$image"
truncate -s 2G "$work/d2.img"
vm -drive if=none,id=d2,format=raw,file="$work/d2.img" \
    -device scsi-hd,drive=d2,serial=TARN2,wwn=0x5000c50000000003
up
mirror_config
wait_health ONLINE

monitor "device_del disk1"
wait_health DEGRADED

sed -i 's/serial: TARN1/serial: TARN2/' "$work/tarn.yaml"
c plan -f "$work/tarn.yaml" | tee "$work/plan"
grep -q 'replace .* (not attached) in pool tank with .*' "$work/plan"
if c apply -f "$work/tarn.yaml"; then
    echo "a disk was replaced without approval" >&2
    exit 1
fi
hash=$(grep -o 'approve [0-9a-f]*' "$work/plan" | awk '{print $2}')
c apply -f "$work/tarn.yaml" --approve "$hash"
wait_health ONLINE

c plan -f "$work/tarn.yaml" | tee "$work/plan"
grep -q 'No changes' "$work/plan"
c disks | tee "$work/disks"
grep 'TARN2' "$work/disks" | grep -w tank >/dev/null
echo "replace test passed"
