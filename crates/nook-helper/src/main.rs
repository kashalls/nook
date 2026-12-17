//! The privileged half of Nook: reads disks and drives ZFS, and answers only
//! the fixed requests of the `nook-host` protocol on a Unix socket. It has no
//! network listener and no TLS; `nookd` does that, unprivileged.

#[cfg(target_os = "linux")]
mod acpi;
#[cfg(unix)]
mod boot;

#[cfg(unix)]
mod unix {
    use std::fs::{self, DirBuilder, Permissions};
    use std::io;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::os::unix::net::UnixListener;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use anyhow::Context;
    use clap::{Parser, Subcommand, ValueEnum};
    use nook_disks::{Inventory, SysfsInventory};
    use nook_host::smart::Smart;
    use nook_host::{Host, Local};
    use nook_pki::approval::Verifier;
    use nook_zfs::{CliZfs, SystemRunner, Zfs};

    /// How often to look for pools whose scrub is due.
    const SCRUB_CHECK: Duration = Duration::from_secs(60 * 60);
    /// Hourly snapshots are taken within this long of the hour.
    const SNAPSHOT_CHECK: Duration = Duration::from_secs(60);
    /// How often to read SMART: often enough to catch a disk heating up, while
    /// smartctl's own `-n standby` leaves sleeping disks asleep.
    const SMART_CHECK: Duration = Duration::from_secs(5 * 60);
    /// How often the bays' fault lights are brought up to date.
    const LIGHTS_CHECK: Duration = Duration::from_secs(15);

    #[derive(Clone, Copy, ValueEnum)]
    enum Backend {
        /// Real disks from sysfs and ZFS through zpool/zfs.
        Host,
        /// In-memory disks and pools, for trying Nook without touching hardware.
        Fake,
    }

    /// What the image's boot units run in place of the service.
    #[derive(Subcommand)]
    enum Job {
        /// Seal the keys `nookctl image prepare` left on the ESP.
        #[command(hide = true)]
        SealKeys,
        /// Mount every imported pool's datasets, but none outside `/<pool>`.
        #[command(hide = true)]
        MountDatasets,
        /// Give up on a trial boot that failed its health check.
        #[command(hide = true)]
        GiveUp,
        /// Load the driver of a GPU that a workload was given.
        #[command(hide = true)]
        LoadGpu { address: String },
    }

    /// The Nook privileged helper.
    #[derive(Parser)]
    #[command(version, args_conflicts_with_subcommands = true)]
    struct Args {
        #[command(subcommand)]
        job: Option<Job>,
        /// Where to listen.
        #[arg(
            long,
            env = "NOOK_HELPER_SOCKET",
            default_value = "/run/nook/helper.sock"
        )]
        socket: PathBuf,
        /// Group allowed to connect, by name or number: the socket is made
        /// 0660 root:<group>. Without it, only the socket's owner can connect.
        #[arg(long)]
        socket_group: Option<String>,
        /// CA whose admin certificates may approve changes (PEM): the same CA
        /// nookd checks clients against.
        #[arg(long, default_value = "/etc/nook/pki/ca.pem")]
        approval_ca: PathBuf,
        /// The name approvals must be for. Default: the kernel's hostname.
        #[arg(long, hide = true)]
        hostname: Option<String>,
        /// Directory for `zpool import -d`; repeat for several. Default: zpool's own search.
        #[arg(long = "zfs-search-dir")]
        zfs_search_dirs: Vec<PathBuf>,
        /// Seconds a read-only zpool/zfs command may run before it is killed.
        #[arg(long, default_value_t = nook_zfs::QUERY_TIMEOUT.as_secs())]
        zfs_query_timeout: u64,
        /// Seconds a zpool/zfs command that changes pools or datasets may run before it is killed.
        #[arg(long, default_value_t = nook_zfs::CHANGE_TIMEOUT.as_secs())]
        zfs_change_timeout: u64,
        #[arg(long, default_value = "/sys", hide = true)]
        sys_root: PathBuf,
        #[arg(long, default_value = "/dev", hide = true)]
        dev_root: PathBuf,
        #[arg(long, value_enum, default_value = "host")]
        backend: Backend,
    }

    /// The gid of `group`, given as a number or as a name in an `/etc/group` file.
    pub(crate) fn gid_of(group: &str, etc_group: &str) -> Option<u32> {
        if let Ok(gid) = group.parse() {
            return Some(gid);
        }
        etc_group.lines().find_map(|line| {
            let mut f = line.split(':');
            if f.next()? != group {
                return None;
            }
            f.next()?;
            f.next()?.parse().ok()
        })
    }

    /// Listen on `path`, readable and writable only by its owner and `gid`.
    /// The socket is set up in a private directory and then moved into place,
    /// so nobody can connect before its permissions are final.
    pub(crate) fn bind(path: &Path, gid: Option<u32>) -> io::Result<UnixListener> {
        let parent = path.parent().unwrap_or(Path::new("."));
        let staging = parent.join(format!(".nook-helper-{}", std::process::id()));
        let _ = fs::remove_dir_all(&staging);
        DirBuilder::new().mode(0o700).create(&staging)?;
        let result = (|| {
            let tmp = staging.join("sock");
            let listener = UnixListener::bind(&tmp)?;
            let mode = if gid.is_some() { 0o660 } else { 0o600 };
            fs::set_permissions(&tmp, Permissions::from_mode(mode))?;
            if gid.is_some() {
                std::os::unix::fs::chown(&tmp, None, gid)?;
            }
            fs::rename(&tmp, path)?;
            Ok(listener)
        })();
        let _ = fs::remove_dir_all(&staging);
        result
    }

    /// Power off cleanly whenever a power button is pressed.
    #[cfg(target_os = "linux")]
    fn power_button() {
        let button = match crate::acpi::Listener::open() {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!("not watching the power button: {e}");
                return;
            }
        };
        loop {
            if let Err(e) = button.wait() {
                tracing::warn!("stopped watching the power button: {e}");
                return;
            }
            tracing::info!("power button pressed: powering off");
            match std::process::Command::new("systemctl")
                .args(["poweroff", "--no-block"])
                .status()
            {
                Ok(s) if s.success() => {}
                Ok(s) => tracing::warn!("systemctl poweroff: {s}"),
                Err(e) => tracing::warn!("systemctl poweroff: {e}"),
            }
        }
    }

    pub fn main() -> anyhow::Result<()> {
        tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "info".into()),
            )
            .init();
        let args = Args::parse();
        match args.job {
            Some(Job::SealKeys) => {
                crate::boot::default_hostname(
                    Path::new("/etc/hostname"),
                    Path::new("/proc/sys/kernel/hostname"),
                )
                .context("set the default hostname")?;
                let src = crate::boot::provision_dir(&SystemRunner)?;
                let store = Path::new("/etc/credstore.encrypted");
                return crate::boot::seal_keys(&SystemRunner, &src, store);
            }
            Some(Job::MountDatasets) => {
                let zfs = CliZfs::system();
                let mut failed = false;
                for pool in zfs.pools()? {
                    if let Err(e) = zfs.mount(&pool.name) {
                        tracing::error!("pool {}: {e}", pool.name);
                        failed |= !pool.read_only;
                    }
                }
                anyhow::ensure!(!failed, "some datasets couldn't be mounted");
                return Ok(());
            }
            Some(Job::GiveUp) => return crate::boot::give_up(&SystemRunner),
            Some(Job::LoadGpu { address }) => {
                return crate::boot::load_gpu(&SystemRunner, Path::new("/"), &address);
            }
            None => {}
        }

        let gid = match &args.socket_group {
            None => None,
            Some(g) => {
                let etc_group = fs::read_to_string("/etc/group").unwrap_or_default();
                Some(gid_of(g, &etc_group).with_context(|| format!("no group named {g}"))?)
            }
        };

        let ca = fs::read(&args.approval_ca)
            .with_context(|| format!("read {}", args.approval_ca.display()))?;
        let approvals = match &args.hostname {
            Some(h) => Verifier::new(&ca, h.clone()),
            None => Verifier::following(&ca, nook_host::hostname),
        }
        .with_context(|| format!("{}", args.approval_ca.display()))?;

        let host: Arc<dyn Host> = match args.backend {
            Backend::Host => {
                let zfs: Arc<dyn Zfs> = Arc::new(
                    CliZfs::system()
                        .with_search_dirs(args.zfs_search_dirs.clone())
                        .with_timeouts(
                            Duration::from_secs(args.zfs_query_timeout),
                            Duration::from_secs(args.zfs_change_timeout),
                        ),
                );
                let scrubs = zfs.clone();
                std::thread::spawn(move || {
                    loop {
                        let now = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map_or(0, |d| d.as_secs());
                        nook_host::scrub::run_due(&*scrubs, now, nook_host::scrub::EVERY);
                        std::thread::sleep(SCRUB_CHECK);
                    }
                });
                #[cfg(target_os = "linux")]
                std::thread::spawn(power_button);
                let inv: Arc<dyn Inventory> =
                    Arc::new(SysfsInventory::new(&args.sys_root, &args.dev_root));
                let smart = Arc::new(Smart::system());
                let (disks, readings) = (inv.clone(), smart.clone());
                std::thread::spawn(move || {
                    loop {
                        match disks.disks() {
                            Ok(d) => readings.refresh(&d),
                            Err(e) => tracing::warn!("smart: list disks: {e}"),
                        }
                        std::thread::sleep(SMART_CHECK);
                    }
                });
                let (disks, pools, readings) = (inv.clone(), zfs.clone(), smart.clone());
                std::thread::spawn(move || {
                    let mut lights = nook_host::lights::Lights::default();
                    loop {
                        if let Err(e) = lights.refresh(&*disks, &*pools, &readings.readings()) {
                            tracing::warn!("fault lights: {e}");
                        }
                        std::thread::sleep(LIGHTS_CHECK);
                    }
                });
                let host = Arc::new(
                    Local::new(inv, zfs, approvals)
                        .with_smart(smart)
                        .with_maintenance(nook_host::os::in_maintenance()),
                );
                let policies = host.clone();
                std::thread::spawn(move || {
                    loop {
                        let now = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map_or(0, |d| d.as_secs());
                        policies.run_snapshot_policies(now);
                        std::thread::sleep(SNAPSHOT_CHECK);
                    }
                });
                host
            }
            Backend::Fake => {
                tracing::warn!("using the fake backend: no real disks or pools are touched");
                Arc::new(Local::fake(approvals))
            }
        };

        let listener = bind(&args.socket, gid)
            .with_context(|| format!("listen on {}", args.socket.display()))?;
        tracing::info!(
            socket = %args.socket.display(),
            version = nook_host::VERSION,
            "nook-helper listening"
        );
        nook_host::serve(listener, host).context("serve")?;
        Ok(())
    }
}

#[cfg(unix)]
fn main() -> anyhow::Result<()> {
    unix::main()
}

#[cfg(not(unix))]
fn main() {
    eprintln!("nook-helper needs a Unix host");
    std::process::exit(1);
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::os::unix::net::UnixStream;

    use super::unix::{bind, gid_of};

    #[test]
    fn groups_resolve_by_name_or_number() {
        let etc = "root:x:0:\ndisk:x:6:\nnook:x:986:\n";
        assert_eq!(gid_of("nook", etc), Some(986));
        assert_eq!(gid_of("1234", etc), Some(1234));
        assert_eq!(gid_of("nobody-here", etc), None);
        assert_eq!(gid_of("tar", etc), None);
    }

    #[test]
    fn the_socket_gets_its_permissions_before_it_appears() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("helper.sock");
        std::fs::write(&path, "stale").unwrap();

        let me = std::fs::metadata(dir.path()).unwrap().gid();
        let _l = bind(&path, Some(me)).unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o660);
        assert_eq!(meta.gid(), me);
        UnixStream::connect(&path).unwrap();
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            1,
            "no staging left"
        );

        let path = dir.path().join("private.sock");
        let _l = bind(&path, None).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
