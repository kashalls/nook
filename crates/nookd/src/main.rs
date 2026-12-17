use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::{Parser, ValueEnum};
use nook_host::{Host, Local};
use nookd::Service;
use nookd::replicate::Replicator;
use nookd::store::Store;
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, watch};

#[derive(Clone, Copy, ValueEnum)]
enum Backend {
    /// The privileged nook-helper, over its Unix socket.
    Helper,
    /// In-memory disks and pools, for trying the API without touching hardware.
    Fake,
}

/// The Nook host daemon.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Address for the mTLS API.
    #[arg(long, env = "NOOK_LISTEN", default_value = "[::]:51000")]
    listen: SocketAddr,
    /// Address for Prometheus metrics, served over mutual TLS: scrapers need an
    /// admin or metrics client certificate from the same CA as the API.
    #[arg(long, env = "NOOK_METRICS_LISTEN", default_value = "[::]:9273")]
    metrics_listen: SocketAddr,
    /// Server certificate (PEM).
    #[arg(long, env = "NOOK_TLS_CERT")]
    tls_cert: PathBuf,
    /// Server private key (PEM).
    #[arg(long, env = "NOOK_TLS_KEY")]
    tls_key: PathBuf,
    /// CA that client certificates must chain to (PEM).
    #[arg(long, env = "NOOK_CLIENT_CA")]
    client_ca: PathBuf,
    /// Where applied config generations are kept.
    #[arg(long, env = "NOOK_STATE_DIR", default_value = "/var/lib/nook")]
    state_dir: PathBuf,
    /// The nook-helper socket.
    #[arg(
        long,
        env = "NOOK_HELPER_SOCKET",
        default_value = "/run/nook/helper.sock"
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

/// How long calls have to end once nookd is told to stop.
const GRACE: Duration = Duration::from_secs(10);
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
    let tls = nook_api::server_tls(&cert, &key, &ca);
    let metrics_tls = nookd::metrics_tls(&cert, &key, &ca).context("metrics TLS")?;

    let host: Arc<dyn Host> = match args.backend {
        #[cfg(unix)]
        Backend::Helper => Arc::new(nook_host::Remote::new(&args.helper_socket)),
        #[cfg(not(unix))]
        Backend::Helper => anyhow::bail!(
            "the helper backend ({}) needs Unix sockets; use --backend fake",
            args.helper_socket.display()
        ),
        Backend::Fake => {
            tracing::warn!("using the fake backend: no real disks or pools are touched");
            let approvals = nook_api::pki::approval::Verifier::following(&ca, nook_host::hostname)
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
        version = nookd::service::VERSION,
        "nookd listening"
    );

    let (tx, rx) = watch::channel(false);
    tokio::spawn(shutdown_signal(tx));

    let events = Arc::new(nookd::events::Hub::new());
    events.publish(nook_api::events::event(
        nook_api::v1alpha1::Severity::Info,
        "nookd.started",
        "nookd",
        format!("nookd {} started", nookd::service::VERSION),
    ));
    tokio::spawn(nookd::events::watch(
        host.clone(),
        events.clone(),
        EVENT_CHECK,
    ));
    let replicator = Arc::new(Replicator::new(
        host.clone(),
        events.clone(),
        &args.state_dir,
    ));
    if nook_host::os::in_maintenance() {
        events.publish(nook_api::events::event(
            nook_api::v1alpha1::Severity::Warning,
            "os.maintenance",
            "host",
            nook_host::os::IN_MAINTENANCE.into(),
        ));
    } else {
        tokio::spawn(replicator.clone().run(nookd::replicate::EVERY));
    }
    let svc = Service {
        host: host.clone(),
        store,
        hostname: None,
        events,
        log_request: PathBuf::from("/run/nook-logship").join(nookd::logship::REQUEST),
        replicator,
        sends: Arc::new(Semaphore::new(nookd::service::MAX_SENDS)),
        toolbox: nook_config::TOOLBOX_SOCKET.into(),
    };
    let metrics_task = tokio::spawn(nookd::serve_metrics(
        metrics,
        metrics_tls,
        host,
        wait(rx.clone()),
    ));
    tokio::select! {
        r = nookd::serve_api(api, tls, svc, wait(rx.clone())) => r?,
        // Followed logs and snapshots on their way to another host can go on
        // for days.
        () = async { wait(rx).await; tokio::time::sleep(GRACE).await } => {}
    }
    metrics_task.await??;
    Ok(())
}
