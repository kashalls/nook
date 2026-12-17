//! The kernel's targets have their settings as a tree of folders, files and
//! links.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Context;

/// What is in a file of JSON, or nothing if there is none.
pub fn read<T: Default + serde::de::DeserializeOwned>(path: &Path) -> anyhow::Result<T> {
    let name = || path.display().to_string();
    match fs::read_to_string(path) {
        Ok(s) => serde_json::from_str(&s).with_context(name),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e).with_context(name),
    }
}

pub fn names(dir: &Path) -> anyhow::Result<BTreeSet<String>> {
    match fs::read_dir(dir) {
        Ok(entries) => entries
            .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
            .collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(e) => Err(e).with_context(|| dir.display().to_string()),
    }
}

pub fn get(path: &Path) -> String {
    let value = fs::read_to_string(path).unwrap_or_default();
    value.trim().to_string()
}

/// The kernel makes the folders that its files are in, which a test has to.
pub fn set(path: &Path, value: &str) -> anyhow::Result<()> {
    if let (true, Some(dir)) = (cfg!(test), path.parent()) {
        fs::create_dir_all(dir)?;
    }
    fs::write(path, value).with_context(|| format!("set {}", path.display()))
}

pub fn link(dir: &Path, name: &str, to: &Path) -> anyhow::Result<()> {
    fs::create_dir_all(dir)?;
    symlink(to, dir.join(name)).with_context(|| format!("link {name} in {}", dir.display()))
}

pub fn unlink(path: &Path) -> anyhow::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// The kernel removes a folder's files with it, which a test's doesn't.
pub fn rmdir(path: &Path) -> anyhow::Result<()> {
    let done = if cfg!(test) {
        fs::remove_dir_all(path)
    } else {
        fs::remove_dir(path)
    };
    done.with_context(|| format!("remove {}", path.display()))
}

/// Keep a target's settings to root: its secrets are in files that are
/// everyone's to read.
pub fn private(root: &Path) -> anyhow::Result<()> {
    fs::set_permissions(root, fs::Permissions::from_mode(0o700))
        .with_context(|| root.display().to_string())
}

/// Wait until every one of `devices` is there, for at most `limit`. The volumes
/// of locked datasets don't get one until they are unlocked.
pub fn wait(devices: &[PathBuf], limit: Duration) {
    let end = Instant::now() + limit;
    while Instant::now() < end && devices.iter().any(|d| !d.exists()) {
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[cfg(test)]
mod tests {
    use nook_config::NvmeKeys;

    use super::*;

    #[test]
    fn files_that_do_not_exist_mean_nothing_is_shared() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.json");
        assert!(read::<NvmeKeys>(&path).unwrap().is_empty());
        fs::write(&path, "{").unwrap();
        assert!(read::<NvmeKeys>(&path).is_err());
    }
}
