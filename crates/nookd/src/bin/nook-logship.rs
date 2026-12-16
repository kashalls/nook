//! Send the journal to the destinations the last applied config named, each
//! from where it last got to.

#[cfg(unix)]
fn main() -> anyhow::Result<()> {
    use std::io::{self, BufReader};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use anyhow::Context;
    use clap::Parser;
    use nook_config::LogDestination;
    use nookd::logship::{connect, cursor_file, own_key, ship};

    #[derive(Parser)]
    #[command(version)]
    struct Args {
        #[arg(long, default_value = "/etc/nook/logging.json")]
        config: PathBuf,
        /// Where each destination's position in the journal is kept.
        #[arg(long, env = "STATE_DIRECTORY", default_value = "/var/lib/nook-logship")]
        state_dir: PathBuf,
        /// Where the request to sign this host's certificate is put.
        #[arg(long, env = "RUNTIME_DIRECTORY", default_value = "/run/nook-logship")]
        run_dir: PathBuf,
        #[arg(long, default_value = "journalctl", hide = true)]
        journalctl: String,
    }

    const MAX_BACKOFF: Duration = Duration::from_secs(60);

    fn save(file: &Path, cursor: &str) {
        let tmp = file.with_extension("new");
        if let Err(e) = std::fs::write(&tmp, cursor).and_then(|()| std::fs::rename(&tmp, file)) {
            tracing::warn!("save {}: {e}", file.display());
        }
    }

    /// Connect, then send from the saved cursor until something fails.
    fn once(d: &LogDestination, key: &str, args: &Args, backoff: &mut Duration) -> io::Result<()> {
        let mut out = connect(d, key)?;
        tracing::info!(endpoint = %d.endpoint, "connected");
        *backoff = Duration::from_secs(1);
        let file = cursor_file(&args.state_dir, &d.endpoint);
        let mut cmd = Command::new(&args.journalctl);
        cmd.args(["--output=json", "--follow", "--no-tail"]);
        match std::fs::read_to_string(&file) {
            Ok(c) if !c.trim().is_empty() => cmd.arg(format!("--after-cursor={}", c.trim())),
            // The first time, everything since this boot.
            _ => cmd.arg("--boot"),
        };
        let mut child = cmd.stdout(Stdio::piped()).spawn()?;
        let journal = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("journalctl has no output"))?;
        let r = ship(BufReader::new(journal), &mut out, d.format, |c| {
            save(&file, c)
        });
        let _ = child.kill();
        let _ = child.wait();
        r.and(Err(io::Error::other("journalctl stopped")))
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .without_time()
        .init();
    let args = Args::parse();
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname").context("read the hostname")?;
    // Also without destinations, so that the certificate can be there first.
    let key = own_key(&args.state_dir, &args.run_dir, host.trim())
        .context("make the key for this host's certificate")?;
    let destinations: Vec<LogDestination> = match std::fs::read_to_string(&args.config) {
        Ok(s) => {
            serde_json::from_str(&s).with_context(|| format!("parse {}", args.config.display()))?
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e).with_context(|| format!("read {}", args.config.display())),
    };
    if destinations.is_empty() {
        tracing::info!("no log destinations configured");
        return Ok(());
    }
    let args = std::sync::Arc::new((args, key));
    let threads: Vec<_> = destinations
        .into_iter()
        .map(|d| {
            let args = args.clone();
            std::thread::spawn(move || {
                let mut backoff = Duration::from_secs(1);
                loop {
                    if let Err(e) = once(&d, &args.1, &args.0, &mut backoff) {
                        tracing::warn!(endpoint = %d.endpoint, "{e}; retrying in {}s", backoff.as_secs());
                    }
                    std::thread::sleep(backoff);
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
            })
        })
        .collect();
    for t in threads {
        let _ = t.join();
    }
    Ok(())
}

#[cfg(not(unix))]
fn main() {
    eprintln!("nook-logship runs only on the Nook host");
    std::process::exit(1);
}
