//! The Tarn host daemon: serves the mTLS API and metrics.

pub mod metrics;
pub mod service;
pub mod store;

use std::sync::Arc;

use tarn_disks::Inventory;
use tarn_zfs::Zfs;
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::{Server, ServerTlsConfig};

pub use service::Service;

/// Serve the API on `listener` until `shutdown` resolves.
pub async fn serve_api(
    listener: TcpListener,
    tls: ServerTlsConfig,
    svc: Service,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<(), tonic::transport::Error> {
    Server::builder()
        .tls_config(tls)?
        .add_service(tarn_api::TarnServer::new(svc))
        .serve_with_incoming_shutdown(TcpListenerStream::new(listener), shutdown)
        .await
}

/// Serve Prometheus metrics over plain HTTP at `/metrics`.
pub async fn serve_metrics(
    listener: TcpListener,
    inv: Arc<dyn Inventory>,
    zfs: Arc<dyn Zfs>,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let app = axum::Router::new().route(
        "/metrics",
        axum::routing::get(move || {
            let (inv, zfs) = (inv.clone(), zfs.clone());
            async move {
                let body = tokio::task::spawn_blocking(move || {
                    metrics::render(inv.as_ref(), zfs.as_ref(), service::VERSION)
                })
                .await
                .unwrap_or_else(|e| format!("# collection panicked: {e}\n"));
                (
                    [("content-type", "text/plain; version=0.0.4; charset=utf-8")],
                    body,
                )
            }
        }),
    );
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
}
