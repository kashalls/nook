# nook

An immutable, API-driven NAS operating system. The host owns disks, ZFS and identity; everything else runs as containers.

You describe a host in one YAML file and apply it with `nookctl`. There is no shell, SSH or package manager on the host.

**Status: early prototype.** It has not been run against production pools.

```yaml
version: v1alpha1
host:
  hostname: tank-01
identity:
  groups: [ { name: media, gid: 2000 } ]
  users: [ { name: media, uid: 2000, groups: [media] } ]
storage:
  pools:
    - { name: tank, mode: import, guid: "1234567890123456789" }
  datasets:
    - name: tank/media
      properties: { recordsize: 1M, compression: zstd }
      owner: { uid: 2000, gid: 2000, mode: "0775" }
    - name: tank/jellyfin
shares:
  nfs:
    - dataset: tank/media
      clients: [ { hosts: 10.0.10.0/24, access: rw } ]
workloads:
  - name: jellyfin
    image: docker.io/jellyfin/jellyfin:10.11
    user: media
    bind:
      - { dataset: tank/jellyfin, path: /config, access: rw }
      - { dataset: tank/media, path: /media }
    ports: [ { host: 8096, container: 8096 } ]
```

```sh
nookctl plan -f nook.yaml     # shows every step; changes nothing
nookctl apply -f nook.yaml    # anything that destroys data needs the plan's hash
```

Install `nookctl` on Linux or macOS, or [on Windows](docs/install.mdx):

```sh
curl -fsSL https://raw.githubusercontent.com/kashalls/nook/main/docs/install.sh | sh
```

## Documentation

Read them at [nook.ok8.sh](https://nook.ok8.sh/), or here:

| | |
| --- | --- |
| **Start** | [Try it without hardware](docs/quickstart.mdx) · [Install a release](docs/install.mdx) |
| **Guides** | [Storage](docs/guides/storage.mdx) · [Replication](docs/guides/replication.mdx) · [File sharing](docs/guides/sharing.mdx) · [Block storage](docs/guides/nvme.mdx) · [iSCSI](docs/guides/iscsi.mdx) · [Kubernetes](docs/guides/kubernetes.mdx) · [Workloads](docs/guides/workloads.mdx) · [Monitoring and logs](docs/guides/monitoring.mdx) · [Web UI](docs/guides/web.mdx) · [Updates and recovery](docs/guides/updates.mdx) · [Toolbox](docs/guides/toolbox.mdx) · [Run on an existing Linux host](docs/guides/existing-host.mdx) |
| **Reference** | [Config](docs/reference/config.mdx) · [nookctl](docs/reference/nookctl.mdx) · [Metrics and alerts](docs/reference/metrics.mdx) · [Safety model](docs/reference/safety.mdx) |
| **Internals** | [Design](docs/internals/design.md) · [Host image](docs/internals/image.md) · [Building on StageX](docs/internals/stagex.md) · [Development](docs/internals/development.mdx) · [CI and releases](docs/internals/ci.mdx) |

## Development

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

[Development](docs/internals/development.mdx) covers the real-ZFS tests. [CI and releases](docs/internals/ci.mdx) covers how a release is made, and how to verify a download.
