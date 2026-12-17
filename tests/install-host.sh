#!/bin/bash
# Run Nook's services on this throwaway Ubuntu machine from target/debug, with
# file-backed disks and new certificates in ./pki. It changes the system: meant
# for CI only.
# Usage: install-host.sh ADDRESS...    which the server certificate is for
# Needs zfsutils-linux, the kernel modules zfs and dm-verity, and sudo.
set -euxo pipefail
sans=()
for a in "$@"; do sans+=(--san "$a"); done
sudo install -m 0755 target/debug/nookd target/debug/nook-helper target/debug/nook-workload target/debug/nook-target /usr/local/bin/
sudo install -D -m 0644 dist/systemd/nook.sysusers.conf /usr/lib/sysusers.d/nook.conf
sudo install -D -m 0644 dist/systemd/resolved-workloads.conf /etc/systemd/resolved.conf.d/nook-workloads.conf
sudo systemctl restart systemd-resolved.service
sudo systemd-sysusers
sudo install -m 0644 dist/systemd/nook-helper.service dist/systemd/nookd.service dist/systemd/nook-nvme.service dist/systemd/nook-iscsi.service dist/systemd/nook-toolbox.service dist/systemd/nook-{fetch,pack,mount,network,workload}@.service /etc/systemd/system/
systemd-analyze verify /etc/systemd/system/nook-helper.service /etc/systemd/system/nookd.service /etc/systemd/system/nook-nvme.service /etc/systemd/system/nook-iscsi.service /etc/systemd/system/nook-toolbox.service
sudo mkdir -p /etc/systemd/system/nook-helper.service.d /var/tmp/nook-vdevs
printf '[Service]\nExecStart=\nExecStart=/usr/local/bin/nook-helper --socket /run/nook/helper.sock --socket-group nook --approval-ca /etc/nook/pki/ca.pem --zfs-search-dir /var/tmp/nook-vdevs\n' \
  | sudo tee /etc/systemd/system/nook-helper.service.d/ci.conf
target/debug/nookctl pki init -o pki "${sans[@]}"
sudo install -d -m 0700 /etc/nook/pki
sudo install -m 0600 pki/server.pem pki/server-key.pem pki/ca.pem /etc/nook/pki/
sudo systemctl daemon-reload
sudo systemctl start nookd.service
