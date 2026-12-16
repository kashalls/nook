#!/bin/bash
# Put images signed by the real cosign in a registry of our own, for
# tests/workloads.sh. It changes the system: meant for CI only.
# usage: sign-images.sh DIR, which gets the keys and `env`
set -euxo pipefail
dir=$(realpath "$1")
cd "$dir"
export COSIGN_PASSWORD=""

# Not called localhost, which tools may talk to without TLS.
registry=registry.test:5000
echo "127.0.0.1 registry.test" >>/etc/hosts
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 \
  -subj "/CN=Test CA" -keyout ca-key.pem -out ca.pem
openssl req -x509 -CA ca.pem -CAkey ca-key.pem -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 \
  -subj "/CN=registry.test" -addext "subjectAltName=DNS:registry.test" \
  -addext "basicConstraints=critical,CA:FALSE" -keyout tls-key.pem -out tls.pem
cp ca.pem /usr/local/share/ca-certificates/tarn-test.crt
update-ca-certificates
docker run -d --name registry -p 127.0.0.1:5000:5000 -v "$dir:/tls:ro" \
  -e REGISTRY_HTTP_TLS_CERTIFICATE=/tls/tls.pem -e REGISTRY_HTTP_TLS_KEY=/tls/tls-key.pem registry:3.1.4
for _ in $(seq 30); do
  if curl -fsS "https://$registry/v2/"; then break; fi
  sleep 1
done

cosign version
cosign generate-key-pair --output-key-prefix ours
cosign generate-key-pair --output-key-prefix theirs
# Without any service there is no public log to write to.
cosign signing-config create --out no-services.json

copy() {
  # Not `cosign copy`: the tags it adds are those that it looks for signatures under.
  docker buildx imagetools create --tag "$registry/pause:$1" "registry.k8s.io/pause:$1" >&2
  curl -fsSI -H "Accept: application/vnd.oci.image.index.v1+json" \
    -H "Accept: application/vnd.docker.distribution.manifest.list.v2+json" \
    "https://$registry/v2/pause/manifests/$1" | tr -d '\r' | awk 'tolower($1) == "docker-content-digest:" { print $2 }'
}
bundle=$(copy 3.10)
old=$(copy 3.9)
for key in theirs ours; do
  cosign sign --yes --key $key.key --signing-config no-services.json "$registry/pause@$bundle"
  cosign sign --yes --key $key.key --new-bundle-format=false --use-signing-config=false --tlog-upload=false \
    "$registry/pause@$old"
done
theirs=$(copy 3.8)
cosign sign --yes --key theirs.key --signing-config no-services.json "$registry/pause@$theirs"
cat >env <<EOF
SIGNED_IMAGE=$registry/pause:any
SIGNED_BUNDLE=$bundle
SIGNED_OLD=$old
SIGNED_THEIRS=$theirs
SIGNED_KEY=$dir/ours.pub
EOF
