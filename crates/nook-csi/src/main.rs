#[cfg(target_os = "linux")]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    use std::path::PathBuf;

    use anyhow::Context;
    use clap::{Parser, Subcommand};
    use nook_csi::controller::{Controller, Host};
    use nook_csi::csi::controller_server::ControllerServer;
    use nook_csi::csi::identity_server::IdentityServer;
    use nook_csi::csi::node_server::NodeServer;
    use nook_csi::identity::Plugin;
    use nook_csi::node::Node;
    use tokio::net::UnixListener;
    use tokio::signal::unix::{SignalKind, signal};
    use tokio_stream::wrappers::UnixListenerStream;
    use tonic::transport::Server;

    /// Volumes for Kubernetes on a Nook host.
    #[derive(Parser)]
    #[command(version)]
    struct Args {
        /// The socket that Kubernetes connects to.
        #[arg(long, env = "CSI_SOCKET", default_value = "/csi/csi.sock")]
        socket: PathBuf,
        #[command(subcommand)]
        part: Part,
    }

    #[derive(Subcommand)]
    enum Part {
        /// Make and destroy volumes. Runs once per cluster.
        Controller {
            /// The host's name or address, with a port if it isn't 51000.
            #[arg(long, env = "NOOK_HOST")]
            host: String,
            /// A folder with `ca.crt`, `tls.crt` and `tls.key`.
            #[arg(long, default_value = "/etc/nook-csi/host")]
            pki: PathBuf,
        },
        /// Mount volumes for the pods of one machine. Runs on each.
        Node {
            /// The host's name or address, as this machine reaches it.
            #[arg(long, env = "NOOK_HOST")]
            host: String,
            /// The name of this machine in Kubernetes.
            #[arg(long, env = "NODE_NAME")]
            name: String,
            /// A folder with a file for each machine, with its NVMe key.
            #[arg(long, default_value = "/etc/nook-csi/nvme")]
            keys: PathBuf,
        },
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let args = Args::parse();
    // One that a killed instance left can't be bound again.
    if args.socket.exists() {
        std::fs::remove_file(&args.socket)?;
    }
    let listener = UnixListener::bind(&args.socket)
        .with_context(|| format!("listen on {}", args.socket.display()))?;
    let mut term = signal(SignalKind::terminate())?;
    let stop = async move {
        term.recv().await;
    };

    let server = Server::builder().add_service(IdentityServer::new(Plugin));
    let server = match args.part {
        Part::Controller { host, pki } => {
            server.add_service(ControllerServer::new(Controller::new(Host::new(host, pki))))
        }
        Part::Node { host, name, keys } => {
            server.add_service(NodeServer::new(Node::new(&host, &name, keys)))
        }
    };
    tracing::info!(socket = %args.socket.display(), "listening");
    server
        .serve_with_incoming_shutdown(UnixListenerStream::new(listener), stop)
        .await?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("nook-csi only runs on Linux");
    std::process::exit(1);
}
