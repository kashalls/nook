#!/bin/bash
# Adopt a pool from another system: partitioned disks, and the kinds of datasets
# that systems installed on ZFS have, with mountpoints such as / and /var/lib.
# Nook has to serve its files, and mount nothing over the host's own, neither
# on import nor when it boots again.
# Usage: adopt-test.sh BUILD-OUTPUT-DIR
# Needs ZFS on the runner.
set -euo pipefail
cd "$(dirname "$0")"
. ./lib.sh

loops=()
for i in 0 1; do
    truncate -s 2G "$work/d$i.img"
    # Swap first, then ZFS.
    printf 'label: gpt\nsize=128M, type=S\ntype=6A898CC3-1DD2-11B2-99A6-080020736631\n' |
        sfdisk -q "$work/d$i.img"
    loops+=("$(sudo losetup -P -f --show "$work/d$i.img")")
done
sudo zpool create -R "$work/elsewhere" -o ashift=12 rpool mirror "${loops[0]}p2" "${loops[1]}p2"
sudo zfs create rpool/media
echo hello | sudo tee "$work/elsewhere/rpool/media/hello.txt" >/dev/null
sudo zfs snapshot rpool/media@auto-2026-12-15_00-00
sudo zfs create -u -o mountpoint=none rpool/ROOT
sudo zfs create -u -o mountpoint=/ rpool/ROOT/pve-1
sudo zfs create -u -o mountpoint=/var/lib rpool/var-lib
head -c 32 /dev/urandom >"$work/key"
sudo zfs create -u -o encryption=on -o keyformat=raw -o keylocation="file://$work/key" rpool/secret
sudo zfs create -V 64M rpool/vm-100-disk-0
guid=$(sudo zpool get -H -o value guid rpool)
sudo zpool export rpool
sudo losetup -d "${loops[@]}"

disk "$(image_in "$1")"
vm
up
# The API can answer before the disks are found.
wait_pool "rpool  *$guid  *ONLINE"
cat >"$work/nook.yaml" <<YAML
version: v1alpha1
host:
  hostname: nook-ci
  network:
    interfaces:
      - { mac: "52:54:00:12:34:56", dns: [10.0.2.3] }
storage:
  pools:
    - { name: rpool, mode: import, guid: "$guid", disks: [ { serial: NOOK0 }, { serial: NOOK1 } ] }
  datasets:
    - { name: rpool/media, properties: { compression: zstd } }
shares:
  nfs:
    - { dataset: rpool/media, clients: [ { hosts: 10.0.2.2, access: ro, insecure: true } ] }
YAML
c apply -f "$work/nook.yaml"
c apply -f "$work/nook.yaml"

# adopted: the pool is as it was, its files are served, and nothing else is mounted.
adopted() {
    c plan -f "$work/nook.yaml" | tee "$work/plan"
    grep -q 'No changes' "$work/plan"
    for left in 'rpool/ROOT/pve-1 (it mounts at /)' 'rpool/var-lib (it mounts at /var/lib)' \
        "rpool/secret (its key isn't loaded)"; do
        grep -qF "$left" "$work/plan" || { echo "the plan doesn't say: $left" >&2; exit 1; }
    done
    c disks | tee "$work/disks"
    [ "$(grep -c 'NOOK[01].*rpool' "$work/disks")" = 2 ]
    mkdir -p "$work/nfs"
    sudo mount -t nfs4 -o port=2049,timeo=50,retrans=2,ro 127.0.0.1:/rpool/media "$work/nfs"
    grep -q hello "$work/nfs/hello.txt"
    sudo umount "$work/nfs"
}
adopted
monitor system_reset
sleep 5
up
wait_pool 'health: ONLINE'
c config get | grep -q '^# generation'
adopted
echo "adopt test passed"
