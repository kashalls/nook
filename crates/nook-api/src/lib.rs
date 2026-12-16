//! The Nook host API: generated gRPC types, mTLS helpers and conversions from
//! the internal disk and pool types.

pub mod v1alpha1 {
    #![allow(clippy::all)]
    tonic::include_proto!("nook.v1alpha1");
}

pub mod events;
mod provision;

pub use nook_pki as pki;

use tonic::transport::{
    Certificate, Channel, ClientTlsConfig, Endpoint, Identity, ServerTlsConfig,
};

pub use v1alpha1::nook_client::NookClient;
pub use v1alpha1::nook_server::{Nook, NookServer};

pub const DEFAULT_PORT: u16 = 51000;

/// Server TLS that requires every client to present a certificate signed by `client_ca_pem`.
pub fn server_tls(cert_pem: &[u8], key_pem: &[u8], client_ca_pem: &[u8]) -> ServerTlsConfig {
    install_crypto_provider();
    ServerTlsConfig::new()
        .identity(Identity::from_pem(cert_pem, key_pem))
        .client_ca_root(Certificate::from_pem(client_ca_pem))
        .client_auth_optional(false)
}

/// TLS for every Nook connection: aws-lc-rs, offering only hybrid
/// post-quantum key exchange, so a session can't be recorded now and
/// decrypted later with a quantum computer.
pub fn crypto_provider() -> rustls::crypto::CryptoProvider {
    use rustls::crypto::aws_lc_rs::{self, kx_group};
    rustls::crypto::CryptoProvider {
        kx_groups: vec![kx_group::X25519MLKEM768, kx_group::SECP256R1MLKEM768],
        ..aws_lc_rs::default_provider()
    }
}

/// Make [`crypto_provider`] the process default, which tonic's TLS uses.
fn install_crypto_provider() {
    // Fails only when a default is already installed: by an earlier call here.
    let _ = crypto_provider().install_default();
}

/// Refuse a call unless the client certificate's role allows `needed`. The TLS
/// layer has already verified the certificate chain.
pub fn authorize<T>(req: &tonic::Request<T>, needed: pki::Role) -> Result<(), tonic::Status> {
    let role = req
        .peer_certs()
        .and_then(|c| c.first().and_then(|c| pki::role_of(c.as_ref())));
    match role {
        Some(r) if r.allows(needed) => Ok(()),
        _ => Err(tonic::Status::permission_denied(match needed {
            pki::Role::Admin => "this call needs an admin client certificate",
            pki::Role::Read => "this call needs a read or admin client certificate",
            pki::Role::Metrics => "this call needs a client certificate with a role",
            pki::Role::Replicate => "this call needs a replicate client certificate",
            pki::Role::Provision => "this call needs a provision client certificate",
        })),
    }
}

/// `host`, `host:port` or a full `https://` URL, with the default port filled in.
pub fn endpoint_url(endpoint: &str) -> String {
    if endpoint.contains("://") {
        return endpoint.to_string();
    }
    let has_port = match endpoint.rsplit_once(':') {
        // A bracketed IPv6 address only has a port after the closing bracket.
        Some((host, port)) => {
            (!host.contains(':') || host.ends_with(']')) && port.parse::<u16>().is_ok()
        }
        None => false,
    };
    if has_port {
        format!("https://{endpoint}")
    } else if endpoint.contains(':') && !endpoint.starts_with('[') {
        format!("https://[{endpoint}]:{DEFAULT_PORT}")
    } else {
        format!("https://{endpoint}:{DEFAULT_PORT}")
    }
}

/// How much a server may send before it hears that some has arrived.
const WINDOW: u32 = 8 << 20;
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error(transparent)]
    Transport(#[from] tonic::transport::Error),
    #[error("no answer within {}s", CONNECT_TIMEOUT.as_secs())]
    Timeout,
}

/// Connect with mutual TLS: the server must chain to `ca_pem`, and we present `cert_pem`.
pub async fn connect(
    endpoint: &str,
    ca_pem: &[u8],
    cert_pem: &[u8],
    key_pem: &[u8],
) -> Result<NookClient<Channel>, ConnectError> {
    install_crypto_provider();
    let tls = ClientTlsConfig::new()
        .ca_certificate(Certificate::from_pem(ca_pem))
        .identity(Identity::from_pem(cert_pem, key_pem));
    let endpoint = Endpoint::from_shared(endpoint_url(endpoint))?
        .tls_config(tls)?
        .connect_timeout(CONNECT_TIMEOUT)
        // A window of 64 KiB, the default, would hold up snapshots.
        .initial_stream_window_size(WINDOW)
        .initial_connection_window_size(WINDOW);
    // connect_timeout covers only the TCP connect. A port forward, such as
    // QEMU's, accepts that at once and then may never answer the handshake.
    let channel = tokio::time::timeout(CONNECT_TIMEOUT, endpoint.connect())
        .await
        .map_err(|_| ConnectError::Timeout)??;
    Ok(NookClient::new(channel))
}

pub fn disk(d: &nook_disks::Disk, member_of: Option<&str>) -> v1alpha1::Disk {
    v1alpha1::Disk {
        name: d.name.clone(),
        path: d.path.display().to_string(),
        by_id: d
            .by_id
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        wwn: d.wwn.clone().unwrap_or_default(),
        serial: d.serial.clone().unwrap_or_default(),
        model: d.model.clone().unwrap_or_default(),
        size_bytes: d.size_bytes,
        rotational: d.rotational,
        removable: d.removable,
        member_of: member_of.unwrap_or_default().to_string(),
        ..Default::default()
    }
}

fn vdev(v: &nook_zfs::Vdev) -> v1alpha1::Vdev {
    v1alpha1::Vdev {
        name: v.name.clone(),
        state: v.state.clone(),
        read_errors: v.read_errors,
        write_errors: v.write_errors,
        checksum_errors: v.checksum_errors,
        note: v.note.clone().unwrap_or_default(),
        children: v.children.iter().map(vdev).collect(),
    }
}

pub fn pool(p: &nook_zfs::Pool) -> v1alpha1::Pool {
    v1alpha1::Pool {
        name: p.name.clone(),
        guid: p.guid,
        health: p.health.clone(),
        size: p.size,
        allocated: p.allocated,
        free: p.free,
        read_only: p.read_only,
        scan: p.status.scan.clone().unwrap_or_default(),
        expand: p.status.expand.clone().unwrap_or_default(),
        errors: p.status.errors.clone().unwrap_or_default(),
        vdevs: p.status.vdevs.iter().map(vdev).collect(),
        groups: p
            .status
            .groups
            .iter()
            .map(|(name, vdevs)| v1alpha1::VdevGroup {
                name: name.clone(),
                vdevs: vdevs.iter().map(vdev).collect(),
            })
            .collect(),
    }
}

pub fn snapshot(s: nook_zfs::Snapshot) -> v1alpha1::Snapshot {
    use v1alpha1::snapshot::MadeBy;
    let made_by = s
        .name
        .split_once("@nook-")
        .and_then(|(_, name)| name.split_once('-'))
        .and_then(|(kind, rest)| match kind {
            // The time has no hyphen, but a workload's name can.
            "update" => Some(MadeBy::Update(rest.rsplit_once('-')?.0.into())),
            "hourly" | "daily" | "weekly" | "monthly" => Some(MadeBy::Policy(kind.into())),
            _ => None,
        });
    v1alpha1::Snapshot {
        name: s.name,
        created: s.created,
        used: s.used,
        referenced: s.referenced,
        made_by,
    }
}

pub fn importable(i: &nook_zfs::Importable) -> v1alpha1::Importable {
    v1alpha1::Importable {
        name: i.name.clone(),
        guid: i.guid,
        state: i.state.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_snapshots_name_tells_what_made_it() {
        use v1alpha1::snapshot::MadeBy;
        let made_by = |name: &str| {
            snapshot(nook_zfs::Snapshot {
                name: name.into(),
                created: 1,
                used: 2,
                referenced: 3,
            })
            .made_by
        };
        for (name, want) in [
            (
                "tank/a@nook-hourly-20261213T050000Z",
                Some(MadeBy::Policy("hourly".into())),
            ),
            (
                "tank/a@nook-update-web-db-20261213T050000Z",
                Some(MadeBy::Update("web-db".into())),
            ),
            ("tank/nook-hourly-1@before-upgrade", None),
            ("tank/a@nook-hourly", None),
            ("tank/a@nook-yearly-1", None),
            ("tank/a@nook-update-web", None),
        ] {
            assert_eq!(made_by(name), want, "{name}");
        }
    }

    #[test]
    fn endpoint_urls() {
        assert_eq!(endpoint_url("nas"), "https://nas:51000");
        assert_eq!(endpoint_url("nas:1234"), "https://nas:1234");
        assert_eq!(endpoint_url("10.0.10.40"), "https://10.0.10.40:51000");
        assert_eq!(endpoint_url("fd00::1"), "https://[fd00::1]:51000");
        assert_eq!(endpoint_url("[fd00::1]:9"), "https://[fd00::1]:9");
        assert_eq!(endpoint_url("https://x:1"), "https://x:1");
    }
}
