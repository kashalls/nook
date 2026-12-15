#!/bin/bash
# Run containers with crun the way docs/design.md describes: systemd starts it
# inside a user namespace made beforehand, so it never has root on the host.
# Needs root, systemd 259 or later, crun, busybox-static, erofs-utils and jq.
set -Eeuo pipefail
trap 'echo "FAILED at line $LINENO" >&2' ERR

base=1000000 # the host's ID for the container's root
work=/var/lib/tarn-container-test
host_ns=$(readlink /proc/self/ns/user)

fail() {
  echo "FAILED: $*" >&2
  exit 1
}

cleanup() {
  systemctl stop 'tarn-test-*.service' 2>/dev/null || true
  { grep -o " $work/[^ ]*" /proc/mounts || true; } | sort -r | while read -r m; do umount -l "$m"; done
  rm -rf "$work" /run/systemd/system/tarn-test-*.service
  systemctl daemon-reload
  groupdel tarn-test 2>/dev/null || true
}
trap cleanup EXIT
cleanup
mkdir -p "$work"

make_userns() {
  unshare --user sleep 60 &
  local pid=$!
  until [ "$(readlink "/proc/$pid/ns/user")" != "$host_ns" ]; do sleep 0.1; done
  echo "0 $base 65536" >"/proc/$pid/uid_map"
  echo "0 $base 65536" >"/proc/$pid/gid_map"
  touch "$work/userns"
  mount --bind "/proc/$pid/ns/user" "$work/userns"
  kill "$pid"
  wait "$pid" 2>/dev/null || true
}

# An image's files, before anything is added to them.
make_tree() {
  local tree=$1
  mkdir -p "$tree"/{bin,etc,dev,proc,sys,tmp,data}
  cp "$(command -v busybox)" "$tree/bin/busybox"
  for a in sh cat id ls stat touch chown sleep; do ln -s busybox "$tree/bin/$a"; done
  echo "for uid 1000" >"$tree/etc/app"
  echo "for root" >"$tree/etc/root"
  chmod 600 "$tree"/etc/{app,root}
  chown 1000:1000 "$tree/etc/app"
}

# container NAME UID CAPABILITIES SCRIPT: make a bundle and a unit for it.
container() {
  local name=$1 uid=$2 caps=$3 script=$4 bundle=$work/$1
  script="case \$(cat /proc/self/uid_map) in *\" $base \"*) ;; *) echo in the wrong user namespace; exit 1 ;; esac
$script"
  mkdir -p "$bundle"/{image,rootfs,state,dataset,data}
  chown "$base:$base" "$bundle/state"
  mkfs.erofs --quiet "$bundle/image.erofs" "$work/$name.tree"
  mount -t erofs -o ro,nodev,nosuid "$bundle/image.erofs" "$bundle/image"
  mount --bind -o "X-mount.idmap=b:0:$base:65536" "$bundle/image" "$bundle/rootfs"
  # Files belong to 3000 on disk and to 1000 in the container.
  chown 3000:3000 "$bundle/dataset"
  chmod 750 "$bundle/dataset"
  mount --bind -o "X-mount.idmap=b:3000:$((base + 1000)):1" "$bundle/dataset" "$bundle/data"

  jq -n --argjson uid "$uid" --argjson caps "$caps" --arg script "$script" '{
    ociVersion: "1.0.2",
    process: {
      user: {uid: $uid, gid: $uid}, cwd: "/", env: ["PATH=/bin"],
      args: ["sh", "-euc", $script], noNewPrivileges: true,
      capabilities: {bounding: $caps, effective: $caps, permitted: $caps}
    },
    root: {path: "rootfs", readonly: true},
    hostname: "container",
    mounts: [
      {destination: "/proc", type: "proc", source: "proc"},
      {destination: "/dev", type: "tmpfs", source: "tmpfs", options: ["nosuid", "mode=755", "size=64k"]},
      {destination: "/tmp", type: "tmpfs", source: "tmpfs", options: ["nosuid", "nodev", "size=1m"]},
      {destination: "/data", source: "data", options: ["rbind", "nosuid", "nodev"]}
    ],
    linux: {namespaces: [{type: "pid"}, {type: "mount"}, {type: "ipc"}, {type: "uts"}, {type: "network"}]}
  }' >"$bundle/config.json"

  # systemd sets the group before it joins the namespace and the user after,
  # so one is the host's ID and the other the container's. Version 259 ignores
  # UserNamespacePath= without another private namespace such as the network's.
  cat >"/run/systemd/system/tarn-test-$name.service" <<UNIT
[Service]
Type=oneshot
UserNamespacePath=$work/userns
User=0
Group=$base
PrivateNetwork=yes
NoNewPrivileges=yes
TemporaryFileSystem=/:ro
MountAPIVFS=yes
BindReadOnlyPaths=/usr -/bin -/lib -/lib64
BindPaths=$bundle
ExecStart=/usr/bin/crun --root=$bundle/state --cgroup-manager=disabled run --bundle=$bundle $name
UNIT
}

start() {
  systemctl daemon-reload
  systemctl start "$@"
}

logs() { journalctl --no-pager -o cat -u "tarn-test-$1.service"; }

# No process of the unit may have any ID outside the container's range.
check_processes() {
  local cgroup pid name ns ids id seen=0
  cgroup=/sys/fs/cgroup$(systemctl show -P ControlGroup "tarn-test-$1.service")
  for pid in $(cat "$cgroup/cgroup.procs"); do
    # The container's short-lived commands can be gone by now.
    { name=$(cat "/proc/$pid/comm") && ns=$(readlink "/proc/$pid/ns/user") &&
      ids=$(awk '/^(Uid|Gid|Groups):/ { $1 = ""; print }' "/proc/$pid/status"); } 2>/dev/null || continue
    echo "$name: IDs" $ids
    for id in $ids; do
      ((id >= base && id < base + 65536)) || fail "$name has ID $id on the host"
    done
    [ "$ns" != "$host_ns" ] || fail "$name is in the host's user namespace"
    seen=$((seen + 1))
  done
  ((seen >= 2)) || fail "found $seen processes, not crun and the container"
}

make_userns
# systemd refuses a group the host has no entry for, even by number.
groupadd --gid "$base" tarn-test

echo "--- an ordinary user, in an image with several"
make_tree "$work/app.tree"
container app 1000 '[]' '
  [ "$(id -u):$(id -g)" = 1000:1000 ]
  [ "$(cat /etc/app)" = "for uid 1000" ]
  if cat /etc/root; then exit 1; fi
  if touch /etc/new; then exit 1; fi
  [ "$(stat -c %u:%g /data /etc/root)" = "1000:1000
0:0" ]
  echo written >/data/file
  echo x >/dev/null
  touch /data/ready
  while [ ! -e /data/stop ]; do sleep 1; done
  touch /data/done
'
start --no-block tarn-test-app.service
for _ in $(seq 30); do [ -e "$work/app/dataset/ready" ] && break; sleep 1; done
[ -e "$work/app/dataset/ready" ] || { logs app; fail "the container did not start"; }
check_processes app
touch "$work/app/dataset/stop"
for _ in $(seq 30); do [ -e "$work/app/dataset/done" ] && break; sleep 1; done
[ -e "$work/app/dataset/done" ] || { logs app; fail "the container did not finish"; }
[ "$(stat -c %u:%g "$work/app/dataset/file")" = 3000:3000 ] || fail "the dataset's file has the wrong owner"

echo "--- root with the right to change owners"
make_tree "$work/root.tree"
container root 0 '["CAP_CHOWN"]' '
  touch /tmp/a
  chown 65534:33 /tmp/a
  [ "$(stat -c %u:%g /tmp/a)" = 65534:33 ]
  if touch /data/file; then exit 1; fi
'
start tarn-test-root.service || { logs root; fail "the container failed"; }

echo "--- an image whose folders are links to the host"
make_tree "$work/hostile.tree"
mkdir -m 777 "$work/victim"
for d in data dev tmp; do
  rmdir "$work/hostile.tree/$d"
  ln -s "../../../../../../../../$work/victim" "$work/hostile.tree/$d"
done
container hostile 0 '["CAP_CHOWN"]' 'echo owned >/data/owned; echo owned >/tmp/owned; echo owned >/dev/owned'
start tarn-test-hostile.service && echo "the container ran" || true
logs hostile
[ -z "$(ls -A "$work/victim")" ] || fail "the container wrote to the host"
! grep " $work/victim " /proc/mounts || fail "something was mounted on the host"

echo "all passed"
