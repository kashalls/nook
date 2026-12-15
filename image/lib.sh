# Helpers shared by test.sh and update-test.sh, which source this from image/.
# Needs qemu-system-x86, ovmf, swtpm, socat, xz, fdisk, jq and a built tarnctl.

tarnctl=$(realpath "${TARNCTL:-../target/release/tarnctl}")
work=$(mktemp -d)
export TARNCONFIG=$work/tarnconfig.yaml
stop_all() {
    for p in qemu swtpm http; do
        kill "$(cat "$work/$p.pid" 2>/dev/null)" 2>/dev/null || true
    done
}
# On exit, show the end of the console without systemd's progress spinner, and
# keep all of it in $TARN_LOG_DIR if that is set.
on_exit() {
    stop_all
    echo "--- console:"
    grep -av 'A start job is running' "$work/console.log" 2>/dev/null | tail -n 300 || true
    if [ -n "${TARN_LOG_DIR:-}" ]; then
        mkdir -p "$TARN_LOG_DIR"
        cp "$work/console.log" "$TARN_LOG_DIR/$(basename "$0" .sh)-console.log" 2>/dev/null || true
    fi
}
trap on_exit EXIT

# The disk image in a build's output directory, not the split-out partitions.
image_in() { find "$1" -maxdepth 1 -name 'tarn-os_*.raw*' ! -name '*.usr-*' ! -name '*.esp.*' | head -1; }

# disk IMAGE: a writable 8G copy of IMAGE at $work/boot.raw, with keys for a
# host reached as localhost.
disk() {
    case $1 in
        *.xz) xz -dc "$1" | cp --sparse=always /dev/stdin "$work/boot.raw" ;;
        *) cp --sparse=always "$1" "$work/boot.raw" ;;
    esac
    truncate -s 8G "$work/boot.raw"
    "$tarnctl" pki init -o "$work/pki" --san localhost >/dev/null
    "$tarnctl" image prepare "$work/boot.raw" --pki "$work/pki"
}

# vm [QEMU-ARG...]: boot $work/boot.raw with an emulated TPM and two blank 2G data disks.
vm() {
    mkdir -p "$work/tpm"
    swtpm socket --tpm2 --tpmstate dir="$work/tpm" --ctrl type=unixio,path="$work/tpm.sock" \
        --daemon --pid file="$work/swtpm.pid"
    cp /usr/share/OVMF/OVMF_VARS_4M.fd "$work/vars.fd"
    for i in 0 1; do truncate -s 2G "$work/d$i.img"; done
    qemu-system-x86_64 \
        -machine q35,accel=kvm -cpu host -smp 2 -m 2048 \
        -drive if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd \
        -drive if=pflash,format=raw,file="$work/vars.fd" \
        -drive if=virtio,format=raw,file="$work/boot.raw" \
        -device virtio-scsi-pci,id=scsi \
        -drive if=none,id=d0,format=raw,file="$work/d0.img" \
        -device scsi-hd,drive=d0,serial=TARN0,wwn=0x5000c50000000001 \
        -drive if=none,id=d1,format=raw,file="$work/d1.img" \
        -device scsi-hd,id=disk1,drive=d1,serial=TARN1,wwn=0x5000c50000000002 \
        -nic user,model=virtio-net-pci,hostfwd=tcp:127.0.0.1:51000-:51000,hostfwd=tcp:127.0.0.1:2049-:2049 \
        -chardev socket,id=tpm,path="$work/tpm.sock" \
        -tpmdev emulator,id=tpm0,chardev=tpm -device tpm-tis,tpmdev=tpm0 \
        -monitor unix:"$work/monitor.sock",server,nowait \
        -serial file:"$work/console.log" -display none \
        -daemonize -pidfile "$work/qemu.pid" "$@"
}

monitor() { echo "$1" | socat - unix-connect:"$work/monitor.sock" >/dev/null; }

poweroff() {
    monitor system_powerdown
    for _ in $(seq 1 60); do kill -0 "$(cat "$work/qemu.pid")" 2>/dev/null || return 0; sleep 1; done
    echo "the VM didn't power off" >&2
    return 1
}

c() { "$tarnctl" -e localhost:51000 "$@"; }

# up: until tarnd answers, for at most three minutes however long each try takes.
up() {
    local deadline=$((SECONDS + 180))
    while [ "$SECONDS" -lt "$deadline" ]; do
        c version >/dev/null 2>&1 && return 0
        sleep 2
    done
    echo "tarnd never answered" >&2
    return 1
}

# wait_for PATTERN [SECONDS]: until the console shows PATTERN.
wait_for() {
    for _ in $(seq 1 "${2:-300}"); do
        grep -q "$1" "$work/console.log" && return 0
        sleep 1
    done
    echo "the console never showed: $1" >&2
    return 1
}

# The partition table of $work/boot.raw: name, type and start sector per line.
layout() {
    sfdisk --json "$work/boot.raw" |
        jq -r '.partitiontable.partitions[] | "\(.name // "-")\t\(.type)\t\(.start)"'
}

usr=8484680C-9521-48C6-9C11-B0720656F69E
usr_verity=77FF5F63-E7B6-4633-ACF4-1565B864C0E6
usr_sig=E7BB33FB-06CF-4E81-8273-E543B413E2E2
root=4F68BCE3-E8CD-4DB1-96E7-FBCAF984B709
esp=C12A7328-F81F-11D2-BA4B-00A0C93EC93B

mirror_config() {
    cat > "$work/tarn.yaml" <<'YAML'
version: v1alpha1
host:
  hostname: tarn-ci
  network:
    interfaces:
      - { mac: "52:54:00:12:34:56", dns: [10.0.2.3] }
storage:
  pools:
    - { name: tank, mode: create, layout: mirror, disks: [ { serial: TARN0 }, { serial: TARN1 } ] }
  datasets:
    - { name: tank/media, properties: { recordsize: 1M, compression: zstd }, owner: { uid: 2000, gid: 2000, mode: "0775" } }
  snapshotPolicies:
    - { name: media, datasets: [tank/media], keep: { hourly: 2 } }
YAML
    local hash
    hash=$(c plan -f "$work/tarn.yaml" | grep -o 'approve [0-9a-f]*' | awk '{print $2}')
    c apply -f "$work/tarn.yaml" --approve "$hash"
}
