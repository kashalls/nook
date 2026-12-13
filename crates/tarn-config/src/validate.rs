use std::collections::{BTreeMap, BTreeSet};

use crate::{Config, DiskRef, PoolMode, VERSION, props};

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
struct Errs(Vec<ValidationError>);

impl Errs {
    fn push(&mut self, path: impl Into<String>, message: impl Into<String>) {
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
    if let Some(h) = &cfg.host.hostname {
        if !valid_hostname(h) {
            e.push("host.hostname", format!("{h:?} is not a valid hostname"));
        }
    }
    validate_identity(cfg, &mut e);
    validate_storage(cfg, &mut e);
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
        if g.gid < MIN_ID || g.gid == NOBODY {
            e.push(
                &p,
                format!("gid {} is reserved (use {MIN_ID}..{NOBODY})", g.gid),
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
        if u.uid < MIN_ID || u.uid == NOBODY {
            e.push(
                &p,
                format!("uid {} is reserved (use {MIN_ID}..{NOBODY})", u.uid),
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
                    Some(_) => {}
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
        let refs = pool
            .disks
            .iter()
            .map(|d| ("disks", d))
            .chain(pool.spares.iter().map(|d| ("spares", d)));
        for (j, (field, d)) in refs.enumerate() {
            let dp = format!("{p}.{field}[{j}]");
            validate_disk_ref(d, &dp, e);
            if let Some(k) = disk_key(d) {
                if let Some(prev) = claimed.insert(k, dp.clone()) {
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
        for (k, v) in &ds.properties {
            let pp = format!("{p}.properties.{k}");
            if !props::valid_key(k) {
                e.push(&pp, "invalid property name");
            } else if let Some(why) = props::unmanaged_reason(k) {
                e.push(&pp, why);
            } else if let Err(msg) = props::normalize(k, v) {
                e.push(&pp, msg);
            }
        }
    }
}

fn valid_hostname(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 253
        && h.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

fn valid_account_name(n: &str) -> bool {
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

fn valid_dataset_name(n: &str) -> Result<(), String> {
    if n.len() > 255 {
        return Err(format!("dataset name {n:?} is longer than 255 characters"));
    }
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
}
