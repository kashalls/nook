//! Show the host's dashboard on its console, redrawn every few seconds: load,
//! network, health, pools, and how to reach the host with nookctl.

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    use std::net::SocketAddr;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime};

    use clap::Parser;
    use nook_api::v1alpha1::VersionResponse;
    use nook_dash::{Console, Dashboard, Snapshot, draw_console};
    use nook_host::Host;
    use nook_host::os::{IN_MAINTENANCE, in_maintenance};
    use nookd::console::fingerprint;
    use nookd::store::Store;
    use ratatui::backend::CrosstermBackend;
    use ratatui::crossterm::cursor::Hide;
    use ratatui::crossterm::execute;
    use ratatui::crossterm::terminal::{Clear, ClearType};
    use ratatui::layout::Rect;
    use ratatui::{Terminal, TerminalOptions, Viewport};

    #[derive(Parser)]
    #[command(version)]
    struct Args {
        #[arg(long, default_value = "/var/lib/nook")]
        state_dir: PathBuf,
        #[arg(long, default_value = "/run/nook/helper.sock")]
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

    let args = Args::parse();
    let host = nook_host::Remote::new(&args.helper_socket);
    let maintenance = in_maintenance();
    let mut dash = Dashboard::new();
    loop {
        let mut system = nookd::system::gather(Path::new("/"));
        system.problems = match Store::open(&args.state_dir) {
            Ok(store) => {
                nookd::health::problems(&args.sys_root, args.api, &store, &host, maintenance)
            }
            Err(e) => vec![format!("can't open {}: {e}", args.state_dir.display())],
        };
        if maintenance {
            system.problems.push(IN_MAINTENANCE.into());
        }
        // health::problems reports it when the pools can't be listed.
        let (pools, importable) = host.pools().map_or_else(
            |_| (Vec::new(), Vec::new()),
            |p| {
                (
                    p.pools.iter().map(nook_api::pool).collect(),
                    p.importable.iter().map(nook_api::importable).collect(),
                )
            },
        );
        let snap = Snapshot {
            host: VersionResponse {
                version: nookd::service::VERSION.into(),
                commit: nookd::service::COMMIT.into(),
                hostname: nook_host::hostname(),
                image_version: ["/etc/os-release", "/usr/lib/os-release"]
                    .iter()
                    .find_map(|p| nook_host::os::image_version(&std::fs::read_to_string(p).ok()?))
                    .unwrap_or_default(),
                maintenance,
            },
            system: Some(system),
            pools,
            importable,
            disks: host
                .disks()
                .map(|d| d.iter().map(nookd::disk).collect())
                .unwrap_or_default(),
            empty_bays: Vec::new(),
            workloads: host
                .workloads()
                .map(|l| l.workloads.iter().map(nookd::workload).collect())
                .unwrap_or_default(),
        };
        dash.update(Ok(snap), SystemTime::now());
        let console = Console {
            api_port: args.api.port(),
            fingerprint: std::fs::read(&args.server_cert)
                .map_err(|e| e.to_string())
                .and_then(|pem| fingerprint(&pem)),
        };
        // Clear the screen and draw it whole on a fresh terminal, so kernel
        // messages printed since the last redraw don't linger. Terminal::clear
        // can't be used: it asks the terminal where the cursor is, and the
        // console has no input to read the answer from.
        let drawn = execute!(std::io::stdout(), Clear(ClearType::All), Hide)
            .and_then(|()| {
                // A console that can't report its size is drawn at the VGA text size.
                let viewport = match ratatui::crossterm::terminal::size() {
                    Ok((w, h)) if w > 0 && h > 0 => Viewport::Fullscreen,
                    _ => Viewport::Fixed(Rect::new(0, 0, 80, 25)),
                };
                let backend = CrosstermBackend::new(std::io::stdout());
                Terminal::with_options(backend, TerminalOptions { viewport })
            })
            .and_then(|mut t| t.draw(|f| draw_console(f, &dash, &console)).map(drop));
        if let Err(e) = drawn {
            eprintln!("nook-console: {e}");
            return std::process::ExitCode::FAILURE;
        }
        if args.once {
            return std::process::ExitCode::SUCCESS;
        }
        std::thread::sleep(Duration::from_secs(args.interval));
    }
}

#[cfg(not(unix))]
fn main() -> std::process::ExitCode {
    eprintln!("nook-console runs only on the host");
    std::process::ExitCode::FAILURE
}
