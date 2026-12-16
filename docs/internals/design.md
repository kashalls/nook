---
title: "Design"
description: "Why Nook exists, how it is put together, and where it is going."
---

> This is the design, not a description of what ships: the [config reference](../reference/config.mdx) has the fields that exist today. The daemons were built under other names. `nookd` is `apid` plus the event and metrics side of `healthd`; the root `nook-helper` covers `configd`, `storaged`, `healthd`'s disk checks and `supervisor`, and drives ZFS through its command-line tools. The root filesystem is erofs.

## Summary

Nook is a NAS operating system built the way Talos builds a Kubernetes node. The host is an immutable image with no shell, managed only through an authenticated API and a declarative config file. The host owns exactly three things: **disks, ZFS and identity**. Everything else, file sharing included, runs as containers: first-party images for SMB, S3, block targets and replication, or any image you bring.

The new primitive is the **dataset binding**. A workload declares which datasets it needs, with what access, UID mapping and quota. The host creates them, mounts them and enforces them. That turns per-app snapshots, rollback of image and data together, and per-app replication into built-in features rather than scripts.

**Recommendation:** build a single-node MVP (M0 to M2 below) on a minimal image built with an existing toolchain, and dogfood it on a real raidz2 pool before writing any UI. Decide on the base build system and the ZFS distribution question (see Open questions) first: they're the only decisions that are expensive to reverse.

![Nook architecture](../architecture.svg)

## Why this doesn't exist yet

| | Immutable, API-only host | ZFS first-class | Containers are the extension model | Dataset binding |
| --- | --- | --- | --- | --- |
| Talos | yes | extension only, no pool management | yes, via Kubernetes | no |
| TrueNAS SCALE | no, mutable appliance | yes | apps, loosely coupled | partial, host paths |
| Unraid | no | optional | Docker | host paths |
| Bottlerocket, Flatcar | yes | no | yes | no |

Each piece exists somewhere. Nobody combines an immutable host, ZFS as a managed resource, and containers as the only way to add behaviour.

## Goals

- A host that can be rebuilt from its config file and its disks alone. No hidden state on the boot device that matters.
- Pools, datasets, snapshots, replication, spares and scrubs as declarative API resources, with safe handling of destructive changes.
- BYOC: any OCI image can run, with explicit, least-privilege access to datasets and devices.
- First-party images for the common jobs (SMB, S3, NFS helpers, block targets, replication receiver, UI).
- Health built in: SMART, scrub results, pool state and capacity exposed as metrics and events without extra installs.
- GitOps-friendly: config is a file you can keep in git and apply, diff and roll back.

## Non-goals

- Clustering or distributed storage (Ceph, multi-node pools). Nook is one box.
- Running Kubernetes on the host by default. It can serve storage to a cluster; it is not a cluster node.
- Non-ZFS filesystems for data pools. The boot device can use whatever is simplest.
- A VM hypervisor. Possibly later as a workload, never in the core.
- A shell, package manager or SSH on the host.

## Architecture

### Host image

- Read-only root (squashfs) with kernel, ZFS module and userspace, `crun` and the Nook daemons, built together and versioned as one unit. **The kernel and ZFS module always ship in lockstep**; there is no way to update one alone.
- Boot device partitions: two system slots (A/B), a small `STATE` partition holding the config and host identity, and an `EPHEMERAL` partition for container images and logs. Losing `EPHEMERAL` costs a re-pull, never data.
- Data pools never live on the boot device.

### Host daemons

| Daemon | Owns |
| --- | --- |
| `apid` | gRPC API over mTLS; the only way in. Every call is audit-logged. |
| `configd` | Validates config, computes a plan, applies changes in order, records generations for rollback. |
| `storaged` | Disk inventory and claiming, pool import/create, datasets, zvols, snapshots, send/receive, dataset bindings. Talks to ZFS through libzfs/ioctls, not by shelling out. |
| `healthd` | SMART polling, scrub scheduling and results, pool and capacity state, disk temperatures. Emits events and Prometheus metrics. |
| `supervisor` | Turns each workload into a systemd service that runs `crun`: fetches and packs images, applies the capability model, mounts bound datasets. See Containers. |
| `identityd` | Users, groups and UID/GID allocation shared by every workload; optional directory join. |

`knfsd` (the kernel NFS server) runs on the host as a deliberate exception: see Shares.

### Request paths

- **Config change:** `nookctl apply` sends the full config; `configd` diffs it against the live state, produces a plan, and refuses destructive steps unless the plan was approved (see Safety).
- **Workload start:** `supervisor` asks `storaged` to resolve each binding, then writes the container's OCI config with exactly those mounts, the mapped UID/GID and the granted capabilities, and systemd starts it. Nothing else from the host is visible.
- **Health:** `healthd` reads SMART and ZFS events, exports metrics on one endpoint and streams events over `apid` for alerting.

## Config model

One document, applied whole. Illustrative, field names not final:

```yaml
version: v1alpha1
host:
  hostname: tank-01
  network:
    interfaces:
      - name: enp1s0            # or mac:
        addresses: [10.0.10.40/24]
        gateways: [10.0.10.1]
        dns: [10.0.10.1]
identity:
  groups: [{ name: media, gid: 2000 }]
  users:  [{ name: media, uid: 2000, groups: [media] }]
storage:
  pools:
    - name: tank
      mode: import            # import | create; create needs an approved plan
      guid: "1234567890123456789"
      layout: raidz2
      disks:
        - wwn: "0x5000c500a1b2c3d4"
        - wwn: "0x5000c500a1b2c3d5"
      spares:
        - wwn: "0x5000c500a1b2c3d9"
      scrub: { schedule: "0 2 1 * *" }
  datasets:
    - name: tank/media
      owner: { uid: 2000, gid: 2000, mode: "0775" }
      properties: { recordsize: 1M, compression: zstd }
      quota: 20T
    - name: tank/apps
  snapshotPolicies:
    - name: hourly
      datasets: [tank/apps]
      keep: { hourly: 48, daily: 14 }   # also weekly, monthly
  replication:
    - name: offsite
      datasets: [tank/apps]
      target: { workload: zrepl-push }
workloads:
  - name: samba
    image: ghcr.io/kashalls/nook-samba:latest
    users: [media]
    capabilities: [net_bind_service, smb_passwords]
    bind:
      - dataset: tank/media
        path: /shares/media
        access: rw
    shares:
      - { name: media, path: /shares/media }
    ports: [{ host: 445, container: 445 }]
  - name: jellyfin
    image: docker.io/jellyfin/jellyfin:latest
    user: media
    bind:
      - dataset: tank/apps/jellyfin     # created on demand under tank/apps
        path: /config
        access: rw
        snapshotBeforeUpdate: true
        properties: { recordsize: 16K }
      - dataset: tank/media
        path: /media
        access: ro
    devices: [gpu.render]
    ports: [{ host: 8096, container: 8096 }]
```

## Containers

**Every service a user talks to is a container, unless the kernel itself provides it.** First-party services get no privileges that an image you bring can't have.

| On the host | Why |
| --- | --- |
| `nookd`, `nook-helper` and the console | They manage the host, containers included |
| NFS (`knfsd`) | It is part of the kernel; see Shares |
| Loading the iSCSI and NVMe-oF target modules | Only the host can load modules; a container configures the target |

SMB, S3, replication, the web UI, metrics exporters beyond the host's own, and everything you bring are containers.

### Running them

There is no container daemon. Each workload is a systemd service that starts `crun`, which sets the container up and then gets out of the way. The steps before it are services too, so each has only the rights it needs: downloading has the network but sees no disk or dataset, packing has neither, and mounting has root but reads nothing an image can shape except its description. systemd handles ordering, restarts, memory limits and logs, so workload logs reach the journal and log shipping like the host's own.

containerd and Podman do more than Nook needs: building images, managing volumes and networks, and an API of their own, with root on the host. The cost of leaving them out is that fetching and storing images is our code.

### Images

1. **Fetch.** An unprivileged process with network access but no access to disks or ZFS downloads the image. Images are always run by digest: a tag in the config is resolved when planning, and the plan shows the digest it would run. A workload can name who must have signed its image: a public key, or the workflows of a repository on GitHub, which sign through Sigstore. First-party images are signed the second way, so there is no key to hold.
2. **Pack.** A second unprivileged process, with no network, checks the signature, so that the downloader isn't trusted with it, and every layer against its digest, and writes one read-only EROFS file plus its dm-verity hash tree. `mkfs.erofs` reads layers as tar files, so nothing downloaded is ever unpacked as root. The image's own `/dev`, `/proc` and `/sys` are replaced with empty directories.
3. **Mount.** The host mounts that file through dm-verity, so the kernel checks every block it reads, and a damaged or changed image fails instead of running.

Containers can't change their image. Scratch space is a size-limited tmpfs, and anything that has to last lives in a bound dataset. An image is one file, so deleting it frees all of its space, but two images never share layers on disk.

### Isolation

The runtimes `crun`, `runc` and `youki` have all had bugs where a malicious image tricks them, through symlinks in its filesystem, into touching host files while they run as root. So the runtime gets nothing worth stealing:

- `crun` itself runs inside the workload's user namespace, as an unprivileged user on the host, in a mount namespace that holds only the image and the bound datasets.
- A small launcher of Nook's makes that namespace, becomes its root and checks that it did before it starts `crun`. systemd can enter a namespace for a service, but 259 ignored the setting without a word and ran `crun` as the host's root.
- Each workload has its own range of host UIDs. Datasets are bound with ID-mapped mounts, so files keep their real owner on disk while the container sees the user it runs as.
- Root filesystem read-only, no new privileges, a system call filter, and no capabilities unless the config grants them.
- `crun` is built without checkpoint/restore, libkrun and the WebAssembly handlers, which Nook doesn't use and which have had bugs of their own.
- Each workload has its own network namespace, reachable only on the ports its config lists. `network: host` is for apps that need broadcast or multicast, and the plan says so. Such a workload has no rights over the network, because its user namespace doesn't own it, but it does reach what listens on the host's loopback.
- That namespace belongs to the host, so even the container's root can't change its addresses or firewall. The kernel forwards its traffic, which costs far less than a proxy in user space; a step of its own sets up the link and the nftables rules, and has the right to change the network but none to files.
- A container with its own network can't reach the host's services, only its DNS resolver.
- Containers have IPv6 the way they have IPv4: a private address, translated to the host's. One of the LAN's own addresses would need the router to delegate a prefix, which many don't, and would change with it.

## Dataset bindings and the capability model

A binding is the only way a workload sees host storage. It names:

- **dataset:** existing, or created on demand under a parent the workload is allowed to create in.
- **access:** `ro` (the default) or `rw`. Read-only is enforced by a read-only bind mount, not trust.
- **identity:** the workload runs as a named Nook user; there are no raw UIDs in workload specs. A service that acts as whoever logs in to it, such as Samba, names `users` instead: it sees them under their own IDs, may switch to any of them, and gets no right over anyone else's files.
- **passwords:** set over the API with a signed approval and kept out of the config, which any admin can read back. Only a workload granted `smb_passwords` sees them, as hashes, and only those of its `users`.
- **shares:** what an SMB server offers is in the config, not in the image, so the plan shows it and names and paths are checked. A share is a folder in a binding and can't be written to unless the binding can.
- **properties and quota:** a workload may request properties (recordsize, compression) on datasets it owns, never on shared ones.

Capabilities are an allow-list per workload: `net_bind_service`, `host_network`, named devices (`gpu.render`, `disk.<wwn>` for block targets), `zfs.snapshot` on bound datasets. There is no `privileged: true`. A workload that needs raw block devices, such as an NVMe-oF target exporting zvols, gets **zvol device nodes only**, never whole disks.

GPU drivers and their firmware aren't in the base image. `gpu.render` will need an optional, signed extension per vendor, chosen in the config. Each one is built with the kernel, because the kernel only loads modules signed by its own build's key, and an update installs and rolls back the OS and its extensions together.

What bindings enable:

- **Snapshot before update:** a binding with `snapshotBeforeUpdate` has its dataset snapshotted between the old image and the new one, which is downloaded and packed before the workload stops. It is set per binding because rolling back a dataset others write to would undo their changes too. `nookctl workload rollback jellyfin` then restores both the previous image digest and the snapshot, as a plan that names what it destroys and needs approval like any other.
- **Per-app backup:** replicating a workload means its owned datasets plus its spec, so it can be restored as a unit on another Nook host.
- **Teardown:** deleting a workload never deletes its datasets. They become orphaned and are reported until explicitly removed.

## Shares

| Protocol | Where | Why |
| --- | --- | --- |
| NFS | Host (`knfsd`), exports declared in config | The kernel server can't run in a container cleanly, and userspace NFS-Ganesha trades performance and maturity for isolation. NFS is common enough to justify a host feature. Ganesha remains an optional image. |
| SMB | Container (Samba), host networking | Runs fine containerized. Needs `identityd` for consistent UIDs; directory join and idmap are the hard part. |
| S3 | Container (Garage or similar) | Ordinary app on a bound dataset. |
| iSCSI / NVMe-oF | Container with zvol device capabilities | Kernel target modules (LIO, nvmet) are loaded by the host; the container only configures them. Needs care: configfs is host-global, so only one target workload is allowed. |

### ACLs

ZFS on Linux supports POSIX ACLs; NFSv4-style ACLs on Linux exist in TrueNAS's OpenZFS builds, and their upstream status needs checking. SMB clients expect NT-style semantics. **MVP uses POSIX ACLs plus `identityd` users**, which covers homelab use; NFSv4 ACLs and AD join come later. This is the area most likely to grow without bound, so it needs a fixed scope.

## Safety

This is the part that decides whether anyone trusts it with their data.

- **Disks are claimed by WWN or serial, never by `/dev/sdX`.** A disk that isn't in the config is never touched.
- **Foreign data is never overwritten implicitly.** If a disk to be claimed has any partition table, filesystem or ZFS label, `configd` refuses unless the plan contains an explicit `wipe` entry naming that disk's serial.
- **Plan, then apply.** `nookctl plan` prints every step. Destructive steps (create, destroy, wipe, detach, adding a vdev, dataset delete, property changes that rewrite data) need `nookctl apply --approve <plan-hash>`, so a stale plan can't be applied to a changed system. Every apply that changes anything carries the admin's signature over the plan's steps, checked by the privileged helper rather than the network daemon.
- **A disk list never means two things.** A new disk among a vdev's disks replaces one; a vdev to add has its own entry in `extraVdevs`. Adding one is for good, so it must match the pool's other vdevs, and the config must name every disk the pool already has.
- **Import by GUID, never by name,** so a second pool called `tank` from another box is never imported by accident.
- **A pool's mountpoints aren't trusted.** One from another system can have datasets for `/var/lib` or `/etc`. Nook mounts only under `/<pool>`, and runs its own step at boot instead of `zfs mount -a`.
- **No automatic `zpool upgrade`.** Feature flags are only enabled by an explicit API call, after warning that older Nook releases can no longer import the pool.
- **Config generations.** Every applied config is kept; rolling back config never rolls back data.

## Updates

- A/B: the new image is written to the inactive slot and booted once on trial. If the API doesn't report healthy, with all configured pools imported, within a timeout, the bootloader returns to the old slot.
- Before staging, `storaged` checks that the new image's ZFS can read every feature enabled on every pool. If not, the update is refused.
- Workload images update independently of the host, with optional snapshots before an update.

## Recovery

No shell, but no dead ends either:

- **Maintenance mode:** booting with pools not imported. The API stays up, pools can be imported read-only, and `zpool status`-equivalent data is available.
- **Toolbox:** `nookctl toolbox` starts a first-party image containing the ZFS and disk utilities with full host access, only after an explicit API call, with a time limit, and audit-logged. This replaces the "privileged pod with host binaries mounted in" pattern people use on Talos today.
- **Rebuild:** fresh install plus config file plus existing disks must reproduce the same system. Tested in CI.

## Observability

- One Prometheus endpoint from the host: pool state, vdev errors, scrub age and result, capacity, ARC stats, SMART attributes and temperature per disk (labelled by WWN, serial and bay if known), workload restarts.
- An event stream over `apid` (disk faulted, resilver started and finished, scrub errors, spare activated) for alerting without polling. nookd looks at pools, disks and workloads every 10 seconds and publishes what changed, plus configs applied, upgrades and reboots. It asks the helper what the snapshot policies did too: each run that took or deleted any is one event, and a failure is repeated once a day while it lasts. It keeps the last 1,000 in memory, numbered from 1 each time nookd starts, and logs each one, so they also reach the journal.
- Shipped alert rules for the obvious failures: degraded pool, no hot spare, scrub older than N days, SMART pending sectors, capacity above 80%, snapshot policies that fail, a workload that is down or keeps stopping.
- Log shipping to syslog servers and SIEMs, set in the config under `host.logging.destinations`. Each destination is an endpoint over TCP, optionally TLS, in one of two formats: `rfc5424` (syslog) or `json_lines`, which suits collectors such as Vector and Fluent Bit. A small shipper in Nook follows the journal from a cursor it saves every second, so a reboot or an unreachable endpoint loses nothing; a crash can resend up to a second of entries. It sends the host's logs, kernel audit records and the event stream. TLS verifies the server against a CA in the config. Client certificates wait for a way to keep their keys out of the config, which any admin can read back. UDP syslog is left out: it drops messages silently and can't be encrypted. The image gets no syslog daemon.
- `nookctl dashboard`: a live terminal view of one host from any workstation, in the spirit of `talosctl dashboard`. It shows:
  - version, uptime, health, CPU, memory and load (the `System` RPC);
  - gateways, DNS and each interface's addresses and traffic;
  - how many workloads run, and the ones that don't;
  - pool health and capacity;
  - scrub and resilver progress;
  - per-disk state and temperature;
  - on `l`, how the disks are laid out: each pool's mirrors and other groups with a box per disk, then the disks nothing uses, the ones the host runs from and, where the enclosure reports them, empty bays;
  - recent events.
  It needs only a `read` certificate and is built from the same API calls and event stream as everything else. The host's console draws the same dashboard with the same code, with a one-line count of the disks by use instead of the disk and event lists, plus the endpoint and the server certificate's fingerprint.

## Kubernetes integration

Optional, outside the core. Existing ZFS CSI drivers assume either SSH access to the storage host or the TrueNAS API, neither of which Nook has. A small Nook CSI driver calls `apid` with a scoped client certificate to create datasets for NFS PVCs and zvols for NVMe-oF/iSCSI PVCs, and to take snapshots. The scoped certificate can only touch datasets under one parent, such as `tank/k8s`.

## First-party images

`samba`, `nfs-ganesha` (optional), `garage`, `nvmeof-target`, `iscsi-target`, `replication` (push and receive over ZFS send/receive), `ui`, `toolbox`. Each is versioned against the Nook API and published with signatures that `supervisor` can verify.

## Milestones

| | Scope | Done when |
| --- | --- | --- |
| M0 | Image builds and boots; `apid`, `storaged` read-only; import an existing pool by GUID | Existing pool imports read-only and `nookctl pool status` matches `zpool status` |
| M1 | Datasets, `identityd`, `supervisor`, bindings; NFS on host; Samba image | Media share served over SMB and NFS from a bound dataset; a test image full of hostile symlinks can't touch the host |
| M2 | `healthd`, scrubs, SMART, metrics, events; snapshot policies; `nookctl dashboard`; alert rules; log shipping | A pulled disk raises an event within a minute and shows in `nookctl dashboard`; scrub results are visible as metrics; the host's logs and events reach a syslog endpoint over TLS |
| M3 | A/B updates with trial boot and ZFS feature check; config generations | Bad update rolls back by itself; rebuild-from-config test passes |
| M4 | Pool create/replace/spare with plan approval; drive bays: each disk's bay number, fault lights and `nookctl disks locate`; replication image | Disk replacement end to end through the API on real hardware, with the failed disk's bay lit |
| M5 | CSI driver, NVMe-oF image, UI | A Kubernetes cluster runs its PVCs from Nook |

## Open questions

Questions 1 to 3 are answered in [Host image](./image.md): StageX with our own kernel, ZFS built from source and baked into the signed `/usr`, systemd as init.

1. **Base build system.** Reuse Talos's open-source build tooling (fast start, familiar model, ties to an upstream whose direction is uncertain), mkosi (systemd-oriented, well suited to image builds), or Buildroot (smallest, most work). Needs a short spike.
2. **Shipping ZFS.** ZFS is CDDL and Linux is GPL. Distributions disagree on whether shipping a prebuilt module is acceptable. Shipping it as a separately built, separately signed extension image is the conservative route. Needs a deliberate decision, not a default.
3. **Init system.** Own PID 1 (Talos model, full control, more code) or systemd (more features for free, larger surface).
4. **ACL scope** beyond POSIX for v1.
5. **UI.** First-party image only, or part of the core? Leaning image.
6. **Name.** "Nook" is a placeholder.

## Risks

- **Data-loss bugs** are fatal to trust. Mitigation: read-only first milestone, plan approval, never touching unclaimed disks, a fault-injection test rig (power loss during resilver, disks dropping mid-write) before M4 ships.
- **Kernel/ZFS lockstep** means every kernel security fix waits on OpenZFS compatibility.
- **Hardware variety** (HBAs, enclosure LEDs, bay mapping) is unbounded. Support a short, tested list.
- **Our own image handling** parses untrusted input: registry answers, manifests and layers. It runs unprivileged and is fuzzed. `crun` fixes have to ship quickly, as an OS update.
- **SMB and identity** can absorb unlimited effort. Keep it scoped.
- **Solo maintenance.** The project is only viable if the core stays small; most features should be images, not host code.
