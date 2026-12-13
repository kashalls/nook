use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use clap::{Parser, ValueEnum};
use tarn_disks::fake::FakeInventory;
use tarn_disks::{Inventory, SysfsInventory};
use tarn_zfs::fake::FakeZfs;
use tarn_zfs::{CliZfs, Zfs};
use tarnd::Service;
use tarnd::store::Store;
use tokio::net::TcpListener;
use tokio::sync::watch;

#[derive(Clone, Copy, ValueEnum)]
enum Backend {
    /// Real disks from sysfs and ZFS through zpool/zfs.
    Host,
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
    /// Address for plain-HTTP Prometheus metrics.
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
    /// Directory for `zpool import -d`; repeat for several. Default: zpool's own search.
    #[arg(long = "zfs-search-dir")]
    zfs_search_dirs: Vec<PathBuf>,
    #[arg(long, default_value = "/sys", hide = true)]
    sys_root: PathBuf,
    #[arg(long, default_value = "/dev", hide = true)]
    dev_root: PathBuf,
    #[arg(long, value_enum, default_value = "host")]
    backend: Backend,
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|h| h.trim().to_string())
        .ok()
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "tarn".into())
}

fn fake_backends() -> (Arc<dyn Inventory>, Arc<dyn Zfs>) {
    let disks = (0..4u8)
        .map(|i| {
            let c = char::from(b'a' + i);
            let d = FakeInventory::disk(
                &format!("sd{c}"),
                &format!("0x5000c5000000000{c}"),
                &format!("FAKE000{i}"),
                4 << 40,
            );
            (d, Vec::new())
        })
        .collect();
    (
        Arc::new(FakeInventory::new(disks)),
        Arc::new(FakeZfs::new()),
    )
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

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let args = Args::parse();

    let read = |p: &PathBuf| std::fs::read(p).with_context(|| format!("read {}", p.display()));
    let tls = tarn_api::server_tls(
        &read(&args.tls_cert)?,
        &read(&args.tls_key)?,
        &read(&args.client_ca)?,
    );

    let (inv, zfs): (Arc<dyn Inventory>, Arc<dyn Zfs>) = match args.backend {
        Backend::Host => (
            Arc::new(SysfsInventory::new(&args.sys_root, &args.dev_root)),
            Arc::new(CliZfs::system().with_search_dirs(args.zfs_search_dirs.clone())),
        ),
        Backend::Fake => {
            tracing::warn!("using the fake backend: no real disks or pools are touched");
            fake_backends()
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

    let svc = Service {
        inv: inv.clone(),
        zfs: zfs.clone(),
        store,
        hostname: hostname(),
        lock: Arc::default(),
    };
    let metrics_task = tokio::spawn(tarnd::serve_metrics(metrics, inv, zfs, wait(rx.clone())));
    tarnd::serve_api(api, tls, svc, wait(rx)).await?;
    metrics_task.await??;
    Ok(())
}
