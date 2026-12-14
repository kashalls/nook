#!/bin/bash
# Make the long-lived module-signing key, once, on a machine you trust. Every
# release's kernel trusts it, and every module the release ships is signed
# with it, so release builds are signed the same way each time.
#   tarn-module.pem   private key and certificate: CONFIG_MODULE_SIG_KEY's format
#   tarn-module.crt   the certificate alone
# The certificate goes into this directory and is committed: the release
# workflow refuses a key that doesn't match it. tarn-module.pem goes into the
# `release` environment's secrets and an offline backup.
# Usage: image/keys/generate-module-key.sh OUTPUT-DIR
set -euo pipefail

out=${1:?usage: generate-module-key.sh OUTPUT-DIR}
here=$(cd "$(dirname "$0")" && pwd)
if [ -e "$here/tarn-module.crt" ]; then
    echo "the module key already exists in $here" >&2
    exit 1
fi

mkdir -m 0700 "$out"
umask 077
# The kernel's own choices for a module key (certs/default_x509.genkey), with
# the SHA-512 that stagex/packages/linux/tarn.config signs with.
openssl req -new -x509 -newkey rsa:4096 -sha512 -days 36500 -nodes -utf8 \
    -subj "/CN=Tarn OS module signing" \
    -addext "basicConstraints=critical,CA:FALSE" \
    -addext "keyUsage=digitalSignature" \
    -addext "subjectKeyIdentifier=hash" \
    -addext "authorityKeyIdentifier=keyid" \
    -keyout "$out/tarn-module.key" -out "$out/tarn-module.crt" 2>/dev/null
cat "$out/tarn-module.key" "$out/tarn-module.crt" >"$out/tarn-module.pem"
rm "$out/tarn-module.key"

install -m 0644 "$out/tarn-module.crt" "$here/"
cat <<MSG
Made the module key in $out. Next:
  1. Back up $out/tarn-module.pem offline.
  2. Store it as a secret of the repository's release environment:
       gh secret set MODULE_SIGNING_KEY --env release < $out/tarn-module.pem
  3. Commit the certificate: image/keys/tarn-module.crt
  4. Delete $out.
MSG
