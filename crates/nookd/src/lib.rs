//! The Nook host daemon: serves the mTLS API and metrics.

pub mod console;
pub mod events;
pub mod health;
#[cfg(unix)]
mod images;
pub mod logship;
pub mod replicate;
pub mod service;
pub mod store;
pub mod system;
#[cfg(unix)]
mod toolbox;

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use hyper_util::rt::{TokioExecutor, TokioIo};
use nook_api::pki::Role;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};

use nook_api::v1alpha1::DiskUse;
use nook_disks::Usage;
use nook_host::{BayInfo, DiskInfo, ErrorKind, Host, HostError, WorkloadInfo};
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::{Server, ServerTlsConfig};

pub use service::Service;

/// How often to ask a client with a call in progress whether it's still there: a
/// toolbox must not stay open for one that isn't.
const KEEPALIVE: Duration = Duration::from_secs(30);

/// Serve the API on `listener` until `shutdown` resolves.
pub async fn serve_api(
    listener: TcpListener,
    tls: ServerTlsConfig,
    svc: Service,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<(), tonic::transport::Error> {
    Server::builder()
        .tls_config(tls)?
        .http2_keepalive_interval(Some(KEEPALIVE))
        .add_service(nook_api::NookServer::new(svc))
        .serve_with_incoming_shutdown(TcpListenerStream::new(listener), shutdown)
        .await
}

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// TLS for the metrics endpoint: the host's server certificate, and client
/// certificates that must chain to `client_ca_pem`.
pub fn metrics_tls(
    cert_pem: &[u8],
    key_pem: &[u8],
    client_ca_pem: &[u8],
) -> anyhow::Result<Arc<rustls::ServerConfig>> {
    let provider = Arc::new(nook_api::crypto_provider());
    let mut roots = rustls::RootCertStore::empty();
    for ca in CertificateDer::pem_slice_iter(client_ca_pem) {
        roots.add(ca?)?;
    }
    let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
        Arc::new(roots),
        provider.clone(),
    )
    .build()?;
    let certs = CertificateDer::pem_slice_iter(cert_pem).collect::<Result<Vec<_>, _>>()?;
    let key = PrivateKeyDer::from_pem_slice(key_pem)?;
    let mut cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_client_cert_verifier(verifier)
        .with_single_cert(certs, key)?;
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

fn metrics_router(host: Arc<dyn Host>) -> axum::Router {
    axum::Router::new().route(
        "/metrics",
        axum::routing::get(move || {
            let host = host.clone();
            async move {
                let result = tokio::task::spawn_blocking(move || host.metrics())
                    .await
                    .unwrap_or_else(|e| Err(HostError::new(ErrorKind::Internal, e)));
                match result {
                    Ok(body) => (
                        StatusCode::OK,
                        [("content-type", "text/plain; version=0.0.4; charset=utf-8")],
                        body,
                    ),
                    Err(e) => (
                        StatusCode::SERVICE_UNAVAILABLE,
                        [("content-type", "text/plain; charset=utf-8")],
                        format!("{e}\n"),
                    ),
                }
            }
        }),
    )
}

/// Serve Prometheus metrics at `/metrics` over mutual TLS until `shutdown`
/// resolves. Any client role may scrape.
pub async fn serve_metrics(
    listener: TcpListener,
    tls: Arc<rustls::ServerConfig>,
    host: Arc<dyn Host>,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let app = metrics_router(host);
    let acceptor = tokio_rustls::TlsAcceptor::from(tls);
    tokio::pin!(shutdown);
    loop {
        let (tcp, peer) = tokio::select! {
            r = listener.accept() => match r {
                Ok(conn) => conn,
                Err(e) => {
                    tracing::warn!(error = %e, "metrics: accept failed");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
            () = &mut shutdown => return Ok(()),
        };
        let (acceptor, app) = (acceptor.clone(), app.clone());
        tokio::spawn(async move {
            let tls = match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(tcp)).await {
                Ok(Ok(tls)) => tls,
                Ok(Err(e)) => {
                    tracing::debug!(%peer, error = %e, "metrics: TLS handshake failed");
                    return;
                }
                Err(_) => {
                    tracing::debug!(%peer, "metrics: TLS handshake timed out");
                    return;
                }
            };
            let role = tls
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|c| c.first())
                .and_then(|c| nook_api::pki::role_of(c.as_ref()));
            if !role.is_some_and(|r| r.allows(Role::Metrics)) {
                tracing::warn!(%peer, "metrics: refused a client certificate with no role");
                return;
            }
            let svc = hyper_util::service::TowerToHyperService::new(app);
            if let Err(e) = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
                .serve_connection(TokioIo::new(tls), svc)
                .await
            {
                tracing::debug!(%peer, error = %e, "metrics: connection ended");
            }
        });
    }
}

pub fn bay(b: &BayInfo) -> nook_api::v1alpha1::Bay {
    nook_api::v1alpha1::Bay {
        enclosure: b.enclosure.clone(),
        slot: b.slot.clone(),
    }
}

/// The API's view of a disk.
pub fn workload(w: &WorkloadInfo) -> nook_api::v1alpha1::Workload {
    nook_api::v1alpha1::Workload {
        name: w.name.clone(),
        image: w.image.clone(),
        digest: w.digest.clone(),
        state: w.status.state.name().into(),
        since: w.status.since.unwrap_or_default(),
        restarts: w.status.restarts,
    }
}

pub fn disk(d: &DiskInfo) -> nook_api::v1alpha1::Disk {
    nook_api::v1alpha1::Disk {
        smart: d.smart.as_ref().map(|h| nook_api::v1alpha1::SmartHealth {
            passed: h.passed,
            temperature_celsius: h.temperature_celsius,
            power_on_hours: h.power_on_hours,
            reallocated_sectors: h.reallocated_sectors,
            unreadable_sectors: h.unreadable_sectors,
            nvme: h.nvme.is_some(),
            nvme_critical_warning: h.nvme.map_or(0, |n| n.0),
            nvme_media_errors: h.nvme.map_or(0, |n| n.1),
        }),
        bay: d.bay.as_ref().map(bay),
        r#use: match (&d.member_of, d.usage) {
            (Some(_), _) => DiskUse::Pool,
            (None, Usage::Host) => DiskUse::Host,
            (None, Usage::Partitioned) => DiskUse::Partitioned,
            (None, Usage::Unused) => DiskUse::Unused,
        }
        .into(),
        member_devices: d.member_devices.clone(),
        ..nook_api::disk(&d.disk, d.member_of.as_deref())
    }
}
