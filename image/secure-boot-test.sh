#!/bin/bash
# Boot an image in QEMU with Secure Boot on: not at all in firmware that trusts
# another key, and in full in firmware that trusts only the image's, ZFS and the
# keys that the host sealed to the TPM before included, also in maintenance mode
# and after a reboot.
# Usage: secure-boot-test.sh BUILD-OUTPUT-DIR IMAGE-CERT
# Also needs openssl and virt-fw-vars.
set -euo pipefail
cert=$(realpath "$2")
cd "$(dirname "$0")"
. ./lib.sh

# trust CERT: firmware variables that trust only CERT, not even Microsoft.
trust() {
    virt-fw-vars --input /usr/share/OVMF/OVMF_VARS_4M.fd --output "$work/trusted.fd" \
        --enroll-cert "$1" --add-db a0baa8a3-041d-48a8-bc87-c36d121b5e3d "$1" \
        --no-microsoft --secure-boot
    trusted=$work/trusted.fd
}

disk "$(image_in "$1")"

openssl req -new -x509 -newkey rsa:2048 -sha256 -days 2 -nodes -subj "/CN=not Nook" \
    -keyout "$work/other.key" -out "$work/other.crt" 2>/dev/null
trust "$work/other.crt"
vm
wait_for 'failed to load.*\(Access Denied\|Security Violation\)' 120
if grep -aq 'Linux version' "$work/console.log"; then
    echo "firmware that doesn't trust the image started it" >&2
    exit 1
fi
cut_power

# The keys are sealed with Secure Boot off, and have to open with it on.
trusted=
vm
up
grep -a 'Secure boot disabled' "$work/console.log"
poweroff

trust "$cert"
vm
up
grep -a 'Secure boot enabled' "$work/console.log"
mirror_config
wait_pool 'health: ONLINE'
c reboot --maintenance
wait_mode maintenance
c reboot
wait_mode normal
wait_pool 'health: ONLINE'
poweroff
echo "Secure Boot test passed"
