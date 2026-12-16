//! Sets up the kernel's NVMe target to offer what `nook-helper` wrote down. It
//! is a program of its own because the kernel's listening socket belongs to
//! whoever sets it up, and `nook-helper` has no network.

#[cfg(unix)]
mod target;

#[cfg(unix)]
fn main() -> anyhow::Result<()> {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use clap::{Parser, Subcommand};
    use nook_config::{NVME_DEVICES, NVME_KEYS, NVME_PROVISIONED};

    #[derive(Parser)]
    #[command(version)]
    struct Args {
        #[command(subcommand)]
        cmd: Cmd,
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

    let target = target::Target::new("/sys/kernel/config/nvmet", "/dev/zvol");
    match Args::parse().cmd {
        Cmd::Apply { wait } => {
            let file = |p: &str| -> PathBuf { Path::new("/").join(p) };
            let mut devices: Vec<nook_config::NvmeDevice> = target::read(&file(NVME_DEVICES))?;
            let provisioned: Vec<_> = target::read(&file(NVME_PROVISIONED))?;
            devices.extend(provisioned);
            let keys: nook_config::NvmeKeys = target::read(&file(NVME_KEYS))?;
            target.wait(&devices, Duration::from_secs(wait));
            target.apply(&devices, &keys)
        }
        Cmd::Stop => target.apply(&[], &Default::default()),
    }
}

#[cfg(not(unix))]
fn main() {
    eprintln!("the NVMe target is part of Linux");
    std::process::exit(1);
}
