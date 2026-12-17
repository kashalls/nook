use std::collections::{BTreeMap, BTreeSet};

use crate::{Config, DiskRef, Layout, PoolMode, VERSION, props};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationError {
    pub path: String,
    pub message: String,
}

impl std::fmt::Display for ValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.path, self.message)
    }
}

#[derive(Default)]
pub(crate) struct Errs(Vec<ValidationError>);

impl Errs {
    pub(crate) fn push(&mut self, path: impl Into<String>, message: impl Into<String>) {
        self.0.push(ValidationError {
            path: path.into(),
            message: message.into(),
        });
    }
}

const RESERVED_POOL_NAMES: &[&str] = &[
    "mirror", "raidz", "raidz1", "raidz2", "raidz3", "draid", "spare", "spares", "log", "logs",
    "cache", "dedup", "special",
];

const MIN_ID: u32 = 1000;
const NOBODY: u32 = 65534;

fn reserved_id(id: u32) -> bool {
    !(MIN_ID..crate::ID_BASE).contains(&id) || id == NOBODY
}

/// Check a parsed config for everything that can be known without looking at the host.
pub fn validate(cfg: &Config) -> Vec<ValidationError> {
    let mut e = Errs::default();

    if cfg.version != VERSION {
        e.push(
            "version",
            format!(
                "unsupported version {:?}, expected {VERSION:?}",
                cfg.version
            ),
        );
    }
    if let Some(h) = &cfg.host.hostname
        && !valid_hostname(h)
    {
        e.push("host.hostname", format!("{h:?} is not a valid hostname"));
    }
    validate_identity(cfg, &mut e);
    validate_storage(cfg, &mut e);
    validate_network(cfg, &mut e);
    validate_logging(cfg, &mut e);
    validate_shares(cfg, &mut e);
    crate::nvme::validate(cfg, &mut e);
    crate::iscsi::validate(cfg, &mut e);
    crate::workload::validate(cfg, &mut e);
    e.0
}

fn validate_identity(cfg: &Config, e: &mut Errs) {
    let mut group_names = BTreeSet::new();
    let mut gids = BTreeSet::new();
    for (i, g) in cfg.identity.groups.iter().enumerate() {
        let p = format!("identity.groups[{i}]");
        if !valid_account_name(&g.name) {
            e.push(&p, format!("invalid group name {:?}", g.name));
        }
        if !group_names.insert(g.name.as_str()) {
            e.push(&p, format!("duplicate group name {:?}", g.name));
        }
        if reserved_id(g.gid) {
            e.push(
                &p,
                format!("gid {} is reserved (use {MIN_ID} to {})", g.gid, NOBODY - 1),
            );
        }
        if !gids.insert(g.gid) {
            e.push(&p, format!("duplicate gid {}", g.gid));
        }
    }
    let mut user_names = BTreeSet::new();
    let mut uids = BTreeSet::new();
    for (i, u) in cfg.identity.users.iter().enumerate() {
        let p = format!("identity.users[{i}]");
        if !valid_account_name(&u.name) {
            e.push(&p, format!("invalid user name {:?}", u.name));
        }
        if !user_names.insert(u.name.as_str()) {
            e.push(&p, format!("duplicate user name {:?}", u.name));
        }
        if reserved_id(u.uid) {
            e.push(
                &p,
                format!("uid {} is reserved (use {MIN_ID} to {})", u.uid, NOBODY - 1),
            );
        }
        if !uids.insert(u.uid) {
            e.push(&p, format!("duplicate uid {}", u.uid));
        }
        for g in &u.groups {
            if !group_names.contains(g.as_str()) {
                e.push(&p, format!("group {g:?} is not defined in identity.groups"));
            }
        }
    }
}

fn disk_key(d: &DiskRef) -> Option<String> {
    match (&d.wwn, &d.serial) {
        (Some(w), None) => {
            let w = w.trim().to_ascii_lowercase();
            let w = w.strip_prefix("wwn-").unwrap_or(&w);
            let w = w
                .strip_prefix("naa.")
                .map_or(w.to_string(), |h| format!("0x{h}"));
            Some(format!("wwn:{w}"))
        }
        (None, Some(s)) => Some(format!("serial:{s}")),
        _ => None,
    }
}

fn validate_disk_ref(d: &DiskRef, path: &str, e: &mut Errs) {
    match (&d.wwn, &d.serial) {
        (Some(_), Some(_)) | (None, None) => {
            e.push(path, "set exactly one of wwn or serial");
        }
        (Some(v), None) | (None, Some(v)) => {
            if v.is_empty() || v.chars().any(char::is_whitespace) {
                e.push(path, format!("{v:?} is empty or contains whitespace"));
            }
        }
    }
}

fn validate_storage(cfg: &Config, e: &mut Errs) {
    let mut pool_names = BTreeSet::new();
    let mut guids = BTreeSet::new();
    let mut claimed: BTreeMap<String, String> = BTreeMap::new();

    for (i, pool) in cfg.storage.pools.iter().enumerate() {
        let p = format!("storage.pools[{i}]");
        if let Err(msg) = valid_pool_name(&pool.name) {
            e.push(&p, msg);
        }
        if !pool_names.insert(pool.name.as_str()) {
            e.push(&p, format!("duplicate pool name {:?}", pool.name));
        }
        match pool.mode {
            PoolMode::Import => {
                match pool.guid_u64() {
                    Some(0) | None => e.push(
                        format!("{p}.guid"),
                        "import needs the pool's numeric GUID (zpool get -H -o value guid <pool>)",
                    ),
                    Some(g) => {
                        if !guids.insert(g) {
                            e.push(format!("{p}.guid"), format!("duplicate pool guid {g}"));
                        }
                    }
                }
                if !pool.properties.is_empty() {
                    e.push(
                        format!("{p}.properties"),
                        "pool properties only apply when creating a pool",
                    );
                }
            }
            PoolMode::Create => {
                if pool.guid.is_some() {
                    e.push(
                        format!("{p}.guid"),
                        "a pool to be created has no guid yet; remove it or use mode: import",
                    );
                }
                match pool.layout {
                    None => e.push(format!("{p}.layout"), "create needs a layout"),
                    Some(l) if pool.disks.len() < l.min_disks() => e.push(
                        format!("{p}.disks"),
                        format!(
                            "{l:?} needs at least {} disks, got {}",
                            l.min_disks(),
                            pool.disks.len()
                        ),
                    ),
                    Some(l) => {
                        let width = match l {
                            Layout::Stripe => 1,
                            _ => pool.disks.len(),
                        };
                        for (j, v) in pool.extra_vdevs.iter().enumerate() {
                            if v.disks.len() != width {
                                e.push(
                                    format!("{p}.extraVdevs[{j}].disks"),
                                    format!(
                                        "needs {width} disk(s) like the pool's first vdev, got {}",
                                        v.disks.len()
                                    ),
                                );
                            }
                        }
                    }
                }
                if pool.read_only {
                    e.push(
                        format!("{p}.readOnly"),
                        "a pool cannot be created read-only",
                    );
                }
                for k in pool.properties.keys() {
                    if !props::valid_key(k) {
                        e.push(
                            format!("{p}.properties"),
                            format!("invalid property name {k:?}"),
                        );
                    }
                }
            }
        }
        let mut lists = vec![(format!("{p}.disks"), &pool.disks)];
        for (j, v) in pool.extra_vdevs.iter().enumerate() {
            let path = format!("{p}.extraVdevs[{j}].disks");
            if pool.mode == PoolMode::Import && v.disks.is_empty() {
                e.push(&path, "no disks");
            }
            lists.push((path, &v.disks));
        }
        lists.push((format!("{p}.spares"), &pool.spares));
        for (list, disks) in lists {
            for (j, d) in disks.iter().enumerate() {
                let dp = format!("{list}[{j}]");
                validate_disk_ref(d, &dp, e);
                if let Some(k) = disk_key(d)
                    && let Some(prev) = claimed.insert(k, dp.clone())
                {
                    e.push(&dp, format!("{d} is already claimed at {prev}"));
                }
            }
        }
    }

    let mut wipe_serials = BTreeSet::new();
    for (i, w) in cfg.storage.wipe.iter().enumerate() {
        let p = format!("storage.wipe[{i}]");
        if w.serial.is_empty() || w.serial.chars().any(char::is_whitespace) {
            e.push(&p, "serial is empty or contains whitespace");
        }
        if !wipe_serials.insert(w.serial.as_str()) {
            e.push(&p, format!("duplicate wipe serial {:?}", w.serial));
        }
    }

    let mut ds_names = BTreeSet::new();
    for (i, ds) in cfg.storage.datasets.iter().enumerate() {
        let p = format!("storage.datasets[{i}]");
        if let Err(msg) = valid_dataset_name(&ds.name) {
            e.push(&p, msg);
        }
        if !pool_names.contains(ds.pool()) {
            e.push(
                &p,
                format!("pool {:?} is not defined in storage.pools", ds.pool()),
            );
        }
        if !ds_names.insert(ds.name.as_str()) {
            e.push(&p, format!("duplicate dataset {:?}", ds.name));
        }
        if let Some(o) = &ds.owner
            && o.mode.is_some()
            && o.mode_bits().is_none()
        {
            e.push(
                format!("{p}.owner.mode"),
                format!(
                    "{:?} is not an octal mode such as \"0775\"",
                    o.mode.as_deref().unwrap_or_default()
                ),
            );
        }
        for (k, v) in &ds.properties {
            let pp = format!("{p}.properties.{k}");
            if !props::valid_key(k) {
                e.push(&pp, "invalid property name");
            } else if let Some(why) = props::unmanaged_reason(k) {
                e.push(&pp, why);
            } else if let Err(msg) = props::normalize(k, v) {
                e.push(&pp, msg);
            } else if k == "mountpoint" && !valid_mountpoint(ds.pool(), v.trim()) {
                e.push(
                    &pp,
                    format!(
                        "must be none, legacy, /{0} or a path below it; Nook mounts nothing elsewhere",
                        ds.pool()
                    ),
                );
            }
        }
    }

    for (i, vol) in cfg.storage.volumes.iter().enumerate() {
        let p = format!("storage.volumes[{i}]");
        if let Err(msg) = valid_dataset_name(&vol.name) {
            e.push(&p, msg);
        } else if !vol.name.contains('/') {
            e.push(&p, "a volume needs a name below its pool's");
        }
        if !pool_names.contains(vol.pool()) {
            e.push(
                &p,
                format!("pool {:?} is not defined in storage.pools", vol.pool()),
            );
        }
        if !ds_names.insert(vol.name.as_str()) {
            e.push(&p, format!("duplicate dataset {:?}", vol.name));
        }
        let block = match vol.block_bytes() {
            Ok(b) if b.is_power_of_two() && (4 << 10..=128 << 10).contains(&b) => b,
            Ok(_) => {
                e.push(
                    format!("{p}.blockSize"),
                    "must be a power of two from 4K to 128K",
                );
                continue;
            }
            Err(msg) => {
                e.push(format!("{p}.blockSize"), msg);
                continue;
            }
        };
        match vol.bytes() {
            Ok(0) => e.push(format!("{p}.size"), "must be more than nothing"),
            Ok(n) if n % block != 0 => e.push(
                format!("{p}.size"),
                format!("must be a multiple of the block size, {}K", block >> 10),
            ),
            Ok(_) => {}
            Err(msg) => e.push(format!("{p}.size"), msg),
        }
        for (k, v) in &vol.properties {
            let pp = format!("{p}.properties.{k}");
            if !props::valid_key(k) {
                e.push(&pp, "invalid property name");
            } else if let Some(why) = props::unmanaged_on_volume(k) {
                e.push(&pp, why);
            } else if let Err(msg) = props::normalize(k, v) {
                e.push(&pp, msg);
            }
        }
    }
    validate_volume_uses(cfg, e);

    let mut policy_names = BTreeSet::new();
    let mut covered: BTreeMap<&str, String> = BTreeMap::new();
    for (i, sp) in cfg.storage.snapshot_policies.iter().enumerate() {
        let p = format!("storage.snapshotPolicies[{i}]");
        if sp.name.is_empty() {
            e.push(&p, "name is empty");
        } else if !policy_names.insert(sp.name.as_str()) {
            e.push(&p, format!("duplicate snapshot policy {:?}", sp.name));
        }
        if sp.keep.kinds().iter().all(|(_, n)| *n == 0) {
            e.push(
                format!("{p}.keep"),
                "keeps nothing; set at least one of hourly, daily, weekly, monthly",
            );
        }
        if sp.datasets.is_empty() {
            e.push(format!("{p}.datasets"), "no datasets");
        }
        for (j, ds) in sp.datasets.iter().enumerate() {
            let dp = format!("{p}.datasets[{j}]");
            if let Err(msg) = valid_dataset_name(ds) {
                e.push(&dp, msg);
                continue;
            }
            let pool = ds.split('/').next().unwrap_or(ds);
            if !pool_names.contains(pool) {
                e.push(
                    &dp,
                    format!("pool {pool:?} is not defined in storage.pools"),
                );
            }
            if let Some(prev) = covered.insert(ds, dp.clone()) {
                e.push(
                    &dp,
                    format!("{ds} is already in a snapshot policy at {prev}"),
                );
            }
        }
    }
    validate_replication(cfg, e);
    validate_provisioning(cfg, e);
}

/// A volume has no files, and nothing can be below it.
fn validate_volume_uses(cfg: &Config, e: &mut Errs) {
    let volumes: BTreeSet<&str> = cfg
        .storage
        .volumes
        .iter()
        .map(|v| v.name.as_str())
        .collect();
    let datasets = cfg.storage.datasets.iter().enumerate();
    let names = datasets
        .map(|(i, d)| (format!("storage.datasets[{i}]"), &d.name))
        .chain(
            (cfg.storage.volumes.iter().enumerate())
                .map(|(i, v)| (format!("storage.volumes[{i}]"), &v.name)),
        );
    for (path, name) in names {
        if let Some(v) = name
            .match_indices('/')
            .map(|(i, _)| &name[..i])
            .find(|parent| volumes.contains(parent))
        {
            e.push(path, format!("{v} is a volume, which nothing can be below"));
        }
    }
    let exports = cfg.shares.nfs.iter().enumerate();
    let files = exports
        .map(|(i, x)| (format!("shares.nfs[{i}].dataset"), &x.dataset))
        .chain(cfg.workloads.iter().enumerate().flat_map(|(i, w)| {
            (w.bind.iter()).map(move |b| (format!("workloads[{i}].bind"), &b.dataset))
        }));
    for (path, ds) in files {
        if volumes.contains(ds.as_str()) {
            e.push(path, format!("{ds} is a volume, which has no files"));
        }
    }
}

/// Where the config uses which dataset or volume, except for replication.
fn uses(cfg: &Config) -> impl Iterator<Item = (String, &str)> {
    let datasets = cfg.storage.datasets.iter().enumerate();
    let policies = cfg.storage.snapshot_policies.iter().enumerate();
    let exports = cfg.shares.nfs.iter().enumerate();
    datasets
        .map(|(i, d)| (format!("storage.datasets[{i}]"), d.name.as_str()))
        .chain(policies.flat_map(|(i, p)| {
            p.datasets
                .iter()
                .map(move |d| (format!("storage.snapshotPolicies[{i}]"), d.as_str()))
        }))
        .chain(exports.map(|(i, x)| (format!("shares.nfs[{i}]"), x.dataset.as_str())))
        .chain(cfg.workloads.iter().enumerate().flat_map(|(i, w)| {
            w.bind
                .iter()
                .map(move |b| (format!("workloads[{i}].bind"), b.dataset.as_str()))
        }))
        .chain(
            (cfg.storage.volumes.iter().enumerate())
                .map(|(i, v)| (format!("storage.volumes[{i}]"), v.name.as_str())),
        )
}

/// Whether `name` is `parent` or below it.
fn within(name: &str, parent: &str) -> bool {
    name.strip_prefix(parent)
        .is_some_and(|r| r.is_empty() || r.starts_with('/'))
}

/// What is below a provisioner's dataset is its own to destroy.
fn validate_provisioning(cfg: &Config, e: &mut Errs) {
    let mut names = BTreeSet::new();
    let all = &cfg.storage.provisioning;
    for (i, p) in all.iter().enumerate() {
        let path = format!("storage.provisioning[{i}]");
        if !valid_label(&p.name) {
            e.push(
                format!("{path}.name"),
                format!("{:?} is not a valid name", p.name),
            );
        } else if !names.insert(&p.name) {
            e.push(
                format!("{path}.name"),
                format!("duplicate name {:?}", p.name),
            );
        }
        if !cfg.storage.datasets.iter().any(|d| d.name == p.parent) {
            e.push(
                format!("{path}.parent"),
                format!("{:?} is not in storage.datasets", p.parent),
            );
        }
        if !p.parent.contains('/') {
            e.push(
                format!("{path}.parent"),
                "must be a dataset below the pool's own",
            );
        }
        if let Some(other) = (all.iter().enumerate())
            .find(|(j, o)| *j != i && within(&p.parent, &o.parent))
            .map(|(_, o)| &o.name)
        {
            e.push(format!("{path}.parent"), format!("is already {other}'s"));
        }
    }
    let replication = &cfg.storage.replication;
    let copies = replication.pull.iter().enumerate();
    let allowed = replication.allow.iter().enumerate();
    let uses = uses(cfg)
        .chain(copies.map(|(i, p)| (format!("storage.replication.pull[{i}].into"), &p.into[..])))
        .chain(allowed.flat_map(|(i, a)| {
            (a.datasets.iter())
                .map(move |d| (format!("storage.replication.allow[{i}]"), d.as_str()))
        }));
    for (path, name) in uses {
        if let Some(p) = (all.iter()).find(|p| name != p.parent && within(name, &p.parent)) {
            e.push(
                path,
                format!(
                    "{name} is below {}, where only the provisioner {} makes volumes",
                    p.parent, p.name
                ),
            );
        }
    }
}

fn validate_replication(cfg: &Config, e: &mut Errs) {
    let pools: BTreeSet<&str> = cfg.storage.pools.iter().map(|p| p.name.as_str()).collect();
    let pool_of = |ds: &str| ds.split('/').next().unwrap_or_default().to_string();
    let r = &cfg.storage.replication;

    let mut names = BTreeSet::new();
    for (i, a) in r.allow.iter().enumerate() {
        let p = format!("storage.replication.allow[{i}]");
        if !valid_label(&a.name) {
            e.push(
                format!("{p}.name"),
                format!("{:?} is not a valid name", a.name),
            );
        } else if !names.insert(&a.name) {
            e.push(format!("{p}.name"), format!("duplicate name {:?}", a.name));
        }
        if a.datasets.is_empty() {
            e.push(format!("{p}.datasets"), "no datasets");
        }
        for (j, ds) in a.datasets.iter().enumerate() {
            let dp = format!("{p}.datasets[{j}]");
            if let Err(msg) = valid_dataset_name(ds) {
                e.push(dp, msg);
            } else if !pools.contains(pool_of(ds).as_str()) {
                e.push(
                    dp,
                    format!("pool {:?} is not defined in storage.pools", pool_of(ds)),
                );
            }
        }
    }

    let mut names = BTreeSet::new();
    let mut copies: BTreeMap<String, String> = BTreeMap::new();
    for (i, pull) in r.pull.iter().enumerate() {
        let p = format!("storage.replication.pull[{i}]");
        if !valid_label(&pull.name) {
            e.push(
                format!("{p}.name"),
                format!("{:?} is not a valid name", pull.name),
            );
        } else if !names.insert(&pull.name) {
            e.push(
                format!("{p}.name"),
                format!("duplicate name {:?}", pull.name),
            );
        }
        if pull.from.is_empty() || pull.from.contains(['/', '@', ' ']) {
            e.push(
                format!("{p}.from"),
                "must be a host name or address, with a port if it isn't 51000",
            );
        }
        for (field, pem) in [("ca", &pull.ca), ("cert", &pull.cert)] {
            if !pem.contains("-----BEGIN CERTIFICATE-----") {
                e.push(format!("{p}.{field}"), "must be a PEM certificate");
            }
            if pem.contains("PRIVATE KEY") {
                e.push(
                    format!("{p}.{field}"),
                    "has a private key in it, which any admin could read back",
                );
            }
        }
        if pull.keep.kinds().iter().all(|(_, n)| *n == 0) {
            e.push(
                format!("{p}.keep"),
                "keeps nothing; set at least one of hourly, daily, weekly, monthly",
            );
        }
        if let Err(msg) = valid_dataset_name(&pull.into) {
            e.push(format!("{p}.into"), msg);
            continue;
        }
        if !pull.into.contains('/') {
            e.push(
                format!("{p}.into"),
                "must be a dataset below the pool's own",
            );
        }
        if !pools.contains(pool_of(&pull.into).as_str()) {
            e.push(
                format!("{p}.into"),
                format!(
                    "pool {:?} is not defined in storage.pools",
                    pool_of(&pull.into)
                ),
            );
        }
        if pull.datasets.is_empty() {
            e.push(format!("{p}.datasets"), "no datasets");
        }
        for (j, ds) in pull.datasets.iter().enumerate() {
            let dp = format!("{p}.datasets[{j}]");
            if let Err(msg) = valid_dataset_name(ds) {
                e.push(dp, msg);
                continue;
            }
            let copy = pull.copy_of(ds);
            if let Some(prev) = copies.insert(copy.clone(), dp.clone()) {
                e.push(&dp, format!("its copy would be {copy}, as that of {prev}"));
            }
        }
    }

    // Copies have to stay what was sent.
    let below_copy = |ds: &str| copies.keys().find(|c| within(ds, c));
    for (path, ds) in uses(cfg) {
        if let Some(copy) = below_copy(ds) {
            e.push(
                path,
                format!("{ds} is in {copy}, a copy that storage.replication fetches"),
            );
        }
    }
}

fn validate_shares(cfg: &Config, e: &mut Errs) {
    let pools: BTreeSet<&str> = cfg.storage.pools.iter().map(|p| p.name.as_str()).collect();
    let mut seen = BTreeSet::new();
    for (i, x) in cfg.shares.nfs.iter().enumerate() {
        let p = format!("shares.nfs[{i}]");
        if let Err(msg) = valid_dataset_name(&x.dataset) {
            e.push(format!("{p}.dataset"), msg);
        } else if !pools.contains(x.dataset.split('/').next().unwrap_or_default()) {
            e.push(
                format!("{p}.dataset"),
                format!("{:?} is not on a pool in storage.pools", x.dataset),
            );
        }
        if !seen.insert(x.dataset.as_str()) {
            e.push(&p, format!("{} is exported twice", x.dataset));
        }
        if x.clients.is_empty() {
            e.push(format!("{p}.clients"), "no clients");
        }
        for (j, c) in x.clients.iter().enumerate() {
            let ok = !c.hosts.is_empty()
                && c.hosts
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ".:/*?-_[]@".contains(ch));
            if !ok {
                e.push(
                    format!("{p}.clients[{j}].hosts"),
                    format!(
                        "{:?} is not an address, range, host name or wildcard",
                        c.hosts
                    ),
                );
            }
        }
    }
}

fn validate_logging(cfg: &Config, e: &mut Errs) {
    let mut seen = BTreeSet::new();
    for (i, d) in cfg.host.logging.destinations.iter().enumerate() {
        let p = format!("host.logging.destinations[{i}]");
        if !seen.insert(d.endpoint.as_str()) {
            e.push(&p, format!("duplicate endpoint {:?}", d.endpoint));
        }
        match d.parts() {
            Err(msg) => e.push(format!("{p}.endpoint"), msg),
            Ok((true, ..)) => {
                if !d
                    .ca
                    .as_deref()
                    .is_some_and(|c| c.contains("-----BEGIN CERTIFICATE-----"))
                {
                    e.push(
                        format!("{p}.ca"),
                        "tls needs the PEM certificate of the CA that signed the server's",
                    );
                }
                if let Some(cert) = &d.cert {
                    if cert.contains("PRIVATE KEY-----") {
                        e.push(
                            format!("{p}.cert"),
                            "contains a private key; the host makes its own, see `nookctl log-request`",
                        );
                    } else if !cert.contains("-----BEGIN CERTIFICATE-----") {
                        e.push(format!("{p}.cert"), "not a certificate in PEM");
                    }
                }
            }
            Ok((false, ..)) => {
                if d.ca.is_some() {
                    e.push(format!("{p}.ca"), "a CA only applies to tls:// endpoints");
                }
                if d.cert.is_some() {
                    e.push(
                        format!("{p}.cert"),
                        "a certificate only applies to tls:// endpoints",
                    );
                }
            }
        }
    }
}

fn validate_network(cfg: &Config, e: &mut Errs) {
    let mut seen = BTreeSet::new();
    for (i, n) in cfg.host.network.interfaces.iter().enumerate() {
        let p = format!("host.network.interfaces[{i}]");
        match (&n.name, &n.mac) {
            (Some(name), None) => {
                if !valid_interface_name(name) {
                    e.push(
                        format!("{p}.name"),
                        format!("{name:?} is not an interface name"),
                    );
                }
            }
            (None, Some(mac)) => {
                if !valid_mac(mac) {
                    e.push(
                        format!("{p}.mac"),
                        format!("{mac:?} is not a MAC address like aa:bb:cc:dd:ee:ff"),
                    );
                }
            }
            _ => e.push(&p, "set exactly one of name and mac"),
        }
        if !seen.insert(n.to_string().to_ascii_lowercase()) {
            e.push(&p, format!("{n} is configured more than once"));
        }
        if !n.dhcp() && n.addresses.is_empty() {
            e.push(&p, "with dhcp off it needs at least one address");
        }
        for (j, a) in n.addresses.iter().enumerate() {
            if !valid_prefix(a) {
                e.push(
                    format!("{p}.addresses[{j}]"),
                    format!("{a:?} is not an address with a prefix length, like 10.0.10.5/24"),
                );
            }
        }
        for (field, list) in [("gateways", &n.gateways), ("dns", &n.dns)] {
            for (j, a) in list.iter().enumerate() {
                if a.parse::<std::net::IpAddr>().is_err() {
                    e.push(
                        format!("{p}.{field}[{j}]"),
                        format!("{a:?} is not an IP address"),
                    );
                }
            }
        }
    }
}

fn valid_interface_name(n: &str) -> bool {
    // The kernel's IFNAMSIZ less the terminating NUL.
    !n.is_empty()
        && n.len() <= 15
        && n.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

fn valid_mac(m: &str) -> bool {
    let parts: Vec<&str> = m.split(':').collect();
    parts.len() == 6
        && parts
            .iter()
            .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn valid_prefix(a: &str) -> bool {
    let Some((ip, len)) = a.split_once('/') else {
        return false;
    };
    let Ok(len) = len.parse::<u8>() else {
        return false;
    };
    match ip.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(_)) => len <= 32,
        Ok(std::net::IpAddr::V6(_)) => len <= 128,
        Err(_) => false,
    }
}

fn valid_hostname(h: &str) -> bool {
    // The kernel keeps at most 64 bytes.
    h.len() <= 64 && h.split('.').all(valid_label)
}

/// Whether `l` is one label of a host name, as workloads are named.
pub fn valid_label(l: &str) -> bool {
    !l.is_empty()
        && l.len() <= 63
        && !l.starts_with('-')
        && !l.ends_with('-')
        && l.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Whether `n` can name a user or group.
pub fn valid_account_name(n: &str) -> bool {
    let mut b = n.bytes();
    matches!(b.next(), Some(c) if c.is_ascii_lowercase() || c == b'_')
        && n.len() <= 32
        && b.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-')
}

fn valid_component(c: &str) -> bool {
    !c.is_empty()
        && c.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
}

fn valid_pool_name(n: &str) -> Result<(), String> {
    let first = n.chars().next();
    if !matches!(first, Some(c) if c.is_ascii_alphabetic()) || !valid_component(n) {
        return Err(format!(
            "pool name {n:?} must start with a letter and contain only letters, digits, _ - . :"
        ));
    }
    if RESERVED_POOL_NAMES.contains(&n) || n.starts_with("raidz") || n.starts_with("draid") {
        return Err(format!("pool name {n:?} is reserved by ZFS"));
    }
    if n.len() >= 2 && n.starts_with('c') && n.as_bytes()[1].is_ascii_digit() {
        return Err(format!(
            "pool name {n:?} may not start with c followed by a digit"
        ));
    }
    Ok(())
}

fn valid_mountpoint(pool: &str, at: &str) -> bool {
    matches!(at, "none" | "legacy")
        || at
            .strip_prefix('/')
            .and_then(|p| p.strip_prefix(pool))
            .is_some_and(|rest| {
                rest.is_empty()
                    || rest.starts_with('/')
                        && rest[1..].split('/').all(|c| !matches!(c, "" | "." | ".."))
            })
}

/// A valid name starts with a letter, so `zfs` can't take it for an option.
pub fn valid_dataset_name(n: &str) -> Result<(), String> {
    if n.len() > 255 {
        return Err(format!("dataset name {n:?} is longer than 255 characters"));
    }
    valid_pool_name(n.split('/').next().unwrap_or(n))?;
    if !n.split('/').all(valid_component) {
        return Err(format!(
            "dataset name {n:?} has an empty or invalid component (letters, digits, _ - . : only)"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::Config;

    fn errors(yaml: &str) -> Vec<String> {
        let cfg: Config = serde_yaml_ng::from_str(yaml).unwrap();
        super::validate(&cfg)
            .into_iter()
            .map(|e| e.to_string())
            .collect()
    }

    fn has(errs: &[String], needle: &str) -> bool {
        errs.iter().any(|e| e.contains(needle))
    }

    #[test]
    fn import_needs_guid() {
        let e = errors("version: v1alpha1\nstorage: { pools: [ { name: tank, mode: import } ] }");
        assert!(has(&e, "numeric GUID"), "{e:?}");
    }

    #[test]
    fn create_rules() {
        let e = errors(
            r#"
version: v1alpha1
storage:
  pools:
    - { name: tank, mode: create, guid: "1", layout: raidz2, disks: [ { serial: A }, { serial: B } ], readOnly: true }
"#,
        );
        assert!(has(&e, "no guid yet"), "{e:?}");
        assert!(has(&e, "at least 3 disks"), "{e:?}");
        assert!(has(&e, "cannot be created read-only"), "{e:?}");
    }

    #[test]
    fn extra_vdevs_match_the_first() {
        let with = |layout: &str, extra: &str| {
            errors(&format!(
                "version: v1alpha1\nstorage: {{ pools: [ {{ name: tank, mode: create, layout: {layout}, disks: [ {{ serial: A }}, {{ serial: B }}, {{ serial: C }} ], extraVdevs: {extra} }} ] }}"
            ))
        };
        let three = "[ { disks: [ { serial: D }, { serial: E }, { serial: F } ] } ]";
        let one = "[ { disks: [ { serial: D } ] }, { disks: [ { serial: E } ] } ]";
        assert!(with("raidz1", three).is_empty());
        assert!(with("stripe", one).is_empty());
        assert!(has(
            &with("raidz1", one),
            "extraVdevs[1].disks: needs 3 disk(s) like the pool's first vdev, got 1"
        ));
        assert!(has(&with("stripe", three), "needs 1 disk(s)"));
        assert!(has(&with("raidz1", "[ { disks: [] } ]"), "got 0"));
        assert!(has(
            &with(
                "raidz1",
                "[ { disks: [ { serial: D }, { serial: D }, { serial: B } ] } ]"
            ),
            "extraVdevs[0].disks[2]: serial B is already claimed at storage.pools[0].disks[1]"
        ));

        let e = errors(
            "version: v1alpha1\nstorage: { pools: [ { name: tank, mode: import, guid: \"1\", extraVdevs: [ { disks: [] } ] } ] }",
        );
        assert!(has(&e, "extraVdevs[0].disks: no disks"), "{e:?}");
    }

    #[test]
    fn disk_claimed_once() {
        let e = errors(
            r#"
version: v1alpha1
storage:
  pools:
    - { name: a, mode: create, layout: stripe, disks: [ { wwn: "0xAB" } ] }
    - { name: b, mode: create, layout: stripe, disks: [ { serial: S } ], spares: [ { wwn: "naa.AB" } ] }
"#,
        );
        assert!(
            has(&e, "already claimed at storage.pools[0].disks[0]"),
            "{e:?}"
        );
    }

    #[test]
    fn disk_ref_needs_one_identity() {
        let e = errors(
            r#"
version: v1alpha1
storage:
  pools:
    - { name: a, mode: create, layout: stripe, disks: [ { wwn: "0xab", serial: S }, {} ] }
"#,
        );
        assert_eq!(
            e.iter()
                .filter(|m| m.contains("exactly one of wwn or serial"))
                .count(),
            2,
            "{e:?}"
        );
    }

    #[test]
    fn pool_names() {
        for bad in [
            "mirror", "logs", "spares", "raidz9", "c0t0", "1tank", "ta/nk", "",
        ] {
            assert!(super::valid_pool_name(bad).is_err(), "{bad}");
        }
        for good in ["tank", "puddle", "cache2x", "my-pool.1"] {
            assert!(super::valid_pool_name(good).is_ok(), "{good}");
        }
        for bad in ["-r", "-t/all", "", "/tank", "tank/", "tank/a@b", "tank/a b"] {
            assert!(super::valid_dataset_name(bad).is_err(), "{bad}");
        }
        assert!(super::valid_dataset_name("tank/apps/-x").is_ok());
    }

    #[test]
    fn datasets_mount_only_under_their_pool() {
        for good in ["none", "legacy", "/tank", "/tank/a/b"] {
            assert!(super::valid_mountpoint("tank", good), "{good}");
        }
        for bad in [
            "/",
            "/etc",
            "/tanker",
            "/tank/../etc",
            "/tank//a",
            "/tank/",
            "tank",
        ] {
            assert!(!super::valid_mountpoint("tank", bad), "{bad}");
        }
    }

    #[test]
    fn dataset_rules() {
        let e = errors(
            r#"
version: v1alpha1
storage:
  pools: [ { name: tank, mode: import, guid: "42" } ]
  datasets:
    - { name: other/x }
    - { name: "tank//x" }
    - { name: tank/x, properties: { encryption: "on", used: "1", quota: lots, "Bad Key": x } }
    - { name: tank/x }
"#,
        );
        assert!(has(&e, "pool \"other\" is not defined"), "{e:?}");
        assert!(has(&e, "empty or invalid component"), "{e:?}");
        assert!(has(&e, "properties.encryption"), "{e:?}");
        assert!(has(&e, "properties.used"), "{e:?}");
        assert!(has(&e, "properties.quota"), "{e:?}");
        assert!(has(&e, "invalid property name"), "{e:?}");
        assert!(has(&e, "duplicate dataset"), "{e:?}");
    }

    #[test]
    fn identity_rules() {
        let e = errors(
            r#"
version: v1alpha1
identity:
  groups: [ { name: media, gid: 2000 }, { name: media, gid: 0 } ]
  users: [ { name: Media, uid: 2000, groups: [nope] }, { name: b, uid: 2000 } ]
"#,
        );
        for needle in [
            "duplicate group name",
            "gid 0 is reserved",
            "invalid user name",
            "group \"nope\"",
            "duplicate uid 2000",
        ] {
            assert!(has(&e, needle), "{needle}: {e:?}");
        }
    }

    #[test]
    fn hostnames() {
        assert!(super::valid_hostname("tank-01.lan"));
        for bad in ["", "-a", "a-", "UPPER", "a_b", "a..b"] {
            assert!(!super::valid_hostname(bad), "{bad}");
        }
    }

    #[test]
    fn empty_config_is_valid() {
        assert!(errors("version: v1alpha1").is_empty());
    }

    #[test]
    fn network_interfaces() {
        let ok = errors(
            r#"
version: v1alpha1
host:
  hostname: nas1
  network:
    interfaces:
      - { name: enp1s0, addresses: [10.0.10.5/24, "fd00::5/64"], gateways: [10.0.10.1], dns: [10.0.10.1] }
      - { mac: "AA:bb:cc:dd:ee:ff" }
"#,
        );
        assert!(ok.is_empty(), "{ok:?}");
        let e = errors(
            r#"
version: v1alpha1
host:
  network:
    interfaces:
      - { name: enp1s0, mac: "aa:bb:cc:dd:ee:ff" }
      - {}
      - { name: "this-name-is-too-long" }
      - { mac: "aa:bb:cc" }
      - { name: eth0, dhcp: false }
      - { name: eth1, addresses: [10.0.0.5], gateways: [nope], dns: ["10.0.0.300"] }
      - { name: eth1 }
"#,
        );
        for needle in [
            "interfaces[0]: set exactly one of name and mac",
            "interfaces[1]: set exactly one of name and mac",
            "interfaces[2].name",
            "interfaces[3].mac",
            "interfaces[4]: with dhcp off it needs at least one address",
            "interfaces[5].addresses[0]",
            "interfaces[5].gateways[0]",
            "interfaces[5].dns[0]",
            "interfaces[6]: eth1 is configured more than once",
        ] {
            assert!(has(&e, needle), "{needle}: {e:?}");
        }
    }

    #[test]
    fn hostnames_fit_the_kernel() {
        let long = "a".repeat(65);
        assert!(has(
            &errors(&format!("version: v1alpha1\nhost: {{ hostname: {long} }}")),
            "not a valid hostname"
        ));
    }

    #[test]
    fn snapshot_policy_rules() {
        let e = errors(
            r#"
version: v1alpha1
storage:
  pools: [ { name: tank, mode: import, guid: "1" } ]
  snapshotPolicies:
    - { name: often, datasets: [tank/apps, other/x], keep: { hourly: 24 } }
    - { name: often, datasets: [tank/apps], keep: {} }
    - { name: none, datasets: [], keep: { daily: 7 } }
"#,
        );
        assert!(has(&e, "pool \"other\" is not defined"), "{e:?}");
        assert!(has(&e, "duplicate snapshot policy"), "{e:?}");
        assert!(has(&e, "keeps nothing"), "{e:?}");
        assert!(has(&e, "already in a snapshot policy"), "{e:?}");
        assert!(has(&e, "no datasets"), "{e:?}");
        assert_eq!(e.len(), 5, "{e:?}");
    }

    #[test]
    fn volume_rules() {
        const VOLUME: &str = r#"
version: v1alpha1
storage:
  pools: [ { name: tank, mode: import, guid: "1" } ]
  datasets: [ { name: tank/apps } ]
  volumes:
    - { name: tank/vm/a, size: 10G, blockSize: 8K, properties: { compression: zstd } }
shares:
  nfs: [ { dataset: tank/apps, clients: [ { hosts: "*" } ] } ]
"#;
        assert!(errors(VOLUME).is_empty(), "{:?}", errors(VOLUME));
        for (from, to, needle) in [
            ("name: tank/vm/a", "name: tank", "below its pool's"),
            (
                "name: tank/vm/a",
                "name: ssd/a",
                "is not defined in storage.pools",
            ),
            ("name: tank/vm/a", "name: tank/apps", "duplicate dataset"),
            ("tank/apps }", "tank/vm/a/b }", "nothing can be below"),
            ("dataset: tank/apps", "dataset: tank/vm/a", "has no files"),
            ("10G", "12K", "multiple of the block size, 8K"),
            ("10G", "\"0\"", "more than nothing"),
            ("8K", "12K", "power of two"),
            ("8K", "1M", "power of two"),
            (
                "compression: zstd",
                "recordsize: 1M",
                "isn't a property of volumes",
            ),
            ("compression: zstd", "volsize: 1G", "follows from size"),
            ("compression: zstd", "volmode: full", "set by Nook"),
        ] {
            assert!(VOLUME.contains(from), "{from}");
            let e = errors(&VOLUME.replacen(from, to, 1));
            assert!(has(&e, needle), "{to}: {e:?}");
        }
    }

    #[test]
    fn provisioning_rules() {
        const PROVISIONING: &str = r#"
version: v1alpha1
host: { hostname: nas }
storage:
  pools: [ { name: tank, mode: import, guid: "1" } ]
  datasets: [ { name: tank/k8s }, { name: tank/other } ]
  provisioning:
    - { name: k8s, parent: tank/k8s, hosts: [nqn.one] }
shares:
  nfs: [ { dataset: tank/k8s, children: true, clients: [ { hosts: "*" } ] } ]
"#;
        assert!(
            errors(PROVISIONING).is_empty(),
            "{:?}",
            errors(PROVISIONING)
        );
        let more = |p: &str| format!("hosts: [nqn.one] }}\n    - {{ {p} }}");
        for (from, to, needle) in [
            ("name: k8s,", "name: \"K 8\",", "not a valid name"),
            (
                "parent: tank/k8s",
                "parent: tank/no",
                "not in storage.datasets",
            ),
            ("parent: tank/k8s", "parent: tank", "below the pool's own"),
            ("[nqn.one]", "[one]", "not the NQN"),
            ("{ hostname: nas }", "{}", "needs host.hostname"),
            (
                "hosts: [nqn.one] }",
                &more("name: k8s, parent: tank/other"),
                "duplicate name",
            ),
            (
                "hosts: [nqn.one] }",
                &more("name: b, parent: tank/k8s"),
                "already k8s's",
            ),
            ("tank/other }", "tank/k8s/pvc }", "only the provisioner k8s"),
            (
                "shares:",
                "  volumes: [ { name: tank/k8s/v, size: 1G } ]\nshares:",
                "only the provisioner k8s",
            ),
            (
                "shares:",
                "  snapshotPolicies: [ { name: a, datasets: [tank/k8s/v], keep: { daily: 1 } } ]\nshares:",
                "only the provisioner k8s",
            ),
        ] {
            assert!(PROVISIONING.contains(from), "{from}");
            let e = errors(&PROVISIONING.replacen(from, to, 1));
            assert!(has(&e, needle), "{to}: {e:?}");
        }
    }

    const PULL: &str = r#"
version: v1alpha1
storage:
  pools: [ { name: vault, mode: import, guid: "1" } ]
  datasets: [ { name: vault/home } ]
  replication:
    allow: [ { name: other, datasets: [vault/home] } ]
    pull:
      - name: home
        from: tank-01.lan
        ca: "-----BEGIN CERTIFICATE-----"
        cert: "-----BEGIN CERTIFICATE-----"
        datasets: [tank/apps, tank/apps/db, tank]
        into: vault/home
        keep: { daily: 30 }
"#;

    #[test]
    fn copies_keep_their_place_below_the_dataset_they_go_into() {
        assert!(errors(PULL).is_empty(), "{:?}", errors(PULL));
        let cfg: Config = serde_yaml_ng::from_str(PULL).unwrap();
        let pull = &cfg.storage.replication.pull[0];
        assert_eq!(pull.copy_of("tank/apps/db"), "vault/home/apps/db");
        assert_eq!(pull.copy_of("tank"), "vault/home/tank");
    }

    #[test]
    fn replication_rules() {
        for (from, to, needle) in [
            ("into: vault/home", "into: vault", "below the pool's own"),
            (
                "into: vault/home",
                "into: other/x",
                "pool \"other\" is not defined",
            ),
            ("{ daily: 30 }", "{}", "keeps nothing"),
            ("tank-01.lan", "https://tank-01", "must be a host name"),
            (
                "datasets: [tank/apps,",
                "datasets: [ssd/apps, tank/apps,",
                "its copy would be",
            ),
            (
                "name: vault/home }",
                "name: vault/home/apps }",
                "a copy that storage.replication",
            ),
            (
                "name: vault/home }",
                "name: vault/home/apps/x }",
                "a copy that storage.replication",
            ),
            ("{ name: other", "{ name: a:b", "not a valid name"),
            (
                "cert: \"-----BEGIN CERTIFICATE-----\"",
                "cert: \"-----BEGIN CERTIFICATE----- -----BEGIN PRIVATE KEY-----\"",
                "has a private key",
            ),
        ] {
            assert!(PULL.contains(from), "{from}");
            let e = errors(&PULL.replacen(from, to, 1));
            assert!(has(&e, needle), "{to}: {e:?}");
        }
    }

    #[test]
    fn snapshot_retention_is_by_dataset() {
        let cfg: Config = serde_yaml_ng::from_str(
            r#"
version: v1alpha1
storage:
  snapshotPolicies:
    - { name: apps, datasets: [tank/apps, tank/db], keep: { hourly: 48, daily: 14 } }
"#,
        )
        .unwrap();
        let r = cfg.storage.snapshot_retention();
        assert_eq!(r.len(), 2);
        assert_eq!(r["tank/db"].to_string(), "48 hourly, 14 daily");
    }

    #[test]
    fn log_destination_rules() {
        let e = errors(
            r#"
version: v1alpha1
host:
  logging:
    destinations:
      - { endpoint: "udp://siem:514", format: rfc5424 }
      - { endpoint: "tls://siem:6514", format: rfc5424 }
      - { endpoint: "tcp://siem", format: json_lines }
      - { endpoint: "tcp://siem:5170", format: json_lines, ca: "x" }
      - { endpoint: "tcp://[fd00::1]:5170", format: json_lines }
      - { endpoint: "tcp://[fd00::1]:5170", format: json_lines }
      - { endpoint: "tcp://b:1", format: json_lines, cert: "x" }
      - { endpoint: "tls://b:2", format: json_lines, ca: "-----BEGIN CERTIFICATE-----", cert: "x" }
      - { endpoint: "tls://b:3", format: json_lines, ca: "-----BEGIN CERTIFICATE-----", cert: "-----BEGIN PRIVATE KEY-----" }
"#,
        );
        assert!(has(&e, "a certificate only applies to tls://"), "{e:?}");
        assert!(has(&e, "not a certificate in PEM"), "{e:?}");
        assert!(has(&e, "contains a private key"), "{e:?}");
        assert!(has(&e, "must start with tcp:// or tls://"), "{e:?}");
        assert!(has(&e, "tls needs the PEM certificate"), "{e:?}");
        assert!(has(&e, "needs a port"), "{e:?}");
        assert!(has(&e, "only applies to tls://"), "{e:?}");
        assert!(has(&e, "duplicate endpoint"), "{e:?}");
        assert_eq!(e.len(), 8, "{e:?}");
    }

    #[test]
    fn nfs_export_rules() {
        let e = errors(
            r#"
version: v1alpha1
storage:
  pools: [ { name: tank, mode: import, guid: "1" } ]
shares:
  nfs:
    - { dataset: tank/media, clients: [ { hosts: 10.0.10.0/24, access: rw }, { hosts: "a b" } ] }
    - { dataset: tank/media, clients: [ { hosts: "*" } ] }
    - { dataset: other/x, clients: [] }
"#,
        );
        assert!(has(&e, "is not an address"), "{e:?}");
        assert!(has(&e, "exported twice"), "{e:?}");
        assert!(has(&e, "not on a pool"), "{e:?}");
        assert!(has(&e, "no clients"), "{e:?}");
        assert_eq!(e.len(), 4, "{e:?}");
    }

    #[test]
    fn dataset_owner_mode_is_octal() {
        let e = errors(
            r#"
version: v1alpha1
storage:
  pools: [ { name: tank, mode: import, guid: "1" } ]
  datasets:
    - { name: tank/a, owner: { uid: 2000, gid: 2000, mode: "0775" } }
    - { name: tank/b, owner: { uid: 2000, gid: 2000, mode: "0995" } }
    - { name: tank/c, owner: { uid: 2000, gid: 2000 } }
"#,
        );
        assert!(has(&e, "not an octal mode"), "{e:?}");
        assert_eq!(e.len(), 1, "{e:?}");
    }
}
