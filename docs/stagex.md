# Building Tarn on StageX

Tarn's image is built with mkosi from Debian packages. This plan moves the whole build to [StageX](https://stagex.tools/): a Linux distribution that is bootstrapped from a tiny seed, reproducible, and signed by several maintainers. Every StageX package is an OCI image layer built from a Containerfile.

We gain three things:

- **Rebuildable from source.** Anyone can rebuild a release, toolchain included, and get the same bytes we published.
- **Our own kernel.** It lets us sign the ZFS module with our own key, which is what booting with Secure Boot on needs. Under Secure Boot, Debian's kernel only loads modules signed by Debian or by a MOK key.
- **Only what Tarn needs.** Every package in the image is one we chose, with the build options we chose.

Talos takes the same path: its toolchain is bootstrapped with StageX ([siderolabs/toolchain](https://github.com/siderolabs/toolchain)), and it builds its own systemd, cryptsetup, ZFS and sd-boot packages on top ([siderolabs/pkgs](https://github.com/siderolabs/pkgs)).

## What StageX provides and what we build

StageX's own systemd is built for containers. It has `sysupdate`, `tmpfiles`, `networkd` and OpenSSL disabled, has no cryptsetup, and is built without the TPM2 libraries. Tarn relies on all of those, so we build systemd ourselves.

| Need | Source |
| --- | --- |
| Rust toolchain, clang, cmake, perl, meson, ninja, gperf | StageX pallets and packages |
| musl, OpenSSL, zlib, xz, libffi, attr, acl, libcap, util-linux, elfutils, kmod, libaio, json-c, argon2, tpm2-tss, libseccomp, gpg, e2fsprogs, dosfstools, libevent, SQLite | StageX packages |
| Kernel | **Ours.** StageX's server config plus `stagex/packages/linux/tarn.config`: module signing by our key, lockdown, the hardening Talos uses, and the console fonts. |
| OpenZFS 2.4.5 (supports Linux 4.18 to 7.3) | **Ours**, built against our kernel. The module is signed. |
| systemd | **Ours**, with these turned on: systemd-boot and the stub, `repart`, `sysupdate`, `veritysetup`, `tmpfiles`, `networkd`, `resolved`, TPM2, OpenSSL, seccomp |
| libcryptsetup (and device-mapper from lvm2, with its udev rules) | **Ours.** systemd-veritysetup needs it. |
| libtirpc | **Ours.** OpenZFS, rpcbind and nfs-utils need it on musl, with its RPC database, since musl has none. |
| erofs-utils | **Ours.** It builds the read-only `/usr`. |
| smartmontools | **Ours.** Only `smartctl`, linked statically, since it is C++ and the image has no C++ runtime. |
| nfs-utils, rpcbind and libnl | **Ours.** The NFS server, without Kerberos, junctions, the client's `nfsidmap` or `nfsdctl`. nfs-utils carries Alpine's two musl patches, and libnl its one. |

D-Bus is left out until something needs it. `systemctl` and `systemd-run` run as root, so they talk to systemd over its private socket.

## Layout

```
stagex/
  tarn.Containerfile           Tarn's binaries (step 1)
  packages/<name>/Containerfile
  image/                       assembles the disk image
```

Each package follows StageX's own pattern:

1. Start from a StageX pallet.
2. Copy in the dependencies from other StageX or Tarn package images.
3. Build into `/rootfs` with no network.
4. Finish with `FROM scratch` and `COPY /rootfs`.

All base images are pinned by digest.

## Assembling the image

The image stage:

1. **Root filesystem.** Copy every runtime package and Tarn's binaries into one `/usr` tree. Add the files `image/mkosi.extra` adds today, and the factory `/etc`.
2. **Initrd.** `stagex/image/initrd.py` copies from the root only what finds, verifies and mounts `/usr` and creates the root partition: systemd without networking, updates or the boot loader, udev and its rules, mke2fs and e2fsck, busybox for the emergency shell, and every library those link or that systemd's `.note.dlopen` lists. erofs and dm-verity are built into the kernel. The build fails if a listed program is missing, or if a udev rule runs a program the image has and the initrd lacks.
3. **UKI.** Build it with `ukify`, run from systemd's source tarball with `pefile` beside it, and sign it with `systemd-sbsign`. The command line carries the `/usr` verity root hash, so `/usr` is built first.
4. **Disk.** Run `systemd-repart` with the same definitions as `image/mkosi.repart` to build the erofs `/usr`, its verity hash and signature partitions, and the ESP.
5. **Sign.** Sign systemd-boot with `systemd-sbsign`.
6. **Output.** Write the same files mkosi writes today: `tarn_<v>.raw.xz`, the split `usr` partitions, `tarn_<v>.efi` and `tarn_<v>.zfs-features`. That way `image/test.sh`, `image/update-test.sh` and the release workflow work unchanged.

Signing keys reach the build as BuildKit secrets, never as layers.

## What booting it needed

Debian's packages do several things a from-source build has to do itself:

- **device-mapper's udev rules.** lvm2 only installs them with `--enable-udev_rules`. Without them a dm device never gets `DM_NAME`, so `/dev/mapper/usr` never appears and the initrd waits forever for `/usr`.
- **udev's built-in blkid.** lvm2's configure only uses it if it finds libudev, which systemd builds after lvm2. The rule otherwise runs a `blkid` program, which in the image is busybox's; it ignores `-o udev`, and udev rejects its output. The lvm2 package rewrites the rule.
- **A separate `/usr/sbin`.** StageX's packages install there, so systemd is built with `split-bin=true`. Otherwise its default `PATH` leaves out `/usr/sbin`, and repart can't find `mkfs.ext4` to format the root.
- **Users in the initrd.** The initrd never runs sysusers itself, so `assemble.sh` does, for udev and journald.
- **musl has no `ldconfig`.** `ldconfig.service` is removed, or it fails on every boot.
- **The hardware database.** `finalize.sh` builds it, as Debian's packaging does.
- **libseccomp.** systemd loads it with `dlopen`, and without it skips every `SystemCallFilter=`, silently. `finalize.sh` checks it's there, and the image test checks systemd reports `+SECCOMP`.
- **Kernel modules on demand.** Talos's kernel sets a static usermode helper, routed to its init. We don't: with nothing to route to, the kernel couldn't load modules on demand.

## Reproducibility and signatures

Signing and reproducibility pull against each other:

- **Kernel's default.** It makes a random module-signing key on every build, so no two builds match.
- **Our approach.** We use a long-lived module key, held with the other release keys in the `release` environment, so a release build is signed the same way each time.
- **Checking a rebuild.** Someone rebuilding without our keys compares the unsigned outputs, or strips the signatures before comparing.
- **CI.** It builds twice and checks that the bytes match, as the binaries job already does.

## Steps

1. **Binaries:** the x86_64 Linux binaries are built in `pallet-rust`, and CI checks that two builds match. Done in the first PR.
2. **Packages:** libtirpc, device-mapper and libcryptsetup, erofs-utils, systemd, the kernel, OpenZFS, the NFS server and smartctl. Each one is built and checked in CI.
3. **Image:** assembly, then the existing boot test (`image/test.sh`) against the StageX image, alongside the Debian one.
4. **Updates:** the existing A/B update and rollback test (`image/update-test.sh`) passes on the StageX image.
5. **Switch:** releases ship the StageX image. mkosi and the Debian configuration are removed.
6. **Secure Boot:** opt-in, and tested both ways. Every build is signed and boots with Secure Boot off; a user who wants it trusts our key in their firmware and turns it on. Either way, the kernel only loads modules we signed.

## Limits

- **arm64:** StageX publishes `pallet-rust` and the core packages for amd64 only. Talos runs a fork for other architectures. The image is x86_64 until that changes, and the arm64 binaries stay on rustup.
- **Unpackaged dependencies:** any new dependency StageX doesn't package becomes one more package we build.
