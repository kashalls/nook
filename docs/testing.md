# Trying a Tarn release in a VM or on hardware

This walks through installing a release on a virtual machine or a spare computer, building a pool, sharing it over NFS, and checking what M2 added: events, SMART, scrubs, snapshot policies, alert rules and log shipping. Everything happens from your workstation through `tarnctl`: the host has no shell, no SSH and no login prompt.

## What you need

- A workstation with `tarnctl`, on Linux, macOS or Windows.
- For a VM: QEMU with KVM and OVMF (UEFI) on Linux, or Proxmox, libvirt or anything else that boots UEFI. 2 CPUs, 2 GiB of memory, a boot disk of 8 GiB or more, and at least two blank data disks.
- For hardware: an x86-64 machine that boots UEFI, a boot disk for Tarn alone (it is wiped), and the disks for the pool. Data disks are never touched until a config names them.
- **Secure Boot off.** Releases sign the kernel, its modules and ZFS with our own keys, but booting with Secure Boot on isn't tested yet. See [image.md](image.md#keys-we-need-to-hold).

## 1. Download and check the release

From the [releases page](https://github.com/kashalls/tarn/releases), take the newest release's `tarn-os_<version>.raw.xz`, `SHA256SUMS`, `SHA256SUMS.gpg`, and the `tarnctl` archive for your workstation.

```sh
gpg --import image/keys/tarn-updates.asc        # from this repository
gpg --verify SHA256SUMS.gpg SHA256SUMS
sha256sum --ignore-missing -c SHA256SUMS
gh attestation verify tarn-os_<version>.raw.xz -R kashalls/tarn   # build provenance
tar xzf tarnctl-<target>.tar.gz                 # .zip on Windows
```

## 2. Make the keys

Everything the host trusts comes from a CA you hold. Name the host by the address you will reach it at. For a VM with a forwarded port that is `localhost`; on a LAN it is the host's DNS name or IP address, and you can repeat `--san` for several.

```sh
tarnctl pki init -o ./pki --san localhost        # or --san nas.lan --san 10.0.10.40
```

This writes the CA, the host's server certificate, an admin client certificate, and a `tarnctl` context that uses them. Keep `pki/ca-key.pem` offline: it is what lets you issue more certificates, and nothing else needs it.

## 3. Prepare the image

```sh
xz -d tarn-os_<version>.raw.xz
tarnctl image prepare tarn-os_<version>.raw --pki ./pki
```

`prepare` puts the server certificate, its key and the CA on the image's EFI partition. On first boot the host seals them with its TPM, or with a host key when there is no TPM, and destroys the plain copies. It never copies `ca-key.pem`.

## 4a. Boot it in a VM

The root partition is created on first boot in the free space after the image, so give the boot disk room:

```sh
truncate -s 16G tarn-os_<version>.raw
for i in 0 1; do truncate -s 8G data$i.img; done
cp /usr/share/OVMF/OVMF_VARS_4M.fd vars.fd
qemu-system-x86_64 \
    -machine q35,accel=kvm -cpu host -smp 2 -m 2048 \
    -drive if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd \
    -drive if=pflash,format=raw,file=vars.fd \
    -drive if=virtio,format=raw,file=tarn-os_<version>.raw \
    -device virtio-scsi-pci,id=scsi \
    -drive if=none,id=d0,format=raw,file=data0.img \
    -device scsi-hd,drive=d0,serial=DATA0,wwn=0x5000c50000000001 \
    -drive if=none,id=d1,format=raw,file=data1.img \
    -device scsi-hd,drive=d1,serial=DATA1,wwn=0x5000c50000000002 \
    -nic user,model=virtio-net-pci,hostfwd=tcp:127.0.0.1:51000-:51000,hostfwd=tcp:127.0.0.1:9273-:9273,hostfwd=tcp:127.0.0.1:2049-:2049 \
    -monitor stdio
```

The data disks get serial numbers and WWNs because a Tarn config names disks by them, never by `/dev/sdX`. In Proxmox, set `serial=` on each data disk; in libvirt, `<serial>` and `<wwn>`. With swtpm you can add a TPM; the CI test does (see `vm()` in [`image/lib.sh`](../image/lib.sh)).

The console shows a status screen: version, addresses, pool health and the server certificate's fingerprint. The first boot takes a little longer, while the host creates its root partition.

## 4b. Boot it on hardware

Write the prepared image to the boot disk from another machine, with `dd` or an image writer such as balenaEtcher or Rufus in DD mode:

```sh
sudo dd if=tarn-os_<version>.raw of=/dev/<boot disk> bs=4M conv=fsync status=progress
```

Boot it with UEFI and Secure Boot off. The root partition grows into the rest of the boot disk. Every wired interface takes an address by DHCP until a config says otherwise; the console shows them.

## 5. Connect

```sh
tarnctl version          # in a VM: tarnctl -e localhost:51000 version
tarnctl disks
tarnctl dashboard        # l for the disk layout, q to quit
```

`pki init` made a context pointing at the first `--san`, so on a LAN no `-e` is needed.

## 6. Build a pool

Use the serials `tarnctl disks` shows. This config makes a mirror and a dataset, keeps snapshots, and ships logs to your workstation.

```yaml
version: v1alpha1
host:
  hostname: tarn-test
  logging:
    destinations:
      - endpoint: "tcp://<workstation address>:5170"
        format: json_lines
storage:
  pools:
    - name: tank
      mode: create
      layout: mirror
      disks: [ { serial: DATA0 }, { serial: DATA1 } ]
  datasets:
    - name: tank/media
      properties: { recordsize: 1M, compression: zstd }
      owner: { uid: 1000, gid: 1000, mode: "0775" }
  snapshotPolicies:
    - { name: media, datasets: [tank/media], keep: { hourly: 24, daily: 7 } }
shares:
  nfs:
    - dataset: tank/media
      clients: [ { hosts: "<workstation address or LAN range>", access: rw, insecure: true } ]
```

In a VM, the workstation's address as the guest sees it is `10.0.2.2`. Set the owner's uid and gid to your own on the workstation (`id -u`, `id -g`) so you can write to the share.

```sh
tarnctl validate -f tarn.yaml
tarnctl plan -f tarn.yaml                    # what would change; changes nothing
tarnctl apply -f tarn.yaml --approve <hash>  # the hash plan printed
tarnctl pools
```

Creating a pool destroys what is on its disks, so it needs approval. If a disk has old partitions or filesystems, the plan says so and is blocked until the config lists the disk under `storage.wipe`.

## 7. What to check

**Logs.** The host has no shell, so log shipping is how you read its journal. Start a listener on the workstation before you apply, such as `nc -lk 5170` or `socat -u TCP-LISTEN:5170,fork,reuseaddr STDOUT`. Each line is one journal entry as JSON, starting with everything since boot. For a syslog server or SIEM, use `format: rfc5424`, and `tls://` with `ca:` set to the CA that signed the server's certificate.

**Events.** `tarnctl events -f` follows what happens. Applying the config shows `config generation 1 applied`, then the new pool and its disks within about 10 seconds.

**A pulled disk.** In QEMU's monitor, `device_del` one data disk; in Proxmox, detach it; on hardware, pull it. Within about 10 seconds `tarnctl events -f` shows the disk removed from the pool and the device REMOVED, both critical, and the pool going DEGRADED. The dashboard shows it too. Put the disk back and use `tarnctl pools` to watch the pool.

**Drive bays.** On hardware whose bays the kernel knows, `tarnctl disks` shows each disk's bay, and `tarnctl disks locate <disk>` turns on its locate light until you run it again with `--off`. The fault light of a disk that fails its SMART check or that ZFS reports as faulted comes on within about 15 seconds. It stays on if the disk disappears, and goes off when the disk recovers, is replaced, or another disk is put in the bay.

**Replacing a disk.** Attach the new disk, find its serial with `tarnctl disks`, and put it in the old one's place in the pool's `disks` list. `tarnctl plan -f tarn.yaml` shows which device it replaces, and applying that needs approval. A new disk that already holds data also has to be named in `storage.wipe`. `tarnctl pools` shows the resilver, and the old disk leaves the pool when it finishes. With several disks swapped at once, they pair up in order.

**NFS.** Mount the share and write to it as yourself:

```sh
sudo mount -t nfs4 <host>:/tank/media /mnt          # in a VM: -o port=2049 127.0.0.1:/tank/media
touch /mnt/hello && ls -ln /mnt
```

The top directory belongs to the `owner` uid and gid. Root on the client is squashed to `nobody` unless the client sets `squash: none`. `insecure: true` is needed for macOS clients and for QEMU's port forwarding, which both connect from ports above 1024.

**Scrubs.** `tarn-helper` scrubs a pool that has never been scrubbed at its next hourly check, then every 30 days. `tarnctl pools` shows the last scan, and the events show it starting and finishing if they catch it running.

**Power button.** Pressing it, or sending an ACPI power-off from the hypervisor (`virsh shutdown`, or `system_powerdown` in the QEMU monitor), shuts the host down cleanly: `tarn-helper` logs `power button pressed: powering off`.

**Snapshots.** Hourly and daily snapshots of `tank/media` appear as `tank/media@tarn-hourly-<time>` and `tank/media@tarn-daily-<time>`. `tarnctl` can't list snapshots yet.

**Metrics and SMART.** Issue a scrape-only certificate and read the metrics:

```sh
tarnctl pki client --ca-key pki/ca-key.pem --name prometheus --role metrics -o ./prom
curl -s --cacert pki/ca.pem --cert prom/prometheus.pem --key prom/prometheus-key.pem \
    https://localhost:9273/metrics | grep -E 'tarn_(pool|disk_(temperature|smart))'
```

curl needs OpenSSL 3.5 or later for the host's ML-DSA certificate. On hardware, `tarnctl disks` and the dashboard show each disk's health and temperature within five minutes of boot, and `tarnctl events -f` reports a disk that fails its health check, gains unreadable sectors or reaches 55°C (70°C for NVMe). QEMU's SCSI disks report no SMART, so in a VM the HEALTH column shows `-`.

**Alert rules.** Point Prometheus at the host with the scrape job in the [README](../README.md) and load [`dist/prometheus/tarn-rules.yaml`](../dist/prometheus/tarn-rules.yaml). Pulling a disk fires `TarnPoolUnhealthy` and `TarnDeviceUnhealthy` after a minute.

**Reboots and updates.** `tarnctl reboot` needs the admin certificate. After a reboot the pool is imported again and `tarnctl plan -f tarn.yaml` shows no changes. `tarnctl updates` shows newer releases, and `tarnctl upgrade` installs one into the other slot. A version that doesn't come up healthy is rolled back by itself.

**Losing the boot disk.** The config and the data disks are enough to rebuild a host, so keep a copy of the config off it: `tarnctl config get > saved.yaml`. To rebuild, prepare a fresh image with the same keys or new ones and boot it with the data disks attached. `tarnctl plan -f saved.yaml` refuses to create a pool that's already on the disks and prints the `mode: import` and `guid:` to set. After that, one `tarnctl apply` brings back the pool, its datasets and the shares. CI does this on every image change.

## Not built yet

- SMB, workloads and dataset bindings; `identity` in the config is checked but not applied, so owners are raw uids and gids.
- Adding a disk to a pool through the API.
- Listing snapshots, and snapshot events.
- Kerberos for NFS.
- Client certificates for log shipping, and UDP syslog.
- Secure Boot with ZFS loaded.

## When something goes wrong

- The console's status screen shows the host's addresses, health problems and fingerprint.
- Log shipping is the way to read the journal; set it up first.
- `tarnctl plan` explains why a plan is blocked, and `tarnctl apply` exits with 2 when it is blocked and 3 when it needs approval.
- Open an issue with the plan output, `tarnctl events`, and the shipped log lines around the problem.
