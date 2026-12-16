#!/bin/bash
# Make the two long-lived release keys, once, on a machine you trust:
#   tarn-image.key / .crt     signs systemd-boot, the UKI and the verity signature
#   tarn-updates-secret.asc   OpenPGP key that signs each release's SHA256SUMS
# The public halves go into this directory and are committed: images trust the
# update key, and the release workflow refuses keys that don't match them. The
# private halves go into the `release` environment's secrets and an offline
# backup. Losing them means existing hosts can't verify any future update.
# Usage: image/keys/generate.sh OUTPUT-DIR
set -euo pipefail
out=${1:?usage: generate.sh OUTPUT-DIR}
here=$(cd "$(dirname "$0")" && pwd)
if [ -e "$here/tarn-image.crt" ] || [ -e "$here/tarn-updates.asc" ]; then
    echo "release keys already exist in $here; making new ones would orphan every installed host" >&2
    exit 1
fi
mkdir -m 0700 "$out"
umask 077

# RSA 2048 is what UEFI firmware accepts everywhere for db keys.
openssl req -new -x509 -newkey rsa:2048 -sha256 -days 3650 -nodes \
    -subj "/CN=Nook OS image signing" \
    -keyout "$out/tarn-image.key" -out "$out/tarn-image.crt" 2>/dev/null

GNUPGHOME=$(mktemp -d)
export GNUPGHOME
trap 'gpgconf --kill gpg-agent 2>/dev/null || true; rm -rf "$GNUPGHOME"' EXIT
gpg --batch --pinentry-mode loopback --passphrase '' \
    --quick-gen-key 'Nook OS updates' ed25519 sign never 2>/dev/null
gpg --armor --export >"$out/tarn-updates.asc"
gpg --armor --export-secret-keys >"$out/tarn-updates-secret.asc"

install -m 0644 "$out/tarn-image.crt" "$out/tarn-updates.asc" "$here/"
cat <<MSG
Made the release keys in $out. Next:
  1. Back up $out/tarn-image.key and $out/tarn-updates-secret.asc offline.
  2. Store them as secrets of the repository's release environment:
       gh secret set IMAGE_SIGNING_KEY --env release < $out/tarn-image.key
       gh secret set UPDATE_SIGNING_KEY --env release < $out/tarn-updates-secret.asc
  3. Commit the public halves: image/keys/tarn-image.crt and image/keys/tarn-updates.asc
  4. Delete $out.
MSG
