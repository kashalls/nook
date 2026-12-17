#!/bin/bash
# Use a volume that a host offers over iSCSI on this machine's port 3260, as
# another machine would: not without its secret or with a wrong one, while it
# grows, and not any longer once the secret is gone.
# CONFIG is applied already, and shares the volume NAME, of 64M, with INITIATOR.
# Usage: iscsi.sh CONFIG NAME INITIATOR NOOKCTL [ARG...]
# Needs open-iscsi, the module iscsi_tcp, and sudo. With NO_DISCARD set, it
# doesn't check that the disk can free space.
set -euo pipefail
config=$1 volume=$2 initiator=$3
shift 3
nookctl=("$@")
portal=127.0.0.1:3260
iqn=$("${nookctl[@]}" iscsi | awk -v v="$volume" '$1 == v {print $3}')
[ -n "$iqn" ]
sudo modprobe iscsi_tcp

fail() {
    echo "$1" >&2
    "${nookctl[@]}" iscsi >&2
    sudo iscsiadm -m session -P 1 >&2 || true
    lsblk -D >&2
    grep -s . /sys/class/scsi_disk/*/{provisioning_mode,thin_provisioning,max_write_same_blocks} >&2 || true
    sudo journalctl -n 20 --no-pager -u iscsid >&2
    sudo dmesg | tail -n 30 >&2
    exit 1
}
am() {
    echo "InitiatorName=$1" | sudo tee /etc/iscsi/initiatorname.iscsi >/dev/null
    sudo systemctl restart iscsid.service
}
node() { sudo timeout 60 iscsiadm -m node -T "$iqn" -p "$portal" "$@"; }
# login [SECRET], with the one hash that every initiator has.
login() {
    node -o delete >/dev/null 2>&1 || true
    node -o new >/dev/null
    local setting
    for setting in node.session.initial_login_retry_max=1 'node.conn[0].timeo.login_timeout=10' \
        node.session.timeo.replacement_timeout=5 \
        ${1:+node.session.auth.authmethod=CHAP "node.session.auth.username=$initiator"} \
        ${1:+"node.session.auth.password=$1" node.session.auth.chap_algs=MD5}; do
        node -o update -n "${setting%%=*}" -v "${setting#*=}"
    done
    node --login
}
# The disk that came of it.
disk() {
    local s
    for s in /sys/class/iscsi_session/session*; do
        [ "$(cat "$s/targetname" 2>/dev/null)" = "$iqn" ] || continue
        find "$s/device/" -maxdepth 4 -path '*/block/sd*' -printf '/dev/%f\n'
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
discover() { sudo timeout 60 iscsiadm -m discovery -t sendtargets -p "$portal" -o nonpersistent 2>&1 || true; }

am "$initiator"
if login; then fail "connected before there was a secret"; fi
secret=$("${nookctl[@]}" iscsi-secret "$initiator")
"${nookctl[@]}" iscsi | grep -E "^$volume +yes "
if login; then fail "connected without the secret"; fi
if login wrong-wrong-1234; then fail "connected with a wrong secret"; fi
discover | grep -F "$iqn" || fail "the share isn't shown"
am "$initiator-2"
if discover | grep -F "$iqn"; then fail "the share is shown to others"; fi
if login "$secret"; then fail "connected as another machine"; fi

am "$initiator"
login "$secret"
until_disk $((64 << 20))
in=$(mktemp)
head -c 8M /dev/urandom >"$in"
sudo dd if="$in" of="$dev" bs=1M conv=fsync status=none
sudo blockdev --flushbufs "$dev"
sudo dd if="$dev" bs=1M count=8 status=none | cmp - "$in"
if [ -z "${NO_DISCARD:-}" ]; then
    sudo blkdiscard "$dev" || fail "what is deleted doesn't free its space"
fi
sudo mkfs.ext4 -q "$dev"

sed -i "/name: ${volume//\//\\/},/s/size: 64M/size: 128M/" "$config"
"${nookctl[@]}" apply -f "$config"
node -R >/dev/null
until_disk $((128 << 20))
sudo e2fsck -fn "$dev"

# The session ends at once, and can't come back.
"${nookctl[@]}" iscsi-secret --remove "$initiator"
"${nookctl[@]}" iscsi | grep -E "^$volume +no "
sudo timeout 60 blockdev --flushbufs "$dev" || true
if sudo timeout 60 dd if="$dev" of=/dev/null bs=1M skip=40 count=8 status=none; then
    fail "the disk still works without a secret"
fi
node --logout || true
if login "$secret"; then fail "connected with a removed secret"; fi
node -o delete || true
echo "iSCSI test passed"
