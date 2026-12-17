---
title: "Design"
description: "Why Nook exists, how it is put together, and where it is going."
---

Nook is a NAS operating system built the way Talos builds a Kubernetes node. The host is an immutable image with no shell, managed only through an authenticated API and one config file. It owns exactly three things: **disks, ZFS and identity**. Everything else, SMB included, runs as containers.

What makes that useful is the **dataset binding**. A workload declares which datasets it needs and with what access, and the host mounts and enforces exactly that. Snapshots per app, and undoing an update together with its data, follow from it instead of being scripts.

This page is about why things are the way they are. What exists is in the [guides](/guides/storage) and the [reference](/reference/config); what doesn't is under [Not built yet](#not-built-yet).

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

- A host that can be rebuilt from its config file and its disks alone. Nothing on the boot disk matters.
- Storage as declarative resources, with safe handling of changes that destroy data.
- Any OCI image can run, with explicit, least-privilege access to datasets and devices.
- Health built in: SMART, scrub results, pool state and capacity as metrics and events, with nothing to install.
- Config as a file you can keep in git, plan and apply.

## Non-goals

- Clustering or distributed storage (Ceph, multi-node pools). Nook is one box.
- Running Kubernetes on the host by default. It can serve storage to a cluster; it is not a cluster node.
- Non-ZFS filesystems for data pools. The boot device can use whatever is simplest.
- A VM hypervisor. Possibly later as a workload, never in the core.
- A shell, package manager or SSH on the host. A [toolbox](../guides/toolbox.mdx) is a container that an admin opens for a while.

## Architecture

### Host image

The kernel, ZFS, systemd, `crun` and Nook's daemons are built together and versioned as one signed, read-only image, so the kernel and the ZFS module can't get out of step. [Host image](./image.md) covers it. Data pools never live on the boot disk.

### Daemons

| Process | Runs as | Does |
| --- | --- | --- |
| `nookd` | `nook`, no capabilities | The gRPC API over mutual TLS, metrics and events. It is the only way in |
| `nook-helper` | root, few capabilities | Plans and applies configs, drives ZFS, reads disks and SMART, starts scrubs and takes snapshots. It only listens on a Unix socket |
| `nook-logship` | a user of its own | Sends the journal and events to log servers |
| `nook-console` | `nook` | Draws the dashboard on the host's screen |
| `nook-workload` | differs per step | Fetches, packs, mounts, connects and starts one container |

- **Config change.** `nookctl apply` sends the whole config. The helper compares it with the live state and makes a plan. It runs the plan only with an admin's signature over those steps, and destructive ones only if the plan was approved. See [Safety model](/reference/safety).
- **Workload start.** The helper writes down what the workload may have: its image's digest, datasets, user IDs, ports and capabilities. systemd runs the steps from that, so a container starts at boot without Nook's daemons.
- **Health.** nookd looks at pools, disks and workloads every 10 seconds and publishes what changed. It asks the helper what the snapshot policies did too.

ZFS is driven through `zpool` and `zfs`, not `libzfs`, whose interface isn't stable. Commands have time limits, and arguments are never put together into a shell command.

NFS is the one file server on the host, and NVMe/TCP and iSCSI are the block servers: see [Shares](#shares).

## Containers

**Every service a user talks to is a container, unless the kernel itself provides it.** First-party services get no privileges that an image you bring can't have.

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

## Dataset bindings

A binding is the only way a workload sees host storage. [Workloads](/guides/workloads) has the fields; the rules behind them are:

- **Access.** Read-only is the default, and enforced by the mount, not by trust.
- **Identity.** A workload runs as a named Nook user; there are no raw UIDs in its spec. A service that acts as whoever logs in to it, such as Samba, names `users` instead: it sees them under their own IDs, may switch to any of them, and gets no right over anyone else's files.
- **Passwords** are set over the API with a signed approval and kept out of the config, which any admin can read back. Only a workload granted `smb_passwords` sees them, as hashes, and only those of its `users`.
- **Shares.** What an SMB server offers is in the config, not in the image, so the plan shows it and names and paths are checked. A share is a folder in a binding and can't be written to unless the binding can.
- **Snapshot before update** is set per binding, because rolling back a dataset others write to would undo their changes too. The rollback is a plan that names what it destroys, and needs approval like any other.
- **Removal.** Deleting a workload never deletes its datasets.

Capabilities are an allow-list. There is no `privileged: true`.

## Shares

| Protocol | Where | Why |
| --- | --- | --- |
| NFS | Host, exports declared in the config | The kernel's server can't run in a container cleanly, and NFS-Ganesha trades performance and maturity for isolation |
| SMB | Container (Samba) | Runs fine in one. It needs the host's users, so that files have the same owners as over NFS |
| S3 | Container, such as Garage | An ordinary app on a bound dataset |
| NVMe/TCP | Host, volumes declared in the config | The target is part of the kernel and has no server program, so a container would only be a privileged way to write the kernel's settings |
| iSCSI | Host, volumes declared in the config | As for NVMe/TCP. It's for machines that can't use that, such as Windows |

A program of its own, `nook-target`, sets the kernel's targets up, because their listening sockets belong to whoever does, and the helper has no network. Three things the NVMe target leaves open are closed there:

- A host without a key could connect without proving who it is, so it isn't let in until it has one.
- A host that loses its access, or whose key changes, stays connected. So the share is taken off the network for a moment, which ends every connection to it.
- The kernel shows the keys to every user on the host, so its settings are made root's only.

For iSCSI only the last one is needed. Its program has `CAP_SYS_ADMIN`, without which the kernel doesn't take secrets, but not the system calls that make that dangerous, such as `mount`.

Access is by POSIX owner and mode. NFSv4 ACLs and joining a directory are out of scope for now: this is the area most likely to grow without bound.

## Updates and recovery

- A new version is written to the inactive slot and booted on trial. If the host isn't healthy in time, it goes back by itself. [Host image](./image.md#boot-health-gate) has the details.
- The ZFS in a new version has to support every feature enabled on every pool, or the update is refused.
- Workload images are updated independently of the host.
- A fresh install, the config file and the data disks have to bring back the same host. CI tests that.

## Replication

The host that keeps the copies pulls, so a source that was taken over can't reach them.

- `zfs send` and `zfs receive` run in `nook-helper`; `nookd` only connects and moves the bytes. Each helper goes by its own config: the source's sends only policy snapshots of datasets that the certificate's name is allowed, and the other one receives only below `into`.
- The `replicate` role is apart from the others: it allows two calls that no other role does, and nothing else.
- A resume token comes from the other host and can name any dataset, and ZFS looks for its snapshot in the whole pool. So the helper reads the token first and checks its dataset, snapshot and base.
- The receiving helper reads the stream's header before ZFS does. A package of several snapshots, which could bring properties or say what to destroy, is refused.
- Nothing is ever received with `-F`. A copy that was changed stays as it is, and replication of it stops.
- It isn't a container, which the rest of the design prefers, because only the host can receive a dataset: a container that could would have to control the whole pool.

## Provisioning

Kubernetes makes and destroys volumes all the time, which neither a config file nor an admin's approval of every step fits. So the config gives a provisioner one dataset, and everything else follows from that:

- It has a role of its own, `provision`, with two calls that no other role has.
- It signs each change with its key, for this host, boot and change, and `nook-helper` checks that. So `nookd` can't change volumes by itself here either.
- What it makes carries its name in the ZFS property `nook:provisioner`. The helper touches nothing without that mark, so a dataset that someone made by hand in the same place is safe.
- It can't destroy a volume that has snapshots, or that a machine may still use, and nothing is ever destroyed recursively.
- A block device is offered to one machine at a time.
- Every change can be asked for again: what is already so is not an error.
- Its volumes aren't in the config, so a plan neither shows them nor reports them as unmanaged. They are offered from a file of their own, `/etc/nook/nvme-provisioned.json`.

The driver, `nook-csi`, has two parts. The controller has the certificate and asks for volumes. The nodes have no access to the API, only their NVMe key, and mount what the controller was given. They talk to the kernel directly, so the image has e2fsprogs and nothing else.

## Web UI

`nook-web` is a client like `nookctl`, in a container of its own, so the host has no web server. Its certificate has the role `read`: it can plan, but whoever breaks into it can't change the host. Applying needs an admin's signature, and that key never goes into a browser or the container. Pages are made on the server, and work without JavaScript.

## Logs

Destinations are endpoints over TCP, with or without TLS, as `rfc5424` syslog or `json_lines`, which suits collectors such as Vector and Fluent Bit. The shipper follows the journal from a position it saves every second, so a reboot or an unreachable endpoint loses nothing.

- The host makes its own key for client certificates and only hands out a signing request, because a key in the config could be read back by any admin.
- UDP syslog is left out: it drops messages silently and can't be encrypted.
- The image has no syslog daemon.

## Not built yet

| | What it would be |
| --- | --- |
| Kerberos for NFS | Needs a keytab on the host, and nfs-utils built with Kerberos |
| NVIDIA GPUs | Their driver is not in the kernel, and most of it runs in the container, so image and driver have to match |

## Milestones

| | Scope | State |
| --- | --- | --- |
| M0 | The image boots; pools can be imported by GUID | Done |
| M1 | Datasets, users, workloads, NFS, and SMB from a container | Done |
| M2 | Scrubs, SMART, metrics, alerts, events, snapshot policies, the dashboard and log shipping | Done |
| M3 | A/B updates with a trial boot and a ZFS feature check; rebuilding a host from its config | Done |
| M4 | Creating, growing and repairing pools with approval; bay lights; [replication](../guides/replication.mdx) | Built, but the bay lights haven't been tried on real hardware |
| M5 | [CSI driver](../guides/kubernetes.mdx), [NVMe/TCP](../guides/nvme.mdx), [web UI](../guides/web.mdx) | Built |
| M6 | [Maintenance mode](../guides/updates.mdx#maintenance-mode), [devices and GPUs](../guides/workloads.mdx#devices), the [toolbox](../guides/toolbox.mdx), [iSCSI](../guides/iscsi.mdx) | Built |

## Risks

- **Data-loss bugs** are fatal to trust. Nook answers with plans and approvals, never touches disks it wasn't given, and in CI loses disks and power in the middle of writes.
- **The kernel waits for ZFS.** Every new kernel series needs an OpenZFS release that supports it.
- **Hardware variety** (disk controllers, enclosure lights, bay numbers) is unbounded. Support a short, tested list.
- **Our own image handling** parses untrusted input: registry answers, manifests and layers. It runs unprivileged and apart from everything else, but isn't fuzzed yet. Fixes to `crun` have to ship quickly, as an OS update.
- **One maintainer.** The project is only viable if the core stays small; most features should be images, not host code.
