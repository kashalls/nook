#!/bin/sh
# Runs inside the image's root: name the image, keep the factory /etc, drop
# build-only files, and check every program finds its libraries.
set -eu
: "${IMAGE_VERSION:?}"

cat >/usr/lib/os-release <<EOF
NAME="Tarn"
ID=tarn
PRETTY_NAME="Tarn $IMAGE_VERSION"
IMAGE_ID=tarn
IMAGE_VERSION=$IMAGE_VERSION
HOME_URL="https://github.com/kashalls/tarn"
EOF
rm -f /etc/os-release
ln -s ../usr/lib/os-release /etc/os-release
: >/etc/machine-id

rm -rf /usr/include /usr/share/man /usr/share/doc /usr/share/info \
    /usr/lib/pkgconfig /usr/share/pkgconfig /usr/share/aclocal /usr/lib/python3*
find /usr/lib -name '*.a' -delete
# ncurses' C++ binding: nothing uses it, and it would need libc++.
rm -f /usr/lib/libncurses++*
# musl has no ldconfig.
rm -f /usr/lib/systemd/system/ldconfig.service /usr/lib/systemd/system/*/ldconfig.service
systemd-hwdb update --usr

# The pool features this version's OpenZFS supports, for hosts to check their
# pools against before booting it: OpenZFS's list for its own major.minor
# release is the newest.
ver=$(ls /usr/share/zfs/compatibility.d | sed -n 's/^openzfs-\([0-9]*\.[0-9]*\)$/\1/p' |
    sort -t. -k1,1n -k2,2n | tail -n 1)
[ -n "$ver" ] || { echo "no OpenZFS compatibility list" >&2; exit 1; }
mkdir -p /usr/share/tarn
cp "/usr/share/zfs/compatibility.d/openzfs-$ver" /usr/share/tarn/zfs-features

# The image ships only /usr; tmpfiles links what the host needs from here.
mkdir -p /usr/share/factory
rm -rf /usr/share/factory/etc
cp -a /etc /usr/share/factory/etc

missing=$(find /usr -type f \( -perm -u+x -o -name '*.so*' \) | while read -r f; do
    head -c 4 "$f" | grep -q 'ELF' || continue
    # A library can rely on symbols its programs bring, so only programs are
    # checked for unresolved symbols.
    case $f in
    *.so | *.so.*) errors='Error loading shared library' ;;
    *) errors='Error (loading shared library|relocating)' ;;
    esac
    LD_LIBRARY_PATH=/usr/lib/systemd /lib/ld-musl-x86_64.so.1 --list "$f" 2>&1 >/dev/null |
        grep -E "$errors" | sed "s|^|$f: |" || true
done)
if [ -n "$missing" ]; then
    echo "$missing" >&2
    exit 1
fi
# Where libcurl looks for the CAs that sysupdate checks the update server against.
test -s /etc/ssl/certs/ca-certificates.crt
# systemd loads libseccomp only when a unit asks for a filter, and without it
# skips every SystemCallFilter=.
test -e /usr/lib/libseccomp.so.2
