#!/bin/bash
# Lay out builds as a server offers them for update, signed with gpg's default key.
# Usage: offer.sh DIR BUILD-OUTPUT-DIR...
set -euo pipefail
to=$1
shift
mkdir -p "$to"
for build in "$@"; do
    find "$build" -maxdepth 1 \( -name 'nook-os_*.usr-*' -o -name 'nook-os_*.efi*' -o -name 'nook-os_*.zfs-features' \) -exec ln -t "$to" {} +
done
cd "$to"
sha256sum -- nook-os_* >SHA256SUMS
gpg --batch --detach-sign -o SHA256SUMS.gpg SHA256SUMS
ls -l
