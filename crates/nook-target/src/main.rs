//! Sets up the kernel's NVMe and iSCSI targets to offer what `nook-helper` wrote
//! down. It is a program of its own because the kernel's listening sockets belong
//! to whoever sets them up, and `nook-helper` has no network.

#[cfg(unix)]
mod configfs;
#[cfg(unix)]
mod iscsi;
#[cfg(unix)]
mod nvme;

#[cfg(unix)]
fn main() -> anyhow::Result<()> {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use clap::{Parser, Subcommand};
    use configfs::{read, wait};
    use nook_config::{
        ISCSI_DEVICES, ISCSI_SECRETS, IscsiDevice, NVME_DEVICES, NVME_KEYS, NVME_PROVISIONED,
        NvmeDevice,
    };

    #[derive(Parser)]
    #[command(version)]
    struct Args {
        #[command(subcommand)]
        target: Target,
    }

    #[derive(Subcommand)]
    enum Target {
        /// NVMe over TCP.
        #[command(subcommand)]
        Nvme(Cmd),
        #[command(subcommand)]
        Iscsi(Cmd),
    }

    #[derive(Subcommand)]
    enum Cmd {
        /// Offer the shares last applied, and nothing else.
        Apply {
            /// How many seconds to wait for volumes that have no device yet.
            #[arg(long, default_value_t = 0)]
            wait: u64,
        },
        /// Disconnect everyone and offer nothing.
        Stop,
    }

    let file = |p: &str| -> PathBuf { Path::new("/").join(p) };
    let volumes = Path::new("/dev/zvol");
    match Args::parse().target {
        Target::Nvme(cmd) => {
            let target = nvme::Target::new("/sys/kernel/config/nvmet", volumes);
            let Cmd::Apply { wait: limit } = cmd else {
                return target.apply(&[], &Default::default());
            };
            let mut devices: Vec<NvmeDevice> = read(&file(NVME_DEVICES))?;
            devices.extend(read::<Vec<_>>(&file(NVME_PROVISIONED))?);
            let keys = read(&file(NVME_KEYS))?;
            let paths: Vec<_> = (devices.iter())
                .map(|d| volumes.join(&d.target.volume))
                .collect();
            wait(&paths, Duration::from_secs(limit));
            target.apply(&devices, &keys)
        }
        Target::Iscsi(cmd) => {
            let target = iscsi::Target::new("/sys/kernel/config/target", volumes);
            let Cmd::Apply { wait: limit } = cmd else {
                return target.apply(&[], &Default::default());
            };
            let devices: Vec<IscsiDevice> = read(&file(ISCSI_DEVICES))?;
            let secrets = read(&file(ISCSI_SECRETS))?;
            let paths: Vec<_> = (devices.iter())
                .map(|d| volumes.join(&d.target.volume))
                .collect();
            wait(&paths, Duration::from_secs(limit));
            target.apply(&devices, &secrets)
        }
    }
}

#[cfg(not(unix))]
fn main() {
    eprintln!("the targets are part of Linux");
    std::process::exit(1);
}
