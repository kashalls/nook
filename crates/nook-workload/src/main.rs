//! The steps of running one workload, each a command of its own so that its
//! systemd unit can give it only what it needs: `fetch` has the network,
//! `pack` nothing, and only those that mount things and set up its network,
//! which read nothing the image chose but its config, have root on the host.
//! `run` gives root up before it starts the container runtime.

#[cfg(target_os = "linux")]
mod accounts;
#[cfg(target_os = "linux")]
mod image;
#[cfg(target_os = "linux")]
mod mounts;
#[cfg(target_os = "linux")]
mod network;
#[cfg(target_os = "linux")]
mod run;
#[cfg(target_os = "linux")]
mod toolbox;

#[cfg(target_os = "linux")]
mod linux {
    use std::path::PathBuf;

    use clap::{Parser, Subcommand};
    use nook_config::{NEXT, TOOLBOX};

    /// Tells systemd not to try again: whoever asked is told instead.
    const NO_RETRY: i32 = 3;

    #[derive(Parser)]
    #[command(version)]
    struct Args {
        #[command(subcommand)]
        step: Step,
    }

    #[derive(Subcommand)]
    enum Step {
        /// Download the workload's image, unless it is already packed.
        Fetch { name: String },
        /// Check the downloaded image and pack it into one read-only file.
        Pack { name: String },
        /// Mount the image and the datasets, and write the runtime's config.
        Prepare { name: String },
        /// Show the running container its users' passwords as they are now.
        Passwords { name: String },
        /// Become the container, as the workload's own users.
        Run { name: String },
        /// Undo `prepare`.
        Release { name: String },
        /// Give the workload a network, with the ports its config lists.
        Connect { name: String },
        /// Undo `connect`.
        Disconnect { name: String },
        /// Be the toolbox, for the admin who opened it.
        Toolbox,
        /// Map a process's users, once it says it is ready.
        #[command(hide = true)]
        MapIds { pid: u32, base: u32 },
    }

    /// Where everything about one workload is.
    pub struct Paths {
        pub name: String,
        /// The [`nook_config::Deployment`]; for root only.
        pub deployment: PathBuf,
        /// The [`nook_config::WantedImage`].
        pub wanted: PathBuf,
        /// Where `fetch` downloads to.
        pub fetched: PathBuf,
        /// Where `pack` writes to.
        pub packed: PathBuf,
        /// The running container's config and mounts.
        pub bundle: PathBuf,
    }

    impl Paths {
        fn new(name: String) -> anyhow::Result<Self> {
            // Units pass their instance name, which anyone who can start units
            // can choose.
            anyhow::ensure!(
                name == TOOLBOX
                    || nook_config::valid_label(name.strip_suffix(NEXT).unwrap_or(&name)),
                "{name:?} is not a workload's name"
            );
            Ok(Self {
                deployment: format!("/etc/nook/workloads/{name}.json").into(),
                wanted: format!("/etc/nook/workloads/{name}.image.json").into(),
                fetched: format!("/var/lib/nook-fetch/{name}").into(),
                packed: format!("/var/lib/nook-images/{name}").into(),
                bundle: format!("/run/nook-workloads/{name}").into(),
                name,
            })
        }
    }

    pub fn main() -> anyhow::Result<()> {
        match Args::parse().step {
            Step::Fetch { name } => match crate::image::fetch(&Paths::new(name.clone())?) {
                Err(e) if name.ends_with(NEXT) || name == TOOLBOX => {
                    eprintln!("Error: {e:?}");
                    std::process::exit(NO_RETRY)
                }
                r => r,
            },
            Step::Pack { name } => crate::image::pack(&Paths::new(name)?),
            Step::Prepare { name } => crate::mounts::prepare(&Paths::new(name)?),
            Step::Passwords { name } => crate::mounts::passwords(&Paths::new(name)?),
            Step::Run { name } => crate::run::run(&Paths::new(name)?),
            Step::Release { name } => crate::mounts::release(&Paths::new(name)?),
            Step::Connect { name } => crate::network::connect(&Paths::new(name)?),
            Step::Disconnect { name } => crate::network::disconnect(&Paths::new(name)?),
            Step::Toolbox => crate::toolbox::run(&Paths::new(TOOLBOX.into())?),
            Step::MapIds { pid, base } => crate::run::map_ids(pid, base),
        }
    }
}

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    linux::main()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("nook-workload only runs on Linux");
    std::process::exit(1);
}
