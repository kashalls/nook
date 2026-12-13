#!/bin/bash
# Boot the image in QEMU with two blank disks, then drive it from outside with
# tarnctl: create a mirror and a dataset, hard-reset the VM, and check the pool
# comes back. Then power off and check the boot disk's layout: a verity /usr in
# slot A, an empty slot B and a root partition, all created on first boot.
# Needs qemu-system-x86, ovmf, socat, fdisk and a built tarnctl.
set -euo pipefail
cd "$(dirname "$0")"
tarnctl=$(realpath "${TARNCTL:-../target/release/tarnctl}")
work=$(mktemp -d)
image=$work/boot.raw
cp --sparse=always "$(ls mkosi.output/tarn_*.raw | head -1)" "$image"
truncate -s 8G "$image"
trap 'kill "$(cat "$work/qemu.pid" 2>/dev/null)" 2>/dev/null || true; echo "--- console:"; tail -n 200 "$work/console.log" || true' EXIT

export TARNCONFIG=$work/tarnconfig.yaml
"$tarnctl" pki init -o "$work/pki" --san localhost >/dev/null

cred() { printf 'io.systemd.credential.binary:%s=%s' "$1" "$(base64 -w0 "$2")"; }
cp /usr/share/OVMF/OVMF_VARS_4M.fd "$work/vars.fd"
for i in 0 1; do truncate -s 2G "$work/d$i.img"; done

qemu-system-x86_64 \
    -machine q35,accel=kvm -cpu host -smp 2 -m 2048 \
    -drive if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd \
    -drive if=pflash,format=raw,file="$work/vars.fd" \
    -drive if=virtio,format=raw,file="$image" \
    -device virtio-scsi-pci,id=scsi \
    -drive if=none,id=d0,format=raw,file="$work/d0.img" \
    -device scsi-hd,drive=d0,serial=TARN0,wwn=0x5000c50000000001 \
    -drive if=none,id=d1,format=raw,file="$work/d1.img" \
    -device scsi-hd,drive=d1,serial=TARN1,wwn=0x5000c50000000002 \
    -nic user,model=virtio-net-pci,hostfwd=tcp:127.0.0.1:51000-:51000 \
    -smbios type=11,value="$(cred tarn.server.pem "$work/pki/server.pem")" \
    -smbios type=11,value="$(cred tarn.server-key.pem "$work/pki/server-key.pem")" \
    -smbios type=11,value="$(cred tarn.ca.pem "$work/pki/ca.pem")" \
    -monitor unix:"$work/monitor.sock",server,nowait \
    -serial file:"$work/console.log" -display none \
    -daemonize -pidfile "$work/qemu.pid"

up() {
    for _ in $(seq 1 90); do
        "$tarnctl" -e localhost:51000 version >/dev/null 2>&1 && return 0
        sleep 2
    done
    echo "tarnd never answered" >&2
    return 1
}
c() { "$tarnctl" -e localhost:51000 "$@"; }

up
c version
c disks
cat > "$work/tarn.yaml" <<'YAML'
version: v1alpha1
storage:
  pools:
    - { name: tank, mode: create, layout: mirror, disks: [ { serial: TARN0 }, { serial: TARN1 } ] }
  datasets:
    - { name: tank/media, properties: { recordsize: 1M, compression: zstd } }
YAML
hash=$(c plan -f "$work/tarn.yaml" | grep -o 'approve [0-9a-f]*' | awk '{print $2}')
c apply -f "$work/tarn.yaml" --approve "$hash"
c pools | tee "$work/pools"
grep -q 'health: ONLINE' "$work/pools"

echo system_reset | socat - unix-connect:"$work/monitor.sock" >/dev/null
sleep 5
up
c pools | tee "$work/pools"
grep -q 'pool:   tank' "$work/pools"
c plan -f "$work/tarn.yaml" | grep -q 'No changes'

grep -q 'Finished.*systemd-veritysetup@usr.service\|Started.*systemd-veritysetup@usr.service' "$work/console.log"
echo system_powerdown | socat - unix-connect:"$work/monitor.sock" >/dev/null
for _ in $(seq 1 60); do kill -0 "$(cat "$work/qemu.pid")" 2>/dev/null || break; sleep 1; done
sfdisk --json "$image" | jq -r '.partitiontable.partitions[] | "\(.name // "-")\t\(.type)"' | tee "$work/layout"
check() { grep -qiP "$1" "$work/layout" || { echo "missing partition: $1" >&2; exit 1; }; }
usr=8484680C-9521-48C6-9C11-B0720656F69E
usr_verity=77FF5F63-E7B6-4633-ACF4-1565B864C0E6
usr_sig=E7BB33FB-06CF-4E81-8273-E543B413E2E2
root=4F68BCE3-E8CD-4DB1-96E7-FBCAF984B709
check "^tarn_[^\t]+\t$usr"
check "^tarn_[^\t]+_verity\t$usr_verity"
check "^tarn_[^\t]+_verity_sig\t$usr_sig"
check "^_empty\t$usr"
check "^_empty\t$usr_verity"
check "^_empty\t$usr_sig"
check "^tarn_root\t$root"
echo "image test passed"
