//! Show the host's status on its console, redrawn every few seconds: version,
//! addresses, the server certificate's fingerprint, health and pools.

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    use std::io::Write;
    use std::net::SocketAddr;
    use std::path::PathBuf;
    use std::time::Duration;

    use clap::Parser;
    use tarn_host::Host;
    use tarnd::console::{Address, PoolLine, Status, fingerprint, reachable, render};
    use tarnd::store::Store;

    #[derive(Parser)]
    #[command(version)]
    struct Args {
        #[arg(long, default_value = "/var/lib/tarn")]
        state_dir: PathBuf,
        #[arg(long, default_value = "/run/tarn/helper.sock")]
        helper_socket: PathBuf,
        #[arg(long, default_value = "127.0.0.1:51000")]
        api: SocketAddr,
        /// The server certificate (PEM) whose fingerprint to show.
        #[arg(long)]
        server_cert: PathBuf,
        /// Seconds between redraws.
        #[arg(long, default_value_t = 5)]
        interval: u64,
        /// Draw once and exit.
        #[arg(long)]
        once: bool,
        #[arg(long, default_value = "/sys", hide = true)]
        sys_root: PathBuf,
    }

    fn read(path: &str) -> String {
        std::fs::read_to_string(path).unwrap_or_default()
    }

    let args = Args::parse();
    let host = tarn_host::Remote::new(&args.helper_socket);
    loop {
        let version = ["/etc/os-release", "/usr/lib/os-release"]
            .iter()
            .find_map(|p| tarn_host::os::image_version(&read(p)));
        let mut addresses: Vec<Address> = if_addrs::get_if_addrs()
            .unwrap_or_default()
            .into_iter()
            .filter(|i| reachable(&i.ip()))
            .map(|i| Address {
                ip: i.ip(),
                interface: i.name,
            })
            .collect();
        addresses.sort_by_key(|a| (a.ip.is_ipv6(), a.interface.clone(), a.ip));
        let problems = match Store::open(&args.state_dir) {
            Ok(store) => tarnd::health::problems(&args.sys_root, args.api, &store, &host),
            Err(e) => vec![format!("can't open {}: {e}", args.state_dir.display())],
        };
        let status = Status {
            version,
            hostname: read("/proc/sys/kernel/hostname").trim().to_string(),
            uptime_secs: read("/proc/uptime")
                .split('.')
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0),
            addresses,
            api_port: args.api.port(),
            fingerprint: std::fs::read(&args.server_cert)
                .map_err(|e| e.to_string())
                .and_then(|pem| fingerprint(&pem)),
            pools: host
                .pools()
                .map(|p| {
                    p.pools
                        .into_iter()
                        .map(|p| PoolLine {
                            name: p.name,
                            health: p.health,
                            size: p.size,
                            allocated: p.allocated,
                        })
                        .collect()
                })
                .map_err(|e| e.message),
            problems,
        };
        let mut out = std::io::stdout().lock();
        // Clear the screen and hide the cursor, so kernel messages printed
        // since the last redraw don't linger.
        let _ = write!(out, "\x1b[?25l\x1b[H\x1b[2J{}", render(&status));
        let _ = out.flush();
        drop(out);
        if args.once {
            return std::process::ExitCode::SUCCESS;
        }
        std::thread::sleep(Duration::from_secs(args.interval));
    }
}

#[cfg(not(unix))]
fn main() -> std::process::ExitCode {
    eprintln!("tarn-console runs only on the host");
    std::process::ExitCode::FAILURE
}
