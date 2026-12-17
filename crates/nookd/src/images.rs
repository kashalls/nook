//! Finding out which image a tag stands for. nookd does it, because the helper
//! that plans has no network. Nothing is trusted to get it right: the digest is
//! in the plan, so it is what the admin sees and signs.

use std::fs;

use nook_config::{Config, TOOLBOX_IMAGE};
use nook_oci::{Client, Https, Reference};

const CA_CERTIFICATES: &str = "/etc/ssl/certs/ca-certificates.crt";
const ARCHITECTURE: &str = if cfg!(target_arch = "aarch64") {
    "arm64"
} else {
    "amd64"
};

fn digest(image: &Reference) -> Result<Reference, String> {
    let ca = fs::read(CA_CERTIFICATES).map_err(|e| format!("{CA_CERTIFICATES}: {e}"))?;
    let http = Https::new(&ca).map_err(|e| e.to_string())?;
    let digest = Client::new(&http, image.clone(), ARCHITECTURE)
        .resolve()
        .map_err(|e| e.to_string())?;
    Ok(Reference {
        digest: Some(digest),
        ..image.clone()
    })
}

/// The image to open a toolbox from: `image`, or Nook's own for this version.
pub fn toolbox(image: &str) -> Result<String, String> {
    let image = match image {
        "" => format!("{TOOLBOX_IMAGE}:{}", crate::service::VERSION),
        i => i.into(),
    };
    let name: Reference = image.parse().map_err(|e| format!("{e}"))?;
    if name.digest.is_some() {
        return Ok(image);
    }
    digest(&name)
        .map(|i| i.to_string())
        .map_err(|e| format!("{image}: {e}"))
}

/// Give every workload's image its digest. Returns why, for each that can't be
/// looked up; the plan says what that means for the workload.
pub fn pin(cfg: &mut Config) -> Vec<String> {
    let mut problems = Vec::new();
    for w in &mut cfg.workloads {
        match w.image.parse::<Reference>() {
            Ok(image) if image.digest.is_none() => match digest(&image) {
                Ok(pinned) => w.image = pinned.to_string(),
                Err(e) => problems.push(format!("workload {}: {e}", w.name)),
            },
            _ => {}
        }
    }
    problems
}
