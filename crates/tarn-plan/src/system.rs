//! The host's name, network settings, snapshot policies, log destinations and
//! NFS exports, as files Tarn owns under /etc.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tarn_config::{Access, Interface, Keep, LogDestination, Network, NfsExport, Squash};

/// Tarn's networkd files are named `10-tarn-NN.network`, ahead of the image's
/// DHCP-everything default, so they win for the interfaces they match.
const PREFIX: &str = "10-tarn-";
const SUFFIX: &str = ".network";

pub trait System: Send + Sync {
    /// The hostname set in /etc/hostname, or the kernel's when there is none.
    fn hostname(&self) -> io::Result<String>;
    /// Tarn's networkd files, by file name.
    fn network_files(&self) -> io::Result<BTreeMap<String, String>>;
    fn set_hostname(&self, name: &str) -> io::Result<()>;
    fn write_network_file(&self, file: &str, content: &str) -> io::Result<()>;
    fn remove_network_file(&self, file: &str) -> io::Result<()>;
    fn restart_network(&self) -> io::Result<()>;
    /// How many snapshots of each kind to keep, by dataset; empty when unset.
    fn snapshot_retention(&self) -> io::Result<BTreeMap<String, Keep>>;
    fn set_snapshot_retention(&self, keep: &BTreeMap<String, Keep>) -> io::Result<()>;
    /// Where the journal is sent; empty when unset.
    fn log_destinations(&self) -> io::Result<Vec<LogDestination>>;
    /// Replace the destinations and restart the shipper to use them.
    fn set_log_destinations(&self, to: &[LogDestination]) -> io::Result<()>;
    /// The NFS exports last applied; empty when unset.
    fn nfs_exports(&self) -> io::Result<Vec<NfsExport>>;
    /// Replace the exports with `to`, whose exports(5) file is `file`, and
    /// start, reload or stop the NFS server to match.
    fn set_nfs_exports(&self, to: &[NfsExport], file: &str) -> io::Result<()>;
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
        String::from("# Written by Tarn from the host config; it replaces this file on apply.\n");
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
        "# Written by Tarn from the host config; it replaces this file on apply.\n[Match]\n",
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
        self.root.join("etc/tarn/snapshots.json")
    }

    fn logging_file(&self) -> PathBuf {
        self.root.join("etc/tarn/logging.json")
    }

    fn nfs_file(&self) -> PathBuf {
        self.root.join("etc/tarn/nfs.json")
    }

    fn file(&self, name: &str) -> io::Result<PathBuf> {
        if !name.starts_with(PREFIX) || !name.ends_with(SUFFIX) || name.contains('/') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{name} is not one of Tarn's network files"),
            ));
        }
        Ok(self.network_dir().join(name))
    }
}

/// Replace `path` with `content` in one step, readable by everyone: networkd
/// reads its files as its own user. The new file is on disk before this
/// returns, so a power cut right after an apply doesn't undo it.
fn write_atomic(path: &Path, content: &str) -> io::Result<()> {
    let tmp = path.with_extension("tarn-new");
    let mut f = fs::File::create(&tmp)?;
    f.write_all(content.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(fs::Permissions::from_mode(0o644))?;
    }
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
        // tarn-helper's umask makes the directory 0700, and networkd reads it as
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
        fs::create_dir_all(self.root.join("etc/tarn"))?;
        let json = serde_json::to_string_pretty(keep).map_err(io::Error::other)?;
        write_atomic(&self.snapshot_file(), &format!("{json}\n"))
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
        let dir = self.root.join("etc/tarn");
        fs::create_dir_all(&dir)?;
        // tarn-helper's umask makes the directory 0700, but tarn-logship runs as
        // a dynamic user and must reach logging.json inside it.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o755))?;
        }
        let json = serde_json::to_string_pretty(to).map_err(io::Error::other)?;
        write_atomic(&self.logging_file(), &format!("{json}\n"))?;
        let out = std::process::Command::new("systemctl")
            .args(["restart", "tarn-logship.service"])
            .output()?;
        if out.status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "systemctl restart tarn-logship: {}",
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
        write_atomic(&dir.join("tarn.exports"), file)?;
        fs::create_dir_all(self.root.join("etc/tarn"))?;
        let json = serde_json::to_string_pretty(to).map_err(io::Error::other)?;
        write_atomic(&self.nfs_file(), &format!("{json}\n"))?;
        if to.is_empty() {
            systemctl(&["disable", "--now", "nfs-server.service"])
        } else {
            systemctl(&["enable", "nfs-server.service"])?;
            systemctl(&["reload-or-restart", "nfs-server.service"])
        }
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
    logging: Vec<LogDestination>,
    nfs: Vec<NfsExport>,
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
        assert_eq!(names, ["10-tarn-00.network", "10-tarn-01.network"]);
        assert_eq!(
            files["10-tarn-00.network"].1,
            "# Written by Tarn from the host config; it replaces this file on apply.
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
        let (iface, mac) = &files["10-tarn-01.network"];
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
        fs::write(dir.path().join("proc/sys/kernel/hostname"), "tarn\n").unwrap();
        let sys = LocalSystem::new(dir.path());
        assert_eq!(sys.hostname().unwrap(), "tarn");
        assert!(sys.network_files().unwrap().is_empty());

        sys.set_hostname("nas1").unwrap();
        assert_eq!(sys.hostname().unwrap(), "nas1");
        assert_eq!(
            fs::read_to_string(dir.path().join("proc/sys/kernel/hostname")).unwrap(),
            "nas1"
        );

        sys.write_network_file("10-tarn-00.network", "x\n").unwrap();
        fs::write(dir.path().join("etc/systemd/network/50-other.network"), "").unwrap();
        let files = sys.network_files().unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files["10-tarn-00.network"], "x\n");
        assert!(sys.write_network_file("../hostname", "x").is_err());
        assert!(sys.remove_network_file("50-other.network").is_err());
        sys.remove_network_file("10-tarn-00.network").unwrap();
        sys.remove_network_file("10-tarn-00.network").unwrap();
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
        let file = fs::read_to_string(dir.path().join("etc/tarn/snapshots.json")).unwrap();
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
