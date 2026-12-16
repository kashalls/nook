use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{Context, bail};
use clap::Parser;
use nook_web::{App, Host, Password};

/// Shows a Nook host in the browser. It can't change anything.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// The host's name or address, with a port if it isn't 51000.
    #[arg(long, env = "NOOK_HOST")]
    host: String,
    /// A folder with `ca.crt`, and the `tls.crt` and `tls.key` of a client
    /// certificate with the role `read`.
    #[arg(long, default_value = "/etc/nook-web/host")]
    pki: PathBuf,
    /// A file with the password that the browser asks for. The user name
    /// doesn't matter.
    #[arg(long, default_value = "/etc/nook-web/password")]
    password_file: PathBuf,
    /// Ask for no password, because something in front of it does.
    #[arg(long)]
    no_password: bool,
    #[arg(long, default_value = "0.0.0.0:8080")]
    listen: SocketAddr,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let args = Args::parse();
    let password = if args.no_password {
        None
    } else {
        let file = args.password_file.display();
        let text = std::fs::read_to_string(&args.password_file)
            .with_context(|| format!("read {file}, or use --no-password"))?;
        match Password::new(text.trim()) {
            Some(p) => Some(p),
            None => bail!("the password in {file} needs at least 12 characters"),
        }
    };
    let listener = tokio::net::TcpListener::bind(args.listen)
        .await
        .with_context(|| format!("listen on {}", args.listen))?;
    tracing::info!(address = %args.listen, host = %args.host, "listening");
    let app = App::new(Host::new(args.host, args.pki), password);
    axum::serve(listener, app.router())
        .with_graceful_shutdown(stopped())
        .await?;
    Ok(())
}

#[cfg(unix)]
async fn stopped() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).expect("signals work");
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}

#[cfg(not(unix))]
async fn stopped() {
    let _ = tokio::signal::ctrl_c().await;
}
