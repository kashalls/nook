#!/bin/bash
# Run workloads with nook-workload and its systemd units, on a ZFS pool made of
# a file. Needs root, systemd, ZFS, crun, busybox-static, erofs-utils,
# cryptsetup-bin, iproute2, nftables, jq, setpriv, and the units, users and binary
# installed as on a host. With SAMBA_IMAGE, what `docker save` wrote of the Samba
# image, unpacked, it runs only that, and needs smbclient and openssl.
set -Eeuo pipefail
trap 'echo "FAILED at line $LINENO" >&2' ERR

base=$((1 << 30)) # the host's ID for the container's root
work=/var/tmp/nook-workloads-test
etc=/etc/nook/workloads
host_ns=$(readlink /proc/self/ns/user)

fail() {
  echo "FAILED: $*" >&2
  exit 1
}

cleanup() {
  systemctl stop 'nook-workload@*.service' 'nook-mount@*.service' 'nook-network@*.service' 2>/dev/null || true
  if [ -n "${listener:-}" ]; then kill "$listener" 2>/dev/null || true; fi
  ip netns delete nooktest-lan 2>/dev/null || true
  rm -rf "$etc" /etc/nook/passwords.json /etc/systemd/system/nook-fetch@.service.d /var/lib/nook-fetch /var/lib/nook-images
  systemctl daemon-reload
  zpool destroy nookwl 2>/dev/null || true
  rm -rf "$work"
  rm -f /dev/ttyACM99 /dev/serial/by-id/usb-nook-{test,other}
}
trap cleanup EXIT
cleanup
mkdir -p "$work" "$etc"
# The host's own /etc/nook may be closed to other users.
chmod 755 /etc/nook "$etc"

digest() { sha256sum "$1" | cut -d' ' -f1; }

# The files every test image has. The caller adds more and then calls `image`.
make_tree() {
  local tree=$1
  mkdir -p "$tree"/{bin,etc}
  cp "$(command -v busybox)" "$tree/bin/busybox"
  for a in sh cat id ls stat touch chown sleep nc grep head wc mknod; do ln -s busybox "$tree/bin/$a"; done
  echo 'app:x:1000:1000::/:' >"$tree/etc/passwd"
  echo "for uid 1000" >"$tree/etc/app"
  echo "for root" >"$tree/etc/root"
  chmod 600 "$tree"/etc/{app,root}
  chown 1000:1000 "$tree/etc/app"
}

# image NAME USER SCRIPT: put an image made of NAME's tree where `fetch` would
# have, and print its digest.
image() {
  local name=$1 user=$2 script=$3 dir=/var/lib/nook-fetch/$1 layer config manifest
  mkdir -p "$dir"
  tar -C "$work/$name.tree" -cf "$dir/layer" .
  layer=$(digest "$dir/layer")
  # A container's first process only heeds the signal to stop if it handles it.
  jq -n --arg user "$user" --arg script "trap 'exit 0' TERM; $script" --arg layer "sha256:$layer" '{
    architecture: "amd64", os: "linux", rootfs: { type: "layers", diff_ids: [$layer] },
    config: { User: $user, Cmd: ["sh", "-euc", $script], Env: ["PATH=/bin", "FROM=image"] }
  }' >"$dir/config"
  config=$(digest "$dir/config")
  jq -n --arg layer "sha256:$layer" --argjson layer_size "$(stat -c %s "$dir/layer")" \
    --arg config "sha256:$config" --argjson config_size "$(stat -c %s "$dir/config")" '{
    schemaVersion: 2, mediaType: "application/vnd.oci.image.manifest.v1+json",
    config: { mediaType: "application/vnd.oci.image.config.v1+json", digest: $config, size: $config_size },
    layers: [{ mediaType: "application/vnd.oci.image.layer.v1.tar", digest: $layer, size: $layer_size }]
  }' >"$dir/manifest"
  manifest=$(digest "$dir/manifest")
  mv "$dir/layer" "$dir/$layer"
  mv "$dir/config" "$dir/$config"
  mv "$dir/manifest" "$dir/$manifest"
  chown -R nook-fetch: "$dir"
  echo "sha256:$manifest"
}

# deploy NAME IMAGE DIGEST WORKLOAD [N]: what an apply will write, with the Nth
# range of IDs.
deploy() {
  jq -n --arg name "$1" --arg image "$2" --arg digest "$3" --argjson more "$4" \
    --argjson base "$((base + ${5:-0} * 65536))" '{
    workload: ({ name: $name, image: $image } + $more), digest: $digest, idBase: $base,
    owner: { uid: 3000, gid: 3000, groups: [3000, 3100] }
  }' >"$etc/$1.json"
  chmod 600 "$etc/$1.json"
  jq '{ image: .workload.image, digest, mounts: ([.workload.bind[]?.path]
    + if .workload.capabilities // [] | index("smb_passwords") then ["/run/nook"] else [] end) }
    + (.workload | if .signedBy then { signedBy } else {} end)' "$etc/$1.json" >"$etc/$1.image.json"
}

logs() { journalctl --no-pager -o short-precise -u "nook-*@$1.service"; }

wait_for() {
  local what=$1 name=$2
  for _ in $(seq 60); do
    if [ -e "$what" ]; then return; fi
    sleep 1
  done
  logs "$name"
  fail "$what never appeared"
}

# No process of the unit may have any ID outside the container's range.
check_processes() {
  local cgroup pid name ns ids id seen=0 first=$((base + ${2:-0} * 65536))
  cgroup=/sys/fs/cgroup$(systemctl show -P ControlGroup "nook-workload@$1.service")
  for pid in $(cat "$cgroup/cgroup.procs"); do
    # The container's short-lived commands can be gone by now.
    { name=$(cat "/proc/$pid/comm") && ns=$(readlink "/proc/$pid/ns/user") &&
      ids=$(awk '/^(Uid|Gid|Groups):/ { $1 = ""; print }' "/proc/$pid/status"); } 2>/dev/null || continue
    echo "$name: IDs" $ids
    for id in $ids; do
      ((id >= first && id < first + 65536)) || fail "$name has ID $id on the host"
    done
    [ "$ns" != "$host_ns" ] || fail "$name is in the host's user namespace"
    seen=$((seen + 1))
  done
  ((seen >= 2)) || fail "found $seen processes, not crun and the container"
}

# Stopped workloads leave nothing mounted.
stop() {
  systemctl stop "nook-workload@$1.service"
  for _ in $(seq 20); do
    if [ ! -e "/run/nook-workloads/$1" ] && ! systemctl is-active -q "nook-mount@$1.service"; then break; fi
    sleep 0.5
  done
  [ ! -e "/run/nook-workloads/$1" ] || { logs "$1"; fail "$1 left its folder behind"; }
  [ ! -e "/dev/mapper/nook-$1" ] || { logs "$1"; fail "$1 left its device behind"; }
  [ ! -e "/run/netns/nook-$1" ] || { logs "$1"; fail "$1 left its network behind"; }
}

truncate -s 512M "$work/vdev"
zpool create -m "$work/pool" nookwl "$work/vdev"
zfs create nookwl/rw
zfs create nookwl/rw/child
zfs create nookwl/ro
chown 3000:3000 "$work"/pool/{rw,ro}
chmod 750 "$work"/pool/{rw,ro}
echo mine >"$work/pool/ro/mine"
echo shared >"$work/pool/ro/shared"
echo other >"$work/pool/ro/other"
chown 3000:3000 "$work/pool/ro/mine"
chown 5000:3100 "$work/pool/ro/shared"
chown 5000:5000 "$work/pool/ro/other"
chmod 640 "$work"/pool/ro/*
echo secret >"$work/pool/rw/child/secret"

# These images are already where `fetch` would put them.
mkdir -p /etc/systemd/system/nook-fetch@.service.d
printf '[Service]\nExecStart=\nExecStart=/usr/bin/true\n' >/etc/systemd/system/nook-fetch@.service.d/local.conf
systemctl daemon-reload
systemd-analyze verify /etc/systemd/system/nook-{fetch,pack,mount,network,workload}@.service

# For workloads that act as several users.
cat >"$work/accounts.json" <<'JSON'
{ "accounts": [
  { "name": "alice", "uid": 3001, "groups": [ { "name": "staff", "gid": 3100 }, { "name": "team", "gid": 3200 } ] },
  { "name": "bob", "uid": 3002, "groups": [ { "name": "staff", "gid": 3100 } ] }
] }
JSON

# A machine on the host's LAN.
ip netns add nooktest-lan
ip link add nooktest0 type veth peer name eth0 netns nooktest-lan
ip address add 10.99.0.1/24 dev nooktest0
ip link set nooktest0 up
ip -n nooktest-lan address add 10.99.0.2/24 dev eth0
ip -n nooktest-lan link set eth0 up
ip -n nooktest-lan route add 198.18.0.0/15 via 10.99.0.1
ip address add fd00:99::1/64 dev nooktest0 nodad
ip -n nooktest-lan address add fd00:99::2/64 dev eth0 nodad
ip -n nooktest-lan route add fd4e:6f6f:6b77::/64 via fd00:99::1

if [ -n "${SAMBA_IMAGE:-}" ]; then
  echo "--- an SMB server"
  mkdir -p /var/lib/nook-fetch/samba
  cp "$SAMBA_IMAGE"/blobs/sha256/* /var/lib/nook-fetch/samba/
  chown -R nook-fetch: /var/lib/nook-fetch/samba
  zfs create nookwl/smb
  zfs create nookwl/private
  zfs create nookwl/archive
  echo old >"$work/pool/archive/old"
  chown 3001:3100 "$work"/pool/{smb,private,archive}
  chmod 2770 "$work/pool/smb"
  chmod 700 "$work/pool/private"
  nt_hash() { printf %s "$1" | iconv -t UTF-16LE | openssl dgst -provider legacy -provider default -md4 -r | cut -d' ' -f1; }
  smb_passwords() {
    jq -n --arg alice "$(nt_hash "$1")" --arg bob "$(nt_hash "$2")" \
      '{ alice: { ntHash: $alice, setAt: 1700000000 }, bob: { ntHash: $bob, setAt: 1700000000 } }' >"$work/passwords"
    install -m 600 "$work/passwords" /etc/nook/passwords.json
  }
  smb() { ip netns exec nooktest-lan timeout 10 smbclient -U "$1" "//10.99.0.1/$2" -c "$3" 2>&1; }
  smb_passwords 'alices password' 'bobs password'
  deploy samba ghcr.io/test/samba:1 "$(jq -r '.manifests[0].digest' "$SAMBA_IMAGE/index.json")" '{
    "users": ["alice", "bob"], "capabilities": ["net_bind_service", "smb_passwords"],
    "bind": [
      { "dataset": "nookwl/smb", "path": "/shares/team", "access": "rw" },
      { "dataset": "nookwl/private", "path": "/shares/private", "access": "rw" },
      { "dataset": "nookwl/archive", "path": "/shares/archive" }
    ],
    "shares": [
      { "name": "Team files", "path": "/shares/team" },
      { "name": "Private", "path": "/shares/private" },
      { "name": "Archive", "path": "/shares/archive" }
    ],
    "ports": [ { "host": 445, "container": 445 } ]
  }' 8
  jq -s '.[0] + .[1] | del(.owner)' "$etc/samba.json" "$work/accounts.json" >"$work/samba.json"
  cp "$work/samba.json" "$etc/samba.json"
  systemctl start nook-workload@samba.service || { logs samba; fail "it did not start"; }
  for _ in $(seq 30); do
    if smb 'alice%alices password' 'Team files' ls >/dev/null; then break; fi
    sleep 1
  done
  head -c 5M /dev/urandom >"$work/sent"
  smb 'alice%alices password' 'Team files' "mkdir album; put $work/sent album/photo" ||
    { logs samba; fail "alice can't write"; }
  smb 'bob%bobs password' 'Team files' "get album/photo $work/received; put $work/sent album/bobs" ||
    { logs samba; fail "bob can't write in alice's folder"; }
  cmp "$work/sent" "$work/received"
  owners=$(stat -c '%u:%g %a' "$work"/pool/smb/{album,album/photo,album/bobs} | tr '\n' ' ')
  [ "$owners" = "3001:3100 2770 3001:3100 660 3002:3100 660 " ] || fail "the files have the wrong owners: $owners"
  smb 'alice%alices password' Private "put $work/sent diary" || { logs samba; fail "alice can't write in Private"; }
  if smb 'bob%bobs password' Private "get diary $work/received"; then fail "bob can read alice's files"; fi
  smb 'alice%alices password' Archive "get old $work/received" || { logs samba; fail "alice can't read in Archive"; }
  if smb 'alice%alices password' Archive "put $work/sent no"; then fail "a read-only share can be written"; fi
  if smb 'alice%wrong' 'Team files' ls; then fail "a wrong password works"; fi
  check_processes samba 8
  smb_passwords 'a new password' 'bobs password'
  systemctl reload nook-mount@samba.service
  smb 'alice%a new password' 'Team files' ls || { logs samba; fail "the new password doesn't work"; }
  if smb 'alice%alices password' 'Team files' ls; then fail "the old password still works"; fi
  logs samba | tail -30
  stop samba
  echo "Samba passed"
  exit
fi

echo "--- an ordinary workload"
make_tree "$work/app.tree"
d=$(image app app '
  [ "$(id -u):$(id -g)" = 1000:1000 ]
  [ "$FROM $TZ" = "image UTC" ]
  [ "$(cat /etc/app)" = "for uid 1000" ]
  if cat /etc/root; then exit 1; fi
  if touch /etc/new; then exit 1; fi
  [ "$(stat -c %u:%g /data /etc/root)" = "1000:1000
0:0" ]
  echo written >/data/file
  if touch /media/file; then exit 1; fi
  [ "$(cat /media/mine /media/shared)" = "mine
shared" ]
  if cat /media/other; then exit 1; fi
  [ -z "$(ls -A /data/child)" ]
  echo x >/dev/null
  echo scratch >/tmp/file
  case $(cat /proc/self/status) in *"CapBnd:	0000000000000000"*"Seccomp:	2"*) ;; *) exit 1 ;; esac
  trap "touch /data/stopped; exit 0" TERM
  touch /data/ready
  while :; do sleep 1; done
')
deploy app ghcr.io/test/app:1 "$d" '{
  "user": "media", "env": { "TZ": "UTC" },
  "bind": [ { "dataset": "nookwl/rw", "path": "/data", "access": "rw" }, { "dataset": "nookwl/ro", "path": "/media" } ]
}'
systemctl start nook-workload@app.service || { logs app; fail "it did not start"; }
wait_for "$work/pool/rw/ready" app
check_processes app
[ "$(stat -c %u:%g "$work/pool/rw/file")" = 3000:3000 ] || fail "its file has the wrong owner"
[ -z "$(ls -A /var/lib/nook-fetch/app)" ] || fail "the download is still there"
stop app
[ -e "$work/pool/rw/stopped" ] || { logs app; fail "it was killed instead of stopped"; }
[ "$(cat "$work/pool/ro/mine" "$work/pool/rw/child/secret")" = "mine
secret" ] || fail "stopping it lost files"

echo "--- starting again uses the packed image"
rm "$work"/pool/rw/{ready,stopped}
systemctl start nook-workload@app.service
wait_for "$work/pool/rw/ready" app
[ "$(logs app | grep -c 'packing ghcr.io/test/app:1')" = 1 ] || fail "it was packed again"
stop app

echo "--- a command of the config's"
cp -p "$etc/app.json" "$work/app.json"
deploy app ghcr.io/test/app:1 "$d" '{
  "user": "media", "command": ["sh", "-c"], "args": ["trap exit TERM; echo $0 >/data/command; while :; do sleep 1; done", "two words"],
  "bind": [ { "dataset": "nookwl/rw", "path": "/data", "access": "rw" }, { "dataset": "nookwl/ro", "path": "/media" } ]
}'
systemctl start nook-workload@app.service
wait_for "$work/pool/rw/command" app
sleep 1
[ "$(cat "$work/pool/rw/command")" = "two words" ] || fail "it ran something else"
stop app
mv "$work/app.json" "$etc/app.json"

echo "--- a device"
# Reads as full of zeros and can't be written, like /dev/full.
mknod /dev/ttyACM99 c 1 7
mkdir -p /dev/serial/by-id
ln -s ../../ttyACM99 /dev/serial/by-id/usb-nook-test
ln -s ../../full /dev/serial/by-id/usb-nook-other
make_tree "$work/device.tree"
d=$(image device app '
  [ "$(stat -c "%a %u:%g %t:%T" /dev/ttyUSB0)" = "600 1000:1000 1:7" ]
  [ "$(head -c 4 /dev/ttyUSB0 | wc -c)" = 4 ]
  if (echo x >/dev/ttyUSB0) 2>/data/why; then exit 1; fi
  grep "No space left" /data/why
  if mknod /tmp/node c 1 3; then exit 1; fi
  touch /data/device
  while :; do sleep 1; done
')
device() {
  deploy device ghcr.io/test/device:1 "$d" '{
    "user": "media", "bind": [ { "dataset": "nookwl/rw", "path": "/data", "access": "rw" } ],
    "devices": [ { "device": "/dev/serial/by-id/'"$1"'", "path": "/dev/ttyUSB0" } ]
  }'
}
device usb-nook-test
systemctl start nook-workload@device.service || { logs device; fail "it did not start"; }
wait_for "$work/pool/rw/device" device
[ "$(stat -c '%a %u' /dev/ttyACM99)" != "600 $((base + 1000))" ] || fail "the host's own node changed"
stop device
for other in usb-nook-other usb-nook-gone; do
  device "$other"
  systemctl start --no-block nook-workload@device.service
  for _ in $(seq 30); do
    if grep -q "$other is /dev/full\|$other isn't attached" <<<"$(logs device)"; then break; fi
    sleep 1
  done
  grep "$other is /dev/full\|$other isn't attached" <<<"$(logs device)" || { logs device; fail "it was given $other"; }
  stop device
done

echo "--- a dataset that isn't mounted"
zfs unmount nookwl/ro
rm "$work/pool/rw/ready"
systemctl start --no-block nook-workload@app.service
for _ in $(seq 30); do
  if grep -q "dataset nookwl/ro isn't mounted" <<<"$(logs app)"; then break; fi
  sleep 1
done
grep -q "dataset nookwl/ro isn't mounted" <<<"$(logs app)" || { logs app; fail "it didn't say why"; }
[ ! -e "$work/pool/rw/ready" ] || fail "it ran without its dataset"
zfs mount nookwl/ro
wait_for "$work/pool/rw/ready" app
stop app

echo "--- an image whose folder for a dataset is a link to the host"
mkdir -m 777 "$work/victim"
make_tree "$work/linked.tree"
ln -s "$work/victim" "$work/linked.tree/data"
d=$(image linked 0 'echo owned >/data/owned')
deploy linked ghcr.io/test/linked:1 "$d" '{ "user": "media", "bind": [ { "dataset": "nookwl/rw", "path": "/data", "access": "rw" } ] }'
if systemctl start nook-workload@linked.service; then logs linked; fail "it started"; fi
logs linked | grep 'nook-workload\[' || true
stop linked

echo "--- an image from a packer that someone took over"
make_tree "$work/hostile.tree"
for m in data dev proc sys tmp; do ln -s "../../../../../../../../$work/victim" "$work/hostile.tree/$m"; done
deploy hostile ghcr.io/test/hostile:1 "sha256:$(printf '%064d' 0)" '{ "user": "media", "bind": [ { "dataset": "nookwl/rw", "path": "/data", "access": "rw" } ] }'
dir=/var/lib/nook-images/hostile
mkdir -p "$dir"
mkfs.erofs --quiet "$dir/image.erofs" "$work/hostile.tree"
size=$(stat -c %s "$dir/image.erofs")
root=$(veritysetup format --hash-offset="$size" "$dir/image.erofs" "$dir/image.erofs" | awk '/^Root hash:/ { print $3 }')
jq --arg root "sha256:$root" --argjson size "$size" '{
  wanted: ., rootHash: $root, hashOffset: $size, user: { uid: 0, gid: 0, groups: [] },
  config: { Cmd: ["sh", "-c", "echo owned >/data/owned; echo owned >/tmp/owned; echo owned >/dev/owned; sleep 5"] }
}' "$etc/hostile.image.json" >"$dir/image.json"
chown -R nook-pack: "$dir"
systemctl start nook-workload@hostile.service || true
sleep 3
logs hostile | grep 'crun\|nook-workload\[' || true
! grep " $work/victim " /proc/mounts || fail "something was mounted on the host"
stop hostile
[ -z "$(ls -A "$work/victim")" ] || fail "a container wrote to the host"

echo "--- a workload that acts as several users"
zfs create nookwl/shared
zfs create nookwl/team
zfs create nookwl/foreign
chown 3001:3100 "$work/pool/shared"
chown 3001:3200 "$work/pool/team"
chown 5000:3100 "$work/pool/foreign"
chmod 770 "$work"/pool/{shared,team,foreign}
make_tree "$work/users.tree"
echo 'alice:x:77:77::/:' >>"$work/users.tree/etc/passwd"
# Uses the C library's own lookups, as a real service does. Busybox has a
# setpriv too, which its shell prefers unless given a path.
setpriv=$(command -v setpriv)
cp "$setpriv" "$work/users.tree/bin/setpriv"
ldd "$setpriv" | grep -o '/[^ ]*' | while read -r lib; do
  mkdir -p "$work/users.tree/$(dirname "$lib")"
  cp -L "$lib" "$work/users.tree/$lib"
done
d=$(image users 0 '
  as() { user=$1; shift; /bin/setpriv --reuid "$user" --regid staff --init-groups "$@"; }
  [ "$(id -u)" = 0 ]
  [ "$(as alice id -u):$(as alice id -Gn)" = "3001:staff team" ]
  [ "$(as bob id -u):$(as bob id -Gn)" = "3002:staff" ]
  [ "$(as app id -u 2>/dev/null)" = 1000 ]
  as alice touch /shared/alice /team/alice
  as bob touch /shared/bob
  if as bob ls /team; then exit 1; fi
  if as bob chown bob /shared/alice; then exit 1; fi
  if touch /shared/root; then exit 1; fi
  as alice ls /foreign
  if as alice touch /foreign/alice; then exit 1; fi
  if echo "eve:x:0:0::/:" >>/etc/passwd; then exit 1; fi
  ls /shared /team
  if ls /foreign; then exit 1; fi
  [ "$(as alice stat -c %U:%G /shared/alice /shared/bob)" = "alice:staff
bob:staff" ]
  case $(cat /proc/self/status) in *"CapBnd:	00000000000000c2"*) ;; *) exit 1 ;; esac
  if as alice cat /run/nook/smbpasswd; then exit 1; fi
  cat /run/nook/smbpasswd
  [ "$(cat /run/nook/shares.conf)" = "[Team files]
    path = /team
    read only = no" ]
  as alice touch /shared/ready
  while ! grep -q "^bob:3002:" /run/nook/smbpasswd; do sleep 1; done
  as bob touch /shared/reloaded
  while :; do sleep 1; done
')
deploy users ghcr.io/test/users:1 "$d" '{
  "users": ["alice", "bob"], "capabilities": ["smb_passwords"],
  "shares": [ { "name": "Team files", "path": "/team" } ],
  "bind": [ { "dataset": "nookwl/shared", "path": "/shared", "access": "rw" }, { "dataset": "nookwl/team", "path": "/team", "access": "rw" }, { "dataset": "nookwl/foreign", "path": "/foreign", "access": "rw" } ]
}'
jq -s '.[0] + .[1] | del(.owner)' "$etc/users.json" "$work/accounts.json" >"$work/users.json"
cp "$work/users.json" "$etc/users.json"
password() {
  jq -n --arg name "$1" --arg hash "$2" '{ ($name): { ntHash: ($hash * 16), setAt: 1700000000 }, carol: { ntHash: "cc", setAt: 1 } }' >"$work/passwords"
  install -m 600 "$work/passwords" /etc/nook/passwords.json
}
password alice ab
systemctl start nook-workload@users.service || { logs users; fail "it did not start"; }
wait_for "$work/pool/shared/ready" users
check_processes users
[ "$(stat -c %u:%g "$work"/pool/shared/{alice,bob} "$work/pool/team/alice" | tr '\n' ' ')" = "3001:3100 3002:3100 3001:3100 " ] ||
  fail "the files have the wrong owners"
logs users | grep "nothing can be created in nookwl/foreign itself" || fail "it did not say why /foreign is read-only"
if logs users | grep -E "nothing can be created in nookwl/(shared|team)"; then fail "it called a writable folder read-only"; fi
! ls /run/nook-workloads/*/passwords/new 2>/dev/null || fail "a half-written password file is left"
logs users | grep -q "alice:3001:X*:$(printf 'AB%.0s' $(seq 16)):" || { logs users; fail "it has no password for alice"; }
! logs users | grep -q carol || fail "it has the password of someone else"
password bob cd
systemctl reload nook-mount@users.service
wait_for "$work/pool/shared/reloaded" users
stop users

echo "--- what the network lets through"
# A service of its own on the LAN.
echo 1 >/proc/sys/net/ipv6/conf/nooktest0/accept_ra
lan() { ip netns exec nooktest-lan timeout 3 busybox "$@"; }
mkdir "$work/www"
echo "a page" >"$work/www/page"
ip netns exec nooktest-lan busybox httpd -p 9000 -h "$work/www"
busybox httpd -f -p 9001 -h "$work/www" &
listener=$!
make_tree "$work/web.tree"
for a in httpd wget nslookup timeout; do ln -s busybox "$work/web.tree/bin/$a"; done
mkdir "$work/web.tree/www"
echo "from the container" >"$work/web.tree/www/page"
d=$(image web 0 '
  get() { timeout 3 wget -qO- "http://$1/page"; }
  httpd -p 80 -h /www
  [ "$(get 10.99.0.2:9000)" = "a page" ] && touch /data/out
  [ "$(get "[fd00:99::2]:9000")" = "a page" ] && touch /data/out6
  if get 10.99.0.1:9001 || get 198.18.255.254:9001 || get "[fd00:99::1]:9001"; then touch /data/reached-the-host; fi
  nslookup example.com && touch /data/dns
  [ "$(get web)" = "from the container" ] && touch /data/own-name
  touch /data/done
  while :; do sleep 1; done
')
deploy web ghcr.io/test/web:1 "$d" '{
  "user": "media", "bind": [ { "dataset": "nookwl/rw", "path": "/data", "access": "rw" } ],
  "ports": [ { "host": 8080, "container": 80 } ], "capabilities": ["net_bind_service"]
}' 7
systemctl start nook-workload@web.service || { logs web; fail "it did not start"; }
wait_for "$work/pool/rw/done" web
[ -e "$work/pool/rw/out" ] || { logs web; fail "it can't reach the LAN"; }
[ -e "$work/pool/rw/out6" ] || { logs web; ip -6 route; fail "it can't reach the LAN over IPv6"; }
[ -e "$work/pool/rw/dns" ] || { logs web; fail "it can't look names up"; }
[ -e "$work/pool/rw/own-name" ] || { logs web; fail "it can't look its own name up"; }
[ ! -e "$work/pool/rw/reached-the-host" ] || fail "it can reach the host's services"
[ "$(lan wget -qO- http://10.99.0.1:8080/page)" = "from the container" ] || fail "its port doesn't answer"
if lan wget -qO- http://198.18.0.8/page; then fail "it can be reached around its port"; fi
[ "$(timeout 3 busybox wget -qO- http://10.99.0.1:8080/page)" = "from the container" ] \
  || fail "its port doesn't answer the host"
[ "$(lan wget -qO- "http://[fd00:99::1]:8080/page")" = "from the container" ] || fail "its port doesn't answer over IPv6"
if lan wget -qO- "http://[fd4e:6f6f:6b77::8]/page"; then fail "it can be reached around its port over IPv6"; fi
[ "$(timeout 3 busybox wget -qO- "http://[fd00:99::1]:8080/page")" = "from the container" ] \
  || fail "its port doesn't answer the host over IPv6"
[ "$(cat /proc/sys/net/ipv6/conf/nooktest0/accept_ra)" = 2 ] || fail "the host stopped listening to routers"

echo "--- a workload without IPv6"
cp -r "$work/web.tree" "$work/four.tree"
d=$(image four 0 '
  get() { timeout 3 wget -qO- "http://$1/page"; }
  httpd -p 80 -h /www
  [ "$(get 10.99.0.2:9000)" = "a page" ] && touch /data/four-out
  [ "$(get four)" = "from the container" ] && touch /data/four-name
  if get "[fd00:99::2]:9000" || get "[fd00:99::1]:8080"; then touch /data/four-out6; fi
  touch /data/four-done
  while :; do sleep 1; done
')
deploy four ghcr.io/test/four:1 "$d" '{
  "user": "media", "bind": [ { "dataset": "nookwl/rw", "path": "/data", "access": "rw" } ], "ipv6": false,
  "ports": [ { "host": 8081, "container": 80 } ], "capabilities": ["net_bind_service"]
}' 9
systemctl start nook-workload@four.service || { logs four; fail "it did not start"; }
wait_for "$work/pool/rw/four-done" four
for what in out name; do
  [ -e "$work/pool/rw/four-$what" ] || { logs four; fail "four-$what is missing"; }
done
[ ! -e "$work/pool/rw/four-out6" ] || fail "it has IPv6"
[ "$(lan wget -qO- http://10.99.0.1:8081/page)" = "from the container" ] || fail "its port doesn't answer"
if lan wget -qO- "http://[fd00:99::1]:8081/page"; then fail "its port answers over IPv6"; fi
[ "$(lan wget -qO- "http://[fd00:99::1]:8080/page")" = "from the container" ] || fail "it turned IPv6 off for another"
stop four

echo "--- a workload on the host's network"
make_tree "$work/direct.tree"
for a in httpd wget nslookup timeout ip; do ln -s busybox "$work/direct.tree/bin/$a"; done
mkdir "$work/direct.tree/www"
echo "on the host's network" >"$work/direct.tree/www/page"
d=$(image direct 0 '
  get() { timeout 3 wget -qO- "http://$1/page"; }
  httpd -p 8090 -h /www
  [ "$(get 127.0.0.1:9001)" = "a page" ] && touch /data/direct-host
  [ "$(get 10.99.0.1:8080)" = "from the container" ] && touch /data/direct-port
  [ "$(get direct:8090)" = "on the host'"'"'s network" ] && touch /data/direct-name
  nslookup example.com && touch /data/direct-dns
  [ "$(get "[fd00:99::1]:8080")" = "from the container" ] && touch /data/direct-port6
  if get 198.18.0.8 || get "[fd4e:6f6f:6b77::8]"; then touch /data/direct-around; fi
  if httpd -p 81 -h /www; then touch /data/direct-low-port; fi
  if ip link set nooktest0 mtu 1400; then touch /data/direct-link; fi
  touch /data/direct-done
  while :; do sleep 1; done
')
deploy direct ghcr.io/test/direct:1 "$d" '{
  "user": "media", "bind": [ { "dataset": "nookwl/rw", "path": "/data", "access": "rw" } ], "network": "host"
}' 8
systemctl start nook-workload@direct.service || { logs direct; fail "it did not start"; }
wait_for "$work/pool/rw/direct-done" direct
check_processes direct 8
for what in host port port6 name dns; do
  [ -e "$work/pool/rw/direct-$what" ] || { logs direct; fail "direct-$what is missing"; }
done
for what in around low-port link; do
  [ ! -e "$work/pool/rw/direct-$what" ] || { logs direct; fail "direct-$what shouldn't be there"; }
done
[ "$(lan wget -qO- http://10.99.0.1:8090/page)" = "on the host's network" ] || fail "the LAN can't reach it"
stop direct
if lan wget -qO- http://10.99.0.1:8090/page; then fail "it still answers"; fi
[ "$(lan wget -qO- http://10.99.0.1:8080/page)" = "from the container" ] || fail "stopping it broke another's port"
stop web
if lan wget -qO- http://10.99.0.1:8080/page; then fail "its port still answers"; fi

echo "--- a real download"
rm -r /etc/systemd/system/nook-fetch@.service.d
systemctl daemon-reload
deploy busybox public.ecr.aws/docker/library/busybox:1.37 \
  sha256:5b0da975d434fb4475a57a353c505122dffbe8b066b7414a3a4391e20bc41028 '{}'
systemctl start nook-workload@busybox.service || { logs busybox; fail "it did not start"; }
[ -s /var/lib/nook-images/busybox/image.erofs ]
# More than one if the registry failed at first.
downloads=$(logs busybox | grep -c 'downloading public.ecr.aws')
systemctl restart nook-workload@busybox.service
[ "$(logs busybox | grep -c 'downloading public.ecr.aws')" = "$downloads" ] || { logs busybox; fail "it was downloaded again"; }
stop busybox

echo "--- an image that GitHub attests"
attested=ghcr.io/home-operations/busybox:1.38.0
digest=sha256:ff88728f0d5fe50a9984f6cc04d7d1185590b628f29ef4e6a3ec8cae7169e0c8
deploy attested.next "$attested" "$digest" '{ "signedBy": { "github": "home-operations/containers", "workflow": "app-builder.yaml" } }'
systemctl start nook-pack@attested.next.service || { logs attested.next; fail "its attestation isn't accepted"; }
[ "$(jq -r .wanted.digest /var/lib/nook-images/attested.next/image.json)" = "$digest" ] || fail "it's not packed"
deploy other.next "$attested" "$digest" '{ "signedBy": { "github": "home-operations/other" } }'
if systemctl start nook-pack@other.next.service; then fail "another repository's attestation is accepted"; fi
logs other.next | grep 'has no signature by a workflow of home-operations/other on GitHub' \
  || { logs other.next; fail "it failed for another reason"; }

if [ -n "${SIGNED_IMAGE:-}" ]; then
  echo "--- signed images"
  signed_by=$(jq -n --rawfile key "$SIGNED_KEY" '{ signedBy: $key }')
  # As an update's image, which isn't tried again.
  for what in BUNDLE OLD; do
    digest=SIGNED_$what
    deploy signed.next "$SIGNED_IMAGE" "${!digest}" "$signed_by"
    systemctl start nook-pack@signed.next.service || { logs signed.next; fail "$what: its signature isn't accepted"; }
    [ "$(jq -r .wanted.digest /var/lib/nook-images/signed.next/image.json)" = "${!digest}" ] || fail "$what: not packed"
  done
  deploy theirs.next "$SIGNED_IMAGE" "$SIGNED_THEIRS" "$signed_by"
  if systemctl start nook-pack@theirs.next.service; then fail "another's signature is accepted"; fi
  logs theirs.next | grep 'has no signature by the key' || { logs theirs.next; fail "it failed for another reason"; }
  [ -z "$(ls /var/lib/nook-fetch/theirs.next)" ] || fail "it was downloaded all the same"
  # The packer checks too, whatever the downloader left for it.
  deploy theirs.next "$SIGNED_IMAGE" "$SIGNED_THEIRS" '{}'
  systemctl start nook-fetch@theirs.next.service
  deploy theirs.next "$SIGNED_IMAGE" "$SIGNED_THEIRS" "$signed_by"
  cp /var/lib/nook-fetch/{signed,theirs}.next/signatures.json
  if nook-workload pack theirs.next 2>"$work/err"; then fail "the packer doesn't check signatures"; fi
  grep 'has no signature by the key' "$work/err" || { cat "$work/err"; fail "it failed for another reason"; }
fi

echo "all passed"
