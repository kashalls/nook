use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use ureq::tls::{Certificate, RootCerts, TlsConfig, TlsProvider};

use crate::{Error, Result};

pub struct Response {
    pub status: u16,
    pub content_type: String,
    pub www_authenticate: String,
    pub body: Box<dyn Read>,
}

/// GET requests, so that tests can stand in for a registry.
pub trait Http {
    fn get(&self, url: &str, accept: &str, token: Option<&str>) -> Result<Response>;
}

/// HTTPS only, redirects included, checked against the given CAs.
pub struct Https(ureq::Agent);

impl Https {
    pub fn new(ca_pem: &[u8]) -> Result<Self> {
        let mut certs = Vec::new();
        for item in ureq::tls::parse_pem(ca_pem) {
            if let Ok(ureq::tls::PemItem::Certificate(c)) = item {
                certs.push(c);
            }
        }
        if certs.is_empty() {
            return Err(Error::Invalid("no CA certificates to trust".into()));
        }
        let certs: Vec<Certificate<'static>> = certs;
        let tls = TlsConfig::builder()
            .provider(TlsProvider::Rustls)
            .root_certs(RootCerts::new_with_certs(&certs))
            .unversioned_rustls_crypto_provider(Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .build();
        Ok(Self(
            ureq::Agent::config_builder()
                .tls_config(tls)
                .https_only(true)
                .http_status_as_error(false)
                .proxy(None)
                .timeout_resolve(Some(Duration::from_secs(30)))
                .timeout_connect(Some(Duration::from_secs(30)))
                .timeout_recv_response(Some(Duration::from_secs(60)))
                .timeout_per_read(Some(Duration::from_secs(60)))
                .build()
                .into(),
        ))
    }
}

impl Http for Https {
    fn get(&self, url: &str, accept: &str, token: Option<&str>) -> Result<Response> {
        let mut req = self.0.get(url).header("Accept", accept);
        if let Some(t) = token {
            req = req.header("Authorization", format!("Bearer {t}"));
        }
        let res = req
            .call()
            .map_err(|e| Error::Http(url.to_string(), e.to_string()))?;
        let header = |name: &str| {
            res.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string()
        };
        Ok(Response {
            status: res.status().as_u16(),
            content_type: header("content-type"),
            www_authenticate: header("www-authenticate"),
            // The caller limits what it reads to the size it expects.
            body: Box::new(res.into_body().into_with_config().limit(u64::MAX).reader()),
        })
    }
}
