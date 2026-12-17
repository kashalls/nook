---
title: "Host image"
description: "The signed, immutable, self-updating OS image, and why it is built this way."
---

The control plane (`nookd`, `nook-helper`, `nookctl`) runs on any Linux host with ZFS, under the systemd units in `dist/systemd`. This document describes the image that makes it an installable, immutable, self-updating OS. How the image is built, package by package, is in [Building on StageX](./stagex.md).

## In one paragraph

The image is built from source on **StageX**, with **our own kernel** and **OpenZFS built against it** into a signed, read-only `/usr`, so the kernel and module only ever ship together. It boots with **systemd-boot** and a signed **UKI**, keeps `/usr` on a **dm-verity** partition with an A/B pair, updates with **systemd-sysupdate** and rolls back with **automatic boot assessment**. **systemd** is init, since the daemons already depend on it (credentials, sysusers, sandboxing). ParticleOS, systemd's own immutable OS, is the closest reference for this stack.

## Decisions

### Build: StageX

- StageX is bootstrapped from a tiny seed and reproducible, and every package is an OCI layer built from a Containerfile. Nook's packages and the image are built the same way, with Docker Bake, on the public runners.
- We build the kernel, systemd, OpenZFS, the NFS server and a few libraries ourselves, with the options Nook needs; everything else comes from StageX. [Building on StageX](./stagex.md) lists which.
- Rejected:
  - Talos's tooling: an upstream we don't control. Its ZFS is a system extension tied to Talos versions.
  - Buildroot: every package would be ours to maintain, with no reproducible toolchain underneath.

### Kernel: our own

- A distribution kernel under Secure Boot only loads modules its vendor signed, so the ZFS module would need the vendor's key or a shim MOK enrolled at every console. Our kernel signs every module with our own key and refuses any module without a signature it trusts, Secure Boot or not.
- The config is StageX's server config plus `stagex/packages/linux/nook.config`: module signing, lockdown, and the hardening Talos uses.
- `nook.config` also turns off what a NAS on ZFS doesn't use: cluster and network storage clients, other disk filesystems, other RAID and volume managers, SCTP, IPVS, Open vSwitch, hosting virtual machines (KVM, vhost, Xen), media drivers, old ciphers, tracing and fault injection, and 32-bit programs. Built-in code starts on every boot whether it's used or not. The build fails if any line of `nook.config` didn't take effect.
- It turns on drive bay support, for bay numbers and lights: SES for SAS and SATA disks behind an expander or backplane, and NPEM for NVMe. A SATA backplane wired straight to the mainboard (SGPIO) isn't supported.
- The console needs no GPU driver: it draws on the framebuffer the firmware sets up.
- The drivers for Intel, AMD and virtio GPUs are modules, with the firmware the first two need. udev is told not to load them: `nook-gpu@.service` does, for a GPU that a workload was given, so a host that gives none away never runs them. An optional extension would keep them off other hosts' disks, but it would have to be signed, offered, updated and rolled back in step with the OS. That isn't worth it for what they add to a download.

### ZFS: build it ourselves, bake it into `/usr`

- OpenZFS 2.4.5 (which supports Linux 4.18 to 7.3) has its modules built in the kernel's package, in the same step, and signed with the same key; its tools and libraries are a package of their own. The modules and tools are covered by the same verity hash and signature as the rest of the OS, and nothing is compiled on the host.
- This is what Talos does with its ZFS extension: extensions are baked into the boot image at install or upgrade time, never added on a running node. It removes the runtime module loading and version matching a sysext would need, and a kernel/ZFS mismatch can't exist.
- The CDDL module and the GPL kernel stay separate files built from their own sources; we distribute both, as Ubuntu does. Shipping the module as a separate extension would change how the files are packaged, not the license question.
- The data pools are never on the boot device, so ZFS isn't needed in the initrd; it only has to load before `nook-helper` starts.

### Init: systemd

Already a dependency:

- `LoadCredential=` for keys;
- `sysusers` for the `nook` user;
- the sandboxing in the units.

Below are the other parts of systemd the image uses. Writing our own PID 1 would only re-implement them.

- **systemd-repart:** creates the B slot and `/var` on first boot. It grows partitions but never deletes or moves them, and it supports factory reset.
- **systemd-sysupdate:** A/B updates.
  - Writes the new version into the inactive slot.
  - Downloads are checked against a GPG-signed `SHA256SUMS`.
  - Writes the UKI with a boot-counting file name.
  - Provides `update`, `list`, `vacuum` and `reboot` verbs.
  - systemd marks it as experimental.
- **systemd-boot automatic boot assessment:** the UKI is named `nook_<v>+3.efi`. `systemd-bless-boot` marks it good once `boot-complete.target` is reached. When the tries run out, the loader falls back to the previous version.

### Kernel hardening

The kernel command line and sysctls follow what Talos applies, from the Kernel Self Protection Project's recommendations:

- **Command line:**
  - `init_on_alloc=1`, `slab_nomerge` and `pti=on` harden memory allocation and page tables.
  - `consoleblank=0` keeps the console dashboard from going dark after ten minutes.
  - `printk.devkmsg=on` stops log lines written to `/dev/kmsg` from being rate-limited away.
- **Sysctls (`/usr/lib/sysctl.d/50-nook.conf`):**
  - Kernel pointers and dmesg are hidden from unprivileged users; so are perf, ptrace beyond a process's children, unprivileged BPF and userfaultfd.
  - User namespaces are limited to 256: one for each workload, and one while each of its mounts is made. Containers and Nook's own services that face the network can't make any.
  - Hard and symbolic links, FIFOs and files in sticky directories get the `fs.protected_*` checks.
  - A panic reboots after ten seconds, so an unattended host comes back, and boot counting rolls back a version that keeps panicking.

The image test checks the command line and that every sysctl applied.

## Disk layout

Following the Discoverable Partitions Specification, so systemd finds everything without an fstab:

| Partition | Contents | Created |
| --- | --- | --- |
| ESP | systemd-boot, UKIs (kernel, initrd, command line with the `usr` root hash), first-boot credentials | at install |
| `usr` A / B | the OS: kernel and modules, ZFS, systemd, the NFS server, Nook's binaries; erofs, read-only, 2G | A at install, B by repart on first boot |
| `usr-verity` A / B, `usr-verity-sig` A / B | dm-verity hashes (64M) and their signature (16K) | with each `usr` |
| root | ext4: `/etc` and `/var`, so config generations, the ZFS cache file and logs; wiped by a factory reset | repart in the initrd on first boot, grown to fill the disk |

## Boot health gate

Updates install their UKI with three tries (`nook_<v>+3.efi`), and the boot counts down on each attempt. `nook-healthy.service` runs `nook-health` before `boot-complete.target`. The check passes only when all of the following hold within 90 seconds:

- `nookd` is listening;
- the ZFS module is loaded;
- every pool in the last applied config is imported, as `nook-helper` reports it.

If the check passes, `systemd-bless-boot` renames the UKI to `nook_<v>.efi` and that version is trusted from then on. If it fails, `nook-unhealthy.service` acts according to the boot:

- **A trial boot of a new version:** it marks the boot bad at once, rather than spending the remaining tries, and reboots. systemd-boot then starts the previous version.
- **A version that's already trusted:** it stays up. A pool missing because a disk died must not cause a reboot loop.

Boot counting still covers a version that never reaches userspace at all.

There is no shell in the image or the initrd, so emergency and rescue mode can't offer one, even with `SYSTEMD_SULOGIN_FORCE=1` on the kernel command line. They show the boot's warnings and errors for two minutes and reboot. A new version that keeps failing this way runs out of tries, and systemd-boot starts the previous one; a trusted version keeps rebooting.

Nothing updates by itself: an admin asks for it through the API (below).

## Maintenance mode

The UKI has two profiles: the normal one and `maintenance`, with the same kernel and initrd, and its own signed command line and signed PCR values. systemd-boot lists them as two entries, and never picks the second by itself.

- Its command line has `systemd.unit=nook-maintenance.target`. That target names the few services it starts, so a share, a workload or anything added later stays off. `zfs-import-cache.service` has a condition against it.
- `nookctl reboot --maintenance` signs its own approval. The helper sets `LoaderEntryOneShot` to the running version's entry, which systemd-boot removes when it reads it.
- The helper reads the mode from the kernel command line and refuses whatever needs a pool.
- It never blesses a trial boot, because it says nothing about the pools. It does use up one of the new version's tries.

## First boot

A fresh image has no certificates, and `nookd` won't start without them. `nookctl image prepare <image or disk> --pki ./pki` puts them there:

- It checks that the server certificate comes from the CA and matches its key, and writes the certificate, key and CA onto the image's ESP under `/nook/provision/`. It never copies `ca-key.pem`.
- The ESP is the only partition that exists before first boot. It is FAT, which `nookctl` writes itself, so this works the same on macOS, Windows and Linux.
- On first boot, `nook-provision.service` seals each file into `/etc/credstore.encrypted/` with `systemd-creds encrypt`, with the TPM if `systemd-analyze has-tpm2` says it is fully usable. It then overwrites and removes the plain copies; FAT overwrites file data in place, so nothing readable is left.
- `nookd` and `nook-helper` pick the credentials up with `ImportCredential=nook.*`.

Two limits follow from that:

- The plain server key sits on the ESP from `prepare` until first boot. Anyone holding the disk in that window can read it.
- Without a TPM, the sealed key protects nothing against someone holding the disk, because the host key sits next to it. With one, the disk alone is not enough.

Credentials that systemd-stub loads from the ESP aren't used: they would have to be encrypted for a host whose key doesn't exist yet. The null key is refused once Secure Boot is on and a TPM is present, which is exactly the setup we want.

Network: DHCP on every wired interface by default through systemd-networkd, until `host.network` in the Nook config says otherwise.

## Keys

| Key | Secret | Public half | Signs | Used by |
| --- | --- | --- | --- | --- |
| Image key (RSA 2048, X.509) | `IMAGE_SIGNING_KEY` | `image/keys/tarn-image.crt` | systemd-boot, UKIs, the `usr` verity signature and each UKI's expected PCR 11 values | firmware, when the user turns Secure Boot on; the TPM, which unseals the credentials only under a UKI it signed |
| Update key (OpenPGP, ed25519) | `UPDATE_SIGNING_KEY` | `image/keys/tarn-updates.asc` | `SHA256SUMS` of each release | systemd-sysupdate, through the keyring baked into every image |
| Module key (RSA 4096, X.509) | `MODULE_SIGNING_KEY` | `image/keys/tarn-module.crt` | every kernel module a release ships | the kernel, which loads no module without a signature it trusts |

- One X.509 key serves Secure Boot, verity and the PCR policy. Until the boot verifies the verity signature itself, the trust in `/usr` comes from the `usrhash=` inside the signed UKI.
- None of them can be keyless like the CLI's Sigstore signing: firmware, sysupdate and the kernel need a long-lived key. They live in the secrets of the `release` environment, which only tag builds can use, with an offline backup. `image/keys/generate.sh` makes the image and update keys, and `image/keys/generate-module-key.sh` the module key.
- Users enroll the Secure Boot key themselves, or run with Secure Boot off. Getting a Microsoft-signed shim is out of reach for now.
- As with ParticleOS, a user can rebuild and sign with their own keys.

## Updates over the API

- **RPCs:** `Updates` (read role), `Upgrade` and `Reboot` (admin role).
  - `Updates` reports the running version, the newest version offered, the installed versions, this boot's ID and the state of the last upgrade.
- **The helper runs the upgrade through systemd.**
  - It checks what is installed and offered with `systemd-sysupdate --offline list` and `check-new`, each in a transient oneshot unit, since its own sandbox has no network. The output comes back through files in `/run/nook`, because the image has no D-Bus broker for `systemd-run --pipe`.
  - It installs by starting `nook-update@<version>.service`, which requires `boot-complete.target`, so a host only updates from a boot that passes its health check.
  - It reboots with `systemctl reboot`.
- **ZFS feature check:** a pool with a feature enabled that an older OpenZFS doesn't know can't be imported by it, and `zpool upgrade` can't be undone. So before rebooting into a newer installed version, the helper checks every imported pool's enabled and active features against the list that version supports.
  - Each image build publishes that list as `nook-os_<version>.zfs-features`, taken from OpenZFS's own `compatibility.d` list for its release; the image also carries its own copy in `/usr/share/nook/zfs-features`.
  - sysupdate installs it next to the rest of the version (`30-zfs-features.transfer`), into `/var/lib/nook-zfs-features`, so it's covered by the same signed `SHA256SUMS`.
  - If any feature is missing, the reboot is refused with the pool and features named, and the new version's UKI is marked bad (`+0-N`), so systemd-boot passes over it even after an unplanned reboot. A version installed by a release without this transfer has no list; the check is then skipped with a warning.
- **Signed approvals:** both changes carry one. The admin signs a digest of `upgrade <version>` or `reboot` together with the host's current boot ID, so an approval can't be replayed after the next reboot. Versions are limited to `[A-Za-z0-9._-]`, because they become unit names.
- **nookctl commands:**
  - `nookctl updates` shows what the host runs and what it can upgrade to.
  - `nookctl upgrade [--to <version>] [--reboot]` installs the newest offered version, or the one given, and waits for the install to finish. With `--reboot`, it also reboots the host and waits for it to come back. If the new version failed its trial boot and the host rolled back, it says so and exits non-zero.
  - `nookctl reboot` reboots the host.

## Console

The host's screen shows a dashboard instead of a login prompt; there is no getty and no sshd. `nook-console` redraws it on tty1 every five seconds, with the same renderer as `nookctl dashboard`. It adds what you need to reach the host: the `nookctl -e` endpoint, and the SHA-256 fingerprint of the server certificate, in the form `openssl x509 -noout -fingerprint -sha256 -in pki/server.pem` prints. Its symbols are all in the Linux console's built-in font.

It runs as `nook` and gets only the server certificate, not its key. The kernel log also goes to the screen, and the next redraw clears it. systemd's status and the journal stay on the serial console.

## Version names

Releases up to v0.3.0-rc.3 have the project's old name, Tarn, in their files, and their hosts' transfer definitions match only that. They are never offered a newer release: they reinstall. On a host, partitions and UKIs are named `nook_<v>`. How a pre-release's version is spelled is under [Pre-releases](./ci.mdx#pre-releases).

systemd's download code follows redirects over HTTP and HTTPS only, so GitHub's release files work as a source. It checks the server against StageX's `core-ca-certificates`, which `/etc/ssl` links to in `/usr`, so an update refreshes it.

## Limits

- **x86_64 only,** because StageX builds amd64 only.
- **Secure Boot on real firmware** is untested. CI boots with it on in OVMF, trusting only the image's key.

## Sources

- StageX: https://stagex.tools/
- ParticleOS: https://github.com/systemd/particleos
- systemd-sysupdate: https://www.freedesktop.org/software/systemd/man/latest/systemd-sysupdate.html, https://www.freedesktop.org/software/systemd/man/latest/sysupdate.d.html
- Boot assessment: https://systemd.io/AUTOMATIC_BOOT_ASSESSMENT/
- systemd-repart: https://www.freedesktop.org/software/systemd/man/latest/systemd-repart.html
- Discoverable partitions: https://uapi-group.org/specifications/specs/discoverable_partitions_specification/
- OpenZFS releases: https://github.com/openzfs/zfs/releases
- Canonical on ZFS licensing: https://ubuntu.com/blog/zfs-licensing-and-linux
- Talos extensions: https://github.com/siderolabs/extensions, https://docs.siderolabs.com/talos/ (v1.14 system extensions)
