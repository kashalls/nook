//! Getting an image and packing it, as two users that can do nothing else.

use std::fs;
use std::path::Path;

use anyhow::{Context, bail};
use nook_config::WantedImage;
use nook_oci::{
    Client, Config, Digest, Https, Layer, Limits, Reference, Signature, User, check_signed,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::linux::Paths;

/// The CAs that registries' certificates are checked against.
const CA_CERTIFICATES: &str = "/etc/ssl/certs/ca-certificates.crt";
pub const ARCHITECTURE: &str = if cfg!(target_arch = "aarch64") {
    "arm64"
} else {
    "amd64"
};

/// Where `fetch` leaves the image's signatures for `pack`.
const SIGNATURES: &str = "signatures.json";

/// What `pack` made, beside the image itself.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Packed {
    pub wanted: WantedImage,
    pub root_hash: Digest,
    pub hash_offset: u64,
    pub user: User,
    /// The image's `/etc/passwd` and `/etc/group`.
    pub passwd: String,
    pub group: String,
    pub config: Config,
}

pub fn read<T: DeserializeOwned>(path: &Path) -> anyhow::Result<T> {
    let text = fs::read(path).with_context(|| path.display().to_string())?;
    serde_json::from_slice(&text).with_context(|| path.display().to_string())
}

/// The packed image at `dir`, if it is the one wanted.
pub fn packed(dir: &Path, wanted: &WantedImage) -> Option<Packed> {
    read::<Packed>(&dir.join("image.json"))
        .ok()
        .filter(|p| p.wanted == *wanted && dir.join("image.erofs").exists())
}

pub fn fetch(paths: &Paths) -> anyhow::Result<()> {
    let wanted: WantedImage = read(&paths.wanted)?;
    if packed(&paths.packed, &wanted).is_some() {
        return Ok(());
    }
    let name: Reference = wanted.image.parse()?;
    println!("downloading {name} ({})", wanted.digest);
    let ca = fs::read(CA_CERTIFICATES).context(CA_CERTIFICATES)?;
    let http = Https::new(&ca)?;
    let client = Client::new(&http, name, ARCHITECTURE);
    let signatures = match &wanted.signed_by {
        Some(signer) => {
            let found = client.signatures(&wanted.digest)?;
            // Not worth downloading otherwise. The check that counts is `pack`'s.
            check_signed(&found, &wanted.digest, signer)?;
            found
        }
        None => Vec::new(),
    };
    client.fetch(&wanted.digest, &paths.fetched)?;
    fs::write(
        paths.fetched.join(SIGNATURES),
        serde_json::to_vec(&signatures)?,
    )?;
    Ok(())
}

pub fn pack(paths: &Paths) -> anyhow::Result<()> {
    let wanted: WantedImage = read(&paths.wanted)?;
    if packed(&paths.packed, &wanted).is_some() {
        return Ok(());
    }
    let name = wanted.image.parse()?;
    if let Some(signer) = &wanted.signed_by {
        let found: Vec<Signature> = read(&paths.fetched.join(SIGNATURES))?;
        check_signed(&found, &wanted.digest, signer)?;
    }
    let image = nook_oci::stored(&name, ARCHITECTURE, &wanted.digest, &paths.fetched)?;
    let layers: Vec<_> = image
        .layers
        .into_iter()
        .map(|(blob, diff_id)| Layer {
            path: paths.fetched.join(blob.digest.hex()),
            diff_id,
        })
        .collect();
    let mounts: Vec<&str> = wanted.mounts.iter().map(String::as_str).collect();
    let new = paths.packed.join("image.erofs.new");
    if new.exists() {
        fs::remove_file(&new)?;
    }
    println!("packing {name}");
    let made = nook_oci::pack(&layers, &mounts, &Limits::default(), &new)?;
    let user = made.accounts.user(&image.config.user)?;
    if user.uid > u32::from(u16::MAX) || user.gid > u32::from(u16::MAX) {
        bail!("the image runs as {}:{}, above 65535", user.uid, user.gid);
    }
    let json = serde_json::to_vec(&Packed {
        root_hash: made.root_hash,
        hash_offset: made.hash_offset,
        user,
        passwd: String::from_utf8_lossy(&made.accounts.passwd).into_owned(),
        group: String::from_utf8_lossy(&made.accounts.group).into_owned(),
        config: image.config,
        wanted,
    })?;
    // Without its description the old image isn't used, so a crash here only
    // means packing again.
    let description = paths.packed.join("image.json");
    if description.exists() {
        fs::remove_file(&description)?;
    }
    fs::rename(&new, paths.packed.join("image.erofs"))?;
    let part = paths.packed.join("image.json.new");
    fs::write(&part, json)?;
    fs::File::open(&part)?.sync_all()?;
    fs::rename(&part, &description)?;
    Ok(())
}
