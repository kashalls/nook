#!/bin/sh
# Build the initrd, the signed UKI and the disk image from /work/root, into
# /out, with the partition definitions in image/repart.
set -eux
# systemd-sbsign is in libexec, where ukify looks for it on the PATH too.
export PATH="$PATH:/usr/lib/systemd"
: "${IMAGE_VERSION:?}"
v=$IMAGE_VERSION
root=/work/root
key=/run/secrets/image_key
cert=/run/secrets/image_cert
kver=$(ls "$root/usr/lib/modules")
mkdir -p /out /work/initrd

python3 -I /opt/noshell.py "$root"

# The initrd only has to find, verify and mount /usr, and create the root
# partition on first boot.
python3 -I /opt/initrd.py "$root" /work/initrd
ln -sf ../usr/lib/os-release /work/initrd/etc/initrd-release
# The initrd never runs sysusers itself; udev and journald need the users.
systemd-sysusers --root=/work/initrd
ln -sf usr/lib/systemd/systemd /work/initrd/init
(cd /work/initrd && find . | LC_ALL=C sort | cpio -o -H newc --reproducible --quiet) \
    | xz --check=crc32 -9 >/work/initrd.img
du -sh /work/initrd /work/initrd.img

# systemd-boot, signed, as the removable-media path and its own path.
mkdir -p "$root/boot" "$root/efi/EFI/BOOT" "$root/efi/EFI/systemd" "$root/efi/EFI/Linux"
for out in "$root/efi/EFI/BOOT/BOOTX64.EFI" "$root/efi/EFI/systemd/systemd-bootx64.efi"; do
    systemd-sbsign sign --private-key="$key" --certificate="$cert" --output="$out" \
        "$root/usr/lib/systemd/boot/efi/systemd-bootx64.efi"
done

# /usr and its verity partitions first, so the UKI can carry the root hash;
# the ESP, which holds the UKI, is filled in afterwards.
systemd-repart --offline=yes --empty=create --size=auto --root="$root" \
    --definitions=/defs --private-key="$key" --certificate="$cert" \
    --defer-partitions=esp --split=yes --json=short "/out/tarn-os_$v.raw" >/work/repart.json
usrhash=$(python3 -c 'import json,sys
print(next(p["roothash"] for p in json.load(open(sys.argv[1])) if p.get("roothash")))' /work/repart.json)

PYTHONPATH=/opt/python python3 /opt/systemd-262.2/src/ukify/ukify.py build \
    --linux="$root/usr/lib/modules/$kver/vmlinuz" \
    --initrd=/work/initrd.img \
    --uname="$kver" \
    --os-release="@$root/usr/lib/os-release" \
    --cmdline="console=tty0 console=ttyS0 systemd.journald.forward_to_console=1 systemd.firstboot=off systemd.getty_auto=0 consoleblank=0 init_on_alloc=1 slab_nomerge pti=on printk.devkmsg=on rw usrhash=$usrhash" \
    --stub="$root/usr/lib/systemd/boot/efi/linuxx64.efi.stub" \
    --signtool=systemd-sbsign --sign-kernel \
    --secureboot-private-key="$key" --secureboot-certificate="$cert" \
    --pcr-private-key="$key" --pcr-certificate="$cert" --pcr-banks=sha256 --sign-initrd-pcrs \
    --output="$root/efi/EFI/Linux/tarn_$v.efi"
cp "$root/efi/EFI/Linux/tarn_$v.efi" "/out/tarn-os_$v.efi"
cp "$root/usr/share/tarn/zfs-features" "/out/tarn-os_$v.zfs-features"

systemd-repart --offline=yes --dry-run=no --root="$root" --definitions=/defs \
    --private-key="$key" --certificate="$cert" "/out/tarn-os_$v.raw"

xz -T0 /out/*.raw
ls -l /out
