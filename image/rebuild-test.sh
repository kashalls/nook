#!/bin/bash
# Lose the boot disk and rebuild the host: build a pool, share it over NFS and
# keep the config, then cut the power and install a fresh image with new keys
# and a new TPM beside the same data disks. The saved config has to bring back
# the same pool, settings, share and files.
# Usage: rebuild-test.sh BUILD-OUTPUT-DIR
set -euo pipefail
cd "$(dirname "$0")"
. ./lib.sh
image=$(image_in "$1")

nfs() {
    mkdir -p "$work/nfs"
    sudo mount -t nfs4 -o port=2049,timeo=50,retrans=2 127.0.0.1:/tank/media "$work/nfs"
}
guid() { c pools | grep -oP '^pool:   tank \(guid \K[0-9]+'; }

disk "$image"
vm
up
mirror_config
cat >>"$work/tarn.yaml" <<'YAML'
shares:
  nfs:
    - { dataset: tank/media, clients: [ { hosts: 10.0.2.2, access: rw, squash: none, insecure: true } ] }
YAML
c apply -f "$work/tarn.yaml"
nfs
echo hello | sudo tee "$work/nfs/hello.txt" >/dev/null
sudo sync -f "$work/nfs/hello.txt"
sudo umount "$work/nfs"
c config get >"$work/saved.yaml"
before=$(guid)
[ -n "$before" ]

# No clean shutdown, so the pool is never exported.
kill -9 "$(cat "$work/qemu.pid")"
stop_all
sleep 2
rm -rf "$work/boot.raw" "$work/pki" "$work/tpm" "$work/tarnconfig.yaml"

disk "$image"
vm
up
# The config says to create the pool. Tarn must refuse, and say what to change.
c plan -f "$work/saved.yaml" 2>&1 | tee "$work/plan" || true
grep -q "set mode: import and guid: \"$before\"" "$work/plan"
sed -i "s/^\( *\)mode: create$/\1mode: import\n\1guid: \"$before\"/" "$work/saved.yaml"
grep -q "guid: \"$before\"" "$work/saved.yaml"
c apply -f "$work/saved.yaml"

c plan -f "$work/saved.yaml" | tee "$work/plan"
grep -q 'No changes' "$work/plan"
[ "$(guid)" = "$before" ]
c pools >"$work/pools"
grep -q 'health: ONLINE' "$work/pools"
c version >"$work/version"
grep -q '^host:   tarn-ci ' "$work/version"
nfs
grep -q hello "$work/nfs/hello.txt"
owner=$(stat -c '%u:%g %a' "$work/nfs")
[ "$owner" = "2000:2000 775" ] || { echo "tank/media is $owner, not 2000:2000 775" >&2; exit 1; }
sudo umount "$work/nfs"
echo "rebuild test passed"
