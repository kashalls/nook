#!/bin/sh
# Stage what the image build needs: Tarn's binaries and units, and the update
# settings. Environment:
#   TARN_BIN_DIR         where tarnd, tarn-helper, tarn-health, tarn-console,
#                        tarn-logship and tarn-workload are
#                        (../target/release)
#   TARN_UPDATE_URL      where sysupdate looks for new versions (GitHub releases)
#   TARN_UPDATE_KEYRING  OpenPGP public keyring that signs SHA256SUMS
#                        (default: the release key in keys/tarn-updates.asc)
set -eu
cd "$(dirname "$0")"
bin=${TARN_BIN_DIR:-../target/release}
install -D -m 0755 "$bin/tarnd" "$bin/tarn-helper" -t extra/usr/local/bin/
install -D -m 0644 ../dist/systemd/tarnd.service ../dist/systemd/tarn-helper.service \
    -t extra/usr/lib/systemd/system/
install -D -m 0644 ../dist/systemd/tarn.sysusers.conf extra/usr/lib/sysusers.d/tarn.conf
install -D -m 0644 sysusers/nfs.conf extra/usr/lib/sysusers.d/tarn-nfs.conf
install -D -m 0644 sysusers/tpm.conf extra/usr/lib/sysusers.d/tarn-tpm.conf
install -D -m 0755 "$bin/tarn-health" "$bin/tarn-console" "$bin/tarn-logship" \
    "$bin/tarn-workload" -t extra/usr/local/bin/
install -D -m 0644 ../dist/systemd/tarn-healthy.service ../dist/systemd/tarn-logship.service \
    ../dist/systemd/tarn-fetch@.service ../dist/systemd/tarn-pack@.service \
    ../dist/systemd/tarn-mount@.service ../dist/systemd/tarn-network@.service \
    ../dist/systemd/tarn-workload@.service \
    -t extra/usr/lib/systemd/system/
install -D -m 0644 ../dist/systemd/resolved-workloads.conf \
    extra/usr/lib/systemd/resolved.conf.d/tarn-workloads.conf

# Updates: where to fetch them, and the key their SHA256SUMS must be signed
# with. Without a keyring, sysupdate refuses every download.
url=${TARN_UPDATE_URL:-https://github.com/kashalls/tarn/releases/latest/download}
mkdir -p extra/usr/lib/sysupdate.d
for t in sysupdate/*.transfer; do
    sed "s|@URL@|$url|" "$t" > "extra/usr/lib/sysupdate.d/$(basename "$t")"
done
rm -f extra/usr/lib/systemd/import-pubring.pgp
if [ -n "${TARN_UPDATE_KEYRING:-}" ]; then
    install -D -m 0644 "$TARN_UPDATE_KEYRING" extra/usr/lib/systemd/import-pubring.pgp
elif [ -f keys/tarn-updates.asc ]; then
    gpg --dearmor <keys/tarn-updates.asc >extra/usr/lib/systemd/import-pubring.pgp
fi
