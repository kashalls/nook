#!/bin/bash
# Boot an image in QEMU straight into the initrd's emergency mode, with the
# option that makes systemd offer a root shell without a password, and check
# that it reboots without offering one.
# Usage: emergency-test.sh BUILD-OUTPUT-DIR
set -euo pipefail
cd "$(dirname "$0")"
. ./lib.sh

disk "$(image_in "$1")"
# systemd-stub takes this only with Secure Boot off.
vm -smbios "type=11,value=io.systemd.stub.kernel-cmdline-extra=rd.systemd.unit=emergency.target SYSTEMD_SULOGIN_FORCE=1"
wait_for 'Kernel command line:.* rd.systemd.unit=emergency.target SYSTEMD_SULOGIN_FORCE=1' 60
wait_for 'reboot: Restarting system' 240
if grep -aE 'You are in emergency mode|Press Enter for maintenance|Give root password' "$work/console.log"; then
    echo "emergency mode offered a shell" >&2
    exit 1
fi
echo "emergency test passed"
