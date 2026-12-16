#!/bin/bash
# Open the pages of the web UI's image against a nookd with fake disks.
# Usage: web.sh IMAGE    with nookd and nookctl in target/debug. Needs docker.
set -euo pipefail
work=$(mktemp -d)
bin=$(realpath target/debug)
export NOOKCONFIG=$work/nookconfig
daemon=
done_here() {
  docker logs nook-web-test 2>&1 | tail -n 20 || true
  docker rm -f nook-web-test >/dev/null 2>&1 || true
  if [ -n "$daemon" ]; then kill "$daemon"; fi
  rm -rf "$work"
}
trap done_here EXIT

"$bin/nookctl" pki init -o "$work/pki" --san localhost
"$bin/nookctl" pki client --ca-key "$work/pki/ca-key.pem" --name web --role read -o "$work/web"
mkdir -p "$work/etc/host"
cp "$work/pki/ca.pem" "$work/etc/host/ca.crt"
cp "$work/web/web.pem" "$work/etc/host/tls.crt"
cp "$work/web/web-key.pem" "$work/etc/host/tls.key"
echo 'correct horse battery' >"$work/etc/password"
"$bin/nookd" --backend fake --state-dir "$work/state" --tls-cert "$work/pki/server.pem" \
  --tls-key "$work/pki/server-key.pem" --client-ca "$work/pki/ca.pem" &
daemon=$!
docker run -d --name nook-web-test --network host --user "$(id -u)" --read-only --cap-drop ALL \
  -e NOOK_HOST=localhost -v "$work/etc:/etc/nook-web:ro" "$1"

page() { curl -fsS --retry 10 --retry-connrefused --retry-delay 1 -u "me:correct horse battery" "http://localhost:8080$1"; }
page /healthz
grep -q "$(hostname)" <<<"$(page /)"
grep -q FAKE0000 <<<"$(page /storage)"
test "$(curl -s -o /dev/null -w '%{http_code}' http://localhost:8080/)" = 401
echo "web test passed"
