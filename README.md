# tarn

An immutable, API-driven NAS operating system: the host owns disks, ZFS and identity; everything else runs as containers. Design: [docs/design.md](docs/design.md).

**Status: early prototype.** This repository holds the host's control plane, not a bootable image yet. Nothing here has been run against production pools.

## What works today

| Piece | What it does |
| --- | --- |
| `tarn-config` | The `v1alpha1` config document: parsing, and validation of everything that can be checked offline. |
| `tarn-disks` | Disk discovery from sysfs by WWN and serial, `/dev/disk/by-id` resolution, and probing for existing data (GPT, MBR, ZFS labels, ext, XFS, btrfs, LUKS, NTFS, swap). |
| `tarn-zfs` | A `Zfs` trait with a CLI backend (`zpool`/`zfs` with script-friendly output) and an in-memory fake. |
| `tarn-plan` | Observes the host, plans the changes a config needs, and applies them under the safety rules below. |
| `tarn-api` | The gRPC API (`proto/tarn/v1alpha1/tarn.proto`), mTLS helpers and a small PKI. |
| `tarn-host` | The privileged operations behind one interface, and the Unix-socket protocol between `tarnd` and `tarn-helper`. |
| `tarn-helper` | The root half: reads disks and drives ZFS, reachable only over a local socket. No network listener, no TLS. Scrubs each pool 30 days after its last scrub, and after a resilver. Powers the host off cleanly when its power button is pressed. |
| `tarnd` | The unprivileged half: the API over mutual TLS, Prometheus metrics and the event stream, forwarding to `tarn-helper`. |
| `tarnctl` | The CLI, for Linux, macOS and Windows. |

Not built yet: replication, and a published image of the SMB server.

## Safety model

- Only disks named in the config are touched, matched by WWN or serial, never by `/dev/sdX`.
- A disk that holds anything (a known signature, ZFS labels inside a partition, or any non-zero bytes at either end) is wiped only if `storage.wipe` names its serial. Its identity is checked again right before writing, and the wipe is refused if the disk or any partition on it is mounted, in a pool, or otherwise held open.
- A disk is never claimed twice, and never if it belongs to an imported pool or to an exported pool that the same config imports. Device links are re-resolved right before `zpool create`.
- Pools are imported by GUID, never forced, never upgraded, and without mounting their datasets.
- Properties that can discard data, such as `volsize`, are not accepted.
- Datasets are never destroyed. Datasets that aren't in the config are reported and left alone.
- Plans that write to disks (wipe, create pool, add spare, replace disk) need you to approve them by their hash. If the host or config changes after you plan, the hash changes and the apply is refused.
- Every change is signed. `tarnctl apply` signs the plan it shows you with your admin key (ML-DSA-65): the full SHA-256 of its steps, the host's name, and a 10-minute deadline. The host checks that signature itself, against its CA, before it runs anything; a plan that changes nothing needs none. tarnctl also checks that the hash the host shows matches the steps it shows.
- Every connection is TLS 1.3 with post-quantum protection on both halves: key exchange is hybrid ML-KEM only (X25519MLKEM768 or SecP256r1MLKEM768, so traffic recorded today can't be decrypted later by a quantum computer), and every certificate and key is ML-DSA-65 (FIPS 204). Clients that offer only classical key exchange are refused.
- Client certificates carry a role. `admin` can do everything; `read` can call everything except apply, including plans; `metrics` can only scrape metrics. Every role can scrape.
- The network-facing daemon has no privileges. `tarnd` runs as the `tarn` user with no capabilities and never touches disks; the root `tarn-helper` answers a fixed set of requests over a Unix socket only the `tarn` group can open. An apply is planned again inside the helper and runs only with an admin's signature over those exact steps, so a compromised `tarnd` can neither run arbitrary commands as root nor approve changes on its own: at worst it can refuse service or lie about what it reads.
- Every `zpool`/`zfs` command has a time limit (`tarn-helper --zfs-query-timeout`, default 60s; `--zfs-change-timeout`, default 30m), so a hung command can't hold the host's lock forever.

## Try it without hardware

```sh
cargo build --release
alias tarnctl=target/release/tarnctl

# CA, server and admin client certificates, plus a tarnctl context.
tarnctl pki init -o ./pki --san 127.0.0.1

# The fake backend has four blank 4 TiB disks and touches nothing real.
target/release/tarnd --backend fake --state-dir ./state \
  --tls-cert pki/server.pem --tls-key pki/server-key.pem --client-ca pki/ca.pem &

tarnctl disks
cat > tarn.yaml <<'YAML'
version: v1alpha1
storage:
  pools:
    - name: tank
      mode: create
      layout: raidz1
      disks: [ { serial: FAKE0000 }, { serial: FAKE0001 }, { serial: FAKE0002 } ]
      spares: [ { serial: FAKE0003 } ]
  datasets:
    - { name: tank/media, properties: { recordsize: 1M, compression: zstd } }
YAML
tarnctl plan -f tarn.yaml
tarnctl apply -f tarn.yaml                    # refused: prints the hash to approve
tarnctl apply -f tarn.yaml --approve <hash>
tarnctl pools
tarnctl events -f                             # what happens, as it happens
tarnctl dashboard                             # live view; l for the disk layout, q to quit

# Metrics need a client certificate too; issue one that can only scrape.
tarnctl pki client --ca-key pki/ca-key.pem --name prometheus --role metrics -o ./prom
curl -s --cacert pki/ca.pem --cert prom/prometheus.pem --key prom/prometheus-key.pem \
  https://127.0.0.1:9273/metrics | grep tarn_pool
```

Besides pool, device and disk health, the metrics cover scrubs: `tarn_pool_scrub_in_progress`, `tarn_pool_resilver_in_progress`, `tarn_pool_scan_progress_ratio`, `tarn_pool_scan_errors`, and `tarn_pool_last_scrub_end_timestamp_seconds`, which is missing when the last scrub is unknown, because the pool was never scrubbed or has resilvered since.

Disk health comes from `smartctl`, read every five minutes in the background, without waking disks that are asleep. `tarn_disk_smart_available` says whether a disk could be read; for those that could, `tarn_disk_smart_passed`, `tarn_disk_temperature_celsius`, `tarn_disk_power_on_hours`, the raw counts of the ATA attributes that most often come before a failure (`tarn_disk_ata_attribute_raw`, ids 5, 187, 188, 197, 198 and 199), and for NVMe the critical warning, spare, endurance used and media errors. `tarnctl disks` and the dashboard show each disk's health and temperature. The event stream reports a disk failing its health check, new unreadable or reallocated sectors, an NVMe critical warning or new media errors, and a disk reaching 55°C (70°C for NVMe) or cooling back down.

For workloads, `tarn_workload_info` has each one's image, digest and state, `tarn_workload_running` whether it is running, and `tarn_workload_restarts` how often it was started again after it stopped by itself. `tarn_workload_memory_bytes` is what it uses, page cache included. The event stream says once when a workload stops by itself, can't start or fails for good, and once when it has been running for a minute again. The dashboard and the console name the ones that aren't running.

A Prometheus scrape job for a host. Prometheus must be built with Go 1.27 or later, the first Go release whose TLS handles ML-DSA certificates; curl needs OpenSSL 3.5 or later.

```yaml
- job_name: tarn
  scheme: https
  tls_config:
    ca_file: /etc/prometheus/tarn/ca.pem
    cert_file: /etc/prometheus/tarn/prometheus.pem
    key_file: /etc/prometheus/tarn/prometheus-key.pem
  static_configs:
    - targets: ["nas.lan:9273"]
```

[`dist/prometheus/tarn-rules.yaml`](dist/prometheus/tarn-rules.yaml) has alert rules for that job: the host or a collector failing, a pool not ONLINE, a device faulted or gaining errors, the last hot spare in use, a scrub older than 40 days or that found errors, a pool over 80% and 90% full, and disks that fail SMART, have unreadable sectors, gain reallocations or CRC errors, run hot, or for NVMe raise a critical warning, wear out or run low on spare, and workloads that are down for 15 minutes or keep stopping. They assume the job is named `tarn`. `promtool test rules dist/prometheus/tarn-rules.test.yaml` checks them.

`tarnctl apply` exits with 2 when the plan is blocked and 3 when it needs approval.

## Run it on a host

Tarn itself is two systemd services from [`dist/systemd`](dist/systemd), on a Linux host with the ZFS module loaded:

- `tarn-helper.service` runs as root, limited to the capabilities ZFS and raw disk access need, with no network access.
- `tarnd.service` runs as `tarn` with no capabilities, a read-only view of the system, and its TLS keys passed in as systemd credentials.

Workloads need `tarn-workload` too, with `crun`, `mkfs.erofs`, `ip`, `nft` and systemd's `systemd-veritysetup` on the host. Starting one turns on IPv4 forwarding and blocks all forwarding that isn't for workloads, so don't run them next to Docker or on a router.

```sh
install -m 0755 tarnd tarn-helper tarn-workload /usr/local/bin/
install -D -m 0644 dist/systemd/tarn.sysusers.conf /usr/lib/sysusers.d/tarn.conf
systemd-sysusers
install -m 0644 dist/systemd/*.service /etc/systemd/system/
install -D -m 0644 dist/systemd/resolved-workloads.conf /etc/systemd/resolved.conf.d/tarn-workloads.conf
systemctl restart systemd-resolved.service

# On your workstation: tarnctl pki init -o ./pki --san nas.lan
install -d -m 0700 /etc/tarn/pki
install -m 0600 pki/server.pem pki/server-key.pem pki/ca.pem /etc/tarn/pki/

systemctl daemon-reload
systemctl enable --now tarnd.service
```

CI installs these exact units on a runner and imports a pool and creates a dataset through them. The helper uses no mount-namespace sandboxing, because datasets it mounts must be visible to the rest of the host.

## Config

```yaml
version: v1alpha1
host:
  hostname: tank-01
  network:
    interfaces:                   # any interface not named here uses DHCP
      - name: enp1s0              # or mac: "aa:bb:cc:dd:ee:ff"
        addresses: [10.0.10.40/24]
        gateways: [10.0.10.1]
        dns: [10.0.10.1]
      - name: enp2s0              # no addresses: DHCP
  logging:
    destinations:
      - endpoint: "tls://siem.lan:6514"   # or tcp://
        format: rfc5424                   # or json_lines
        ca: |                             # the CA that signed the server's certificate
          -----BEGIN CERTIFICATE-----
          ...
identity:
  groups: [ { name: media, gid: 2000 } ]
  users: [ { name: media, uid: 2000, groups: [media] } ]
storage:
  pools:
    - name: tank
      mode: import                # or create, which needs layout and disks
      guid: "1234567890123456789" # zpool get -H -o value guid tank
      readOnly: false
      spares: [ { wwn: "0x5000c500a1b2c3d9" } ]
  datasets:
    - name: tank/media
      properties: { recordsize: 1M, compression: zstd, quota: 20T }
      owner: { uid: 2000, gid: 2000, mode: "0775" }   # the top directory only
  snapshotPolicies:
    - name: apps
      datasets: [tank/apps]
      keep: { hourly: 48, daily: 14, weekly: 8, monthly: 12 }
  wipe:
    - serial: ZCH0FFE1            # allow destroying what's on this disk
shares:
  nfs:
    - dataset: tank/media
      clients:
        - { hosts: 10.0.10.0/24, access: rw }   # squash: root (default), none or all
        - { hosts: "*", access: ro }
workloads:                        # containers
  - name: jellyfin
    image: docker.io/jellyfin/jellyfin:10.11   # the registry is always spelled out
    user: media                   # owns the files it writes to its datasets
    env: { TZ: Etc/UTC }
    bind:                         # the only host storage it can see
      - { dataset: tank/apps/jellyfin, path: /config, access: rw }
      - { dataset: tank/media, path: /media }   # read-only unless access is rw
    ports: [ { host: 8096, container: 8096 } ]  # tcp, or protocol: udp
```

`identity` only says who owns workloads' files so far.

Each workload runs as its own systemd units, one per step: `tarn-fetch@NAME` downloads the image, `tarn-pack@NAME` checks it and packs it into one read-only file, `tarn-mount@NAME` mounts that and the datasets, `tarn-network@NAME` gives it a network, and `tarn-workload@NAME` is the container. Nothing in the container, and not `crun` either, runs as root on the host: each workload has 65,536 host IDs of its own, from 1073741824 up. Its `user` owns what it writes to its datasets, with the first of that user's groups. Files of that user and those groups look like the container's own; everyone else's belong to nobody.

A service that acts as whoever logs in to it, such as a file server, takes `users: [alice, bob]` instead of `user`. It finds those users and their groups in its `/etc/passwd` and `/etc/group` under their own names and IDs, can switch to any of them, and what each writes is theirs on the host. The container's root can open their files too, since it could switch to them anyway, but owns nothing in the datasets and can't open anyone else's.

A workload can only write to files and folders whose owner and group it has: its `user` or one of its `users`, and one of their groups. Linux refuses the rest whatever the permission bits say, so a dataset several people share needs one of them as its `owner`, not root. When a dataset's top directory belongs to someone else, the workload's log says so.

Those who log in need a password, which never goes in the config. `tarnctl user password alice` asks for one and sends only its NT hash, the form SMB uses, in a signed request. The host keeps the hashes in `/etc/tarn/passwords.json`, for root only, and no API call returns them. A workload with `capabilities: [smb_passwords]` finds those of its own `users` in `/run/tarn/smbpasswd`, which follows changes while it runs. An NT hash is as good as the password for logging in over SMB, and the host's disk isn't encrypted yet, so use a password for this alone. A rebuilt host needs its passwords set again.

```sh
tarnctl users                      # who the config names, and who has a password
tarnctl user password alice        # --remove to take it away
```

An SMB server lists its `shares`. Each has a name and a folder in one of the workload's bindings, and can be written to only where the binding can. Who may read or change a file is up to the owners and permission bits of the files.

```yaml
  - name: files
    image: ghcr.io/example/samba:1        # not published yet; built from stagex/workloads/samba
    users: [alice, bob]
    capabilities: [net_bind_service, smb_passwords]
    bind:
      - { dataset: tank/media, path: /shares/media, access: rw }
      - { dataset: tank/archive, path: /shares/archive }
    shares:
      - { name: Media, path: /shares/media }
      - { name: Archive, path: /shares/archive }
    ports: [ { host: 445, container: 445 } ]
```

The server finds them in `/run/tarn/shares.conf`, as sections of Samba's `smb.conf`.

`memory: 2G` on a workload is the most memory it may use. One that needs more is stopped and started again, which affects nothing else on the host. Without a limit a workload can use whatever is free, but if the host runs out, containers are stopped before Tarn's own services.

A tag is looked up when planning, and the plan shows the digest it would run. Applying the same config again after the tag moved therefore updates the workload.

An update downloads and packs the new image first, reusing the layers both versions have, and the old one runs until that is done. If the image can't be had, the apply fails and nothing changed. The apply takes as long as the download does, and other changes to the host wait for it. A new workload isn't waited for: it downloads in the background, and tries again until it works.

With `snapshotBeforeUpdate: true` on a binding, each update then stops the workload and snapshots that dataset, as `<dataset>@tarn-update-<workload>-<time>`, so there is a way back when a new version converts its data and then doesn't work. If the snapshot fails, the old version is started again. The newest three are kept. Use it for an app's own data rather than for a dataset others write to. To undo the last update:

```sh
tarnctl workload rollback jellyfin                  # shows what it would do
tarnctl workload rollback jellyfin --approve <hash>
```

That puts back the image that ran before and those datasets as they were in the snapshots. Everything written to them since is lost, whoever wrote it, and so are their later snapshots, which the plan names. The old image is downloaded first, so nothing changes if its registry no longer has it. The config still asks for the newer version, and the next apply would update again, so set `image` to the digest the command prints to stay on the old one. Only the last update can be undone.

Each workload has a network of its own. From outside, only its `ports` lead to it, on every address of the host's, and it sees the real address of whoever connects. It can reach the LAN and the internet, and other workloads on their `ports`, but nothing on the host itself except its DNS resolver. Containers use addresses in 198.18.0.0/15, and only IPv4 so far. `network: host` blocks the plan: it doesn't work yet.

```sh
tarnctl workloads                  # what each is doing
tarnctl workload logs jellyfin -f
tarnctl workload restart jellyfin  # or stop, start
```

`stop` lasts until the next start, change or boot. Taking a workload out of the config removes it and its image; its datasets always stay.

Log destinations go to `/etc/tarn/logging.json`, and `tarn-logship` restarts to use them. It follows the journal (system logs, kernel messages and audit records) and sends each entry as RFC 5424 syslog, framed by octet counting, or as a line of JSON. Each destination keeps its own position in the journal, so one that is down gets what it missed when it comes back; the first time, it gets everything since boot. The position is saved every second, so after a crash the last second can be sent twice. `tls://` checks the server's certificate against `ca`; client certificates aren't supported yet. There is no UDP.

A dataset's `owner` sets the uid, gid and, if `mode` is given, the permission bits of its top directory once it is mounted. Nothing below that directory changes, so files already in it keep their owners.

NFS exports go to `/etc/exports.d/tarn.exports`, with each dataset at its ZFS mountpoint, and the kernel NFS server starts, reloads or stops to match. An export only takes effect while its dataset is mounted (`mp`), so an unmounted dataset is never exported as the empty directory beneath it. Every export is `sync` and `sec=sys`; `squash` is `root` (the default), `none` or `all`, and `insecure: true` accepts clients on ports above 1024, as macOS sends from.

Snapshot policies go to `/etc/tarn/snapshots.json`, which `tarn-helper` checks every minute. It takes each kind it keeps once a period, in UTC, as `<dataset>@tarn-<kind>-<time>`, such as `tank/apps@tarn-hourly-20261213T050000Z`, and destroys the oldest of that kind past the count. It destroys no others. Keeping fewer of a kind needs approval, since it destroys the oldest. A kind left out, or a dataset dropped from every policy, stops being snapshotted, and the snapshots it already has stay. Snapshots are per dataset, not recursive.

The hostname goes to `/etc/hostname` and the kernel. Each interface becomes a systemd-networkd file, `/etc/systemd/network/10-tarn-NN.network`, and networkd restarts when any of them change; interfaces dropped from the config lose their files. Both take effect without a reboot, and like every change they need a signed approval. A host renamed this way takes approvals for its new name.

## Development

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

The real-ZFS tests create file-backed pools, so they need root and the ZFS tools. They're skipped unless asked for:

```sh
bin=$(cargo test -p tarnd --test real_zfs --no-run --message-format=json \
  | jq -r 'select(.profile.test and .target.name == "real_zfs") | .executable')
sudo TARN_REAL_ZFS=1 "$bin" --test-threads=1
```

CI runs all of this, including the real-ZFS tests on an Ubuntu runner, and checks the minimum supported Rust version from `Cargo.toml`.

## Releases and verifying them

Pushing a `v*` tag that matches the workspace version builds:

- `tarnctl` for Linux (x86_64 and aarch64, static musl), macOS (Apple silicon and Intel) and Windows (x86_64 and arm64);
- `tarnd`, `tarn-helper` and `tarn-health` for Linux (x86_64 and aarch64, static musl);
- `SHA256SUMS.binaries` for all of the above;
- the Tarn OS image (`tarn-os_<version>.raw.xz`) and the pieces `systemd-sysupdate` installs on running hosts: the `usr` partition, its verity hash and signature, and the UKI. Their `SHA256SUMS` is signed by the update key in `image/keys/tarn-updates.asc` (`SHA256SUMS.gpg`), which every image trusts. systemd-boot and the UKI are signed by the key in `image/keys/tarn-image.crt`.

Pre-releases are tagged `vX.Y.0-alpha.N`, `-beta.N` or `-rc.N`, and published as GitHub pre-releases. Hosts update from the latest release, which is never a pre-release, so a pre-release reaches only hosts installed from its disk image, and those are offered the final release when it is out. Their image version is spelled `X.Y.rc.N` (see [docs/image.md](docs/image.md)).

On macOS and Linux, Homebrew installs the latest release's `tarnctl`, though not a pre-release's:

```sh
brew install kashalls/tap/tarnctl
```

The release workflow writes that formula, with the checksums of the builds it just signed, to [kashalls/homebrew-tap](https://github.com/kashalls/homebrew-tap).

Every file is signed keylessly with Sigstore (a `.sigstore.json` bundle next to it) and has a GitHub build provenance attestation. Pin the verification to the release tag: pushes to `main` are signed by the same workflow, so checking only the workflow name would also accept builds of unreleased code. To verify a download of `v0.1.0`:

```sh
cosign verify-blob \
  --bundle tarnctl-x86_64-unknown-linux-musl.tar.gz.sigstore.json \
  --certificate-identity https://github.com/kashalls/tarn/.github/workflows/build.yaml@refs/tags/v0.1.0 \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  tarnctl-x86_64-unknown-linux-musl.tar.gz

gh attestation verify tarnctl-x86_64-unknown-linux-musl.tar.gz \
  --repo kashalls/tarn \
  --signer-workflow kashalls/tarn/.github/workflows/build.yaml \
  --source-ref refs/tags/v0.1.0
```

To check an image download by hand:

```sh
gpg --import image/keys/tarn-updates.asc
gpg --verify SHA256SUMS.gpg SHA256SUMS
sha256sum --check --ignore-missing SHA256SUMS
```

Pushes to `main` build, sign and verify the same binaries, so signing is exercised before a release. Pull request builds are not signed. The image keys are long-lived and sit in the `release` environment's secrets; `image/keys/generate.sh` makes them once. The image CI job signs with throwaway keys and checks the boot chain verifies against them.
