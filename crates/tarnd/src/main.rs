use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::{Parser, ValueEnum};
use tarn_host::{Host, Local};
use tarnd::Service;
use tarnd::store::Store;
use tokio::net::TcpListener;
use tokio::sync::watch;

#[derive(Clone, Copy, ValueEnum)]
enum Backend {
    /// The privileged tarn-helper, over its Unix socket.
    Helper,
    /// In-memory disks and pools, for trying the API without touching hardware.
    Fake,
}

/// The Tarn host daemon.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Address for the mTLS API.
    #[arg(long, env = "TARN_LISTEN", default_value = "[::]:51000")]
    listen: SocketAddr,
    /// Address for Prometheus metrics, served over mutual TLS: scrapers need an
    /// admin or metrics client certificate from the same CA as the API.
    #[arg(long, env = "TARN_METRICS_LISTEN", default_value = "[::]:9273")]
    metrics_listen: SocketAddr,
    /// Server certificate (PEM).
    #[arg(long, env = "TARN_TLS_CERT")]
    tls_cert: PathBuf,
    /// Server private key (PEM).
    #[arg(long, env = "TARN_TLS_KEY")]
    tls_key: PathBuf,
    /// CA that client certificates must chain to (PEM).
    #[arg(long, env = "TARN_CLIENT_CA")]
    client_ca: PathBuf,
    /// Where applied config generations are kept.
    #[arg(long, env = "TARN_STATE_DIR", default_value = "/var/lib/tarn")]
    state_dir: PathBuf,
    /// The tarn-helper socket.
    #[arg(
        long,
        env = "TARN_HELPER_SOCKET",
        default_value = "/run/tarn/helper.sock"
    )]
    helper_socket: PathBuf,
    #[arg(long, value_enum, default_value = "helper")]
    backend: Backend,
}

async fn shutdown_signal(tx: watch::Sender<bool>) {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler");
        tokio::select! {
            _ = ctrl_c => {},
            _ = term.recv() => {},
        }
    }
    #[cfg(not(unix))]
    let _ = ctrl_c.await;
    tracing::info!("shutting down");
    let _ = tx.send(true);
}

async fn wait(mut rx: watch::Receiver<bool>) {
    let _ = rx.wait_for(|stop| *stop).await;
}

/// How often to look for changes in pools and disks.
const EVENT_CHECK: Duration = Duration::from_secs(10);

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let args = Args::parse();

    let read = |p: &PathBuf| std::fs::read(p).with_context(|| format!("read {}", p.display()));
    let (cert, key, ca) = (
        read(&args.tls_cert)?,
        read(&args.tls_key)?,
        read(&args.client_ca)?,
    );
    let tls = tarn_api::server_tls(&cert, &key, &ca);
    let metrics_tls = tarnd::metrics_tls(&cert, &key, &ca).context("metrics TLS")?;

    let host: Arc<dyn Host> = match args.backend {
        #[cfg(unix)]
        Backend::Helper => Arc::new(tarn_host::Remote::new(&args.helper_socket)),
        #[cfg(not(unix))]
        Backend::Helper => anyhow::bail!(
            "the helper backend ({}) needs Unix sockets; use --backend fake",
            args.helper_socket.display()
        ),
        Backend::Fake => {
            tracing::warn!("using the fake backend: no real disks or pools are touched");
            let approvals = tarn_api::pki::approval::Verifier::following(&ca, tarn_host::hostname)
                .context("client CA")?;
            Arc::new(Local::fake(approvals))
        }
    };

    let store = Arc::new(
        Store::open(&args.state_dir)
            .with_context(|| format!("open state dir {}", args.state_dir.display()))?,
    );
    if let Some((generation, _)) = store.latest()? {
        tracing::info!(generation, "last applied config found");
    }

    let api = TcpListener::bind(args.listen)
        .await
        .with_context(|| format!("bind {}", args.listen))?;
    let metrics = TcpListener::bind(args.metrics_listen)
        .await
        .with_context(|| format!("bind {}", args.metrics_listen))?;
    tracing::info!(
        api = %api.local_addr()?,
        metrics = %metrics.local_addr()?,
        version = tarnd::service::VERSION,
        "tarnd listening"
    );

    let (tx, rx) = watch::channel(false);
    tokio::spawn(shutdown_signal(tx));

    let events = Arc::new(tarnd::events::Hub::new());
    events.publish(tarn_api::events::event(
        tarn_api::v1alpha1::Severity::Info,
        "tarnd.started",
        "tarnd",
        format!("tarnd {} started", tarnd::service::VERSION),
    ));
    tokio::spawn(tarnd::events::watch(
        host.clone(),
        events.clone(),
        EVENT_CHECK,
    ));
    let svc = Service {
        host: host.clone(),
        store,
        hostname: None,
        events,
    };
    let metrics_task = tokio::spawn(tarnd::serve_metrics(
        metrics,
        metrics_tls,
        host,
        wait(rx.clone()),
    ));
    tarnd::serve_api(api, tls, svc, wait(rx)).await?;
    metrics_task.await??;
    Ok(())
}
