# The Tarn host image: what we need

This is the image's original design. After v0.2.0 the image is built on StageX rather than with mkosi on Debian: see [stagex.md](stagex.md). The layout, signing, updates and rollback described here are unchanged.

The control plane (`tarnd`, `tarn-helper`, `tarnctl`) runs today on any Linux host with ZFS, under the systemd units in `dist/systemd`. This document lists what it takes to turn that into an installable, immutable, self-updating image, and proposes answers to the design doc's open questions on build system, ZFS distribution and init.

## Proposal in one paragraph

Build the image with **mkosi** on **Debian trixie**, boot it with **systemd-boot** and a signed **UKI**, keep `/usr` on a **dm-verity** partition with an A/B pair, update with **systemd-sysupdate** and roll back with **automatic boot assessment**. Use **systemd** as init, since the daemons already depend on it (credentials, sysusers, sandboxing). Build **ZFS from OpenZFS source against the image's own kernel** in the image build and bake it into the signed `/usr`, so the kernel and module can only ever ship together. ParticleOS (systemd's own mkosi-built immutable OS) is the closest existing reference for this exact stack.

## Decisions

### Build system: mkosi

- mkosi builds Debian, Ubuntu, Fedora, Arch and others. It produces `disk` (GPT through systemd-repart), `uki`, `sysext`, `esp` and `oci` outputs. It handles verity, Secure Boot signing and UKIs, and boots the result with `mkosi vm`. The latest release is v27.1. A `setup-mkosi` GitHub Action exists, and mkosi builds unprivileged in a user namespace, so it fits the public runners.
- ParticleOS builds with mkosi on Arch, Fedora, Debian or Ubuntu. It uses signed dm-verity, UKIs, Secure Boot with the user's own keys (`mkosi genkey`) and sysupdate. We can copy its layout rather than invent one.
- Rejected:
  - Talos's tooling: an upstream we don't control. Its ZFS is a system extension tied to Talos versions.
  - Buildroot: the most work, and every package would be ours to maintain.

### Base distribution: Debian trixie

- Debian ships ZFS only as DKMS source in `contrib` (`zfs-dkms` 2.3.9 in trixie). Ubuntu ships prebuilt modules; Canonical's 2016 legal review concluded that this is allowed. We don't want to depend on either distribution's module: see ZFS below.
- Debian gives us a stable kernel, systemd, containerd and Samba/NFS userland on a long support cycle, without needing anyone's prebuilt ZFS. Ubuntu is the fallback if we decide to rely on a prebuilt module after all.

### ZFS: build it ourselves, bake it into `/usr`

- Build the latest OpenZFS release (currently 2.4.5, which supports Linux 4.18 to 7.3) in mkosi's build stage, against the exact kernel headers of the image, and install the module and utilities into `/usr`. They are covered by the same verity hash and signature as the rest of the OS, and no DKMS build ever runs on the host.
- This is what Talos does with its ZFS extension: extensions are baked into the boot image at install or upgrade time, never added on a running node. It removes the runtime module loading and version matching a sysext would need, and a kernel/ZFS mismatch can't exist.
- The CDDL module and the GPL kernel stay separate files built from their own sources; we distribute both, as Ubuntu does. The design doc's more conservative "separate extension" route is still possible later, but it would only change how the files are packaged, not the license question.
- The data pools are never on the boot device, so ZFS isn't needed in the initrd; it only has to load before `tarn-helper` starts.

### Init: systemd

Already a dependency:

- `LoadCredential=` for keys;
- `sysusers` for the `tarn` user;
- the sandboxing in the units.

Below are the other parts of systemd the image needs. Writing our own PID 1 would only re-implement them.

- **systemd-repart:** creates the B slot and `/var` on first boot. It grows partitions but never deletes or moves them, and it supports factory reset.
- **systemd-sysupdate:** A/B updates.
  - Writes the new version into the inactive slot.
  - Downloads are checked against a GPG-signed `SHA256SUMS`.
  - Writes the UKI with a boot-counting file name.
  - Provides `update`, `list`, `vacuum` and `reboot` verbs.
  - systemd marks it as experimental.
- **systemd-boot automatic boot assessment:** the UKI is named `tarn_<v>+3.efi`. `systemd-bless-boot` marks it good once `boot-complete.target` is reached. When the tries run out, the loader falls back to the previous version.

### Kernel hardening

The kernel command line and sysctls follow what Talos applies, from the Kernel Self Protection Project's recommendations:

- **Command line:**
  - `init_on_alloc=1`, `slab_nomerge` and `pti=on` harden memory allocation and page tables.
  - `consoleblank=0` keeps the console dashboard from going dark after ten minutes.
  - `printk.devkmsg=on` stops log lines written to `/dev/kmsg` from being rate-limited away.
- **Sysctls (`/usr/lib/sysctl.d/50-tarn.conf`):**
  - Kernel pointers and dmesg are hidden from unprivileged users; so are perf, ptrace beyond a process's children, unprivileged BPF and userfaultfd.
  - User namespaces are off; nothing on the host uses them.
  - Hard and symbolic links, FIFOs and files in sticky directories get the `fs.protected_*` checks.
  - A panic reboots after ten seconds, so an unattended host comes back, and boot counting rolls back a version that keeps panicking.

The image test checks the command line and that every sysctl applied.

## Disk layout

Following the Discoverable Partitions Specification, so systemd finds everything without an fstab:

| Partition | Contents | Created |
| --- | --- | --- |
| ESP | systemd-boot, UKIs (kernel, initrd, command line with the `usr` root hash), first-boot credentials | at install |
| `usr` A / B | the OS: kernel modules, systemd, containerd, Tarn binaries, read-only | A at install, B by repart on first boot |
| `usr-verity` A / B, `usr-verity-sig` A / B | dm-verity hashes and their signature | with each `usr` |
| `var` | `/var/lib/tarn` (config generations), `/var/lib/containerd`, logs | repart on first boot, grown to fill the disk |
| root | tmpfs, populated from `/usr` | every boot |

This maps the design doc's `STATE` and `EPHEMERAL` onto a single `var`. Splitting them back out is one more repart file if we want `EPHEMERAL` to be wipeable on its own.

## Boot health gate

Updates install their UKI with three tries (`tarn_<v>+3.efi`), and the boot counts down on each attempt. `tarn-healthy.service` runs `tarn-health` before `boot-complete.target`. The check passes only when all of the following hold within 90 seconds:

- `tarnd` is listening;
- the ZFS module is loaded;
- every pool in the last applied config is imported, as `tarn-helper` reports it.

If the check passes, `systemd-bless-boot` renames the UKI to `tarn_<v>.efi` and that version is trusted from then on. If it fails, `tarn-unhealthy.service` acts according to the boot:

- **A trial boot of a new version:** it marks the boot bad at once, rather than spending the remaining tries, and reboots. systemd-boot then starts the previous version.
- **A version that's already trusted:** it stays up. A pool missing because a disk died must not cause a reboot loop.

Boot counting still covers a version that never reaches userspace at all.

Nothing updates by itself: an admin asks for it through the API (below).

The design doc also calls for a ZFS feature check: refuse an update whose ZFS can't read every enabled pool feature. That runs in the helper before it calls sysupdate. The new image publishes its supported feature list alongside its artifacts.

## Provisioning: the bootstrap problem

A fresh image has no PKI, and `tarnd` won't start without one. Options:

1. **Install-time injection (chosen, built in step 3).** `tarnctl image prepare <image or disk> --pki ./pki` checks that the server certificate comes from the CA and matches its key, then writes the certificate, key and CA onto the image's ESP under `/tarn/provision/`. It never copies `ca-key.pem`. The ESP is the only partition that exists before first boot, because the root partition is created then. It is FAT, which `tarnctl` writes itself, so preparing works the same on macOS, Windows and Linux.
   - On first boot, `tarn-provision.service` seals each file into `/etc/credstore.encrypted/` with `systemd-creds encrypt`. It uses `--with-key=host+tpm2` when `systemd-analyze has-tpm2` says the TPM is fully usable, and `host` otherwise. It then shreds the plain copies; FAT overwrites file data in place, so nothing readable is left. `tarnd` and `tarn-helper` pick the credentials up with `ImportCredential=tarn.*`.
   - The plain server key sits on the ESP from `prepare` until first boot. Anyone holding the disk in that window can read it.
   - Until the root partition is encrypted, a `host`-only credential protects nothing against someone holding the disk, because the host key sits next to it. With a TPM, the disk alone is not enough.
   - **Spike finding: ESP credentials don't fit.** systemd-stub does load `*.cred` files from `/loader/credentials/` and `<uki>.efi.extra.d/` on the ESP. But they are meant to be encrypted, and a machine preparing the install can't encrypt them for the target: the target's host key doesn't exist yet, and its TPM isn't reachable. The only alternative is the null key. Under the default `systemd.credentials_boot_policy=relaxed`, null-key credentials are refused once Secure Boot is on and a TPM is present, which is exactly the setup we want.
2. **Maintenance mode.** On first boot without credentials, `tarnd` generates its own key, shows its fingerprint on the console, and accepts one CA, trusting the first use (the way Talos's insecure mode works). Easier to use, but someone on the LAN can race you to it.

Network: DHCP on every wired interface by default through systemd-networkd. A `network:` section in the Tarn config comes later.

## Keys we need to hold

| Key | Secret | Public half | Signs | Used by |
| --- | --- | --- | --- | --- |
| Image key (RSA 2048, X.509) | `IMAGE_SIGNING_KEY` | `image/keys/tarn-image.crt` | systemd-boot, UKIs, the `usr` verity signature and each UKI's expected PCR 11 values | firmware, when the user turns Secure Boot on; the TPM, which unseals the credentials only under a UKI it signed |
| Update key (OpenPGP, ed25519) | `UPDATE_SIGNING_KEY` | `image/keys/tarn-updates.asc` | `SHA256SUMS` of each release | systemd-sysupdate, through the keyring baked into every image |
| Module key (RSA 4096, X.509) | `MODULE_SIGNING_KEY` | `image/keys/tarn-module.crt` | every kernel module a release ships | the kernel, which loads no module without a signature it trusts |

- One X.509 key serves both Secure Boot and verity, as mkosi's defaults do. Until the boot verifies the verity signature itself, the trust in `/usr` comes from the `usrhash=` inside the signed UKI.
- None of them can be keyless like the CLI's Sigstore signing: firmware, sysupdate and the kernel need a long-lived key. They live in the secrets of the `release` environment, which only tag builds can use, with an offline backup. `image/keys/generate.sh` makes the image and update keys, and `image/keys/generate-module-key.sh` the module key.
- Users enroll the Secure Boot key themselves, or run with Secure Boot off. Getting a Microsoft-signed shim is out of reach for now.
- Hosts installed with v0.2.0 or earlier should stay with Secure Boot off. Their systemd (257) sealed the credentials to PCR 7, the Secure Boot state, as well as to the signed PCR 11 values, and updates don't seal them again. Turning Secure Boot on changes PCR 7, so the TPM no longer unseals them, and tarnd and tarn-helper don't start until the host is provisioned again. Hosts installed later seal to the signed PCR 11 values alone, which Secure Boot doesn't change.
- As with ParticleOS, a user can rebuild and sign with their own keys.

## API work

Built in step 5:

- **RPCs:** `Updates` (read role), `Upgrade` and `Reboot` (admin role).
  - `Updates` reports the running version, the newest version offered, the installed versions, this boot's ID and the state of the last upgrade.
- **The helper runs the upgrade through systemd.**
  - It checks what is installed and offered with `systemd-sysupdate --offline list` and `check-new`, each in a transient unit (`systemd-run --wait --pipe`). Its own sandbox has no network.
  - It installs by starting `tarn-update@<version>.service`, which requires `boot-complete.target`, so a host only updates from a boot that passes its health check.
  - It reboots with `systemctl reboot`.
- **ZFS feature check:** a pool with a feature enabled that an older OpenZFS doesn't know can't be imported by it, and `zpool upgrade` can't be undone. So before rebooting into a newer installed version, the helper checks every imported pool's enabled and active features against the list that version supports.
  - Each image build publishes that list as `tarn_<version>.zfs-features`, taken from OpenZFS's own `compatibility.d` list for its release; the image also carries its own copy in `/usr/share/tarn/zfs-features`.
  - sysupdate installs it next to the rest of the version (`30-zfs-features.transfer`), into `/var/lib/tarn-zfs-features`, so it's covered by the same signed `SHA256SUMS`.
  - If any feature is missing, the reboot is refused with the pool and features named, and the new version's UKI is marked bad (`+0-N`), so systemd-boot passes over it even after an unplanned reboot. A version installed by a release without this transfer has no list; the check is then skipped with a warning.
- **Signed approvals:** both changes carry one. The admin signs a digest of `upgrade <version>` or `reboot` together with the host's current boot ID, so an approval can't be replayed after the next reboot. Versions are limited to `[A-Za-z0-9._-]`, because they become unit names.
- **tarnctl commands:**
  - `tarnctl updates` shows what the host runs and what it can upgrade to.
  - `tarnctl upgrade [--to <version>] [--reboot]` installs the newest offered version, or the one given, and waits for the install to finish. With `--reboot`, it also reboots the host and waits for it to come back. If the new version failed its trial boot and the host rolled back, it says so and exits non-zero.
  - `tarnctl reboot` reboots the host.

The console shows a dashboard instead of a login prompt; there is no getty and no sshd. `tarn-console` redraws it on tty1 every five seconds, with the same renderer as `tarnctl dashboard` (the `tarn-dash` crate):

- the hostname, OS and tarnd versions, uptime, CPUs and memory;
- whether the host is healthy, by the same checks that bless a boot, and what is wrong if not;
- the `tarnctl -e` endpoint to reach the host;
- CPU and memory gauges, load, tasks, and CPU and network history;
- the default gateways and DNS servers, and each interface's state, speed, addresses and traffic;
- each pool's health and space used;
- the SHA-256 fingerprint of the server certificate, in the form `openssl x509 -noout -fingerprint -sha256 -in pki/server.pem` prints, so it can be checked against the one `tarnctl pki init` made.

Its symbols are all in the Linux console's built-in font.

It runs as `tarn` and gets only the server certificate, not its key. The kernel log also goes to the screen, and the next redraw clears it. systemd's status and the journal stay on the serial console.

Still to do:

- The ZFS feature check: refuse an update whose ZFS can't read every enabled pool feature. It needs each release to publish its supported feature list.

## CI

- **`image` job:**
  - builds with mkosi on `ubuntu-26.04`;
  - boots the image in QEMU with two extra virtual disks;
  - uses `tarnctl` from outside to create a mirror on them and a dataset;
  - reboots, and checks that the pool comes back.
- **`update` job:**
  - builds two versions;
  - updates from the first to the second;
  - checks that the boot was blessed;
  - then boots a deliberately broken third version and checks that the host falls back to the second.
- **Releases** attach these to the GitHub release, which is the `url-file` source for sysupdate:
  - the disk image;
  - the sysupdate artifacts (the `usr`, verity and signature partition images, and the UKI);
  - `SHA256SUMS` and `SHA256SUMS.gpg`.
  - **Spike finding:** systemd's download code tells curl to follow redirects, over HTTP and HTTPS only. That holds in v257 (trixie) and on main, so GitHub's release-asset redirects should work. A live test waits on the first signed release.
- x86_64 first; aarch64 after the first image boots.

## Order of work

1. Spike (`image/`): done. A mkosi image of Debian trixie with OpenZFS 2.4.5 built from source into `/usr` boots in QEMU in CI in about 7 seconds. Driven from outside with `tarnctl`, it creates a signed mirror and dataset, and the pool comes back after a hard reset. Lessons:
   - build with mkosi's Fedora tools tree;
   - point OpenZFS at the kernel's `source` and `build` trees separately, as Debian's DKMS packaging does;
   - set `systemd.firstboot=off` and mask the gettys.
2. Disk layout with verity and repart, and the `image` CI job: done. The build makes the ESP and a signed, verity-protected erofs `/usr` in slot A, labelled with the image version; the UKI pins it with `usrhash=`. On first boot, `systemd-repart` in the initrd adds an empty slot B and the root partition. `/etc` starts empty: the packages' `/etc` is kept as `/usr/share/factory/etc`, tmpfiles links back what the host needs, and presets enable only Tarn's units. CI checks the layout from outside after a clean power-off.
3. Provisioning, `tarnctl image prepare`: done. CI prepares the image, boots it with an emulated TPM (swtpm), and checks three things: all three files were sealed with `host+tpm2`, the second boot comes up from the sealed credentials, and the plain server key appears nowhere on the boot disk afterwards.
4. sysupdate, boot assessment and the health gate, plus the `update` CI job: done. CI builds 0.1.0, 0.2.0 and a 0.3.0 whose tarnd never starts, all signed with a throwaway GPG key, and serves them over HTTP to the VM. It checks two things:
   - 0.1.0 updates to 0.2.0, which is blessed (`tarn_0.2.0.efi`).
   - 0.3.0 takes over the old slot, fails its health check on its one trial boot, is marked bad (`tarn_0.3.0+0-1.efi`), and the host falls back to 0.2.0 and stays there.
5. Upgrade and reboot through the API: done, and the CI update test drives both upgrades with `tarnctl upgrade --reboot`. For the broken version, `tarnctl` reports the rollback. The ZFS feature check and the console status screen are done.
6. Release signing keys and the published update channel: built, waiting on the keys. A `v*` tag builds the image in the `release` environment and signs it:
   - systemd-boot, the UKI and the verity signature with `IMAGE_SIGNING_KEY`;
   - `SHA256SUMS` with `UPDATE_SIGNING_KEY`.
   It refuses keys that don't match the public halves committed in `image/keys/`, attests build provenance, and attaches everything to the GitHub release. sysupdate fetches updates from `releases/latest/download/` there. `image/keys/generate.sh` makes the keys. The image CI job checks that systemd-boot and the UKI verify against the key that signed them.
   - **Secure Boot is signed but not enforced.** Under Secure Boot, Debian's kernel locks down and loads only modules signed by its own built-in keys or by MOK keys added through shim; keys in the UEFI db don't count. So an enrolled db key would stop the ZFS module loading. Enforcing it needs one of:
     - building our own kernel with our module-signing key, as Talos does;
     - shipping shim and enrolling a MOK, which needs someone at the console of every host.

## Sources

- mkosi: https://github.com/systemd/mkosi, https://github.com/systemd/mkosi/blob/main/mkosi/resources/man/mkosi.1.md, https://github.com/systemd/mkosi/releases
- ParticleOS: https://github.com/systemd/particleos
- systemd-sysupdate: https://www.freedesktop.org/software/systemd/man/latest/systemd-sysupdate.html, https://www.freedesktop.org/software/systemd/man/latest/sysupdate.d.html
- Boot assessment: https://systemd.io/AUTOMATIC_BOOT_ASSESSMENT/
- systemd-repart: https://www.freedesktop.org/software/systemd/man/latest/systemd-repart.html
- Discoverable partitions: https://uapi-group.org/specifications/specs/discoverable_partitions_specification/
- OpenZFS releases: https://github.com/openzfs/zfs/releases
- Debian ZFS: https://openzfs.github.io/openzfs-docs/Getting%20Started/Debian/index.html, https://packages.debian.org/trixie/zfs-dkms
- Canonical on ZFS licensing: https://ubuntu.com/blog/zfs-licensing-and-linux
- Talos extensions: https://github.com/siderolabs/extensions, https://docs.siderolabs.com/talos/ (v1.14 system extensions)
