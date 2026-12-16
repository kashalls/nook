---
title: "Replication (proposal)"
description: "How one Nook could keep a copy of another's datasets. Not built yet."
---

<Note>
This is a proposal. Nothing on this page exists yet, and the names may change.
</Note>

The goal is a second host with a recent copy of chosen datasets, which survives the first host being lost, stolen or taken over.

## The copy pulls

The host that keeps the copies connects to the one that has the data, never the other way around.

| If this host is taken over | Pull | Push |
| --- | --- | --- |
| The source | The copies stay: the source has no access to the backup host | It can destroy or overwrite the copies |
| The backup host | It can read the datasets it copies | It can read the datasets it has |

It also means that the backup host needs no open port for this, so it can sit behind a router somewhere else.

## Config

On the source, who may read what:

```yaml
storage:
  replication:
    allow:
      - { name: backup-01, datasets: [tank/apps, tank/media] }
```

On the backup host, what to fetch and how much to keep:

```yaml
storage:
  replication:
    pull:
      - name: home
        from: https://tank-01.lan:51000
        ca: |
          -----BEGIN CERTIFICATE-----
          ...
        cert: |
          -----BEGIN CERTIFICATE-----
          ...
        datasets: [tank/apps, tank/media]
        into: vault/tank-01
        keep: { daily: 30, monthly: 12 }
```

The backup host makes its own key and prints a signing request, as it does [for log servers](/guides/monitoring#log-shipping). An admin of the source signs it with a new role, `replicate`. That role can do nothing but fetch snapshots of the datasets listed for its name, so access ends by taking the name out of the source's config, with no certificate to revoke.

## What is sent

- **Snapshots that the source's [policies](/guides/storage#snapshots) took.** Replication takes none of its own, so a dataset needs a policy to be replicated.
- **Raw** (`zfs send --raw`). Blocks travel as they are on disk, so compression is kept, and encrypted datasets stay encrypted: the backup host never needs their key.
- **Increments from a bookmark.** The source bookmarks the last snapshot each backup host has. A bookmark takes next to no space, so the source can delete its snapshots on schedule even if the backup host is away for months.
- **Resumable.** A broken transfer continues where it stopped (`zfs receive -s`), which matters for a first copy that takes days.

It goes over the API's existing connection, which is mutual TLS with post-quantum key exchange. There is no SSH.

## What the copy allows

- Copies are read-only and not mounted, and properties from the source, such as a mountpoint, aren't applied.
- The backup host deletes by its own `keep`, never because the source deleted something.
- If a copy and its source no longer have a snapshot in common, replication of that dataset stops with an event and an alert. It never rolls the copy back or starts over by itself, because that destroys what it has.
- Metrics show the age of the newest copy of each dataset, with an alert when it gets too old.

## Privileges

`zfs send` and `zfs receive` run in `nook-helper`, and `nookd` only moves the bytes:

- On the source, the helper sends only datasets that the applied config allows.
- On the backup host, the helper receives only below `into`, with the flags above, whatever nookd asks for.

What remains is that the backup host's kernel parses a stream from the source, as root. A source that was taken over could attack it through a bug in ZFS. Nook can't rule that out; keeping both hosts updated is the only remedy.

The [design](./design.md#containers) wants services to be containers. This isn't one, because only the host can receive a dataset: a container that could would have to control the whole pool.

## Getting data back

1. **A file or a dataset.** Clone a snapshot on the backup host, and share it or copy it back.
2. **The whole host.** Reinstall the source, create its pool and pull in the other direction, with the same mechanism. Remove that `pull` entry afterwards; only then can the datasets be written to.

## To decide

1. **Children.** Snapshot policies cover one dataset, not its children. Replication could do the same, or take a whole tree. The proposal is the same, so that a config always names what is copied.
2. **Bandwidth.** A limit, and hours in which to run, are easy to add later. The proposal leaves them out.
3. **Other systems.** Pulling from or pushing to TrueNAS or a plain Linux host would need SSH. The proposal is Nook to Nook only.
4. **Approval.** A first copy changes nothing that exists, so the proposal asks for none. Dropping a `pull` entry keeps its copies.
