//! The toolbox: a container with a shell and full access to the host, for what
//! nothing else in Nook can do.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::{GithubWorkflow, Reference, SignedBy, WantedImage};

/// Its name to the units that get workloads' images. No workload can have it.
pub const TOOLBOX: &str = "nook.toolbox";
/// Nook's own image of it, with a tag for each version.
pub const TOOLBOX_IMAGE: &str = "ghcr.io/kashalls/nook-toolbox";
/// The [`ToolboxSession`] approved last, for root only.
pub const TOOLBOX_SESSION: &str = "/run/nook/toolbox.json";
/// Where it listens for the admin who opened it.
pub const TOOLBOX_SOCKET: &str = "/run/nook-toolbox/socket";
/// The longest one may stay open.
pub const TOOLBOX_MAX: Duration = Duration::from_secs(12 * 60 * 60);

/// Who may use a toolbox, and for how long.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ToolboxSession {
    /// The client certificate that approved it: DER, in hex.
    pub client: String,
    pub seconds: u64,
}

/// The image `image` for a toolbox. Nook's own has to be signed by the workflow
/// that publishes it. An admin vouches for any other with its digest, which is
/// in what they sign.
pub fn toolbox_image(image: &str) -> Result<WantedImage, String> {
    let name: Reference = image.parse().map_err(|e| format!("{e}"))?;
    let digest = name
        .digest
        .clone()
        .ok_or_else(|| format!("{image} has no digest"))?;
    let own = format!("{}/{}", name.registry, name.repository) == TOOLBOX_IMAGE;
    Ok(WantedImage {
        image: image.into(),
        digest,
        signed_by: own.then(|| {
            SignedBy::Github(GithubWorkflow {
                github: "kashalls/nook".into(),
                workflow: Some("toolbox.yaml".into()),
            })
        }),
        mounts: ["/dev", "/host", "/proc", "/sys", "/tmp"]
            .map(String::from)
            .into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_nooks_own_image_has_to_be_signed() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let own = toolbox_image(&format!("{TOOLBOX_IMAGE}:1.0.0@{digest}")).unwrap();
        assert_eq!(
            own.signed_by.unwrap().to_string(),
            "toolbox.yaml of kashalls/nook on GitHub"
        );
        for other in [
            "ghcr.io/kashalls/nook-toolbox2",
            "quay.io/kashalls/nook-toolbox",
        ] {
            let other = toolbox_image(&format!("{other}@{digest}")).unwrap();
            assert_eq!(other.signed_by, None);
        }
        assert!(toolbox_image(&format!("{TOOLBOX_IMAGE}:1.0.0")).is_err());
        assert!(!crate::valid_label(TOOLBOX));
    }
}
