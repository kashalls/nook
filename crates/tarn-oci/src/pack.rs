use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;

use crate::{Accounts, Digest, Error, Layer, Limits, Result, flatten, verity};

/// An image file: an EROFS filesystem followed by its dm-verity hash tree.
#[derive(Debug, PartialEq, Eq)]
pub struct Packed {
    /// The kernel checks every block it reads against this.
    pub root_hash: Digest,
    /// Where the verity superblock starts.
    pub hash_offset: u64,
    /// The image's own users and groups.
    pub accounts: Accounts,
}

/// Merge `layers`, lowest first, into a new image file at `out`, with a
/// directory at each of `mounts`: the image is read-only, so none can be made
/// later. The same input always gives the same file with the same `mkfs.erofs`.
/// Nothing is left at `out` on failure.
pub fn pack(layers: &[Layer], mounts: &[&str], limits: &Limits, out: &Path) -> Result<Packed> {
    let err = |e| Error::Io(out.display().to_string(), e);
    let file = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(out)
        .map_err(err)?;
    let result = mkfs(layers, mounts, limits, out).and_then(|accounts| {
        let (root_hash, hash_offset) = verity::append(&file).map_err(err)?;
        file.sync_all().map_err(err)?;
        Ok(Packed {
            root_hash,
            hash_offset,
            accounts,
        })
    });
    if result.is_err() {
        let _ = fs::remove_file(out);
    }
    result
}

fn mkfs(layers: &[Layer], mounts: &[&str], limits: &Limits, out: &Path) -> Result<Accounts> {
    let err = |e| Error::Io("mkfs.erofs".into(), e);
    let mut child = Command::new("mkfs.erofs")
        .args(["--tar=f", "--quiet", "-b4096", "-zlz4"])
        // The build time and UUID would otherwise differ each time.
        .args(["-T0", "--mkfs-time", "-Uclear"])
        .arg(out)
        // It keeps a copy of every file's contents here while it runs.
        .env("TMPDIR", out.parent().unwrap_or(Path::new(".")))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(err)?;
    let mut stderr = child.stderr.take().expect("stderr is piped");
    let messages = thread::spawn(move || {
        let mut text = Vec::new();
        let _ = (&mut stderr).take(4096).read_to_end(&mut text);
        let _ = io::copy(&mut stderr, &mut io::sink());
        text
    });
    let stdin = child.stdin.take().expect("stdin is piped");
    let written = flatten(layers, mounts, limits, stdin);
    let stopped_reading =
        matches!(&written, Err(Error::Io(_, e)) if e.kind() == io::ErrorKind::BrokenPipe);
    if written.is_err() && !stopped_reading {
        let _ = child.kill();
    }
    let status = child.wait().map_err(err)?;
    let messages = messages.join().unwrap_or_default();
    if !status.success() && (written.is_ok() || stopped_reading) {
        return Err(Error::Invalid(format!(
            "mkfs.erofs: {status}: {}",
            String::from_utf8_lossy(&messages).trim()
        )));
    }
    written
}
