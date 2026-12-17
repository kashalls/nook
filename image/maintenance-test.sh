#!/bin/bash
# Reboot a host that has a pool, a share and a workload into maintenance mode,
# through the API and then from the boot menu: none of them may start, the pool
# has to be listed as importable, and a plain reboot has to bring it all back.
# A toolbox has to be root on the host in both modes.
# Usage: maintenance-test.sh BUILD-OUTPUT-DIR
set -euo pipefail
cd "$(dirname "$0")"
. ./lib.sh

disk "$(image_in "$1")"
vm
up
mirror_config
cat >>"$work/nook.yaml" <<'YAML'
shares:
  nfs:
    - { dataset: tank/media, clients: [ { hosts: 10.0.2.2, access: rw, squash: none, insecure: true } ] }
identity:
  groups: [ { name: media, gid: 2000 } ]
  users: [ { name: media, uid: 2000, groups: [media] } ]
workloads:
  - { name: pause, image: "registry.k8s.io/pause:3.10", user: media, bind: [ { dataset: tank/media, path: /media } ] }
YAML
c apply -f "$work/nook.yaml"
runs() {
    for _ in $(seq 60); do
        c workloads >"$work/workloads"
        ! grep -qE '^pause +running ' "$work/workloads" || return 0
        sleep 2
    done
    cat "$work/workloads" >&2
    return 1
}
runs

# t: run a command in a toolbox.
shell=registry.k8s.io/e2e-test-images/busybox@sha256:a9155b13325b2abef48e71de77bb8ac015412a566829f621d06bfae5c699b1b9
t() { c toolbox --image "$shell" "$@"; }
zpool="nsenter -t 1 -m -- /usr/sbin/zpool"

# boot_log: what the console showed since the last kernel started.
boot_log() { awk '/Linux version/ {text = ""} {text = text $0 "\n"} END {printf "%s", text}' "$work/console.log"; }

maintained() {
    cat "$work/version"
    # The disks may still be coming up when nookd first answers.
    wait_pool tank
    cat "$work/pools"
    if grep -q 'health: ONLINE' "$work/pools"; then
        echo "tank is imported in maintenance mode" >&2
        exit 1
    fi
    c disks | grep NOOK0
    if c apply -f "$work/nook.yaml" >"$work/refused" 2>&1; then
        echo "a config was applied in maintenance mode" >&2
        exit 1
    fi
    grep 'the host is in maintenance mode' "$work/refused"
    c events | grep 'the host is in maintenance mode'
    boot_log >"$work/boot.log"
    grep -a 'Reached target.*nook-maintenance.target' "$work/boot.log"
    if grep -aE '(Starting|Started|Finished).*(zfs-import-cache|nfs-server|nook-workload@)' "$work/boot.log"; then
        echo "the services above started in maintenance mode" >&2
        exit 1
    fi
    if grep -aE '\[FAILED\]|: Failed with result' "$work/boot.log"; then
        echo "the units above failed" >&2
        exit 1
    fi
}

back() {
    wait_mode normal
    wait_pool 'health: ONLINE'
    runs
    c plan -f "$work/nook.yaml" | grep 'No changes'
}

t -- sh -c "id -u; cat /host/proc/sys/kernel/hostname; $zpool list -H -o name" | tee "$work/toolbox"
diff "$work/toolbox" <(printf '0\nnook-ci\ntank\n')
seq 100000 | t -- cat | cmp - <(seq 100000)
code=0
t -- sh -c 'exit 5' || code=$?
[ "$code" = 5 ]
# With a terminal, and for no longer than was signed for.
script -qec "$nookctl -e localhost:51000 toolbox --image $shell --for 5s -- sh -c 'tty; sleep 1d'" /dev/null </dev/null \
    >"$work/terminal" || true
cat "$work/terminal"
grep -q '/dev/pts/' "$work/terminal"
grep -q 'time is up' "$work/terminal"
c events | grep 'opened a toolbox'
t -- sh -c "! ps -o args | grep '[s]leep 1d'"

c reboot --maintenance
wait_mode maintenance
maintained
t -- sh -c "$zpool import" | grep 'pool: tank'
c reboot
back
poweroff

# systemd-boot shows its menu, on the serial port too, if a key is held down.
: >"$work/console.log"
vm
for _ in $(seq 120); do
    ! grep -aq 'Maintenance mode' "$work/console.log" || break
    monitor 'sendkey spc'
    sleep 0.25
done
grep -aq 'Maintenance mode' "$work/console.log" || { echo "no boot menu" >&2; exit 1; }
monitor 'sendkey down'
sleep 1
monitor 'sendkey ret'
wait_mode maintenance
maintained
monitor system_reset
sleep 5
back
echo "maintenance test passed"
