#!/bin/sh
# Stage what the image build needs: the OpenZFS source and Tarn's binaries and units.
set -eu
cd "$(dirname "$0")"
zfs_version=2.4.5
zfs_sha256=d67b9492c4457e0825fe9265e5a5fd4d7563b0d0a75ca91e5bcf9674f1d3dfec

mkdir -p sources
if ! echo "$zfs_sha256  sources/zfs.tar.gz" | sha256sum -c --status 2>/dev/null; then
    curl -fsSL -o sources/zfs.tar.gz \
        "https://github.com/openzfs/zfs/releases/download/zfs-$zfs_version/zfs-$zfs_version.tar.gz"
    echo "$zfs_sha256  sources/zfs.tar.gz" | sha256sum -c
fi

bin=${TARN_BIN_DIR:-../target/release}
install -D -m 0755 "$bin/tarnd" "$bin/tarn-helper" -t mkosi.extra/usr/local/bin/
install -D -m 0644 ../dist/systemd/tarnd.service ../dist/systemd/tarn-helper.service \
    -t mkosi.extra/usr/lib/systemd/system/
install -D -m 0644 ../dist/systemd/tarn.sysusers.conf mkosi.extra/usr/lib/sysusers.d/tarn.conf
