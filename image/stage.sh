#!/bin/sh
# Stage what the image build needs: Nook's binaries and units, and the update
# settings. Environment:
#   NOOK_BIN_DIR         where nookd, nook-helper, nook-health, nook-console,
#                        nook-logship, nook-workload and nook-target are
#                        (../target/release)
#   NOOK_UPDATE_URL      where sysupdate looks for new versions (GitHub releases)
#   NOOK_UPDATE_KEYRING  OpenPGP public keyring that signs SHA256SUMS
#                        (default: the release key in keys/tarn-updates.asc)
set -eu
cd "$(dirname "$0")"
bin=${NOOK_BIN_DIR:-../target/release}
install -D -m 0755 "$bin/nookd" "$bin/nook-helper" -t extra/usr/local/bin/
install -D -m 0644 ../dist/systemd/nookd.service ../dist/systemd/nook-helper.service \
    -t extra/usr/lib/systemd/system/
install -D -m 0644 ../dist/systemd/nook.sysusers.conf extra/usr/lib/sysusers.d/nook.conf
install -D -m 0644 sysusers/nfs.conf extra/usr/lib/sysusers.d/nook-nfs.conf
install -D -m 0644 sysusers/tpm.conf extra/usr/lib/sysusers.d/nook-tpm.conf
install -D -m 0755 "$bin/nook-health" "$bin/nook-console" "$bin/nook-logship" \
    "$bin/nook-workload" "$bin/nook-target" -t extra/usr/local/bin/
install -D -m 0644 ../dist/systemd/nook-healthy.service ../dist/systemd/nook-logship.service \
    ../dist/systemd/nook-fetch@.service ../dist/systemd/nook-pack@.service \
    ../dist/systemd/nook-mount@.service ../dist/systemd/nook-network@.service \
    ../dist/systemd/nook-workload@.service ../dist/systemd/nook-nvme.service \
    ../dist/systemd/nook-iscsi.service ../dist/systemd/nook-toolbox.service \
    -t extra/usr/lib/systemd/system/
install -D -m 0644 ../dist/systemd/resolved-workloads.conf \
    extra/usr/lib/systemd/resolved.conf.d/nook-workloads.conf

# Updates: where to fetch them, and the key their SHA256SUMS must be signed
# with. Without a keyring, sysupdate refuses every download.
url=${NOOK_UPDATE_URL:-https://github.com/kashalls/nook/releases/latest/download}
mkdir -p extra/usr/lib/sysupdate.d
for t in sysupdate/*.transfer; do
    sed "s|@URL@|$url|" "$t" > "extra/usr/lib/sysupdate.d/$(basename "$t")"
done
rm -f extra/usr/lib/systemd/import-pubring.pgp
if [ -n "${NOOK_UPDATE_KEYRING:-}" ]; then
    install -D -m 0644 "$NOOK_UPDATE_KEYRING" extra/usr/lib/systemd/import-pubring.pgp
elif [ -f keys/tarn-updates.asc ]; then
    gpg --dearmor <keys/tarn-updates.asc >extra/usr/lib/systemd/import-pubring.pgp
fi
