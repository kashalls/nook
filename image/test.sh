#!/bin/bash
# Boot an image in QEMU with two blank disks, then drive it from outside with
# nookctl: check the latest release on GitHub for an update, create a mirror and
# a dataset, run a container, hard-reset the VM, and check that the pool and the
# container come back. The host gets its keys from `nookctl image prepare` and
# seals them to an emulated TPM on first boot, and shows its status on the console.
# Then power off and check the boot disk: a verity /usr in slot A, an empty
# slot B and a root partition, all created on first boot, and no plain copy of
# the server key anywhere.
# Usage: test.sh BUILD-OUTPUT-DIR
# With NOOK_SCREENSHOT set, a PNG of the screen is saved there once a pool exists.
# The image must trust the release key in keys/tarn-updates.asc.
set -euo pipefail
cd "$(dirname "$0")"
. ./lib.sh

disk "$(image_in "$1")"
# Test images update from a server on the runner, over plain HTTP. Point this one
# at GitHub, as releases are, with a systemd credential.
for t in sysupdate/*.transfer; do
    printf 'f~ /etc/sysupdate.d/%s 0644 - - - %s\n' "$(basename "$t")" \
        "$(sed 's|@URL@|https://github.com/kashalls/nook/releases/latest/download|' "$t" | base64 -w 0)"
done >"$work/tmpfiles.extra"
vm -smbios "type=11,value=io.systemd.credential.binary:tmpfiles.extra=$(base64 -w 0 "$work/tmpfiles.extra")"
up
# Without seccomp, systemd ignores every unit's SystemCallFilter=.
grep -q 'systemd .* running in system mode (.*+SECCOMP' "$work/console.log"
c version
c disks
c updates
mirror_config
c pools | tee "$work/pools"
grep -q 'health: ONLINE' "$work/pools"
# networkd picked up the applied settings, not the image's fallback.
wait_for 'Configuring with /etc/systemd/network/10-nook-00.network' 60
for _ in $(seq 15); do
    c events >"$work/events"
    grep -q 'pool tank imported' "$work/events" && break
    sleep 2
done
cat "$work/events"
grep -q 'config generation 1 applied by' "$work/events"
grep -q 'pool tank imported' "$work/events" || { echo "no event for the new pool" >&2; exit 1; }
c version | grep -q '^host:   nook-ci ' || { echo "the hostname wasn't applied" >&2; exit 1; }
if [ -n "${NOOK_SCREENSHOT:-}" ]; then
    # Let the console redraw with the new pool first.
    sleep 6
    monitor "screendump $NOOK_SCREENSHOT -f png"
fi

# Ship the journal over TLS to a receiver on the runner, which the VM reaches
# as QEMU's host address, 10.0.2.2, and which wants a certificate from its CA.
c log-request >"$work/host.csr"
(
    cd "$work"
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 \
        -subj /CN=nook-test-ca -keyout ca.key -out ca.pem \
        -addext basicConstraints=critical,CA:TRUE -addext keyUsage=critical,keyCertSign 2>/dev/null
    openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj /CN=10.0.2.2 \
        -keyout syslog.key -out syslog.csr 2>/dev/null
    printf 'subjectAltName=IP:10.0.2.2\nextendedKeyUsage=serverAuth\nbasicConstraints=CA:FALSE\n' >syslog.ext
    openssl x509 -req -in syslog.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 2 \
        -extfile syslog.ext -out syslog.pem 2>/dev/null
    openssl x509 -req -in host.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 2 \
        -copy_extensions copy -out host.pem
)
python3 ./syslog-receiver.py serve "$work/syslog.pem" "$work/syslog.key" "$work/ca.pem" "$work/syslog.out" 6514 &
{
    sed -n '1,/^  hostname:/p' "$work/nook.yaml"
    printf '  logging:\n    destinations:\n      - endpoint: "tls://10.0.2.2:6514"\n        format: rfc5424\n        ca: |\n'
    sed 's/^/          /' "$work/ca.pem"
    printf '        cert: |\n'
    sed 's/^/          /' "$work/host.pem"
    sed '1,/^  hostname:/d' "$work/nook.yaml"
} >"$work/logging.yaml"
mv "$work/logging.yaml" "$work/nook.yaml"
# Shipping logs changes no data, so it applies without approval.
c apply -f "$work/nook.yaml"
for _ in $(seq 30); do
    grep -qa 'nookd' "$work/syslog.out" 2>/dev/null && break
    sleep 2
done
grep -qa 'nookd' "$work/syslog.out" || { echo "no logs reached the syslog receiver" >&2; exit 1; }
echo "syslog messages received: $(python3 ./syslog-receiver.py check "$work/syslog.out")"

# Export tank/media over NFS and mount it from the runner. QEMU's user
# networking makes the runner 10.0.2.2, from an unprivileged port.
cat >>"$work/nook.yaml" <<'YAML'
shares:
  nfs:
    - { dataset: tank/media, clients: [ { hosts: 10.0.2.2, access: rw, squash: none, insecure: true } ] }
YAML
c apply -f "$work/nook.yaml"
mkdir -p "$work/nfs"
sudo mount -t nfs4 -o port=2049,timeo=50,retrans=2 127.0.0.1:/tank/media "$work/nfs"
owner=$(stat -c '%u:%g %a' "$work/nfs")
[ "$owner" = "2000:2000 775" ] || { echo "tank/media is $owner, not 2000:2000 775" >&2; exit 1; }
echo hello | sudo tee "$work/nfs/hello.txt" >/dev/null
sudo umount "$work/nfs"
sudo mount -t nfs4 -o port=2049,ro 127.0.0.1:/tank/media "$work/nfs"
grep -q hello "$work/nfs/hello.txt" || { echo "the file written over NFS didn't come back" >&2; exit 1; }
sudo umount "$work/nfs"

# Offer a volume over NVMe/TCP and use it from the runner.
nvme=nqn.2014-08.org.nvmexpress:uuid:5d1c8a52-6f0e-4a3b-9f35-0d6f0a7c2b11
cat >>"$work/nook.yaml" <<YAML
  nvme:
    - { volume: tank/disk, hosts: [ "$nvme" ] }
YAML
sed -i 's|^  datasets:|  volumes:\n    - { name: tank/disk, size: 64M, sparse: true }\n&|' "$work/nook.yaml"
c apply -f "$work/nook.yaml"
../tests/nvme.sh "$work/nook.yaml" tank/disk "$nvme" "$nookctl" -e localhost:51000

# And another over iSCSI.
initiator=iqn.2026-12.io.github.kashalls:ci
cat >>"$work/nook.yaml" <<YAML
  iscsi:
    - { volume: tank/old, initiators: [ "$initiator" ] }
YAML
sed -i 's|^  volumes:|&\n    - { name: tank/old, size: 64M, sparse: true }|' "$work/nook.yaml"
c apply -f "$work/nook.yaml"
../tests/iscsi.sh "$work/nook.yaml" tank/old "$initiator" "$nookctl" -e localhost:51000

# Containers from registries: one as a user that owns its dataset, and one that
# answers on a port of the host's.
cat >>"$work/nook.yaml" <<'YAML'
identity:
  groups: [ { name: media, gid: 2000 } ]
  users: [ { name: media, uid: 2000, groups: [media] } ]
workloads:
  - name: pause
    image: registry.k8s.io/pause:3.10
    user: media
    bind: [ { dataset: tank/media, path: /media, access: rw } ]
  - name: web
    image: ghcr.io/traefik/whoami:v1.11
    ports: [ { host: 8081, container: 80 } ]
    capabilities: [net_bind_service]
YAML
answers() {
    for _ in $(seq 60); do
        curl -sS -m 5 http://127.0.0.1:8081 >"$work/web" 2>/dev/null && grep '^RemoteAddr: 10.0.2.2:' "$work/web" && return
        sleep 2
    done
    c workloads
    c workload logs web
    echo "the web container doesn't answer" >&2
    exit 1
}
running() {
    for _ in $(seq 60); do
        c workloads >"$work/workloads"
        grep -qE '^pause +running ' "$work/workloads" && return
        sleep 2
    done
    cat "$work/workloads"
    c workload logs pause
    echo "the workload isn't running" >&2
    exit 1
}
c apply -f "$work/nook.yaml"
running
answers
c workload logs pause | tee "$work/logs"
grep -q 'packing registry.k8s.io/pause:3.10' "$work/logs"
c workload stop pause
for _ in $(seq 30); do
    c workloads >"$work/workloads"
    grep -qE '^pause +stopped ' "$work/workloads" && break
    sleep 1
done
grep -E '^pause +stopped ' "$work/workloads"
c workload logs pause | grep 'Shutting down'

monitor system_reset
sleep 5
up
running
answers
c pools | tee "$work/pools"
grep -q 'pool:   tank' "$work/pools"
c plan -f "$work/nook.yaml" | tee "$work/plan"
grep -q 'No changes' "$work/plan"
# tank was created after the first boot's scrub check, so the helper scrubs it
# when it starts again.
for _ in $(seq 1 15); do
    c pools | grep -q '^scan:   scrub' && break
    sleep 2
done
c pools | grep '^scan:   scrub' || { echo "the helper didn't scrub tank" >&2; exit 1; }

grep -q 'Kernel command line:.* consoleblank=0 .*slab_nomerge pti=on' "$work/console.log"
if grep -E 'systemd-udevd\[[0-9]+\]: .*(Unknown|Failed to resolve) (user|group)' "$work/console.log"; then
    echo "a udev rule names a user or group the image doesn't have" >&2
    exit 1
fi
if grep -E 'systemd-sysctl\[[0-9]+\]: .*(Couldn.t|Failed)' "$work/console.log"; then
    echo "a sysctl didn't apply" >&2
    exit 1
fi
grep -q 'Started.*nook-console.service' "$work/console.log"
if grep -E 'nook-console.service: (Main process exited|Failed|Scheduled restart)' "$work/console.log"; then
    echo "the console status screen stopped" >&2
    exit 1
fi
grep -q 'Finished.*systemd-veritysetup@usr.service\|Started.*systemd-veritysetup@usr.service' "$work/console.log"
for f in nook.ca.pem nook.server.pem nook.server-key.pem; do
    grep -q "sealed $f with host+tpm2" "$work/console.log" || { echo "$f was not sealed to the TPM" >&2; exit 1; }
done
poweroff
layout | tee "$work/layout"
check() { grep -qiP "$1" "$work/layout" || { echo "missing partition: $1" >&2; exit 1; }; }
check "^nook_[^\t]+\t$usr\t"
check "^nook_[^\t]+_verity\t$usr_verity\t"
check "^nook_[^\t]+_verity_sig\t$usr_sig\t"
check "^_empty\t$usr\t"
check "^_empty\t$usr_verity\t"
check "^_empty\t$usr_sig\t"
check "^nook_root\t$root\t"

# The second boot came up from the sealed credentials alone: the plain key is gone.
if grep -aqF "$(sed -n 2p "$work/pki/server-key.pem")" "$work/boot.raw"; then
    echo "the plain server key is still on the boot disk" >&2
    exit 1
fi
echo "image test passed"
