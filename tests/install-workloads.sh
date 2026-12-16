#!/bin/bash
# Install what tests/workloads.sh needs on a throwaway Ubuntu machine, after
# `cargo build -p nook-workload`. It changes the system: meant for CI only.
set -euxo pipefail
cd "$(dirname "$0")/.."
apt-get update
apt-get install -y busybox-static crun cryptsetup-bin erofs-utils iproute2 nftables systemd-cryptsetup zfsutils-linux
modprobe zfs
modprobe dm-verity
systemctl --version
crun --version

install -m 0755 target/debug/nook-workload /usr/local/bin/
install -m 0644 dist/systemd/nook-{fetch,pack,mount,network,workload}@.service /etc/systemd/system/
install -D -m 0644 dist/systemd/nook.sysusers.conf /usr/lib/sysusers.d/nook.conf
install -D -m 0644 dist/systemd/resolved-workloads.conf /etc/systemd/resolved.conf.d/nook-workloads.conf
systemctl restart systemd-resolved.service
systemd-sysusers
# Ubuntu's own limit on who may use user namespaces; Nook's kernel has none.
sysctl kernel.apparmor_restrict_unprivileged_userns=0

# Keep Docker's firewall out of the way.
iptables -S FORWARD
iptables -P FORWARD ACCEPT
