#!/bin/bash
# Pull a disk out of a running mirror and replace it by naming the new disk in
# the config.
# Usage: replace-test.sh BUILD-OUTPUT-DIR
set -euo pipefail
cd "$(dirname "$0")"
. ./lib.sh
image=$(image_in "$1")

disk "$image"
data_disks="0 1 2"
vm
up
mirror_config
wait_pool 'health: ONLINE'

monitor "device_del disk1"
wait_pool 'health: DEGRADED'

sed 's/serial: NOOK1/serial: NOOK2/' "$work/nook.yaml" >"$work/swapped.yaml"
if c apply -f "$work/swapped.yaml"; then
    echo "a disk was replaced without approval" >&2
    exit 1
fi
swap_disk NOOK1 NOOK2
grep -q 'replace .* (not attached) in pool tank with .*' "$work/plan"
wait_pool 'health: ONLINE'

c plan -f "$work/nook.yaml" | tee "$work/plan"
grep -q 'No changes' "$work/plan"
c disks | tee "$work/disks"
grep 'NOOK2' "$work/disks" | grep -w tank >/dev/null
echo "replace test passed"
