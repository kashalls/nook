#!/bin/bash
# Log in to the Samba image over SMB:  sudo tests/samba.sh IMAGE
# The container gets what tarn-workload gives one: a read-only root, a small
# /tmp, and the three capabilities for acting as users. Needs docker, smbclient
# and openssl.
set -Eeuo pipefail
trap 'echo "FAILED at line $LINENO" >&2' ERR
image=$1
name=tarn-samba-test
work=$(mktemp -d)
port=1445
trap 'docker rm -f "$name" >/dev/null 2>&1 || true; rm -rf "$work"' EXIT

fail() {
  echo "FAILED: $*" >&2
  docker logs "$name" 2>&1 | tail -80 >&2
  exit 1
}

# password USER UID PASSWORD: a line of the file that tarn-workload writes.
password() {
  local hash
  hash=$(printf %s "$3" | iconv -t UTF-16LE | openssl dgst -provider legacy -provider default -md4 -r | cut -d' ' -f1)
  printf '%s:%s:%s:%s:[U          ]:LCT-%08X:\n' "$1" "$2" "$(printf 'X%.0s' $(seq 32))" "${hash^^}" "$(date +%s)"
}

passwords() {
  install -m 0600 /dev/stdin "$work/run/new"
  mv "$work/run/new" "$work/run/smbpasswd"
}

smb() {
  local login=$1
  shift
  timeout 30 smbclient -p "$port" -U "$login" "$@" 2>&1
}

chmod 755 "$work"
mkdir "$work"/{etc,run,media,private}
docker create --name "$name" "$image" >/dev/null
docker cp -q "$name:/etc/passwd" "$work/etc/image-passwd"
docker cp -q "$name:/etc/group" "$work/etc/image-group"
docker rm "$name" >/dev/null
{
  printf 'alice:x:3001:3100::/:/sbin/nologin\nbob:x:3002:3100::/:/sbin/nologin\n'
  cat "$work/etc/image-passwd"
} >"$work/etc/passwd"
{
  printf 'staff:x:3100:alice,bob\n'
  cat "$work/etc/image-group"
} >"$work/etc/group"
{
  password alice 3001 'correct horse'
  password bob 3002 'battery staple'
} | passwords
cat >"$work/run/shares.conf" <<'CONF'
[media]
    path = /shares/media
    read only = no
[private]
    path = /shares/private
    read only = no
[archive]
    path = /shares/media
CONF
chown 3001:3100 "$work"/{media,private}
chmod 2770 "$work/media"
chmod 700 "$work/private"

docker run -d --name "$name" --read-only --tmpfs /tmp:size=64m,mode=1777,nosuid,nodev \
  --cap-drop ALL --cap-add SETUID --cap-add SETGID --cap-add DAC_OVERRIDE --security-opt no-new-privileges \
  -v "$work/etc/passwd:/etc/passwd:ro" -v "$work/etc/group:/etc/group:ro" -v "$work/run:/run/tarn:ro" \
  -v "$work/media:/shares/media" -v "$work/private:/shares/private" \
  -p "127.0.0.1:$port:445" "$image" >/dev/null
for _ in $(seq 30); do
  if smb 'alice%correct horse' //127.0.0.1/media -c ls >/dev/null; then break; fi
  [ "$(docker inspect -f '{{.State.Running}}' "$name")" = true ] || fail "it stopped"
  sleep 1
done

echo "--- logging in"
smb 'alice%correct horse' -L //127.0.0.1 >"$work/list" || fail "$(cat "$work/list")"
for share in media private archive; do
  grep -q "^[[:space:]]*$share[[:space:]]*Disk" "$work/list" || fail "$share isn't listed"
done
if smb 'alice%wrong' //127.0.0.1/media -c ls >"$work/out"; then fail "a wrong password works"; fi
grep -q NT_STATUS_LOGON_FAILURE "$work/out" || fail "$(cat "$work/out")"
if smb 'root%' //127.0.0.1/media -c ls >"$work/out"; then fail "root can log in"; fi
if smb % //127.0.0.1/media -c ls >"$work/out"; then fail "anyone can log in"; fi
if smb % -L //127.0.0.1 >"$work/out" && grep -q media "$work/out"; then fail "anyone can list the shares"; fi
if smb 'alice%correct horse' //127.0.0.1/media -m NT1 --option='client min protocol=NT1' -c ls >"$work/out"; then
  fail "SMB1 works"
fi

echo "--- files"
head -c 20M /dev/urandom >"$work/sent"
smb 'alice%correct horse' //127.0.0.1/media -c "mkdir album; put $work/sent album/photo; get album/photo $work/received" ||
  fail "alice can't write"
cmp "$work/sent" "$work/received"
echo more >"$work/more"
smb 'bob%battery staple' //127.0.0.1/media -c "put $work/more album/bobs; get album/photo $work/received" ||
  fail "bob can't write in alice's folder"
cmp "$work/sent" "$work/received"
owners=$(stat -c '%n %u:%g %a' "$work"/media/{album,album/photo,album/bobs} | sed "s|$work/||")
[ "$owners" = "media/album 3001:3100 2770
media/album/photo 3001:3100 660
media/album/bobs 3002:3100 660" ] || fail "wrong owners: $owners"
smb 'alice%correct horse' //127.0.0.1/private -c "put $work/more diary" || fail "alice can't write in private"
if smb 'bob%battery staple' //127.0.0.1/private -c "get diary $work/received" >"$work/out"; then
  fail "bob can read alice's files"
fi
if smb 'alice%correct horse' //127.0.0.1/archive -c "put $work/more no" >"$work/out"; then
  fail "a read-only share can be written"
fi
smb 'bob%battery staple' //127.0.0.1/media -c 'rename album/bobs renamed; del renamed' || fail "bob can't rename and delete"
[ -z "$(find "$work/media" -name renamed -o -name bobs -o -name no)" ] || fail "bob's file is still there"

echo "--- a new password"
password alice 3001 'new horse' | passwords
smb 'alice%new horse' //127.0.0.1/media -c ls >/dev/null || fail "the new password doesn't work"
if smb 'alice%correct horse' //127.0.0.1/media -c ls >/dev/null; then fail "the old password still works"; fi
if smb 'bob%battery staple' //127.0.0.1/media -c ls >/dev/null; then fail "bob can log in without a password set"; fi

if docker logs "$name" 2>&1 | grep 'vfs_ChDir_shareroot.* uid=3001,'; then fail "it can't close a share"; fi

echo "--- stopping"
docker logs "$name" 2>&1 | tail -40
docker stop -t 10 "$name" >/dev/null
[ "$(docker inspect -f '{{.State.ExitCode}}' "$name")" != 137 ] || fail "it had to be killed"
echo "samba test passed"
