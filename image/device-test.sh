#!/bin/bash
# Give a container a USB serial port, unplug that and plug another in, and then
# the first again: the container has to stop, stay away from the other and start
# again by itself, also after a reboot without the device. Another container is
# given a GPU, whose driver must load for it and not before.
# Usage: device-test.sh BUILD-OUTPUT-DIR
set -euo pipefail
cd "$(dirname "$0")"
. ./lib.sh

# plug SERIAL: attach a USB serial port that writes a line a second to $work/SERIAL.
plug() {
    monitor "chardev-add socket,id=c$1,path=$work/$1.sock,server=on,wait=off"
    monitor "device_add usb-serial,always-plugged=true,id=$1,bus=usb.0,chardev=c$1,serial=$1"
}
unplug() {
    monitor "device_del $1"
    sleep 2
    monitor "chardev-remove c$1"
}
# state WANTED
state() {
    for _ in $(seq 90); do
        c workloads >"$work/workloads"
        ! grep -qE "^reader +$1 " "$work/workloads" || return 0
        sleep 2
    done
    cat "$work/workloads" >&2
    c workload logs reader >&2
    echo "the workload never was: $1" >&2
    exit 1
}
# hears SERIAL TEXT: send TEXT down the port until the container has logged it.
hears() {
    for _ in $(seq 30); do
        echo "$2" | socat -t 1 - "unix-connect:$work/$1.sock" >/dev/null || true
        ! grep -q "heard $2" <<<"$(c workload logs reader)" || return 0
        sleep 1
    done
    c workload logs reader >&2
    echo "the container never got $2" >&2
    exit 1
}

disk "$(image_in "$1")"
vm -device virtio-gpu-pci,id=gpu
up
plug STICK
for _ in $(seq 30); do
    c devices >"$work/devices"
    ! grep -q STICK "$work/devices" || break
    sleep 1
done
cat "$work/devices"
port=$(awk '/STICK/ {print $1}' "$work/devices")
grep -E "^$port +serial +ftdi_sio +-$" "$work/devices"

gpu=$(awk '$2 == "gpu" {print $1}' "$work/devices")
grep -E "^$gpu +gpu +- +-$" "$work/devices"

mirror_config
cat >>"$work/nook.yaml" <<YAML
workloads:
  - name: reader
    image: registry.k8s.io/e2e-test-images/busybox:1.36.1-1
    command: [sh, -c]
    args:
      - 'trap exit TERM; stty -F /dev/ttyUSB0 raw -echo; while read -r line; do echo "heard \$line"; done </dev/ttyUSB0 & wait'
    devices: [ { device: "$port", path: /dev/ttyUSB0 } ]
  - name: render
    image: registry.k8s.io/e2e-test-images/busybox:1.36.1-1
    command: [sh, -c]
    args: ['trap exit TERM; : <>/dev/dri/renderD128 && stat -c "opened %t:%T" /dev/dri/renderD128; sleep 1d & wait']
    devices: [ { device: "$gpu", path: /dev/dri/renderD128 } ]
YAML
c plan -f "$work/nook.yaml" | tee "$work/plan"
grep -qF "device $port at /dev/ttyUSB0" "$work/plan"
c apply -f "$work/nook.yaml"
state running
hears STICK one
c devices | tee "$work/devices"
grep 'reader$' "$work/devices"
for _ in $(seq 60); do
    c workload logs render >"$work/render"
    ! grep -q 'opened e2:80' "$work/render" || break
    sleep 2
done
cat "$work/render"
grep -q 'opened e2:80' "$work/render"
c devices | grep -E "^$gpu +gpu +virtio-pci +render$"

unplug STICK
state 'no device'
plug OTHER
sleep 15
state 'no device'
unplug OTHER
plug STICK
state running
hears STICK two

unplug STICK
state 'no device'
c reboot
wait_mode normal
wait_pool 'health: ONLINE'
state 'no device'
plug STICK
state running
hears STICK three
echo "device test passed"
