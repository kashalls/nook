#!/bin/sh
# Runs inside the image's root: name the image, keep the factory /etc, drop
# build-only files, and check every program finds its libraries.
set -eu
: "${IMAGE_VERSION:?}"

cat >/usr/lib/os-release <<EOF
NAME="Nook"
ID=nook
PRETTY_NAME="Nook $IMAGE_VERSION"
IMAGE_ID=nook
IMAGE_VERSION=$IMAGE_VERSION
HOME_URL="https://github.com/kashalls/nook"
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
# Only its compiled form is read.
rm -r /usr/lib/udev/hwdb.d

# What packages install that no host runs. Named one by one, so a package that
# renames or drops one fails the build.
(
    cd /usr/share
    rm -r zfs/zfs-tests zfs/test-runner zfs/runfiles locale common-lisp \
        initramfs-tools bash-completion zsh fish tabset
    rm zfs/*.sh
)
(
    cd /usr/lib
    rm -r dracut cmake rpm
    rm ./*.la ./*crt*.o e2initrd_helper
)
(
    cd /usr/sbin
    rm ztest zinject zhack debugfs e2freefrag e2image e2scrub e2scrub_all \
        e2undo e4crypt e4defrag filefrag addgnupghome applygnupgdefaults
    rm /usr/etc/e2scrub.conf
)
(
    cd /usr/bin
    rm raidz_test sqlite3 compile_et mk_cmds curl-config event_rpcgen.py \
        ncursesw6-config gpgrt-config yat2m gpgv gpgsm gpgconf gpgscm gpgsplit \
        gpgtar gpgparsemail gpg-agent gpg-authcode-sign.sh gpg-card \
        gpg-connect-agent gpg-error gpg-mail-tube gpg-wks-client \
        gpg-wks-server kbxutil watchgnupg dumpsexp hmac256 mpicalc
)
(
    cd /usr/libexec
    rm scdaemon gpg-auth gpg-check-pattern gpg-pair-tool gpg-preset-passphrase \
        gpg-protect-tool gpg-wks-client
)
find /usr/share/terminfo -type f ! -name linux ! -name 'vt[12][02][02]' \
    ! -name xterm ! -name xterm-256color ! -name dumb ! -name ansi -delete
find /usr/share/terminfo -type l ! -exec test -e {} \; -delete
find /usr/share/terminfo -mindepth 1 -type d -empty -delete

# The pool features this version's OpenZFS supports, for hosts to check their
# pools against before booting it: OpenZFS's list for its own major.minor
# release is the newest.
ver=$(ls /usr/share/zfs/compatibility.d | sed -n 's/^openzfs-\([0-9]*\.[0-9]*\)$/\1/p' |
    sort -t. -k1,1n -k2,2n | tail -n 1)
[ -n "$ver" ] || { echo "no OpenZFS compatibility list" >&2; exit 1; }
mkdir -p /usr/share/nook
cp "/usr/share/zfs/compatibility.d/openzfs-$ver" /usr/share/nook/zfs-features

# zed's scripts. Its own agents, which fault disks and activate spares, are
# built in. /etc/zfs/zed.d links to this directory, which zed must find.
rm -r /usr/libexec/zfs/zed.d /usr/libexec/zfs/zpool.d /etc/zfs/zed.d
mkdir /etc/zfs/zed.d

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
