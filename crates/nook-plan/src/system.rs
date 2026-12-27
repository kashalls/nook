//! The host's name, network settings, snapshot policies, replication, log
//! destinations and
//! NFS exports, as files Nook owns under /etc.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nook_config::{
    Access, Deployment, ISCSI_DEVICES, ISCSI_SECRETS, Interface, IscsiDevice, IscsiSecrets, Keep,
    LogDestination, NEXT, NVME_DEVICES, NVME_KEYS, NVME_PROVISIONED, Network, NfsExport,
    NvmeDevice, NvmeKeys, Passwords, Previous, Provisioner, Replication, Squash, Workload,
    gpu_address,
};

/// Nook's networkd files are named `10-nook-NN.network`, ahead of the image's
/// DHCP-everything default, so they win for the interfaces they match.
/// Read by `nook-workload` too.
const PASSWORDS: &str = "etc/nook/passwords.json";
const PREFIX: &str = "10-nook-";
const SUFFIX: &str = ".network";

/// The longest wait for a flush of the NFS server's caches to count.
const FLUSH_WAIT: Duration = Duration::from_secs(10);

fn unix_now() -> u64 {
    (SystemTime::now().duration_since(UNIX_EPOCH)).map_or(0, |d| d.as_secs())
}

pub trait System: Send + Sync {
    /// The hostname set in /etc/hostname, or the kernel's when there is none.
    fn hostname(&self) -> io::Result<String>;
    /// Nook's networkd files, by file name.
    fn network_files(&self) -> io::Result<BTreeMap<String, String>>;
    fn set_hostname(&self, name: &str) -> io::Result<()>;
    fn write_network_file(&self, file: &str, content: &str) -> io::Result<()>;
    fn remove_network_file(&self, file: &str) -> io::Result<()>;
    fn restart_network(&self) -> io::Result<()>;
    /// How many snapshots of each kind to keep, by dataset; empty when unset.
    fn snapshot_retention(&self) -> io::Result<BTreeMap<String, Keep>>;
    fn set_snapshot_retention(&self, keep: &BTreeMap<String, Keep>) -> io::Result<()>;
    /// Who may fetch from this host, and what it fetches; empty when unset.
    fn replication(&self) -> io::Result<Replication>;
    fn set_replication(&self, to: &Replication) -> io::Result<()>;
    /// Who may make volumes of their own; empty when unset.
    fn provisioners(&self) -> io::Result<Vec<Provisioner>>;
    /// Replace them. What no longer has a provisioner, or is used by a machine
    /// that it may not be used by anymore, isn't offered any longer.
    fn set_provisioners(&self, to: &[Provisioner]) -> io::Result<()>;
    /// The volumes that they let a machine use.
    fn nvme_published(&self) -> io::Result<Vec<NvmeDevice>>;
    fn set_nvme_published(&self, to: &[NvmeDevice]) -> io::Result<()>;
    /// Have the kernel's NFS server let go of the mounts that it has cached.
    fn refresh_nfs(&self) -> io::Result<()>;
    /// Where the journal is sent; empty when unset.
    fn log_destinations(&self) -> io::Result<Vec<LogDestination>>;
    /// Replace the destinations and restart the shipper to use them.
    fn set_log_destinations(&self, to: &[LogDestination]) -> io::Result<()>;
    /// The NFS exports last applied; empty when unset.
    fn nfs_exports(&self) -> io::Result<Vec<NfsExport>>;
    /// Replace the exports with `to`, whose exports(5) file is `file`, and
    /// start, reload or stop the NFS server to match.
    fn set_nfs_exports(&self, to: &[NfsExport], file: &str) -> io::Result<()>;
    /// The volumes last offered over NVMe/TCP; empty when unset.
    fn nvme_devices(&self) -> io::Result<Vec<NvmeDevice>>;
    /// Offer `to` and nothing else, and forget the keys of other hosts.
    fn set_nvme_devices(&self, to: &[NvmeDevice]) -> io::Result<()>;
    /// Have the target look again at its volumes and keys, if it has any.
    fn refresh_nvme(&self) -> io::Result<()>;
    /// Note that the target has to look again, until a refresh has worked.
    fn owe_nvme_refresh(&self) -> io::Result<()>;
    fn nvme_refresh_owed(&self) -> io::Result<bool>;
    /// Which shares the target offers right now, by name.
    fn nvme_offered(&self) -> io::Result<BTreeSet<String>>;
    /// The keys of hosts that use volumes, which no config or plan shows.
    fn nvme_keys(&self) -> io::Result<NvmeKeys>;
    fn set_nvme_keys(&self, to: &NvmeKeys) -> io::Result<()>;
    /// The volumes last offered over iSCSI; empty when unset.
    fn iscsi_devices(&self) -> io::Result<Vec<IscsiDevice>>;
    /// Offer `to` and nothing else, and forget the secrets of other machines.
    fn set_iscsi_devices(&self, to: &[IscsiDevice]) -> io::Result<()>;
    /// Have the target look again at its volumes and secrets, if it has any.
    fn refresh_iscsi(&self) -> io::Result<()>;
    /// Which shares the target offers right now, by name.
    fn iscsi_offered(&self) -> io::Result<BTreeSet<String>>;
    /// The secrets of machines that use volumes, which no config or plan shows.
    fn iscsi_secrets(&self) -> io::Result<IscsiSecrets>;
    fn set_iscsi_secrets(&self, to: &IscsiSecrets) -> io::Result<()>;
    /// The workloads last applied.
    fn workloads(&self) -> io::Result<Vec<Deployment>>;
    /// Get the image of `to` ready, if it can be had, without touching the
    /// workload that runs. Deploying `to` then uses it.
    fn stage_workload(&self, to: &Deployment) -> io::Result<()>;
    /// Start a workload, or restart it if it runs, without waiting for its
    /// image to download.
    fn deploy_workload(&self, to: &Deployment) -> io::Result<()>;
    /// Stop a workload until the next start, and wait until it has.
    fn stop_workload(&self, name: &str) -> io::Result<()>;
    /// Start a stopped workload as it was, without waiting for it.
    fn start_workload(&self, name: &str) -> io::Result<()>;
    /// Stop a workload for good and delete its image.
    fn remove_workload(&self, name: &str) -> io::Result<()>;
    /// What a workload ran before its last update, unless it went back to that.
    fn previous(&self, name: &str) -> io::Result<Option<Previous>>;
    fn set_previous(&self, name: &str, to: Option<&Previous>) -> io::Result<()>;
    /// Users' passwords for SMB, which no config or plan shows.
    fn passwords(&self) -> io::Result<Passwords>;
    fn set_passwords(&self, to: &Passwords) -> io::Result<()>;
    /// The owner, group and permission bits of the directory at `path`.
    fn owner(&self, path: &str) -> io::Result<(u32, u32, u32)>;
    /// Change the owner and group of the directory at `path`, and its
    /// permission bits when `mode` is given. Not recursive.
    fn set_owner(&self, path: &str, uid: u32, gid: u32, mode: Option<u32>) -> io::Result<()>;
}

/// The exports(5) file for `exports`, each with the path it is mounted at.
/// `mp` keeps a dataset that isn't mounted from being exported as the empty
/// directory under it.
pub fn exports_file(exports: &[(String, &NfsExport)]) -> String {
    let mut s =
        String::from("# Written by Nook from the host config; it replaces this file on apply.\n");
    for (path, x) in exports {
        s += path;
        for c in &x.clients {
            let mut opts = vec![
                match c.access {
                    Access::Ro => "ro",
                    Access::Rw => "rw",
                },
                "sync",
                "no_subtree_check",
                match c.squash {
                    Squash::None => "no_root_squash",
                    Squash::Root => "root_squash",
                    Squash::All => "all_squash",
                },
            ];
            if c.insecure {
                opts.push("insecure");
            }
            if x.children {
                opts.push("crossmnt");
            }
            opts.extend(["mp", "sec=sys"]);
            s += &format!(" {}({})", c.hosts, opts.join(","));
        }
        s += "\n";
    }
    s
}

fn systemctl(args: &[&str]) -> io::Result<()> {
    let out = std::process::Command::new("systemctl")
        .args(args)
        .output()?;
    if out.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "systemctl {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }
}

/// What is in a file of Nook's, or nothing if there is none.
fn read_json<T: Default + serde::de::DeserializeOwned>(path: &Path) -> io::Result<T> {
    match fs::read_to_string(path) {
        Ok(s) => {
            serde_json::from_str(&s).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e),
    }
}

/// Drop the keys of hosts that neither a share nor a provisioner is for.
fn used_keys(mut keys: NvmeKeys, devices: &[NvmeDevice], all: &[Provisioner]) -> NvmeKeys {
    keys.retain(|h, _| {
        devices.iter().any(|d| d.target.hosts.contains(h))
            || all.iter().any(|p| p.hosts.contains(h))
    });
    keys
}

/// Drop the secrets of machines that no share is for.
fn used_secrets(mut secrets: IscsiSecrets, devices: &[IscsiDevice]) -> IscsiSecrets {
    secrets.retain(|i, _| devices.iter().any(|d| d.target.initiators.contains(i)));
    secrets
}

/// Those of `published` that the provisioners in `all` can still let be used.
fn still_published(mut published: Vec<NvmeDevice>, all: &[Provisioner]) -> Vec<NvmeDevice> {
    published.retain(|d| {
        all.iter().any(|p| {
            (d.target.volume.strip_prefix(&p.parent)).is_some_and(|r| r.starts_with('/'))
                && d.target.hosts.iter().all(|h| p.hosts.contains(h))
        })
    });
    published
}

/// Stop the units a workload needs, and the workload with them.
fn stop_steps(name: &str) -> io::Result<()> {
    let units =
        ["fetch", "pack", "mount", "network"].map(|step| format!("nook-{step}@{name}.service"));
    systemctl(&["stop", &units[0], &units[1], &units[2], &units[3]])
}

const PROVISIONERS: &str = "etc/nook/provisioners.json";
/// Exists while the target has yet to look again.
const NVME_OWED: &str = "etc/nook/nvme-refresh-owed";
const NVME_UNIT: &str = "nook-nvme.service";
/// What `nook-target` links there is offered on the network.
const NVME_OFFERED: &str = "sys/kernel/config/nvmet/ports/1/subsystems";
const ISCSI_UNIT: &str = "nook-iscsi.service";
const ISCSI_OFFERED: &str = "sys/kernel/config/target/iscsi";

/// Where the steps that get images keep them, under /var/lib.
const IMAGES: [&str; 2] = ["nook-fetch", "nook-images"];

/// Take something that isn't there as removed.
fn removed(r: io::Result<()>) -> io::Result<()> {
    match r {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn wanted_json(to: &Deployment) -> io::Result<String> {
    serde_json::to_string_pretty(&to.wanted())
        .map(|s| s + "\n")
        .map_err(io::Error::other)
}

/// The unit settings that keep a workload under its memory limit.
fn limits(memory: u64) -> String {
    format!(
        "# Written by Nook from the host config; it replaces this file on apply.\n[Service]\nMemoryMax={memory}\n"
    )
}

/// The unit systemd keeps for the device at `path`, as `systemd-escape` has it.
fn device_unit(path: &str) -> String {
    let name: String = path
        .trim_start_matches('/')
        .bytes()
        .map(|b| match b {
            b'/' => "-".to_string(),
            b if b.is_ascii_alphanumeric() || b":_.".contains(&b) => char::from(b).to_string(),
            b => format!("\\x{b:02x}"),
        })
        .collect();
    name + ".device"
}

/// The unit settings that stop a workload when one of `devices` is unplugged:
/// the next one plugged in can get the same number. The GPUs at the PCI
/// addresses `gpus` first need a driver.
fn bound_to(devices: &[String], gpus: &[&str]) -> String {
    let units = devices.join(" ");
    format!(
        "# Written by Nook from the host config; it replaces this file on apply.\n[Unit]\nBindsTo={units}\nAfter={units}\n"
    ) + &gpus
        .iter()
        .map(|g| format!("Wants=nook-gpu@{g}.service\n"))
        .collect::<String>()
}

/// The networkd files for `net`, by file name, with the interface each is for.
pub fn network_files(net: &Network) -> BTreeMap<String, (String, String)> {
    net.interfaces
        .iter()
        .enumerate()
        .map(|(i, n)| {
            (
                format!("{PREFIX}{i:02}{SUFFIX}"),
                (n.to_string(), render(n)),
            )
        })
        .collect()
}

/// What an interface's settings come to, in a few words.
pub fn summary(n: &Interface) -> String {
    let mut parts = Vec::new();
    if n.dhcp() {
        parts.push("dhcp".to_string());
    }
    parts.extend(n.addresses.iter().cloned());
    if !n.gateways.is_empty() {
        parts.push(format!("via {}", n.gateways.join(", ")));
    }
    if !n.dns.is_empty() {
        parts.push(format!("dns {}", n.dns.join(", ")));
    }
    parts.join(" ")
}

fn render(n: &Interface) -> String {
    let mut s = String::from(
        "# Written by Nook from the host config; it replaces this file on apply.\n[Match]\n",
    );
    match (&n.name, &n.mac) {
        (Some(name), _) => s += &format!("Name={name}\n"),
        (None, Some(mac)) => s += &format!("MACAddress={}\n", mac.to_ascii_lowercase()),
        (None, None) => {}
    }
    s += "\n[Network]\n";
    if n.dhcp() {
        s += "DHCP=yes\n";
    } else {
        s += "DHCP=no\nIPv6AcceptRA=no\n";
    }
    for a in &n.addresses {
        s += &format!("Address={a}\n");
    }
    for g in &n.gateways {
        s += &format!("Gateway={g}\n");
    }
    for d in &n.dns {
        s += &format!("DNS={d}\n");
    }
    s
}

/// The running host, with its files under `root`.
pub struct LocalSystem {
    root: PathBuf,
}

impl LocalSystem {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn network_dir(&self) -> PathBuf {
        self.root.join("etc/systemd/network")
    }

    fn snapshot_file(&self) -> PathBuf {
        self.root.join("etc/nook/snapshots.json")
    }

    fn replication_file(&self) -> PathBuf {
        self.root.join("etc/nook/replication.json")
    }

    fn logging_file(&self) -> PathBuf {
        self.root.join("etc/nook/logging.json")
    }

    fn nfs_file(&self) -> PathBuf {
        self.root.join("etc/nook/nfs.json")
    }

    fn write_json<T: serde::Serialize + ?Sized>(&self, file: &str, to: &T) -> io::Result<()> {
        let json = serde_json::to_string_pretty(to).map_err(io::Error::other)?;
        write_atomic(&self.root.join(file), &format!("{json}\n"))
    }

    fn keep_used_keys(&self, devices: &[NvmeDevice], all: &[Provisioner]) -> io::Result<()> {
        let keys = self.nvme_keys()?;
        let used = used_keys(keys.clone(), devices, all);
        if used == keys {
            return Ok(());
        }
        self.set_nvme_keys(&used)
    }

    /// Run the NVMe target for as long as there is something to offer.
    fn run_nvme(&self) -> io::Result<()> {
        if self.nvme_devices()?.is_empty() && self.nvme_published()?.is_empty() {
            systemctl(&["disable", "--now", NVME_UNIT])
        } else {
            systemctl(&["enable", NVME_UNIT])?;
            systemctl(&["reload-or-restart", NVME_UNIT])
        }
    }

    fn workload_dir(&self) -> PathBuf {
        self.root.join("etc/nook/workloads")
    }

    /// Put the image `stage_workload` got in the place of the workload's own, if
    /// it is the one `wanted`, and forget any other.
    fn use_staged(&self, name: &str, wanted: &str) -> io::Result<()> {
        let next = format!("{name}{NEXT}");
        let file = self.workload_dir().join(format!("{next}.image.json"));
        let ready = fs::read_to_string(&file).is_ok_and(|s| s == wanted);
        for dir in IMAGES {
            let dir = self.root.join("var/lib").join(dir);
            if ready && dir.join(&next).exists() {
                removed(fs::remove_dir_all(dir.join(name)))?;
                fs::rename(dir.join(&next), dir.join(name))?;
            } else {
                removed(fs::remove_dir_all(dir.join(&next)))?;
            }
        }
        removed(fs::remove_file(file))
    }

    /// Make a workload's units keep it under its memory limit, and run only
    /// while its devices are there. Without a workload, remove those settings.
    fn set_up_units(&self, name: &str, w: Option<&Workload>) -> io::Result<()> {
        let devices: Vec<_> = w
            .into_iter()
            .flat_map(|w| &w.devices)
            .map(|d| device_unit(&d.device))
            .collect();
        let gpus: Vec<_> = w
            .into_iter()
            .flat_map(|w| &w.devices)
            .filter_map(|d| gpu_address(&d.device))
            .collect();
        let memory = w.and_then(Workload::memory_limit);
        let units = self.root.join("etc/systemd/system");
        let mut changed = self.start_with_devices(&units, name, &devices)?;
        for (unit, file, content) in [
            ("workload", "50-nook-limits.conf", memory.map(limits)),
            (
                "mount",
                "50-nook-devices.conf",
                (!devices.is_empty()).then(|| bound_to(&devices, &gpus)),
            ),
        ] {
            let dir = units.join(format!("nook-{unit}@{name}.service.d"));
            let file = dir.join(file);
            changed |= content.is_some() || file.exists();
            match content {
                Some(content) => {
                    fs::create_dir_all(&dir)?;
                    write_atomic(&file, &content)?;
                }
                None => removed(fs::remove_file(&file))?,
            }
        }
        if changed {
            systemctl(&["daemon-reload"])?;
        }
        Ok(())
    }

    /// Have systemd start the workload whenever one of `devices` appears, and
    /// with no others.
    fn start_with_devices(&self, units: &Path, name: &str, devices: &[String]) -> io::Result<bool> {
        let link = format!("nook-workload@{name}.service");
        let mut changed = false;
        for e in fs::read_dir(units).into_iter().flatten() {
            let dir = e?;
            let of = dir.file_name().to_string_lossy().into_owned();
            if of.ends_with(".device.wants") && dir.path().join(&link).is_symlink() {
                fs::remove_file(dir.path().join(&link))?;
                changed = true;
            }
        }
        for d in devices {
            let dir = units.join(format!("{d}.wants"));
            fs::create_dir_all(&dir)?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(
                "/usr/lib/systemd/system/nook-workload@.service",
                dir.join(&link),
            )?;
            changed = true;
        }
        Ok(changed)
    }

    fn file(&self, name: &str) -> io::Result<PathBuf> {
        if !name.starts_with(PREFIX) || !name.ends_with(SUFFIX) || name.contains('/') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{name} is not one of Nook's network files"),
            ));
        }
        Ok(self.network_dir().join(name))
    }
}

/// Replace `path` with `content` in one step, readable by everyone: networkd
/// reads its files as its own user.
fn write_atomic(path: &Path, content: &str) -> io::Result<()> {
    write_mode(path, content, 0o644)
}

/// Replace `path` with `content` in one step, with permission bits `mode`. The new file is on disk before this
/// returns, so a power cut right after an apply doesn't undo it.
fn write_mode(path: &Path, content: &str, mode: u32) -> io::Result<()> {
    let tmp = path.with_extension("nook-new");
    let mut f = fs::File::create(&tmp)?;
    f.write_all(content.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    f.sync_all()?;
    fs::rename(&tmp, path)?;
    sync_dir(path.parent().unwrap_or(Path::new(".")))
}

/// Make a rename in `dir` durable. Windows can't open a directory as a file.
#[cfg(unix)]
fn sync_dir(dir: &Path) -> io::Result<()> {
    fs::File::open(dir)?.sync_all()
}

#[cfg(not(unix))]
fn sync_dir(_: &Path) -> io::Result<()> {
    Ok(())
}

impl System for LocalSystem {
    fn hostname(&self) -> io::Result<String> {
        let read = |p: &str| {
            fs::read_to_string(self.root.join(p))
                .map(|s| s.trim().to_string())
                .ok()
                .filter(|s| !s.is_empty())
        };
        read("etc/hostname")
            .or_else(|| read("proc/sys/kernel/hostname"))
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no hostname is set"))
    }

    fn network_files(&self) -> io::Result<BTreeMap<String, String>> {
        let entries = match fs::read_dir(self.network_dir()) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(e) => return Err(e),
        };
        let mut out = BTreeMap::new();
        for e in entries {
            let e = e?;
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with(PREFIX) && name.ends_with(SUFFIX) {
                out.insert(name, fs::read_to_string(e.path())?);
            }
        }
        Ok(out)
    }

    fn set_hostname(&self, name: &str) -> io::Result<()> {
        write_atomic(&self.root.join("etc/hostname"), &format!("{name}\n"))?;
        fs::write(self.root.join("proc/sys/kernel/hostname"), name)
    }

    fn write_network_file(&self, file: &str, content: &str) -> io::Result<()> {
        let path = self.file(file)?;
        let dir = self.network_dir();
        fs::create_dir_all(&dir)?;
        // nook-helper's umask makes the directory 0700, and networkd reads it as
        // its own user.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o755))?;
        }
        write_atomic(&path, content)
    }

    fn remove_network_file(&self, file: &str) -> io::Result<()> {
        match fs::remove_file(self.file(file)?) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            r => r,
        }
    }

    fn restart_network(&self) -> io::Result<()> {
        let out = std::process::Command::new("systemctl")
            .args(["restart", "systemd-networkd.service"])
            .output()?;
        if out.status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "systemctl restart systemd-networkd: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )))
        }
    }

    fn snapshot_retention(&self) -> io::Result<BTreeMap<String, Keep>> {
        match fs::read_to_string(self.snapshot_file()) {
            Ok(s) => {
                serde_json::from_str(&s).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(e),
        }
    }

    fn set_snapshot_retention(&self, keep: &BTreeMap<String, Keep>) -> io::Result<()> {
        fs::create_dir_all(self.root.join("etc/nook"))?;
        let json = serde_json::to_string_pretty(keep).map_err(io::Error::other)?;
        write_atomic(&self.snapshot_file(), &format!("{json}\n"))
    }

    fn replication(&self) -> io::Result<Replication> {
        match fs::read_to_string(self.replication_file()) {
            Ok(s) => {
                serde_json::from_str(&s).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Replication::default()),
            Err(e) => Err(e),
        }
    }

    fn set_replication(&self, to: &Replication) -> io::Result<()> {
        fs::create_dir_all(self.root.join("etc/nook"))?;
        let json = serde_json::to_string_pretty(to).map_err(io::Error::other)?;
        write_atomic(&self.replication_file(), &format!("{json}\n"))
    }

    fn log_destinations(&self) -> io::Result<Vec<LogDestination>> {
        match fs::read_to_string(self.logging_file()) {
            Ok(s) => {
                serde_json::from_str(&s).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    fn set_log_destinations(&self, to: &[LogDestination]) -> io::Result<()> {
        let dir = self.root.join("etc/nook");
        fs::create_dir_all(&dir)?;
        // nook-helper's umask makes the directory 0700, but nook-logship runs as
        // a dynamic user and must reach logging.json inside it.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o755))?;
        }
        let json = serde_json::to_string_pretty(to).map_err(io::Error::other)?;
        write_atomic(&self.logging_file(), &format!("{json}\n"))?;
        let out = std::process::Command::new("systemctl")
            .args(["restart", "nook-logship.service"])
            .output()?;
        if out.status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "systemctl restart nook-logship: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )))
        }
    }

    fn nfs_exports(&self) -> io::Result<Vec<NfsExport>> {
        match fs::read_to_string(self.nfs_file()) {
            Ok(s) => {
                serde_json::from_str(&s).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    fn set_nfs_exports(&self, to: &[NfsExport], file: &str) -> io::Result<()> {
        let dir = self.root.join("etc/exports.d");
        fs::create_dir_all(&dir)?;
        write_atomic(&dir.join("nook.exports"), file)?;
        fs::create_dir_all(self.root.join("etc/nook"))?;
        let json = serde_json::to_string_pretty(to).map_err(io::Error::other)?;
        write_atomic(&self.nfs_file(), &format!("{json}\n"))?;
        if to.is_empty() {
            systemctl(&["disable", "--now", "nfs-server.service"])
        } else {
            systemctl(&["enable", "nfs-server.service"])?;
            systemctl(&["reload-or-restart", "nfs-server.service"])
        }
    }

    fn nvme_devices(&self) -> io::Result<Vec<NvmeDevice>> {
        read_json(&self.root.join(NVME_DEVICES))
    }

    fn set_nvme_devices(&self, to: &[NvmeDevice]) -> io::Result<()> {
        fs::create_dir_all(self.root.join("etc/nook"))?;
        self.keep_used_keys(to, &self.provisioners()?)?;
        self.write_json(NVME_DEVICES, to)?;
        self.run_nvme()
    }

    fn refresh_nvme(&self) -> io::Result<()> {
        if !self.nvme_devices()?.is_empty() || !self.nvme_published()?.is_empty() {
            systemctl(&["reload-or-restart", NVME_UNIT])?;
        }
        match fs::remove_file(self.root.join(NVME_OWED)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    fn owe_nvme_refresh(&self) -> io::Result<()> {
        fs::create_dir_all(self.root.join("etc/nook"))?;
        fs::write(self.root.join(NVME_OWED), "")
    }

    fn nvme_refresh_owed(&self) -> io::Result<bool> {
        self.root.join(NVME_OWED).try_exists()
    }

    fn provisioners(&self) -> io::Result<Vec<Provisioner>> {
        read_json(&self.root.join(PROVISIONERS))
    }

    fn set_provisioners(&self, to: &[Provisioner]) -> io::Result<()> {
        fs::create_dir_all(self.root.join("etc/nook"))?;
        self.write_json(PROVISIONERS, to)?;
        let old = self.nvme_published()?;
        let published = still_published(old.clone(), to);
        if published != old {
            self.set_nvme_published(&published)?;
        }
        self.keep_used_keys(&self.nvme_devices()?, to)
    }

    fn nvme_published(&self) -> io::Result<Vec<NvmeDevice>> {
        read_json(&self.root.join(NVME_PROVISIONED))
    }

    fn set_nvme_published(&self, to: &[NvmeDevice]) -> io::Result<()> {
        self.write_json(NVME_PROVISIONED, to)?;
        self.run_nvme()
    }

    fn refresh_nfs(&self) -> io::Result<()> {
        for cache in ["nfsd.export", "nfsd.fh"] {
            let file = self.root.join("proc/net/rpc").join(cache).join("flush");
            let flushed = match fs::read_to_string(&file) {
                Ok(s) => s.trim().parse().unwrap_or(0),
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            // The kernel dates every flush after the last one, and cleans
            // nothing while that is in the future. Each change to ZFS flushes
            // too, so it often is.
            let start = Instant::now();
            while unix_now() <= flushed && start.elapsed() < FLUSH_WAIT {
                std::thread::sleep(Duration::from_millis(100));
            }
            fs::write(&file, format!("{}\n", unix_now()))?;
        }
        Ok(())
    }

    fn nvme_offered(&self) -> io::Result<BTreeSet<String>> {
        match fs::read_dir(self.root.join(NVME_OFFERED)) {
            Ok(entries) => entries
                .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
                .collect(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(BTreeSet::new()),
            Err(e) => Err(e),
        }
    }

    fn nvme_keys(&self) -> io::Result<NvmeKeys> {
        read_json(&self.root.join(NVME_KEYS))
    }

    fn set_nvme_keys(&self, to: &NvmeKeys) -> io::Result<()> {
        let json = serde_json::to_string_pretty(to).map_err(io::Error::other)?;
        write_mode(&self.root.join(NVME_KEYS), &format!("{json}\n"), 0o600)
    }

    fn iscsi_devices(&self) -> io::Result<Vec<IscsiDevice>> {
        read_json(&self.root.join(ISCSI_DEVICES))
    }

    fn set_iscsi_devices(&self, to: &[IscsiDevice]) -> io::Result<()> {
        fs::create_dir_all(self.root.join("etc/nook"))?;
        let secrets = self.iscsi_secrets()?;
        let used = used_secrets(secrets.clone(), to);
        if used != secrets {
            self.set_iscsi_secrets(&used)?;
        }
        self.write_json(ISCSI_DEVICES, to)?;
        if to.is_empty() {
            systemctl(&["disable", "--now", ISCSI_UNIT])
        } else {
            systemctl(&["enable", ISCSI_UNIT])?;
            self.refresh_iscsi()
        }
    }

    fn refresh_iscsi(&self) -> io::Result<()> {
        if self.iscsi_devices()?.is_empty() {
            return Ok(());
        }
        systemctl(&["reload-or-restart", ISCSI_UNIT])
    }

    fn iscsi_offered(&self) -> io::Result<BTreeSet<String>> {
        let dir = self.root.join(ISCSI_OFFERED);
        let mut offered = BTreeSet::new();
        for d in self.iscsi_devices()? {
            match fs::read_to_string(dir.join(&d.target.iqn).join("tpgt_1/enable")) {
                Ok(on) if on.trim() == "1" => {
                    offered.insert(d.target.iqn);
                }
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        Ok(offered)
    }

    fn iscsi_secrets(&self) -> io::Result<IscsiSecrets> {
        read_json(&self.root.join(ISCSI_SECRETS))
    }

    fn set_iscsi_secrets(&self, to: &IscsiSecrets) -> io::Result<()> {
        let json = serde_json::to_string_pretty(to).map_err(io::Error::other)?;
        write_mode(&self.root.join(ISCSI_SECRETS), &format!("{json}\n"), 0o600)
    }

    fn workloads(&self) -> io::Result<Vec<Deployment>> {
        let entries = match fs::read_dir(self.workload_dir()) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut out: Vec<Deployment> = Vec::new();
        for e in entries {
            let e = e?;
            let name = e.file_name().to_string_lossy().into_owned();
            // NAME.json is the deployment and NAME.image.json a part of it.
            if name.strip_suffix(".json").is_some_and(|n| !n.contains('.')) {
                let json = fs::read_to_string(e.path())?;
                out.push(
                    serde_json::from_str(&json)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
                );
            }
        }
        out.sort_by(|a, b| a.workload.name.cmp(&b.workload.name));
        Ok(out)
    }

    fn stage_workload(&self, to: &Deployment) -> io::Result<()> {
        let name = &to.workload.name;
        let next = format!("{name}{NEXT}");
        write_atomic(
            &self.workload_dir().join(format!("{next}.image.json")),
            &wanted_json(to)?,
        )?;
        systemctl(&["start", &format!("nook-pack@{next}.service")]).map_err(|_| {
            io::Error::other(format!(
                "couldn't get the new image ready; `nookctl workload logs {name}` says why"
            ))
        })
    }

    fn deploy_workload(&self, to: &Deployment) -> io::Result<()> {
        let name = &to.workload.name;
        let dir = self.workload_dir();
        fs::create_dir_all(&dir)?;
        // It starts again from the first step, with the new image and mounts.
        stop_steps(name)?;
        let wanted = wanted_json(to)?;
        self.use_staged(name, &wanted)?;
        write_atomic(&dir.join(format!("{name}.image.json")), &wanted)?;
        let json = serde_json::to_string_pretty(to).map_err(io::Error::other)?;
        // Its environment can hold passwords.
        write_mode(
            &dir.join(format!("{name}.json")),
            &format!("{json}\n"),
            0o600,
        )?;
        self.set_up_units(name, Some(&to.workload))?;
        let unit = format!("nook-workload@{name}.service");
        systemctl(&["enable", &unit])?;
        systemctl(&["restart", "--no-block", &unit])
    }

    fn previous(&self, name: &str) -> io::Result<Option<Previous>> {
        match fs::read_to_string(self.workload_dir().join(format!("{name}.previous.json"))) {
            Ok(json) => serde_json::from_str(&json)
                .map(Some)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn set_previous(&self, name: &str, to: Option<&Previous>) -> io::Result<()> {
        let file = self.workload_dir().join(format!("{name}.previous.json"));
        match to {
            Some(to) => {
                let json = serde_json::to_string_pretty(to).map_err(io::Error::other)?;
                write_atomic(&file, &format!("{json}\n"))
            }
            None => removed(fs::remove_file(file)),
        }
    }

    fn stop_workload(&self, name: &str) -> io::Result<()> {
        stop_steps(name)
    }

    fn start_workload(&self, name: &str) -> io::Result<()> {
        systemctl(&[
            "start",
            "--no-block",
            &format!("nook-workload@{name}.service"),
        ])
    }

    fn passwords(&self) -> io::Result<Passwords> {
        match fs::read_to_string(self.root.join(PASSWORDS)) {
            Ok(json) => serde_json::from_str(&json)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Passwords::new()),
            Err(e) => Err(e),
        }
    }

    fn set_passwords(&self, to: &Passwords) -> io::Result<()> {
        let json = serde_json::to_string_pretty(to).map_err(io::Error::other)?;
        write_mode(&self.root.join(PASSWORDS), &format!("{json}\n"), 0o600)
    }

    fn remove_workload(&self, name: &str) -> io::Result<()> {
        let unit = format!("nook-workload@{name}.service");
        systemctl(&["disable", "--now", &unit])?;
        stop_steps(name)?;
        self.use_staged(name, "")?;
        for dir in IMAGES {
            removed(fs::remove_dir_all(
                self.root.join("var/lib").join(dir).join(name),
            ))?;
        }
        self.set_up_units(name, None)?;
        // Last, so that a removal that fails is planned again.
        let dir = self.workload_dir();
        self.set_previous(name, None)?;
        removed(fs::remove_file(dir.join(format!("{name}.image.json"))))?;
        removed(fs::remove_file(dir.join(format!("{name}.json"))))
    }

    #[cfg(unix)]
    fn owner(&self, path: &str) -> io::Result<(u32, u32, u32)> {
        use std::os::unix::fs::MetadataExt;
        let m = fs::metadata(self.root.join(path.trim_start_matches('/')))?;
        Ok((m.uid(), m.gid(), m.mode() & 0o7777))
    }

    #[cfg(not(unix))]
    fn owner(&self, _: &str) -> io::Result<(u32, u32, u32)> {
        Err(io::ErrorKind::Unsupported.into())
    }

    #[cfg(unix)]
    fn set_owner(&self, path: &str, uid: u32, gid: u32, mode: Option<u32>) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let p = self.root.join(path.trim_start_matches('/'));
        std::os::unix::fs::chown(&p, Some(uid), Some(gid))?;
        if let Some(m) = mode {
            fs::set_permissions(&p, fs::Permissions::from_mode(m))?;
        }
        Ok(())
    }

    #[cfg(not(unix))]
    fn set_owner(&self, _: &str, _: u32, _: u32, _: Option<u32>) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// An in-memory host, which counts network restarts.
#[derive(Default)]
pub struct FakeSystem {
    state: Mutex<FakeState>,
}

#[derive(Default)]
struct FakeState {
    hostname: String,
    network: BTreeMap<String, String>,
    restarts: usize,
    snapshots: BTreeMap<String, Keep>,
    replication: Replication,
    logging: Vec<LogDestination>,
    nfs: Vec<NfsExport>,
    nvme: Vec<NvmeDevice>,
    nvme_keys: NvmeKeys,
    iscsi: Vec<IscsiDevice>,
    iscsi_secrets: IscsiSecrets,
    provisioners: Vec<Provisioner>,
    published: Vec<NvmeDevice>,
    /// How often the target had to look again.
    nvme_refreshed: usize,
    nvme_owed: bool,
    nvme_fails: bool,
    workloads: Vec<Deployment>,
    passwords: Passwords,
    /// Names of workloads that aren't running.
    stopped: BTreeSet<String>,
    previous: BTreeMap<String, Previous>,
    /// Digests of images that can't be downloaded.
    missing: BTreeSet<String>,
    /// Directories whose owner changed, by path; any other is root's, 0755.
    owners: BTreeMap<String, (u32, u32, u32)>,
}

impl FakeSystem {
    pub fn new(hostname: &str) -> Self {
        Self {
            state: Mutex::new(FakeState {
                hostname: hostname.to_string(),
                ..FakeState::default()
            }),
        }
    }

    /// Have getting the image with `digest` fail.
    pub fn miss_image(&self, digest: &str) {
        self.lock().missing.insert(digest.into());
    }

    pub fn find_image(&self, digest: &str) {
        self.lock().missing.remove(digest);
    }

    pub fn runs(&self, workload: &str) -> bool {
        !self.lock().stopped.contains(workload)
    }

    pub fn nvme_refreshed(&self) -> usize {
        self.lock().nvme_refreshed
    }

    /// Have the next refresh of the NVMe target fail.
    pub fn fail_nvme_refresh(&self) {
        self.lock().nvme_fails = true;
    }

    pub fn restarts(&self) -> usize {
        self.lock().restarts
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl System for FakeSystem {
    fn hostname(&self) -> io::Result<String> {
        Ok(self.lock().hostname.clone())
    }

    fn network_files(&self) -> io::Result<BTreeMap<String, String>> {
        Ok(self.lock().network.clone())
    }

    fn set_hostname(&self, name: &str) -> io::Result<()> {
        self.lock().hostname = name.to_string();
        Ok(())
    }

    fn write_network_file(&self, file: &str, content: &str) -> io::Result<()> {
        self.lock()
            .network
            .insert(file.to_string(), content.to_string());
        Ok(())
    }

    fn remove_network_file(&self, file: &str) -> io::Result<()> {
        self.lock().network.remove(file);
        Ok(())
    }

    fn restart_network(&self) -> io::Result<()> {
        self.lock().restarts += 1;
        Ok(())
    }

    fn snapshot_retention(&self) -> io::Result<BTreeMap<String, Keep>> {
        Ok(self.lock().snapshots.clone())
    }

    fn set_snapshot_retention(&self, keep: &BTreeMap<String, Keep>) -> io::Result<()> {
        self.lock().snapshots = keep.clone();
        Ok(())
    }

    fn replication(&self) -> io::Result<Replication> {
        Ok(self.lock().replication.clone())
    }

    fn set_replication(&self, to: &Replication) -> io::Result<()> {
        self.lock().replication = to.clone();
        Ok(())
    }

    fn log_destinations(&self) -> io::Result<Vec<LogDestination>> {
        Ok(self.lock().logging.clone())
    }

    fn set_log_destinations(&self, to: &[LogDestination]) -> io::Result<()> {
        self.lock().logging = to.to_vec();
        Ok(())
    }

    fn nfs_exports(&self) -> io::Result<Vec<NfsExport>> {
        Ok(self.lock().nfs.clone())
    }

    fn set_nfs_exports(&self, to: &[NfsExport], _file: &str) -> io::Result<()> {
        self.lock().nfs = to.to_vec();
        Ok(())
    }

    fn nvme_devices(&self) -> io::Result<Vec<NvmeDevice>> {
        Ok(self.lock().nvme.clone())
    }

    fn set_nvme_devices(&self, to: &[NvmeDevice]) -> io::Result<()> {
        let mut st = self.lock();
        st.nvme_keys = used_keys(std::mem::take(&mut st.nvme_keys), to, &st.provisioners);
        st.nvme = to.to_vec();
        Ok(())
    }

    fn provisioners(&self) -> io::Result<Vec<Provisioner>> {
        Ok(self.lock().provisioners.clone())
    }

    fn set_provisioners(&self, to: &[Provisioner]) -> io::Result<()> {
        let mut st = self.lock();
        st.published = still_published(std::mem::take(&mut st.published), to);
        st.nvme_keys = used_keys(std::mem::take(&mut st.nvme_keys), &st.nvme, to);
        st.provisioners = to.to_vec();
        Ok(())
    }

    fn nvme_published(&self) -> io::Result<Vec<NvmeDevice>> {
        Ok(self.lock().published.clone())
    }

    fn set_nvme_published(&self, to: &[NvmeDevice]) -> io::Result<()> {
        self.lock().published = to.to_vec();
        Ok(())
    }

    fn refresh_nfs(&self) -> io::Result<()> {
        Ok(())
    }

    fn refresh_nvme(&self) -> io::Result<()> {
        let mut st = self.lock();
        if std::mem::take(&mut st.nvme_fails) {
            return Err(io::Error::other("the target didn't reload"));
        }
        st.nvme_refreshed += 1;
        st.nvme_owed = false;
        Ok(())
    }

    fn owe_nvme_refresh(&self) -> io::Result<()> {
        self.lock().nvme_owed = true;
        Ok(())
    }

    fn nvme_refresh_owed(&self) -> io::Result<bool> {
        Ok(self.lock().nvme_owed)
    }

    /// As the real target does: what has a host with a key.
    fn nvme_offered(&self) -> io::Result<BTreeSet<String>> {
        let st = self.lock();
        Ok((st.nvme.iter().chain(&st.published))
            .filter(|d| (d.target.hosts.iter()).any(|h| st.nvme_keys.contains_key(h)))
            .map(|d| d.target.nqn.clone())
            .collect())
    }

    fn nvme_keys(&self) -> io::Result<NvmeKeys> {
        Ok(self.lock().nvme_keys.clone())
    }

    fn set_nvme_keys(&self, to: &NvmeKeys) -> io::Result<()> {
        self.lock().nvme_keys = to.clone();
        Ok(())
    }

    fn iscsi_devices(&self) -> io::Result<Vec<IscsiDevice>> {
        Ok(self.lock().iscsi.clone())
    }

    fn set_iscsi_devices(&self, to: &[IscsiDevice]) -> io::Result<()> {
        let mut st = self.lock();
        st.iscsi_secrets = used_secrets(std::mem::take(&mut st.iscsi_secrets), to);
        st.iscsi = to.to_vec();
        Ok(())
    }

    fn refresh_iscsi(&self) -> io::Result<()> {
        Ok(())
    }

    /// As the real target does: what has an initiator with a secret.
    fn iscsi_offered(&self) -> io::Result<BTreeSet<String>> {
        let st = self.lock();
        Ok((st.iscsi.iter())
            .filter(|d| (d.target.initiators.iter()).any(|i| st.iscsi_secrets.contains_key(i)))
            .map(|d| d.target.iqn.clone())
            .collect())
    }

    fn iscsi_secrets(&self) -> io::Result<IscsiSecrets> {
        Ok(self.lock().iscsi_secrets.clone())
    }

    fn set_iscsi_secrets(&self, to: &IscsiSecrets) -> io::Result<()> {
        self.lock().iscsi_secrets = to.clone();
        Ok(())
    }

    fn workloads(&self) -> io::Result<Vec<Deployment>> {
        Ok(self.lock().workloads.clone())
    }

    fn passwords(&self) -> io::Result<Passwords> {
        Ok(self.lock().passwords.clone())
    }

    fn set_passwords(&self, to: &Passwords) -> io::Result<()> {
        self.lock().passwords = to.clone();
        Ok(())
    }

    fn stage_workload(&self, to: &Deployment) -> io::Result<()> {
        if self.lock().missing.contains(&to.digest.to_string()) {
            return Err(io::Error::other("no such image"));
        }
        Ok(())
    }

    fn deploy_workload(&self, to: &Deployment) -> io::Result<()> {
        let mut st = self.lock();
        st.workloads.retain(|d| d.workload.name != to.workload.name);
        st.workloads.push(to.clone());
        st.stopped.remove(&to.workload.name);
        Ok(())
    }

    fn previous(&self, name: &str) -> io::Result<Option<Previous>> {
        Ok(self.lock().previous.get(name).cloned())
    }

    fn set_previous(&self, name: &str, to: Option<&Previous>) -> io::Result<()> {
        let mut st = self.lock();
        match to {
            Some(to) => st.previous.insert(name.into(), to.clone()),
            None => st.previous.remove(name),
        };
        Ok(())
    }

    fn stop_workload(&self, name: &str) -> io::Result<()> {
        self.lock().stopped.insert(name.into());
        Ok(())
    }

    fn start_workload(&self, name: &str) -> io::Result<()> {
        self.lock().stopped.remove(name);
        Ok(())
    }

    fn remove_workload(&self, name: &str) -> io::Result<()> {
        let mut st = self.lock();
        st.workloads.retain(|d| d.workload.name != name);
        st.previous.remove(name);
        Ok(())
    }

    fn owner(&self, path: &str) -> io::Result<(u32, u32, u32)> {
        Ok(self
            .lock()
            .owners
            .get(path)
            .copied()
            .unwrap_or((0, 0, 0o755)))
    }

    fn set_owner(&self, path: &str, uid: u32, gid: u32, mode: Option<u32>) -> io::Result<()> {
        let mut st = self.lock();
        let old = st.owners.get(path).copied().unwrap_or((0, 0, 0o755));
        st.owners
            .insert(path.to_string(), (uid, gid, mode.unwrap_or(old.2)));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_have_the_units_that_systemd_gives_them() {
        assert_eq!(
            device_unit("/dev/serial/by-id/usb-Stick_0x1+a@b=c-if00.1:2"),
            "dev-serial-by\\x2did-usb\\x2dStick_0x1\\x2ba\\x40b\\x3dc\\x2dif00.1:2.device"
        );
        let unit = bound_to(&["a.device".into(), "b.device".into()], &["0000:00:02.0"]);
        assert!(unit.ends_with(
            "[Unit]\nBindsTo=a.device b.device\nAfter=a.device b.device\nWants=nook-gpu@0000:00:02.0.service\n"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_workload_starts_with_its_devices_only() {
        let dir = tempfile::tempdir().unwrap();
        let sys = LocalSystem::new(dir.path());
        let links = || {
            let mut out: Vec<_> = fs::read_dir(dir.path())
                .unwrap()
                .filter(|e| {
                    let link = e.as_ref().unwrap().path().join("nook-workload@web.service");
                    link.is_symlink()
                })
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            out.sort();
            out
        };
        let set = |devices: &[&str]| {
            let devices: Vec<_> = devices.iter().map(|d| d.to_string()).collect();
            sys.start_with_devices(dir.path(), "web", &devices).unwrap()
        };
        assert!(!set(&[]));
        assert!(set(&["a.device", "b.device"]));
        assert_eq!(links(), ["a.device.wants", "b.device.wants"]);
        assert!(set(&["b.device"]));
        assert_eq!(links(), ["b.device.wants"]);
        assert!(set(&[]));
        assert!(links().is_empty());
    }

    #[test]
    fn a_flush_of_the_nfs_caches_waits_until_it_counts() {
        let dir = tempfile::tempdir().unwrap();
        let sys = LocalSystem::new(dir.path());
        // Without an NFS server there is nothing to flush.
        sys.refresh_nfs().unwrap();
        let caches = ["nfsd.export", "nfsd.fh"].map(|c| {
            let cache = dir.path().join("proc/net/rpc").join(c);
            fs::create_dir_all(&cache).unwrap();
            cache.join("flush")
        });
        let ahead = unix_now() + 1;
        for c in &caches {
            fs::write(c, format!("{ahead}\n")).unwrap();
        }
        sys.refresh_nfs().unwrap();
        for c in &caches {
            let flushed: u64 = fs::read_to_string(c).unwrap().trim().parse().unwrap();
            assert!(flushed > ahead, "{flushed} isn't after {ahead}");
        }
    }

    #[test]
    fn renders_networkd_files() {
        let net: Network = serde_yaml_ng::from_str(
            r#"
interfaces:
  - { name: enp1s0, addresses: [10.0.10.5/24], gateways: [10.0.10.1], dns: [10.0.10.1, 1.1.1.1] }
  - { mac: "AA:BB:CC:DD:EE:FF" }
"#,
        )
        .unwrap();
        let files = network_files(&net);
        let names: Vec<&str> = files.keys().map(String::as_str).collect();
        assert_eq!(names, ["10-nook-00.network", "10-nook-01.network"]);
        assert_eq!(
            files["10-nook-00.network"].1,
            "# Written by Nook from the host config; it replaces this file on apply.
[Match]
Name=enp1s0

[Network]
DHCP=no
IPv6AcceptRA=no
Address=10.0.10.5/24
Gateway=10.0.10.1
DNS=10.0.10.1
DNS=1.1.1.1
"
        );
        let (iface, mac) = &files["10-nook-01.network"];
        assert_eq!(iface, "mac AA:BB:CC:DD:EE:FF");
        assert!(mac.contains("MACAddress=aa:bb:cc:dd:ee:ff\n\n[Network]\nDHCP=yes\n"));
        assert_eq!(
            summary(&net.interfaces[0]),
            "10.0.10.5/24 via 10.0.10.1 dns 10.0.10.1, 1.1.1.1"
        );
    }

    #[test]
    fn local_files_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("proc/sys/kernel")).unwrap();
        fs::create_dir_all(dir.path().join("etc")).unwrap();
        fs::write(dir.path().join("proc/sys/kernel/hostname"), "nook\n").unwrap();
        let sys = LocalSystem::new(dir.path());
        assert_eq!(sys.hostname().unwrap(), "nook");
        assert!(sys.network_files().unwrap().is_empty());

        sys.set_hostname("nas1").unwrap();
        assert_eq!(sys.hostname().unwrap(), "nas1");
        assert_eq!(
            fs::read_to_string(dir.path().join("proc/sys/kernel/hostname")).unwrap(),
            "nas1"
        );

        sys.write_network_file("10-nook-00.network", "x\n").unwrap();
        fs::write(dir.path().join("etc/systemd/network/50-other.network"), "").unwrap();
        let files = sys.network_files().unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files["10-nook-00.network"], "x\n");
        assert!(sys.write_network_file("../hostname", "x").is_err());
        assert!(sys.remove_network_file("50-other.network").is_err());
        sys.remove_network_file("10-nook-00.network").unwrap();
        sys.remove_network_file("10-nook-00.network").unwrap();
        assert!(sys.network_files().unwrap().is_empty());
    }

    #[test]
    fn snapshot_policies_round_trip_through_their_file() {
        let dir = tempfile::tempdir().unwrap();
        let sys = LocalSystem::new(dir.path());
        assert!(sys.snapshot_retention().unwrap().is_empty());
        let keep = BTreeMap::from([(
            "tank/apps".to_string(),
            Keep {
                hourly: 48,
                daily: 14,
                ..Keep::default()
            },
        )]);
        sys.set_snapshot_retention(&keep).unwrap();
        assert_eq!(sys.snapshot_retention().unwrap(), keep);
        let file = fs::read_to_string(dir.path().join("etc/nook/snapshots.json")).unwrap();
        assert!(file.contains("\"hourly\": 48"), "{file}");
    }

    #[test]
    fn exports_name_the_mount_and_each_client() {
        let x: NfsExport = serde_yaml_ng::from_str(
            "{ dataset: tank/media, clients: [ { hosts: 10.0.10.0/24, access: rw, squash: none }, { hosts: \"*\", insecure: true } ] }",
        )
        .unwrap();
        assert_eq!(
            exports_file(&[("/tank/media".into(), &x)]).lines().nth(1),
            Some(
                "/tank/media 10.0.10.0/24(rw,sync,no_subtree_check,no_root_squash,mp,sec=sys) \
                 *(ro,sync,no_subtree_check,root_squash,insecure,mp,sec=sys)"
            )
        );
    }
}
