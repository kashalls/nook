//! The target's settings are a tree of folders, files and links that the kernel
//! provides, as `nvmetcli` uses them.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Context;
use nook_config::{NVME_PORT, NvmeDevice, NvmeKeys};

pub struct Target {
    root: PathBuf,
    /// Where volumes' devices are, by name.
    volumes: PathBuf,
}

/// What is in a file of JSON, or nothing if there is none.
pub fn read<T: Default + serde::de::DeserializeOwned>(path: &Path) -> anyhow::Result<T> {
    let name = || path.display().to_string();
    match fs::read_to_string(path) {
        Ok(s) => serde_json::from_str(&s).with_context(name),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e).with_context(name),
    }
}

fn names(dir: &Path) -> anyhow::Result<BTreeSet<String>> {
    match fs::read_dir(dir) {
        Ok(entries) => entries
            .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
            .collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(e) => Err(e).with_context(|| dir.display().to_string()),
    }
}

fn get(path: &Path) -> String {
    let value = fs::read_to_string(path).unwrap_or_default();
    value.trim().to_string()
}

fn set(path: &Path, value: &str) -> anyhow::Result<()> {
    fs::write(path, value).with_context(|| format!("set {}", path.display()))
}

fn link(dir: &Path, name: &str, to: &Path) -> anyhow::Result<()> {
    fs::create_dir_all(dir)?;
    symlink(to, dir.join(name)).with_context(|| format!("link {name} in {}", dir.display()))
}

fn unlink(path: &Path) -> anyhow::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// The kernel removes a folder's files with it, which a test's doesn't.
fn rmdir(path: &Path) -> anyhow::Result<()> {
    let done = if cfg!(test) {
        fs::remove_dir_all(path)
    } else {
        fs::remove_dir(path)
    };
    done.with_context(|| format!("remove {}", path.display()))
}

impl Target {
    pub fn new(root: impl Into<PathBuf>, volumes: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            volumes: volumes.into(),
        }
    }

    fn device(&self, d: &NvmeDevice) -> PathBuf {
        self.volumes.join(&d.target.volume)
    }

    fn subsystem(&self, nqn: &str) -> PathBuf {
        self.root.join("subsystems").join(nqn)
    }

    fn host(&self, nqn: &str) -> PathBuf {
        self.root.join("hosts").join(nqn)
    }

    fn port(&self) -> PathBuf {
        self.root.join("ports/1")
    }

    fn offered(&self) -> PathBuf {
        self.port().join("subsystems")
    }

    /// Wait until every volume has its device, for at most `limit`. Those of
    /// locked datasets don't get one until they are unlocked.
    pub fn wait(&self, devices: &[NvmeDevice], limit: Duration) {
        let end = Instant::now() + limit;
        while Instant::now() < end && devices.iter().any(|d| !self.device(d).exists()) {
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// Make the target offer `devices`, and nothing else, to their hosts that
    /// have a key. A connection ends only with a share, or if one of the
    /// share's hosts lost its access or got another key.
    pub fn apply(&self, devices: &[NvmeDevice], keys: &NvmeKeys) -> anyhow::Result<()> {
        // It has the keys, in files that are everyone's to read.
        fs::set_permissions(&self.root, fs::Permissions::from_mode(0o700))
            .with_context(|| self.root.display().to_string())?;

        let wanted: BTreeMap<&str, &NvmeDevice> =
            devices.iter().map(|d| (d.target.nqn.as_str(), d)).collect();
        for old in names(&self.root.join("subsystems"))? {
            if !wanted.contains_key(old.as_str()) {
                self.remove(&old)?;
            }
        }
        self.cut(&wanted, keys)?;

        let used: BTreeSet<&str> = devices
            .iter()
            .flat_map(|d| &d.target.hosts)
            .filter(|h| keys.contains_key(*h))
            .map(String::as_str)
            .collect();
        for nqn in &used {
            let dir = self.host(nqn);
            fs::create_dir_all(&dir).with_context(|| dir.display().to_string())?;
            let key = dir.join("dhchap_key");
            if get(&key) != keys[*nqn].key {
                set(&key, &keys[*nqn].key)?;
            }
        }
        let mut result = Ok(());
        for d in wanted.values() {
            if !self.device(d).exists() {
                eprintln!("{} has no device, so it isn't offered", d.target.volume);
                // The volume may be gone, and then its old device is held open.
                if self.subsystem(&d.target.nqn).exists() {
                    self.remove(&d.target.nqn)?;
                }
                continue;
            }
            let offered = self.offer(d, &used);
            if let Err(e) = &offered {
                eprintln!("{} isn't offered: {e:#}", d.target.volume);
            }
            result = result.and(offered);
        }
        for old in names(&self.root.join("hosts"))? {
            if !used.contains(old.as_str()) {
                rmdir(&self.host(&old))?;
            }
        }
        result
    }

    /// The kernel lets a host that is connected stay when it is no longer
    /// allowed or its key changes. Not offering the share for a moment ends
    /// every connection to it; the other hosts come back by themselves.
    fn cut(&self, wanted: &BTreeMap<&str, &NvmeDevice>, keys: &NvmeKeys) -> anyhow::Result<()> {
        for (nqn, d) in wanted {
            let allowed = self.subsystem(nqn).join("allowed_hosts");
            let gone: Vec<String> = names(&allowed)?
                .into_iter()
                .filter(|h| {
                    let key = keys.get(h).map(|k| k.key.as_str());
                    !d.target.hosts.contains(h)
                        || key != Some(&get(&self.host(h).join("dhchap_key")))
                })
                .collect();
            if !gone.is_empty() {
                unlink(&self.offered().join(nqn))?;
            }
            for h in gone {
                unlink(&allowed.join(h))?;
            }
        }
        Ok(())
    }

    fn offer(&self, d: &NvmeDevice, used: &BTreeSet<&str>) -> anyhow::Result<()> {
        let subsystem = self.subsystem(&d.target.nqn);
        let namespace = subsystem.join("namespaces/1");
        let uuid = d.uuid();
        if namespace.exists() && get(&namespace.join("device_uuid")) != uuid {
            self.remove(&d.target.nqn)?;
        }
        if !subsystem.exists() {
            fs::create_dir_all(&subsystem).with_context(|| subsystem.display().to_string())?;
            set(&subsystem.join("attr_allow_any_host"), "0")?;
            set(&subsystem.join("attr_serial"), &d.serial())?;
            set(&subsystem.join("attr_model"), "Nook")?;
        }
        if get(&namespace.join("enable")) == "1" {
            // Tells those who are connected if the volume grew.
            set(&namespace.join("revalidate_size"), "1")?;
        } else {
            fs::create_dir_all(&namespace).with_context(|| namespace.display().to_string())?;
            let device = self.device(d);
            set(&namespace.join("device_path"), &device.to_string_lossy())?;
            set(&namespace.join("device_uuid"), &uuid)?;
            set(&namespace.join("enable"), "1")?;
        }
        let allowed = subsystem.join("allowed_hosts");
        let have = names(&allowed)?;
        let mut hosts = d.target.hosts.iter().filter(|h| used.contains(h.as_str()));
        for h in hosts.clone().filter(|h| !have.contains(*h)) {
            link(&allowed, h, &self.host(h))?;
        }
        let offered = self.offered();
        if hosts.next().is_none() {
            eprintln!(
                "{} has no host with a key, so it isn't offered",
                d.target.volume
            );
            return unlink(&offered.join(&d.target.nqn));
        }
        if names(&offered)?.contains(&d.target.nqn) {
            return Ok(());
        }
        let port = self.port();
        if !port.exists() {
            fs::create_dir_all(&port).with_context(|| port.display().to_string())?;
            set(&port.join("addr_trtype"), "tcp")?;
            // Takes IPv4 too.
            set(&port.join("addr_adrfam"), "ipv6")?;
            set(&port.join("addr_traddr"), "::")?;
            set(&port.join("addr_trsvcid"), &NVME_PORT.to_string())?;
        }
        link(&offered, &d.target.nqn, &subsystem)
    }

    fn remove(&self, nqn: &str) -> anyhow::Result<()> {
        unlink(&self.offered().join(nqn))?;
        let subsystem = self.subsystem(nqn);
        for n in names(&subsystem.join("namespaces"))? {
            let namespace = subsystem.join("namespaces").join(n);
            set(&namespace.join("enable"), "0")?;
            rmdir(&namespace)?;
        }
        for h in names(&subsystem.join("allowed_hosts"))? {
            unlink(&subsystem.join("allowed_hosts").join(h))?;
        }
        rmdir(&subsystem)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nook_config::{NvmeKey, NvmeTarget};

    fn device(volume: &str, hosts: &[&str]) -> NvmeDevice {
        NvmeDevice {
            target: NvmeTarget {
                nqn: format!("nqn.x:{}", volume.replace('/', ":")),
                volume: volume.into(),
                hosts: hosts.iter().map(|h| h.to_string()).collect(),
            },
            guid: volume.len() as u64,
        }
    }

    fn keys(hosts: &[(&str, &str)]) -> NvmeKeys {
        hosts
            .iter()
            .map(|(h, k)| {
                let key = NvmeKey {
                    key: k.to_string(),
                    set_at: 1,
                };
                (h.to_string(), key)
            })
            .collect()
    }

    /// When a share was last put on the port, to see whether it stayed there.
    fn since(t: &Target, nqn: &str) -> std::time::SystemTime {
        let link = t.offered().join(nqn);
        fs::symlink_metadata(link).unwrap().modified().unwrap()
    }

    #[test]
    fn follows_what_is_shared() {
        let dir = tempfile::tempdir().unwrap();
        let (root, zvol) = (dir.path().join("nvmet"), dir.path().join("zvol"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(zvol.join("tank")).unwrap();
        for v in ["a", "bb"] {
            fs::write(zvol.join("tank").join(v), "").unwrap();
        }
        let t = Target::new(&root, &zvol);
        let offered = || names(&t.offered()).unwrap().into_iter().collect::<Vec<_>>();
        let allowed = |nqn: &str| {
            let dir = t.subsystem(nqn).join("allowed_hosts");
            names(&dir).unwrap().into_iter().collect::<Vec<_>>()
        };

        // Without a key a host isn't let in, and neither is anyone else.
        let shares = [
            device("tank/a", &["nqn.one", "nqn.two"]),
            device("tank/bb", &["nqn.two"]),
            device("tank/locked", &["nqn.one"]),
        ];
        t.apply(&shares, &keys(&[("nqn.one", "k1")])).unwrap();
        assert_eq!(offered(), ["nqn.x:tank:a"]);
        assert_eq!(allowed("nqn.x:tank:a"), ["nqn.one"]);
        assert!(allowed("nqn.x:tank:bb").is_empty());
        assert!(!t.subsystem("nqn.x:tank:locked").exists());
        assert_eq!(get(&t.host("nqn.one").join("dhchap_key")), "k1");
        let mode = fs::metadata(&root).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        let namespace = t.subsystem("nqn.x:tank:a").join("namespaces/1");
        assert_eq!(get(&namespace.join("device_uuid")), shares[0].uuid());
        assert!(!namespace.join("revalidate_size").exists());

        // Another host's key doesn't disturb those who are connected.
        let first = since(&t, "nqn.x:tank:a");
        std::thread::sleep(Duration::from_millis(20));
        let both = keys(&[("nqn.one", "k1"), ("nqn.two", "k2"), ("nqn.old", "k3")]);
        t.apply(&shares, &both).unwrap();
        assert_eq!(offered(), ["nqn.x:tank:a", "nqn.x:tank:bb"]);
        assert_eq!(allowed("nqn.x:tank:a"), ["nqn.one", "nqn.two"]);
        assert_eq!(since(&t, "nqn.x:tank:a"), first);
        assert_eq!(get(&namespace.join("revalidate_size")), "1");
        assert!(!t.host("nqn.old").exists());

        // A changed key and a removed host end the share's connections.
        let second = since(&t, "nqn.x:tank:bb");
        std::thread::sleep(Duration::from_millis(20));
        let changed = keys(&[("nqn.one", "new"), ("nqn.two", "k2")]);
        t.apply(&shares, &changed).unwrap();
        assert!(since(&t, "nqn.x:tank:a") > first);
        assert_eq!(since(&t, "nqn.x:tank:bb"), second);
        assert_eq!(get(&t.host("nqn.one").join("dhchap_key")), "new");
        let third = since(&t, "nqn.x:tank:a");
        std::thread::sleep(Duration::from_millis(20));
        let fewer = [device("tank/a", &["nqn.one"]), shares[1].clone()];
        t.apply(&fewer, &changed).unwrap();
        assert_eq!(allowed("nqn.x:tank:a"), ["nqn.one"]);
        assert!(since(&t, "nqn.x:tank:a") > third);

        // A volume made anew is another disk, and one that is gone isn't one.
        let anew = NvmeDevice {
            guid: 99,
            ..fewer[0].clone()
        };
        t.apply(&[anew.clone(), shares[1].clone()], &changed)
            .unwrap();
        assert_eq!(get(&namespace.join("device_uuid")), anew.uuid());
        fs::remove_file(zvol.join("tank/bb")).unwrap();
        t.apply(&[anew, shares[1].clone()], &changed).unwrap();
        assert_eq!(offered(), ["nqn.x:tank:a"]);

        t.apply(&[], &NvmeKeys::new()).unwrap();
        assert!(offered().is_empty());
        for dir in ["subsystems", "hosts"] {
            assert!(names(&root.join(dir)).unwrap().is_empty(), "{dir}");
        }
    }

    #[test]
    fn files_that_do_not_exist_mean_nothing_is_shared() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.json");
        assert!(read::<NvmeKeys>(&path).unwrap().is_empty());
        fs::write(&path, "{").unwrap();
        assert!(read::<NvmeKeys>(&path).is_err());
    }
}
