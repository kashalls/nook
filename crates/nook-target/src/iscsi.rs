//! The kernel's iSCSI target, set up as `targetcli` does it. Each share is a
//! target of its own with one disk.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;
use nook_config::{ISCSI_PORT, IscsiDevice, IscsiSecrets};

use crate::configfs::{get, link, names, private, rmdir, set, unlink};

pub struct Target {
    root: PathBuf,
    /// Where volumes' devices are, by name.
    volumes: PathBuf,
}

fn mkdir(dir: &Path) -> anyhow::Result<()> {
    fs::create_dir_all(dir).with_context(|| dir.display().to_string())
}

impl Target {
    pub fn new(root: impl Into<PathBuf>, volumes: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            volumes: volumes.into(),
        }
    }

    fn device(&self, d: &IscsiDevice) -> PathBuf {
        self.volumes.join(&d.target.volume)
    }

    fn disks(&self) -> PathBuf {
        self.root.join("core/iblock_0")
    }

    fn disk(&self, iqn: &str) -> PathBuf {
        self.disks().join(iqn)
    }

    fn group(&self, iqn: &str) -> PathBuf {
        self.root.join("iscsi").join(iqn).join("tpgt_1")
    }

    /// Make the target offer `devices`, and nothing else, to their initiators
    /// that have a secret. Only the sessions of those that lost their access, or
    /// got another secret, end.
    pub fn apply(&self, devices: &[IscsiDevice], secrets: &IscsiSecrets) -> anyhow::Result<()> {
        private(&self.root)?;
        let wanted: BTreeMap<&str, &IscsiDevice> =
            devices.iter().map(|d| (d.target.iqn.as_str(), d)).collect();
        for old in names(&self.root.join("iscsi"))? {
            if old.starts_with("iqn.") && !wanted.contains_key(old.as_str()) {
                self.remove(&old)?;
            }
        }
        for old in names(&self.disks())? {
            // The kernel has files there too.
            if old.starts_with("iqn.") && !wanted.contains_key(old.as_str()) {
                rmdir(&self.disks().join(&old))?;
            }
        }
        let mut result = Ok(());
        for d in wanted.values() {
            let iqn = &d.target.iqn;
            let allowed: BTreeMap<&str, &str> = (d.target.initiators.iter())
                .filter_map(|i| Some((i.as_str(), secrets.get(i)?.secret.as_str())))
                .collect();
            let missing = match (self.device(d).exists(), allowed.is_empty()) {
                (false, _) => "device",
                (_, true) => "initiator with a secret",
                _ => {
                    let offered = self.offer(d, &allowed);
                    if let Err(e) = &offered {
                        eprintln!("{} isn't offered: {e:#}", d.target.volume);
                    }
                    result = result.and(offered);
                    continue;
                }
            };
            eprintln!("{} has no {missing}, so it isn't offered", d.target.volume);
            self.remove(iqn)?;
        }
        result
    }

    fn offer(&self, d: &IscsiDevice, allowed: &BTreeMap<&str, &str>) -> anyhow::Result<()> {
        let iqn = &d.target.iqn;
        let (disk, uuid) = (self.disk(iqn), d.uuid());
        let serial = disk.join("wwn/vpd_unit_serial");
        if disk.exists() && !(get(&serial).ends_with(&uuid) && get(&disk.join("enable")) == "1") {
            self.remove(iqn)?;
        }
        if !disk.exists() {
            mkdir(&disk)?;
            set(
                &disk.join("control"),
                &format!("udev_path={}", self.device(d).display()),
            )?;
            set(&serial, &uuid)?;
            set(&disk.join("wwn/vendor_id"), "Nook")?;
            set(&disk.join("wwn/product_id"), "Volume")?;
            set(&disk.join("enable"), "1")?;
            // Lets what is deleted on the disk free its space here.
            set(&disk.join("attrib/emulate_tpu"), "1")?;
        }

        let group = self.group(iqn);
        let lun = group.join("lun/lun_0");
        mkdir(&group)?;
        for (name, value) in [
            ("authentication", "1"),
            ("generate_node_acls", "0"),
            // Only show the share to those who may use it.
            ("demo_mode_discovery", "0"),
        ] {
            set(&group.join("attrib").join(name), value)?;
        }
        if !names(&lun)?.contains("disk") {
            mkdir(&lun)?;
            link(&lun, "disk", &disk)?;
        }

        let access = group.join("acls");
        for name in names(&access)? {
            let has = get(&access.join(&name).join("auth/password"));
            if allowed.get(name.as_str()) != Some(&has.as_str()) {
                self.refuse(iqn, &name)?;
            }
        }
        let have = names(&access)?;
        for (name, secret) in allowed.iter().filter(|(n, _)| !have.contains(**n)) {
            let acl = access.join(name);
            mkdir(&acl)?;
            set(&acl.join("auth/userid"), name)?;
            set(&acl.join("auth/password"), secret)?;
            let mapped = acl.join("lun_0");
            mkdir(&mapped)?;
            link(&mapped, "disk", &lun)?;
        }

        // Takes IPv4 too.
        mkdir(&group.join("np").join(format!("[::]:{ISCSI_PORT}")))?;
        if get(&group.join("enable")) != "1" {
            set(&group.join("enable"), "1")?;
        }
        Ok(())
    }

    /// The kernel ends the machine's sessions with this.
    fn refuse(&self, iqn: &str, initiator: &str) -> anyhow::Result<()> {
        let acl = self.group(iqn).join("acls").join(initiator);
        let mapped = acl.join("lun_0");
        if mapped.exists() {
            unlink(&mapped.join("disk"))?;
            rmdir(&mapped)?;
        }
        rmdir(&acl)
    }

    fn remove(&self, iqn: &str) -> anyhow::Result<()> {
        let group = self.group(iqn);
        if group.exists() {
            if get(&group.join("enable")) == "1" {
                set(&group.join("enable"), "0")?;
            }
            for portal in names(&group.join("np"))? {
                rmdir(&group.join("np").join(portal))?;
            }
            for initiator in names(&group.join("acls"))? {
                self.refuse(iqn, &initiator)?;
            }
            let lun = group.join("lun/lun_0");
            if lun.exists() {
                unlink(&lun.join("disk"))?;
                rmdir(&lun)?;
            }
            rmdir(&group)?;
        }
        for dir in [self.root.join("iscsi").join(iqn), self.disk(iqn)] {
            if dir.exists() {
                rmdir(&dir)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use nook_config::{IscsiSecret, IscsiTarget};

    use super::*;

    fn device(volume: &str, initiators: &[&str]) -> IscsiDevice {
        IscsiDevice {
            target: IscsiTarget {
                iqn: format!("iqn.x:{}", volume.replace('/', ":")),
                volume: volume.into(),
                initiators: initiators.iter().map(|i| i.to_string()).collect(),
            },
            guid: volume.len() as u64,
        }
    }

    fn secrets(of: &[(&str, &str)]) -> IscsiSecrets {
        (of.iter())
            .map(|(name, secret)| {
                let secret = IscsiSecret {
                    secret: secret.to_string(),
                    set_at: 1,
                };
                (name.to_string(), secret)
            })
            .collect()
    }

    #[test]
    fn follows_what_is_shared() {
        let dir = tempfile::tempdir().unwrap();
        let (root, zvol) = (dir.path().join("target"), dir.path().join("zvol"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(root.join("iscsi/discovery_auth")).unwrap();
        fs::create_dir_all(zvol.join("tank")).unwrap();
        for v in ["a", "bb"] {
            fs::write(zvol.join("tank").join(v), "").unwrap();
        }
        let t = Target::new(&root, &zvol);
        let offered = || {
            let all = names(&root.join("iscsi")).unwrap().into_iter();
            all.filter(|n| get(&t.group(n).join("enable")) == "1")
                .collect::<Vec<_>>()
        };
        let allowed = |iqn: &str| {
            let dir = t.group(iqn).join("acls");
            names(&dir).unwrap().into_iter().collect::<Vec<_>>()
        };
        // When a machine was let in, to see whether its sessions went on.
        let since = |iqn: &str, initiator: &str| -> SystemTime {
            let disk = t.group(iqn).join("acls").join(initiator).join("lun_0/disk");
            fs::symlink_metadata(disk).unwrap().modified().unwrap()
        };
        let (a, b) = ("iqn.x:tank:a", "iqn.x:tank:bb");

        // Without a secret a machine isn't let in, and neither is anyone else.
        let shares = [
            device("tank/a", &["iqn.one", "iqn.two"]),
            device("tank/bb", &["iqn.two"]),
            device("tank/locked", &["iqn.one"]),
        ];
        t.apply(&shares, &secrets(&[("iqn.one", "s1")])).unwrap();
        assert_eq!(offered(), [a]);
        assert_eq!(allowed(a), ["iqn.one"]);
        let auth = t.group(a).join("acls/iqn.one/auth");
        assert_eq!(get(&auth.join("userid")), "iqn.one");
        assert_eq!(get(&auth.join("password")), "s1");
        for (name, value) in [("authentication", "1"), ("generate_node_acls", "0")] {
            assert_eq!(get(&t.group(a).join("attrib").join(name)), value);
        }
        assert!(t.group(a).join("np/[::]:3260").exists());
        let disk = t.disk(a);
        let path = format!("udev_path={}", zvol.join("tank/a").display());
        assert_eq!(get(&disk.join("control")), path);
        assert_eq!(get(&disk.join("wwn/vpd_unit_serial")), shares[0].uuid());

        // Another machine's secret, or none, doesn't disturb those connected.
        let first = since(a, "iqn.one");
        std::thread::sleep(Duration::from_millis(20));
        let both = secrets(&[("iqn.one", "s1"), ("iqn.two", "s2")]);
        t.apply(&shares, &both).unwrap();
        assert_eq!(offered(), [a, b]);
        assert_eq!(allowed(a), ["iqn.one", "iqn.two"]);
        assert_eq!(since(a, "iqn.one"), first);

        // Whoever got another secret has to come back, and only they.
        let second = since(a, "iqn.two");
        std::thread::sleep(Duration::from_millis(20));
        let changed = secrets(&[("iqn.one", "new"), ("iqn.two", "s2")]);
        t.apply(&shares, &changed).unwrap();
        assert!(since(a, "iqn.one") > first);
        assert_eq!(since(a, "iqn.two"), second);
        assert_eq!(get(&auth.join("password")), "new");
        let fewer = [device("tank/a", &["iqn.one"]), shares[1].clone()];
        t.apply(&fewer, &changed).unwrap();
        assert_eq!(allowed(a), ["iqn.one"]);

        // A volume made anew is another disk, and one that is gone isn't one.
        let anew = IscsiDevice {
            guid: 99,
            ..fewer[0].clone()
        };
        t.apply(&[anew.clone(), shares[1].clone()], &changed)
            .unwrap();
        assert_eq!(get(&disk.join("wwn/vpd_unit_serial")), anew.uuid());
        fs::remove_file(zvol.join("tank/bb")).unwrap();
        t.apply(&[anew, shares[1].clone()], &changed).unwrap();
        assert_eq!(offered(), [a]);

        t.apply(&[], &IscsiSecrets::new()).unwrap();
        assert!(names(&t.disks()).unwrap().is_empty());
        assert_eq!(
            names(&root.join("iscsi"))
                .unwrap()
                .into_iter()
                .collect::<Vec<_>>(),
            ["discovery_auth"]
        );
    }
}
