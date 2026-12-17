//! What `nookctl toolbox` and the toolbox on the host say to each other.
//!
//! A toolbox is root on the host, and the API that their connection goes
//! through isn't. So the two have a TLS connection of their own inside it, and
//! the toolbox only talks to the client certificate that signed the approval to
//! open it: whatever relays the bytes can drop them, but not type anything.
//!
//! The other way round nothing is proven. The host has no key that its API
//! can't use, so if that is in the wrong hands, it can pretend to be a toolbox.

use std::io;
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{WebPkiSupportedAlgorithms, verify_tls13_signature};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, DistinguishedName, ServerConfig,
    SignatureScheme,
};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_rustls::{TlsAcceptor, TlsConnector, client, server};

/// What the toolbox's certificate is for. Nothing checks it.
const NAME: &str = "toolbox";
/// The most that one frame holds.
pub const MAX: usize = 64 << 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Size {
    pub columns: u16,
    pub rows: u16,
}

/// What to run in the toolbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Start {
    /// A login shell if empty.
    pub command: Vec<String>,
    /// The size of the caller's terminal, if it gets one.
    pub terminal: Option<Size>,
    /// `$TERM`.
    pub term: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// First, and only once.
    Start(Start),
    Input(Vec<u8>),
    /// There is no more input.
    End,
    Resize(Size),
    Output(Vec<u8>),
    Error(Vec<u8>),
    /// Last: what the command exited with.
    Exit(u8),
}

fn invalid(e: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

impl Frame {
    /// Write it as its kind, its length and what it holds.
    pub async fn send(&self, to: &mut (impl AsyncWrite + Unpin)) -> io::Result<()> {
        let (kind, data) = match self {
            Frame::Start(s) => (0, &serde_json::to_vec(s)?),
            Frame::Input(d) => (1, d),
            Frame::End => (2, &Vec::new()),
            Frame::Resize(s) => (3, &serde_json::to_vec(s)?),
            Frame::Output(d) => (4, d),
            Frame::Error(d) => (5, d),
            Frame::Exit(code) => (6, &vec![*code]),
        };
        if data.len() > MAX {
            return Err(invalid("the frame is too long"));
        }
        to.write_u8(kind).await?;
        to.write_u32(data.len() as u32).await?;
        to.write_all(data).await?;
        to.flush().await
    }

    /// The next one, unless the other side is done.
    pub async fn receive(from: &mut (impl AsyncRead + Unpin)) -> io::Result<Option<Self>> {
        let kind = match from.read_u8().await {
            Ok(k) => k,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e),
        };
        let length = from.read_u32().await? as usize;
        if length > MAX {
            return Err(invalid("the frame is too long"));
        }
        let mut data = vec![0; length];
        from.read_exact(&mut data).await?;
        Ok(Some(match (kind, &data[..]) {
            (0, d) => Frame::Start(serde_json::from_slice(d)?),
            (1, _) => Frame::Input(data),
            (2, []) => Frame::End,
            (3, d) => Frame::Resize(serde_json::from_slice(d)?),
            (4, _) => Frame::Output(data),
            (5, _) => Frame::Error(data),
            (6, [code]) => Frame::Exit(*code),
            _ => return Err(invalid(format!("there is no frame of kind {kind}"))),
        }))
    }
}

/// Accepts one client certificate, whoever signed it.
#[derive(Debug)]
struct Only {
    cert: CertificateDer<'static>,
    algorithms: WebPkiSupportedAlgorithms,
}

impl ClientCertVerifier for Only {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        cert: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        if *cert == self.cert {
            Ok(ClientCertVerified::assertion())
        } else {
            Err(CertificateError::ApplicationVerificationFailure.into())
        }
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.3 only".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, signed, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

/// Accepts any server: see the top of this file.
#[derive(Debug)]
struct Any(WebPkiSupportedAlgorithms);

impl ServerCertVerifier for Any {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.3 only".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, signed, &self.0)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_schemes()
    }
}

/// The toolbox's side, for the client with the certificate `client` (DER) only.
pub struct Acceptor(TlsAcceptor);

impl Acceptor {
    pub fn new(client: Vec<u8>) -> io::Result<Self> {
        let provider = nook_api::crypto_provider();
        let only = Only {
            cert: client.into(),
            algorithms: provider.signature_verification_algorithms,
        };
        let own = nook_api::pki::self_signed(NAME).map_err(invalid)?;
        let config = ServerConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(invalid)?
            .with_client_cert_verifier(Arc::new(only))
            .with_single_cert(
                vec![CertificateDer::from_pem_slice(own.cert.as_bytes()).map_err(invalid)?],
                PrivateKeyDer::from_pem_slice(own.key.as_bytes()).map_err(invalid)?,
            )
            .map_err(invalid)?;
        Ok(Self(Arc::new(config).into()))
    }

    pub async fn accept<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        stream: S,
    ) -> io::Result<server::TlsStream<S>> {
        self.0.accept(stream).await
    }
}

/// The admin's side, with their certificate and its key (PEM).
pub async fn connect<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    cert: &[u8],
    key: &[u8],
) -> io::Result<client::TlsStream<S>> {
    let provider = nook_api::crypto_provider();
    let any = Any(provider.signature_verification_algorithms);
    let certs: Result<Vec<_>, _> = CertificateDer::pem_slice_iter(cert).collect();
    let config = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(invalid)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(any))
        .with_client_auth_cert(
            certs.map_err(invalid)?,
            PrivateKeyDer::from_pem_slice(key).map_err(invalid)?,
        )
        .map_err(invalid)?;
    let name = ServerName::try_from(NAME).map_err(invalid)?;
    TlsConnector::from(Arc::new(config))
        .connect(name, stream)
        .await
}

#[cfg(test)]
mod tests {
    use nook_api::pki::{self, Pem, Role};

    use super::*;

    fn der(cert: &Pem) -> Vec<u8> {
        CertificateDer::from_pem_slice(cert.cert.as_bytes())
            .unwrap()
            .to_vec()
    }

    #[tokio::test]
    async fn frames_arrive_as_they_were_sent() {
        let frames = [
            Frame::Start(Start {
                command: vec!["ls".into(), "-l".into()],
                terminal: Some(Size {
                    columns: 80,
                    rows: 24,
                }),
                term: "xterm".into(),
            }),
            Frame::Input(b"one\n".to_vec()),
            Frame::Resize(Size {
                columns: 100,
                rows: 30,
            }),
            Frame::End,
            Frame::Output(vec![0; MAX]),
            Frame::Error(Vec::new()),
            Frame::Exit(3),
        ];
        let mut bytes = Vec::new();
        for f in &frames {
            f.send(&mut bytes).await.unwrap();
        }
        let mut from = &bytes[..];
        for f in frames {
            assert_eq!(Frame::receive(&mut from).await.unwrap(), Some(f));
        }
        assert_eq!(Frame::receive(&mut from).await.unwrap(), None);

        assert!(
            Frame::Input(vec![0; MAX + 1])
                .send(&mut Vec::new())
                .await
                .is_err()
        );
        for bad in [
            &[1, 0xff, 0, 0, 0][..],
            &[9, 0, 0, 0, 0],
            &[6, 0, 0, 0, 0],
            &[1, 0, 0, 0, 5, 1],
        ] {
            assert!(Frame::receive(&mut &bad[..]).await.is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn only_the_admin_who_opened_it_gets_in() {
        let pki = pki::generate(&["nas".into()], "admin", 30, 30).unwrap();
        let other = pki::issue_client(&pki.ca.key, "other", Role::Admin, 30).unwrap();
        let acceptor = Acceptor::new(der(&pki.client)).unwrap();

        // The client only hears that it was refused when it reads.
        let (ours, theirs) = tokio::io::duplex(MAX);
        let (accepted, ()) = tokio::join!(acceptor.accept(theirs), async {
            let mut tls = connect(ours, other.cert.as_bytes(), other.key.as_bytes())
                .await
                .unwrap();
            assert!(Frame::receive(&mut tls).await.is_err());
        });
        assert!(accepted.is_err());

        // Nor does that certificate with another's key.
        let (ours, theirs) = tokio::io::duplex(MAX);
        let (accepted, _) = tokio::join!(
            acceptor.accept(theirs),
            connect(ours, pki.client.cert.as_bytes(), other.key.as_bytes())
        );
        assert!(accepted.is_err());

        let (ours, theirs) = tokio::io::duplex(MAX);
        let (accepted, tls) = tokio::join!(
            acceptor.accept(theirs),
            connect(ours, pki.client.cert.as_bytes(), pki.client.key.as_bytes())
        );
        let (mut host, mut admin) = (accepted.unwrap(), tls.unwrap());
        Frame::Input(b"id\n".to_vec())
            .send(&mut admin)
            .await
            .unwrap();
        assert_eq!(
            Frame::receive(&mut host).await.unwrap(),
            Some(Frame::Input(b"id\n".to_vec()))
        );
    }
}
