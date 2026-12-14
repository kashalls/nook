#!/bin/sh
# Stage what the image build needs: the OpenZFS source, Tarn's binaries and
# units, and the update settings. Environment:
#   TARN_BIN_DIR         where tarnd, tarn-helper, tarn-health, tarn-console and
#                        tarn-logship are
#                        (../target/release)
#   TARN_UPDATE_URL      where sysupdate looks for new versions (GitHub releases)
#   TARN_UPDATE_KEYRING  OpenPGP public keyring that signs SHA256SUMS
#                        (default: the release key in keys/tarn-updates.asc)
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
install -D -m 0644 sysusers/nfs.conf mkosi.extra/usr/lib/sysusers.d/tarn-nfs.conf
install -D -m 0644 sysusers/tpm.conf mkosi.extra/usr/lib/sysusers.d/tarn-tpm.conf
install -D -m 0755 "$bin/tarn-health" "$bin/tarn-console" "$bin/tarn-logship" -t mkosi.extra/usr/local/bin/
install -D -m 0644 ../dist/systemd/tarn-healthy.service ../dist/systemd/tarn-logship.service \
    -t mkosi.extra/usr/lib/systemd/system/

# Updates: where to fetch them, and the key their SHA256SUMS must be signed
# with. Without a keyring, sysupdate refuses every download.
url=${TARN_UPDATE_URL:-https://github.com/kashalls/tarn/releases/latest/download}
mkdir -p mkosi.extra/usr/lib/sysupdate.d
for t in sysupdate/*.transfer; do
    sed "s|@URL@|$url|" "$t" > "mkosi.extra/usr/lib/sysupdate.d/$(basename "$t")"
done
rm -f mkosi.extra/usr/lib/systemd/import-pubring.gpg mkosi.extra/usr/lib/systemd/import-pubring.pgp
if [ -n "${TARN_UPDATE_KEYRING:-}" ]; then
    install -D -m 0644 "$TARN_UPDATE_KEYRING" mkosi.extra/usr/lib/systemd/import-pubring.gpg
elif [ -f keys/tarn-updates.asc ]; then
    gpg --dearmor <keys/tarn-updates.asc >mkosi.extra/usr/lib/systemd/import-pubring.gpg
fi
# systemd 257 (Debian) reads import-pubring.gpg, systemd 262 import-pubring.pgp.
if [ -f mkosi.extra/usr/lib/systemd/import-pubring.gpg ]; then
    cp mkosi.extra/usr/lib/systemd/import-pubring.gpg mkosi.extra/usr/lib/systemd/import-pubring.pgp
fi
