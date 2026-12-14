#!/bin/bash
# Boot an image in QEMU with two blank disks, then drive it from outside with
# tarnctl: create a mirror and a dataset, hard-reset the VM, and check the pool
# comes back. The host gets its keys from `tarnctl image prepare` and seals
# them to an emulated TPM on first boot, and shows its status on the console.
# Then power off and check the boot disk: a verity /usr in slot A, an empty
# slot B and a root partition, all created on first boot, and no plain copy of
# the server key anywhere.
# Usage: test.sh BUILD-OUTPUT-DIR
# With TARN_SCREENSHOT set, a PNG of the screen is saved there once a pool exists.
set -euo pipefail
cd "$(dirname "$0")"
. ./lib.sh

disk "$(image_in "$1")"
vm
up
c version
c disks
mirror_config
c pools | tee "$work/pools"
grep -q 'health: ONLINE' "$work/pools"
for _ in $(seq 15); do
    c events >"$work/events"
    grep -q 'pool tank imported' "$work/events" && break
    sleep 2
done
cat "$work/events"
grep -q 'config generation 1 applied by' "$work/events"
grep -q 'pool tank imported' "$work/events" || { echo "no event for the new pool" >&2; exit 1; }
c version | grep -q '^host:   tarn-ci ' || { echo "the hostname wasn't applied" >&2; exit 1; }
if [ -n "${TARN_SCREENSHOT:-}" ]; then
    # Let the console redraw with the new pool first.
    sleep 6
    monitor "screendump $TARN_SCREENSHOT -f png"
fi

monitor system_reset
sleep 5
up
c pools | tee "$work/pools"
grep -q 'pool:   tank' "$work/pools"
c plan -f "$work/tarn.yaml" | tee "$work/plan"
grep -q 'No changes' "$work/plan"
# tank was created after the first boot's scrub check, so the helper scrubs it
# when it starts again.
for _ in $(seq 1 15); do
    c pools | grep -q '^scan:   scrub' && break
    sleep 2
done
c pools | grep '^scan:   scrub' || { echo "the helper didn't scrub tank" >&2; exit 1; }

grep -q 'Kernel command line:.* consoleblank=0 .*slab_nomerge pti=on' "$work/console.log"
if grep -E 'systemd-sysctl\[[0-9]+\]: .*(Couldn.t|Failed)' "$work/console.log"; then
    echo "a sysctl didn't apply" >&2
    exit 1
fi
grep -q 'Started.*tarn-console.service' "$work/console.log"
if grep -E 'tarn-console.service: (Main process exited|Failed|Scheduled restart)' "$work/console.log"; then
    echo "the console status screen stopped" >&2
    exit 1
fi
grep -q 'Finished.*systemd-veritysetup@usr.service\|Started.*systemd-veritysetup@usr.service' "$work/console.log"
for f in tarn.ca.pem tarn.server.pem tarn.server-key.pem; do
    grep -q "sealed $f with host+tpm2" "$work/console.log" || { echo "$f was not sealed to the TPM" >&2; exit 1; }
done
poweroff
layout | tee "$work/layout"
check() { grep -qiP "$1" "$work/layout" || { echo "missing partition: $1" >&2; exit 1; }; }
check "^tarn_[^\t]+\t$usr\t"
check "^tarn_[^\t]+_verity\t$usr_verity\t"
check "^tarn_[^\t]+_verity_sig\t$usr_sig\t"
check "^_empty\t$usr\t"
check "^_empty\t$usr_verity\t"
check "^_empty\t$usr_sig\t"
check "^tarn_root\t$root\t"

# The second boot came up from the sealed credentials alone: the plain key is gone.
if grep -aqF "$(sed -n 2p "$work/pki/server-key.pem")" "$work/boot.raw"; then
    echo "the plain server key is still on the boot disk" >&2
    exit 1
fi
echo "image test passed"
