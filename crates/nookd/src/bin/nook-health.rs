//! Decide whether this boot is healthy: nookd answers, ZFS is loaded and every
//! pool of the last applied config is imported, but in maintenance mode. Exits non-zero if that doesn't
//! hold within the timeout, so the boot isn't blessed.

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    use std::net::SocketAddr;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use clap::Parser;
    use nookd::store::Store;

    #[derive(Parser)]
    #[command(version)]
    struct Args {
        #[arg(long, default_value = "/var/lib/nook")]
        state_dir: PathBuf,
        #[arg(long, default_value = "/run/nook/helper.sock")]
        helper_socket: PathBuf,
        /// nookd's API address, to check it is listening.
        #[arg(long, default_value = "127.0.0.1:51000")]
        api: SocketAddr,
        /// Seconds to keep trying before giving up.
        #[arg(long, default_value_t = 90)]
        timeout: u64,
        #[arg(long, default_value = "/sys", hide = true)]
        sys_root: PathBuf,
    }

    let args = Args::parse();
    let host = nook_host::Remote::new(&args.helper_socket);
    let maintenance = nook_host::os::in_maintenance();
    let deadline = Instant::now() + Duration::from_secs(args.timeout);
    loop {
        let problems = match Store::open(&args.state_dir) {
            Ok(store) => {
                nookd::health::problems(&args.sys_root, args.api, &store, &host, maintenance)
            }
            Err(e) => vec![format!("can't open {}: {e}", args.state_dir.display())],
        };
        if problems.is_empty() {
            println!("healthy");
            return std::process::ExitCode::SUCCESS;
        }
        if Instant::now() >= deadline {
            for p in problems {
                eprintln!("unhealthy: {p}");
            }
            return std::process::ExitCode::FAILURE;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

#[cfg(not(unix))]
fn main() -> std::process::ExitCode {
    eprintln!("nook-health runs only on the host");
    std::process::ExitCode::FAILURE
}
