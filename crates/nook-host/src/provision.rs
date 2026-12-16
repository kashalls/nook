//! Volumes that a provisioner, such as Kubernetes, makes and destroys itself.
//! The config gives it one dataset. What is right below that and carries its
//! mark is its own; it can't touch anything else.

use std::collections::BTreeMap;
use std::time::Duration;

use nook_config::{NvmeDevice, NvmeTarget, Provisioner, nvme_name};
use nook_pki::approval::Change;
use nook_plan::System;
use nook_zfs::Zfs;
use serde::{Deserialize, Serialize};

use crate::{ErrorKind, HostError, unavailable};

/// The property that says whose a volume is.
const MARK: &str = "nook:provisioner";
const BLOCK: u64 = nook_config::Volume::BLOCK;
/// Udev and the NFS server can hold on to a volume for a moment.
const BUSY_TRIES: u32 = 5;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provisioned {
    /// Without the parent.
    pub name: String,
    pub size: u64,
    /// Where its files are, unless it is a block device.
    pub path: Option<String>,
    /// What to connect to for a block device.
    pub nqn: Option<String>,
    /// The machine that may use the block device now.
    pub host: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provisioning {
    /// The running boot and this host's name, which signatures name.
    pub boot_id: String,
    pub hostname: String,
    pub parent: String,
    /// How much the parent has room for, in bytes.
    pub available: u64,
    pub volumes: Vec<Provisioned>,
}

fn invalid(m: impl std::fmt::Display) -> HostError {
    HostError::new(ErrorKind::Invalid, m)
}

fn refused(m: impl std::fmt::Display) -> HostError {
    HostError::new(ErrorKind::Precondition, m)
}

pub(crate) struct Volumes<'a> {
    pub zfs: &'a dyn Zfs,
    pub sys: &'a dyn System,
    pub who: &'a Provisioner,
}

pub(crate) fn provisioner(sys: &dyn System, name: &str) -> Result<Provisioner, HostError> {
    (sys.provisioners().map_err(unavailable)?.into_iter())
        .find(|p| p.name == name)
        .ok_or_else(|| {
            HostError::new(
                ErrorKind::Denied,
                format!("storage.provisioning has no {name:?}"),
            )
        })
}

impl Volumes<'_> {
    fn dataset(&self, name: &str) -> Result<String, HostError> {
        let full = format!("{}/{name}", self.who.parent);
        nook_config::valid_dataset_name(&full).map_err(invalid)?;
        if name.is_empty() || name.contains('/') {
            return Err(invalid(format!("{name:?} is not a volume's name")));
        }
        Ok(full)
    }

    /// The volume `name`, if there is one. Another's dataset in its place is an
    /// error.
    fn find(&self, name: &str) -> Result<Option<Provisioned>, HostError> {
        let dataset = self.dataset(name)?;
        let pool = dataset.split('/').next().unwrap_or_default();
        let all = self.zfs.datasets(pool).map_err(unavailable)?;
        if !all.contains(&dataset) {
            return Ok(None);
        }
        self.read(name, &dataset)?
            .map(Some)
            .ok_or_else(|| refused(format!("{dataset} wasn't made by {}", self.who.name)))
    }

    /// The volume `name`, unless it isn't this provisioner's.
    fn read(&self, name: &str, dataset: &str) -> Result<Option<Provisioned>, HostError> {
        let keys = [MARK, "volsize", "refquota", "mountpoint"].map(String::from);
        let props = self.zfs.properties(dataset, &keys).map_err(unavailable)?;
        let mine =
            (props.get(MARK)).is_some_and(|p| p.source == "local" && p.value == self.who.name);
        if !mine {
            return Ok(None);
        }
        let get = |k: &str| props.get(k).map(|p| p.value.as_str()).unwrap_or_default();
        let number = |k: &str| get(k).parse::<u64>().ok();
        let volume = match number("volsize") {
            Some(size) => {
                let published = self.sys.nvme_published().map_err(unavailable)?;
                // Its name is the one it was published with, even if the host
                // has been renamed since.
                let target =
                    (published.into_iter().map(|d| d.target)).find(|t| t.volume == dataset);
                let (nqn, host) = match target {
                    Some(t) => (t.nqn, t.hosts.into_iter().next()),
                    None => (self.nqn(dataset)?, None),
                };
                Provisioned {
                    name: name.into(),
                    size,
                    path: None,
                    nqn: Some(nqn),
                    host,
                }
            }
            None => Provisioned {
                name: name.into(),
                size: number("refquota").unwrap_or_default(),
                path: Some(get("mountpoint").into()),
                nqn: None,
                host: None,
            },
        };
        Ok(Some(volume))
    }

    fn nqn(&self, dataset: &str) -> Result<String, HostError> {
        Ok(nvme_name(
            &self.sys.hostname().map_err(unavailable)?,
            dataset,
        ))
    }

    fn own(&self, name: &str) -> Result<Provisioned, HostError> {
        self.find(name)?
            .ok_or_else(|| refused(format!("{} has no volume {name}", self.who.name)))
    }

    /// All of the provisioner's volumes, or only `name`, and the room left.
    pub fn list(&self, name: Option<&str>) -> Result<(Vec<Provisioned>, u64), HostError> {
        let parent = &self.who.parent;
        let available = (self.zfs.properties(parent, &["available".into()]))
            .map_err(unavailable)?
            .get("available")
            .and_then(|v| v.value.parse().ok())
            .unwrap_or_default();
        if let Some(name) = name {
            let found = self.find(name)?;
            return Ok((found.into_iter().collect(), available));
        }
        let pool = parent.split('/').next().unwrap_or_default();
        let mut volumes = Vec::new();
        for dataset in self.zfs.datasets(pool).map_err(unavailable)? {
            let child = (dataset.strip_prefix(parent.as_str())).and_then(|r| r.strip_prefix('/'));
            if let Some(name) = child.filter(|n| !n.contains('/')) {
                volumes.extend(self.read(name, &dataset)?);
            }
        }
        Ok((volumes, available))
    }

    /// Asking again for what is already so does nothing, because whoever asks
    /// may not have seen that it worked.
    pub fn change(&self, change: &Change) -> Result<(), HostError> {
        let dataset = self.dataset(change.name())?;
        match change {
            Change::CreateFiles { name, size } => {
                if self.exists(name, *size, false)? {
                    return Ok(());
                }
                let props = self.props([("refquota", size.to_string())]);
                (self.zfs.create_dataset(&dataset, &props)).map_err(unavailable)?;
                self.own_like_parent(&dataset).map_err(|e| {
                    let undone = self.destroy(&dataset, true);
                    unavailable(match undone {
                        Ok(()) => e,
                        Err(u) => format!("{e}; {dataset} is left over: {u}"),
                    })
                })
            }
            Change::CreateBlock { name, size, sparse } => {
                if *size % BLOCK != 0 {
                    return Err(invalid(format!("the size must be a multiple of {BLOCK}")));
                }
                if self.exists(name, *size, true)? {
                    return Ok(());
                }
                let props = self.props([("volmode", "dev".into())]);
                (self.zfs.create_volume(&dataset, *size, *sparse, &props)).map_err(unavailable)
            }
            Change::Grow { name, size } => {
                let volume = self.own(name)?;
                let block = volume.nqn.is_some();
                if *size < volume.size || (block && *size % BLOCK != 0) {
                    return Err(invalid(format!(
                        "{size} isn't a size that {dataset} can grow to"
                    )));
                }
                let key = if block { "volsize" } else { "refquota" };
                (self.zfs.set_property(&dataset, key, &size.to_string())).map_err(unavailable)?;
                if block {
                    self.sys.refresh_nvme().map_err(unavailable)?;
                }
                Ok(())
            }
            Change::Publish { name, host } => self.publish(name, dataset, host),
            Change::Unpublish { name, host } => {
                // Even if it isn't published, since an earlier try may have
                // failed to cut the connection.
                if self.find(name)?.is_none_or(|v| v.nqn.is_none()) {
                    return Ok(());
                }
                let mut all = self.sys.nvme_published().map_err(unavailable)?;
                all.retain(|d| d.target.volume != dataset || !d.target.hosts.contains(host));
                self.sys.set_nvme_published(&all).map_err(unavailable)
            }
            Change::Destroy { name } => {
                let Some(volume) = self.find(name)? else {
                    return Ok(());
                };
                if let Some(host) = volume.host {
                    return Err(refused(format!("{host} still uses {dataset}")));
                }
                self.destroy(&dataset, volume.path.is_some())
            }
        }
    }

    /// Whoever may write to the parent may write to what is made in it.
    fn own_like_parent(&self, dataset: &str) -> Result<(), String> {
        let path = |ds: &str| {
            nook_plan::mounted_at(self.zfs, ds)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("{ds} is not mounted"))
        };
        let (uid, gid, mode) =
            (self.sys.owner(&path(&self.who.parent)?)).map_err(|e| e.to_string())?;
        // The helper's unit can't set the setuid and setgid bits.
        (self
            .sys
            .set_owner(&path(dataset)?, uid, gid, Some(mode & 0o1777)))
        .map_err(|e| e.to_string())
    }

    fn props<const N: usize>(&self, with: [(&str, String); N]) -> BTreeMap<String, String> {
        (with.into_iter().map(|(k, v)| (k.to_string(), v)))
            .chain([(MARK.to_string(), self.who.name.clone())])
            .collect()
    }

    /// Whether what is asked for was made before.
    fn exists(&self, name: &str, size: u64, block: bool) -> Result<bool, HostError> {
        if size == 0 {
            return Err(invalid("the size must be more than nothing"));
        }
        match self.find(name)? {
            Some(v) if v.size == size && v.nqn.is_some() == block => Ok(true),
            Some(_) => Err(refused(format!("{name} exists already, and is different"))),
            // Creating it would make a missing parent too, with none of the
            // config's properties.
            None if self.room()? => Ok(false),
            None => Err(unavailable(format!("there is no {}", self.who.parent))),
        }
    }

    fn room(&self) -> Result<bool, HostError> {
        let pool = self.who.parent.split('/').next().unwrap_or_default();
        let all = self.zfs.datasets(pool).map_err(unavailable)?;
        Ok(all.contains(&self.who.parent))
    }

    /// Only one machine at a time, because the filesystem on it is made for that.
    fn publish(&self, name: &str, dataset: String, host: &String) -> Result<(), HostError> {
        let volume = self.own(name)?;
        let Some(nqn) = volume.nqn else {
            return Err(invalid(format!("{dataset} isn't a block device")));
        };
        if !self.who.hosts.contains(host) {
            return Err(HostError::new(
                ErrorKind::Denied,
                format!("storage.provisioning doesn't list {host}"),
            ));
        }
        if !(self.sys.nvme_keys().map_err(unavailable)?).contains_key(host) {
            return Err(refused(format!(
                "{host} has no key; make one with nookctl nvme-key"
            )));
        }
        match volume.host {
            Some(h) if h == *host => return self.sys.refresh_nvme().map_err(unavailable),
            Some(h) => return Err(refused(format!("{h} still uses {dataset}"))),
            None => {}
        }
        let guid = (self.zfs.properties(&dataset, &["guid".into()]))
            .map_err(unavailable)?
            .get("guid")
            .and_then(|v| v.value.parse().ok())
            .ok_or_else(|| unavailable(format!("{dataset} has no GUID")))?;
        let mut all = self.sys.nvme_published().map_err(unavailable)?;
        all.push(NvmeDevice {
            target: NvmeTarget {
                nqn,
                volume: dataset,
                hosts: vec![host.clone()],
            },
            guid,
        });
        self.sys.set_nvme_published(&all).map_err(unavailable)
    }

    fn destroy(&self, dataset: &str, files: bool) -> Result<(), HostError> {
        let mut tries = 0;
        loop {
            if files {
                self.sys.refresh_nfs().map_err(unavailable)?;
            }
            let e = match self.zfs.destroy(dataset) {
                Ok(()) => return Ok(()),
                Err(e) => e.to_string(),
            };
            tries += 1;
            if !e.contains("busy") || tries == BUSY_TRIES {
                return Err(refused(e));
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}

#[cfg(test)]
mod tests {
    use nook_plan::FakeSystem;
    use nook_zfs::fake::FakeZfs;

    use super::*;

    const G: u64 = 1 << 30;

    struct Nas {
        zfs: FakeZfs,
        sys: FakeSystem,
        who: Provisioner,
    }

    impl Nas {
        fn new() -> Self {
            let zfs = FakeZfs::new();
            zfs.create_pool(&crate::tests::tank()).unwrap();
            let mounted = |ds: &str| {
                BTreeMap::from([
                    ("mounted".to_string(), "yes".to_string()),
                    ("mountpoint".to_string(), format!("/{ds}")),
                ])
            };
            for ds in ["tank/k8s", "tank/k8s/manual", "tank/other"] {
                zfs.create_dataset(ds, &mounted(ds)).unwrap();
            }
            let sys = FakeSystem::default();
            sys.set_hostname("nas").unwrap();
            let who = Provisioner {
                name: "k8s".into(),
                parent: "tank/k8s".into(),
                hosts: vec!["nqn.one".into(), "nqn.two".into()],
            };
            sys.set_provisioners(std::slice::from_ref(&who)).unwrap();
            Self { zfs, sys, who }
        }

        fn volumes(&self) -> Volumes<'_> {
            Volumes {
                zfs: &self.zfs,
                sys: &self.sys,
                who: &self.who,
            }
        }

        fn change(&self, c: Change) -> Result<(), ErrorKind> {
            self.volumes().change(&c).map_err(|e| e.kind)
        }

        fn get(&self, name: &str) -> Option<Provisioned> {
            self.volumes().list(Some(name)).unwrap().0.pop()
        }
    }

    fn block(name: &str, size: u64) -> Change {
        Change::CreateBlock {
            name: name.into(),
            size,
            sparse: true,
        }
    }

    #[test]
    fn a_block_device_goes_from_machine_to_machine() {
        let nas = Nas::new();
        nas.change(block("pvc-1", G)).unwrap();
        nas.change(block("pvc-1", G)).unwrap();
        assert_eq!(
            nas.change(block("pvc-1", 2 * G)),
            Err(ErrorKind::Precondition)
        );
        assert_eq!(nas.change(block("pvc-2", G + 1)), Err(ErrorKind::Invalid));
        assert_eq!(nas.change(block("pvc-2", 0)), Err(ErrorKind::Invalid));

        let publish = |host: &str| Change::Publish {
            name: "pvc-1".into(),
            host: host.into(),
        };
        let unpublish = |host: &str| Change::Unpublish {
            name: "pvc-1".into(),
            host: host.into(),
        };
        let destroy = || Change::Destroy {
            name: "pvc-1".into(),
        };
        assert_eq!(nas.change(publish("nqn.one")), Err(ErrorKind::Precondition));
        let key = nook_config::NvmeKey {
            key: nook_config::nvme_key(&[7; 32]),
            set_at: 1,
        };
        let keys = ["nqn.one", "nqn.two", "nqn.three"].map(|h| (h.to_string(), key.clone()));
        nas.sys.set_nvme_keys(&keys.into()).unwrap();
        assert_eq!(nas.change(publish("nqn.three")), Err(ErrorKind::Denied));
        nas.change(publish("nqn.one")).unwrap();
        nas.change(publish("nqn.one")).unwrap();
        assert_eq!(nas.change(publish("nqn.two")), Err(ErrorKind::Precondition));
        assert_eq!(nas.change(destroy()), Err(ErrorKind::Precondition));
        let v = nas.get("pvc-1").unwrap();
        assert_eq!(v.host.as_deref(), Some("nqn.one"));
        assert!(v.nqn.unwrap().ends_with(":nas:tank:k8s:pvc-1"));

        nas.change(unpublish("nqn.two")).unwrap();
        assert!(nas.get("pvc-1").unwrap().host.is_some());
        nas.change(unpublish("nqn.one")).unwrap();
        nas.change(publish("nqn.two")).unwrap();
        // Its machine is taken off the list.
        let fewer = Provisioner {
            hosts: vec!["nqn.one".into()],
            ..nas.who.clone()
        };
        nas.sys.set_provisioners(&[fewer]).unwrap();
        assert!(nas.get("pvc-1").unwrap().host.is_none());
        assert_eq!(nas.sys.nvme_keys().unwrap().len(), 1);

        nas.change(destroy()).unwrap();
        nas.change(destroy()).unwrap();
        assert!(nas.get("pvc-1").is_none());
    }

    #[test]
    fn volumes_only_grow() {
        let nas = Nas::new();
        nas.change(block("pvc-1", G)).unwrap();
        let grow = |size| {
            nas.change(Change::Grow {
                name: "pvc-1".into(),
                size,
            })
        };
        grow(2 * G).unwrap();
        grow(2 * G).unwrap();
        assert_eq!(grow(G), Err(ErrorKind::Invalid));
        assert_eq!(grow(2 * G + 512), Err(ErrorKind::Invalid));
        assert_eq!(nas.get("pvc-1").unwrap().size, 2 * G);
    }

    #[test]
    fn nothing_but_its_own_volumes_is_the_provisioners() {
        let nas = Nas::new();
        let destroy = |name: &str| nas.change(Change::Destroy { name: name.into() });
        assert_eq!(destroy("manual"), Err(ErrorKind::Precondition));
        assert_eq!(nas.change(block("manual", G)), Err(ErrorKind::Precondition));
        for bad in ["", "../other", "a/b", "a@b", "a b"] {
            assert_eq!(destroy(bad), Err(ErrorKind::Invalid), "{bad:?}");
        }
        assert!(nas.volumes().list(None).unwrap().0.is_empty());
        nas.change(block("pvc-1", G)).unwrap();
        let names = nas.volumes().list(None).unwrap().0;
        assert_eq!(names.len(), 1);
        let other = Provisioner {
            name: "other".into(),
            ..nas.who.clone()
        };
        let theirs = Volumes {
            who: &other,
            ..nas.volumes()
        };
        assert!(
            theirs
                .change(&Change::Destroy {
                    name: "pvc-1".into()
                })
                .is_err()
        );
    }
}
