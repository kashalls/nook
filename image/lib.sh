# Helpers shared by test.sh and update-test.sh, which source this from image/.
# Needs qemu-system-x86, ovmf, swtpm, socat, xz, fdisk, jq and a built nookctl.

nookctl=$(realpath "${NOOKCTL:-../target/release/nookctl}")
work=$(mktemp -d)
export NOOKCONFIG=$work/nookconfig.yaml
stop_all() {
    local p pid alive pids=()
    for p in qemu swtpm http; do
        pid=$(cat "$work/$p.pid" 2>/dev/null) || continue
        ! kill "$pid" 2>/dev/null || pids+=("$pid")
    done
    # A new swtpm can't take over the TPM's state while the old one still runs.
    for _ in $(seq 50); do
        alive=
        for pid in "${pids[@]}"; do ! kill -0 "$pid" 2>/dev/null || alive=1; done
        [ -n "$alive" ] || return 0
        sleep 0.2
    done
}
# On exit, show the end of the console without systemd's progress spinner, and
# keep all of it in $NOOK_LOG_DIR if that is set.
on_exit() {
    stop_all
    echo "--- console:"
    grep -av 'A start job is running' "$work/console.log" 2>/dev/null | tail -n 300 || true
    if [ -n "${NOOK_LOG_DIR:-}" ]; then
        mkdir -p "$NOOK_LOG_DIR"
        cp "$work/console.log" "$NOOK_LOG_DIR/$(basename "$0" .sh)-console.log" 2>/dev/null || true
    fi
}
trap on_exit EXIT

# The disk image in a build's output directory, not the split-out partitions.
image_in() { find "$1" -maxdepth 1 -name 'nook-os_*.raw*' ! -name '*.usr-*' ! -name '*.esp.*' | head -1; }

# disk IMAGE: a writable 8G copy of IMAGE at $work/boot.raw, with keys for a
# host reached as localhost.
disk() {
    case $1 in
        *.xz) xz -dc "$1" | cp --sparse=always /dev/stdin "$work/boot.raw" ;;
        *) cp --sparse=always "$1" "$work/boot.raw" ;;
    esac
    truncate -s 8G "$work/boot.raw"
    "$nookctl" pki init -o "$work/pki" --san localhost >/dev/null
    "$nookctl" image prepare "$work/boot.raw" --pki "$work/pki"
}

# vm [QEMU-ARG...]: boot $work/boot.raw with an emulated TPM and 2G data disks,
# which keep their contents between boots. $data_disks lists them: disk N has
# the QEMU id diskN and the serial NOOKN.
data_disks="0 1"
# Set $trusted to a firmware variable store to boot with Secure Boot on.
trusted=
vm() {
    local i disks=()
    local machine=q35,accel=kvm code=/usr/share/OVMF/OVMF_CODE_4M.fd
    local firmware=()
    if [ -n "$trusted" ]; then
        # This build keeps its variables from the OS with System Management Mode.
        machine+=,smm=on
        code=/usr/share/OVMF/OVMF_CODE_4M.secboot.fd
        firmware=(-global driver=cfi.pflash01,property=secure,value=on)
    fi
    mkdir -p "$work/tpm"
    swtpm socket --tpm2 --tpmstate dir="$work/tpm" --ctrl type=unixio,path="$work/tpm.sock" \
        --daemon --pid file="$work/swtpm.pid"
    cp "${trusted:-/usr/share/OVMF/OVMF_VARS_4M.fd}" "$work/vars.fd"
    for i in $data_disks; do
        truncate -s 2G "$work/d$i.img"
        disks+=(-drive "if=none,id=d$i,format=raw,file=$work/d$i.img"
            -device "scsi-hd,id=disk$i,drive=d$i,serial=NOOK$i,wwn=0x5000c5000000000$((i + 1))")
    done
    qemu-system-x86_64 \
        -machine "$machine" "${firmware[@]}" -cpu host -smp 2 -m 2048 \
        -drive if=pflash,format=raw,readonly=on,file="$code" \
        -drive if=pflash,format=raw,file="$work/vars.fd" \
        -drive if=virtio,format=raw,file="$work/boot.raw" \
        -device virtio-scsi-pci,id=scsi \
        "${disks[@]}" \
        -nic user,model=virtio-net-pci,hostfwd=tcp:127.0.0.1:51000-:51000,hostfwd=tcp:127.0.0.1:2049-:2049,hostfwd=tcp:127.0.0.1:4420-:4420,hostfwd=tcp:127.0.0.1:3260-:3260,hostfwd=tcp:127.0.0.1:8081-:8081 \
        -device qemu-xhci,id=usb \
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

# Stop the VM with no warning, as a power cut does.
cut_power() {
    kill -9 "$(cat "$work/qemu.pid")"
    stop_all
    sleep 2
}

c() { "$nookctl" -e localhost:51000 "$@"; }

# up: until nookd answers, for at most three minutes however long each try takes.
up() {
    local deadline=$((SECONDS + 180))
    while [ "$SECONDS" -lt "$deadline" ]; do
        c version >/dev/null 2>&1 && return 0
        sleep 2
    done
    echo "nookd never answered" >&2
    return 1
}

# wait_mode maintenance|normal: until the host answers in that mode.
wait_mode() {
    local now deadline=$((SECONDS + 180))
    while [ "$SECONDS" -lt "$deadline" ]; do
        if c version >"$work/version" 2>/dev/null; then
            now=normal
            ! grep -q '^mode:   maintenance' "$work/version" || now=maintenance
            [ "$now" != "$1" ] || return 0
        fi
        sleep 2
    done
    echo "the host never came up in $1 mode" >&2
    return 1
}

# reboot_normal: reboot a host in normal mode and wait until it answers again.
# It still answers in that mode until it goes down, so this waits for a new
# kernel first.
reboot_normal() {
    local boots
    boots=$(grep -ac 'Linux version' "$work/console.log")
    c reboot
    for _ in $(seq 180); do
        [ "$(grep -ac 'Linux version' "$work/console.log")" -le "$boots" ] || break
        sleep 1
    done
    wait_mode normal
}

# wait_pool PATTERN [SECONDS]: until `nookctl pools` shows PATTERN.
wait_pool() {
    local deadline=$((SECONDS + ${2:-120}))
    while [ "$SECONDS" -lt "$deadline" ]; do
        c pools >"$work/pools" && grep -q "$1" "$work/pools" && return 0
        sleep 2
    done
    echo "the pool never showed: $1" >&2
    cat "$work/pools" >&2
    return 1
}

# swap_disk OLD NEW: put the disk with serial NEW in OLD's place in the config
# and apply that with approval. The plan stays in $work/plan.
swap_disk() {
    sed -i "s/serial: $1/serial: $2/" "$work/nook.yaml"
    c plan -f "$work/nook.yaml" | tee "$work/plan"
    c apply -f "$work/nook.yaml" --approve "$(grep -o 'approve [0-9a-f]*' "$work/plan" | awk '{print $2}')"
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
    cat > "$work/nook.yaml" <<'YAML'
version: v1alpha1
host:
  hostname: nook-ci
  network:
    interfaces:
      - { mac: "52:54:00:12:34:56", dns: [10.0.2.3] }
storage:
  pools:
    - { name: tank, mode: create, layout: mirror, disks: [ { serial: NOOK0 }, { serial: NOOK1 } ] }
  datasets:
    - { name: tank/media, properties: { recordsize: 1M, compression: zstd }, owner: { uid: 2000, gid: 2000, mode: "0775" } }
  snapshotPolicies:
    - { name: media, datasets: [tank/media], keep: { hourly: 2 } }
YAML
    local hash
    hash=$(c plan -f "$work/nook.yaml" | grep -o 'approve [0-9a-f]*' | awk '{print $2}')
    c apply -f "$work/nook.yaml" --approve "$hash"
}
