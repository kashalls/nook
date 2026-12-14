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
| musl, OpenSSL, zlib, xz, libffi, attr, acl, libcap, util-linux, elfutils, kmod, libaio, json-c, argon2, tpm2-tss, gpg, e2fsprogs, dosfstools | StageX packages |
| Kernel | **Ours.** Our config, with module signing by our key and lockdown. |
| OpenZFS 2.4.5 (supports Linux 4.18 to 7.3) | **Ours**, built against our kernel. The module is signed. |
| systemd | **Ours**, with these turned on: systemd-boot and the stub, `repart`, `sysupdate`, `veritysetup`, `tmpfiles`, `networkd`, `resolved`, TPM2, OpenSSL |
| libcryptsetup (and device-mapper from lvm2) | **Ours.** systemd-veritysetup needs it. |
| libtirpc | **Ours.** OpenZFS needs it on musl. |
| erofs-utils | **Ours.** It builds the read-only `/usr`. |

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
2. **Initrd.** Build it from the same packages: systemd, `repart`, `veritysetup`, and the erofs and dm-verity modules.
3. **UKI.** Add the kernel, initrd, command line and os-release to `systemd-stub` as sections, with `objcopy`. This avoids needing `ukify` and its Python dependencies.
4. **Disk.** Run `systemd-repart` with the same definitions as `image/mkosi.repart` to build the erofs `/usr`, its verity hash and signature partitions, and the ESP.
5. **Sign.** Sign systemd-boot and the UKI with `systemd-sbsign`.
6. **Output.** Write the same files mkosi writes today: `tarn_<v>.raw.xz`, the split `usr` partitions and `tarn_<v>.efi`. That way `image/test.sh`, `image/update-test.sh` and the release workflow work unchanged.

Signing keys reach the build as BuildKit secrets, never as layers.

## Reproducibility and signatures

Signing and reproducibility pull against each other:

- **Kernel's default.** It makes a random module-signing key on every build, so no two builds match.
- **Our approach.** We use a long-lived module key, held with the other release keys in the `release` environment, so a release build is signed the same way each time.
- **Checking a rebuild.** Someone rebuilding without our keys compares the unsigned outputs, or strips the signatures before comparing.
- **CI.** It builds twice and checks that the bytes match, as the binaries job already does.

## Steps

1. **Binaries:** the x86_64 Linux binaries are built in `pallet-rust`, and CI checks that two builds match. Done in the first PR.
2. **Packages:** libtirpc, device-mapper and libcryptsetup, erofs-utils, systemd, the kernel and OpenZFS. Each one is built and checked in CI.
3. **Image:** assembly, then the existing boot test (`image/test.sh`) against the StageX image, alongside the Debian one.
4. **Updates:** the existing A/B update and rollback test (`image/update-test.sh`) passes on the StageX image.
5. **Switch:** releases ship the StageX image. mkosi and the Debian configuration are removed.
6. **Secure Boot:** opt-in, and tested both ways. Every build is signed and boots with Secure Boot off; a user who wants it trusts our key in their firmware and turns it on. Either way, the kernel only loads modules we signed.

## Limits

- **arm64:** StageX publishes `pallet-rust` and the core packages for amd64 only. Talos runs a fork for other architectures. The image is x86_64 until that changes, and the arm64 binaries stay on rustup.
- **Unpackaged dependencies:** any new dependency StageX doesn't package becomes one more package we build.
