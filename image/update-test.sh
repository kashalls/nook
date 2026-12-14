#!/bin/bash
# Upgrade a host through the API with `tarnctl upgrade --reboot` from version 1
# to 2, and check that 2 is blessed after a healthy boot. Then offer a version 3
# whose tarnd never starts, and check that the host tries it once, marks it bad
# and falls back to 2 for good, and that tarnctl says so.
# Usage: update-test.sh V1-OUTPUT-DIR V2-OUTPUT-DIR V3-OUTPUT-DIR
# The images must fetch updates from http://10.0.2.2:8080 and trust the
# OpenPGP key gpg signs with by default here.
set -euo pipefail
cd "$(dirname "$0")"
. ./lib.sh

www=$work/www
mkdir "$www"
python3 -m http.server 8080 --bind 127.0.0.1 --directory "$www" >"$work/http.log" 2>&1 &
echo $! >"$work/http.pid"

# publish DIR: offer the build in DIR as an update, next to what is already offered.
publish() {
    find "$1" -maxdepth 1 \( -name 'tarn_*.usr-*' -o -name 'tarn_*.efi*' -o -name 'tarn_*.zfs-features' \) -exec cp -t "$www" {} +
    (cd "$www" && find . -maxdepth 1 -type f ! -name 'SHA256SUMS*' -printf '%f\n' | sort |
        xargs sha256sum >SHA256SUMS && gpg --batch --yes --detach-sign -o SHA256SUMS.gpg SHA256SUMS)
    ls -l "$www"
}
running() { c version 2>/dev/null | awk '/^image:/ {print $2}'; }
wait_running() {
    for _ in $(seq 1 200); do
        [ "$(running)" = "$1" ] && return 0
        sleep 3
    done
    echo "the host never came up running $1" >&2
    return 1
}
v() { basename "$(image_in "$1")" | sed -E 's/^tarn_(.*)\.raw.*/\1/'; }
v1=$(v "$1") v2=$(v "$2") v3=$(v "$3")

disk "$(image_in "$1")"
vm
wait_running "$v1"
mirror_config

publish "$2"
c updates | tee "$work/updates"
grep -q "available: $v2" "$work/updates"
c upgrade --reboot | tee "$work/upgrade"
grep -q "is running $v2" "$work/upgrade"
wait_for 'Finished.*systemd-bless-boot.service'
c pools | grep -q 'pool:   tank'
echo "updated to $v2 and blessed it"

publish "$3"
if c upgrade --reboot >"$work/upgrade" 2>&1; then
    cat "$work/upgrade"
    echo "upgrading to the broken $v3 claimed success" >&2
    exit 1
fi
cat "$work/upgrade"
grep -q "came back running $v2: $v3 failed its trial boot and was rolled back" "$work/upgrade"
wait_for 'trial boot failed its health check' 10
boots=$(grep -c 'Linux version' "$work/console.log")
sleep 60
[ "$(grep -c 'Linux version' "$work/console.log")" = "$boots" ] || { echo "the host kept rebooting" >&2; exit 1; }
[ "$(running)" = "$v2" ]
c pools | grep -q 'pool:   tank'
echo "fell back from $v3 to $v2 and stayed"

poweroff
layout | tee "$work/layout"
start=$(awk -v t="$esp" 'toupper($2) == t {print $3}' "$work/layout")
MTOOLS_SKIP_CHECK=1 mdir -b -i "$work/boot.raw@@$((start * 512))" ::/EFI/Linux | tee "$work/ukis"
grep -q "/tarn_$v2.efi\$" "$work/ukis" || { echo "$v2 isn't blessed" >&2; exit 1; }
grep -q "/tarn_$v3+0-[0-9]*.efi\$" "$work/ukis" || { echo "$v3 isn't marked bad" >&2; exit 1; }
! grep -q "tarn_$v1" "$work/ukis" || { echo "$v1 should have been removed" >&2; exit 1; }
for v in "$v2" "$v3"; do
    grep -qiP "^tarn_$v\t$usr\t" "$work/layout" || { echo "no usr partition for $v" >&2; exit 1; }
done
echo "update test passed"
