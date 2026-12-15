//! Getting an image and packing it, as two users that can do nothing else.

use std::fs;
use std::path::Path;

use anyhow::{Context, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tarn_oci::{Client, Config, Digest, Https, Layer, Limits, Reference, User};

use crate::linux::Paths;

/// The CAs that registries' certificates are checked against.
const CA_CERTIFICATES: &str = "/etc/ssl/certs/ca-certificates.crt";
pub const ARCHITECTURE: &str = if cfg!(target_arch = "aarch64") {
    "arm64"
} else {
    "amd64"
};

/// The image to run, and where it needs folders to mount datasets on: it is
/// read-only, so they have to be packed with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Wanted {
    pub image: String,
    pub digest: Digest,
    pub mounts: Vec<String>,
}

/// What `pack` made, beside the image itself.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Packed {
    pub wanted: Wanted,
    pub root_hash: Digest,
    pub hash_offset: u64,
    pub user: User,
    pub config: Config,
}

pub fn read<T: DeserializeOwned>(path: &Path) -> anyhow::Result<T> {
    let text = fs::read(path).with_context(|| path.display().to_string())?;
    serde_json::from_slice(&text).with_context(|| path.display().to_string())
}

/// The packed image at `dir`, if it is the one wanted.
pub fn packed(dir: &Path, wanted: &Wanted) -> Option<Packed> {
    read::<Packed>(&dir.join("image.json"))
        .ok()
        .filter(|p| p.wanted == *wanted && dir.join("image.erofs").exists())
}

pub fn fetch(paths: &Paths) -> anyhow::Result<()> {
    let wanted: Wanted = read(&paths.wanted)?;
    if packed(&paths.packed, &wanted).is_some() {
        return Ok(());
    }
    let name: Reference = wanted.image.parse()?;
    println!("downloading {name} ({})", wanted.digest);
    let ca = fs::read(CA_CERTIFICATES).context(CA_CERTIFICATES)?;
    let http = Https::new(&ca)?;
    Client::new(&http, name, ARCHITECTURE).fetch(&wanted.digest, &paths.fetched)?;
    Ok(())
}

pub fn pack(paths: &Paths) -> anyhow::Result<()> {
    let wanted: Wanted = read(&paths.wanted)?;
    if packed(&paths.packed, &wanted).is_some() {
        return Ok(());
    }
    let name = wanted.image.parse()?;
    let image = tarn_oci::stored(&name, ARCHITECTURE, &wanted.digest, &paths.fetched)?;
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
    let made = tarn_oci::pack(&layers, &mounts, &Limits::default(), &new)?;
    let user = made.accounts.user(&image.config.user)?;
    if user.uid > u32::from(u16::MAX) || user.gid > u32::from(u16::MAX) {
        bail!("the image runs as {}:{}, above 65535", user.uid, user.gid);
    }
    let json = serde_json::to_vec(&Packed {
        root_hash: made.root_hash,
        hash_offset: made.hash_offset,
        user,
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
