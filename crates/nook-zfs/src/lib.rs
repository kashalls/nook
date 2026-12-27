//! ZFS access behind a trait: a CLI-driven implementation for real hosts and an
//! in-memory fake for tests.

mod cli;
pub mod fake;
mod parse;
pub mod stream;

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub use cli::{CHANGE_TIMEOUT, CliZfs, Output, QUERY_TIMEOUT, Runner, SystemRunner};
pub use parse::{parse_importable, parse_scan, parse_status};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{cmd} failed (exit {code:?}): {stderr}")]
    Command {
        cmd: String,
        code: Option<i32>,
        stderr: String,
    },
    #[error("unexpected output from {cmd}: {detail}")]
    Parse { cmd: String, detail: String },
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    NotFound(String),
    #[error("{cmd} did not finish within {}s and was killed{}", after.as_secs(), if *changing { "; it may still have taken effect, so plan again to see the current state" } else { "" })]
    Timeout {
        cmd: String,
        after: std::time::Duration,
        changing: bool,
    },
}

pub type Result<T> = std::result::Result<T, Error>;

/// A node in a pool's vdev tree, as `zpool status` shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vdev {
    pub name: String,
    pub state: String,
    pub read_errors: u64,
    pub write_errors: u64,
    pub checksum_errors: u64,
    /// Free text after the counters, such as `was /dev/sdd1` or `currently in use`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<Vdev>,
}

impl Vdev {
    pub fn leaves(&self) -> Vec<&Vdev> {
        if self.children.is_empty() {
            vec![self]
        } else {
            self.children.iter().flat_map(Vdev::leaves).collect()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolStatus {
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan: Option<String>,
    /// The latest widening of a raidz vdev by a disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expand: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub errors: Option<String>,
    /// The pool's data vdevs: the children of the pool's root line.
    pub vdevs: Vec<Vdev>,
    /// Auxiliary groups by header: `spares`, `logs`, `cache`, `special`, `dedup`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub groups: BTreeMap<String, Vec<Vdev>>,
}

impl PoolStatus {
    /// Every leaf device path: data, auxiliary and spare devices.
    pub fn device_paths(&self) -> Vec<&str> {
        self.vdevs
            .iter()
            .chain(self.groups.values().flatten())
            .flat_map(Vdev::leaves)
            .map(|v| v.name.as_str())
            .collect()
    }

    /// Whether a disk is being rebuilt or replaced, or waits to be.
    pub fn resilvering(&self) -> bool {
        fn rebuilding(v: &Vdev) -> bool {
            v.name.starts_with("replacing-")
                || v.note.as_deref().is_some_and(|n| n.contains("resilver"))
                || v.children.iter().any(rebuilding)
        }
        self.scan
            .as_deref()
            .is_some_and(|s| s.starts_with("resilver") && s.contains("in progress"))
            || self.vdevs.iter().any(rebuilding)
    }

    /// Whether a raidz vdev is still spreading its data onto a disk it got.
    pub fn expanding(&self) -> bool {
        self.expand
            .as_deref()
            .is_some_and(|s| s.contains("in progress"))
    }

    pub fn spares(&self) -> &[Vdev] {
        self.groups.get("spares").map(Vec::as_slice).unwrap_or(&[])
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pool {
    pub name: String,
    pub guid: u64,
    pub health: String,
    pub size: u64,
    pub allocated: u64,
    pub free: u64,
    pub read_only: bool,
    pub status: PoolStatus,
}

/// A pool found on disks but not imported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Importable {
    pub name: String,
    pub guid: u64,
    pub state: String,
    /// What `zpool import` says about it, if it isn't simply fine.
    #[serde(default)]
    pub status: Option<String>,
    /// Names from the pool's config listing, as `zpool import` prints them: vdev
    /// names, devices relative to `/dev` or `/dev/disk/by-id`, or absolute paths.
    #[serde(default)]
    pub devices: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatePool {
    pub name: String,
    /// `mirror`, `raidz2`, ...; `None` for a stripe.
    pub vdev_type: Option<String>,
    pub devices: Vec<PathBuf>,
    pub spares: Vec<PathBuf>,
    pub properties: BTreeMap<String, String>,
    /// Root dataset properties, passed with `-O`.
    #[serde(default)]
    pub root_properties: BTreeMap<String, String>,
}

/// A pool's latest scrub or resilver. ZFS keeps only the latest, so a
/// resilver replaces the record of the scrub before it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scan {
    /// `SCRUB`, `RESILVER` or `ERRORSCRUB`.
    pub function: String,
    /// `SCANNING`, `FINISHED` or `CANCELED`.
    pub state: String,
    /// Unix seconds.
    pub start_time: u64,
    /// Unix seconds; 0 while scanning.
    pub end_time: u64,
    pub to_examine: u64,
    pub issued: u64,
    pub errors: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PropValue {
    pub value: String,
    pub source: String,
}

/// A snapshot, `dataset@name`, and when it was taken in seconds since the epoch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub name: String,
    pub created: u64,
    /// Bytes that only this snapshot holds, so what destroying it would free.
    pub used: u64,
    /// Bytes of data it gives access to, shared or not.
    pub referenced: u64,
}

/// A snapshot or a bookmark: something to send, or to send the changes since.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Point {
    /// `dataset@name`, or `dataset#name` for a bookmark.
    pub name: String,
    /// The same for a snapshot, its bookmarks and its copies.
    pub guid: u64,
    /// The order in which a pool's snapshots were taken. A bookmark has that of
    /// its snapshot.
    pub txg: u64,
    pub created: u64,
}

impl Point {
    /// The name after `dataset@`, if it is a snapshot.
    pub fn snapshot(&self) -> Option<&str> {
        self.name.split_once('@').map(|(_, n)| n)
    }

    /// The name after `dataset#`, if it is a bookmark.
    pub fn bookmark(&self) -> Option<&str> {
        self.name.split_once('#').map(|(_, n)| n)
    }
}

/// What a token from an interrupted receive asks `zfs send` for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    /// `dataset@name` where it was sent.
    pub snapshot: String,
    pub guid: u64,
    /// The GUID of the snapshot it builds on, or 0.
    pub from_guid: u64,
}

pub trait Zfs: Send + Sync {
    fn pools(&self) -> Result<Vec<Pool>>;
    fn importable(&self) -> Result<Vec<Importable>>;
    /// Import by GUID, never by name, never forced, and without mounting datasets.
    fn import(&self, guid: u64, read_only: bool) -> Result<()>;
    /// Like [`Zfs::import`], for a pool that another system used last and didn't
    /// export. ZFS can't tell whether that system still uses it.
    fn take_over(&self, guid: u64, read_only: bool) -> Result<()>;
    /// Mount a pool's filesystems that mount under `/<pool>`. Ones that mount
    /// elsewhere, where they could cover host paths, or are locked stay
    /// unmounted. One that fails doesn't stop the others.
    fn mount(&self, pool: &str) -> Result<()>;
    /// Filesystems that [`Zfs::mount`] leaves out though they are meant to be
    /// mounted, and why.
    fn unmounted(&self, pool: &str) -> Result<Vec<(String, String)>>;
    /// Load the key of an encrypted dataset, as a passphrase, in hex or raw,
    /// whichever it was made with. Until then it can't be mounted.
    fn load_key(&self, dataset: &str, key: &[u8]) -> Result<()>;
    fn create_pool(&self, req: &CreatePool) -> Result<()>;
    fn add_spare(&self, pool: &str, device: &std::path::Path) -> Result<()>;
    /// Add a data vdev of `vdev_type`, or a single disk if `None`. Never
    /// forced, so ZFS refuses one that doesn't match the pool's others.
    fn add_vdev(&self, pool: &str, vdev_type: Option<&str>, devices: &[PathBuf]) -> Result<()>;
    /// Add `device` to the mirror or raidz vdev `status` calls `vdev`.
    fn attach(&self, pool: &str, vdev: &str, device: &std::path::Path) -> Result<()>;
    /// Start replacing the device `status` calls `old` with `device`. The old
    /// one leaves the pool once the resilver is done.
    fn replace(&self, pool: &str, old: &str, device: &std::path::Path) -> Result<()>;
    /// Filesystems and volumes in a pool, the root dataset included.
    fn datasets(&self, pool: &str) -> Result<Vec<String>>;
    /// Values of the requested properties; unset user properties are left out.
    fn properties(&self, dataset: &str, keys: &[String]) -> Result<BTreeMap<String, PropValue>>;
    /// [`Zfs::properties`] of several datasets at once, by dataset.
    fn properties_of(
        &self,
        datasets: &[String],
        keys: &[String],
    ) -> Result<BTreeMap<String, BTreeMap<String, PropValue>>> {
        datasets
            .iter()
            .map(|d| Ok((d.clone(), self.properties(d, keys)?)))
            .collect()
    }
    /// Create a dataset and any missing parents; `props` apply to the dataset itself.
    fn create_dataset(&self, name: &str, props: &BTreeMap<String, String>) -> Result<()>;
    /// Create a volume of `size` bytes and any missing parents. All of that is
    /// set aside on the pool, unless it is `sparse`.
    fn create_volume(
        &self,
        name: &str,
        size: u64,
        sparse: bool,
        props: &BTreeMap<String, String>,
    ) -> Result<()>;
    fn set_property(&self, dataset: &str, key: &str, value: &str) -> Result<()>;
    /// Destroy a dataset or volume for good, if it has no snapshots and nothing
    /// is below it.
    fn destroy(&self, name: &str) -> Result<()>;
    fn scrub(&self, pool: &str) -> Result<()>;
    /// The pool's latest scrub or resilver; `None` if it has never had one.
    fn scan(&self, pool: &str) -> Result<Option<Scan>>;
    /// The pool features enabled or active on an imported pool: what any
    /// OpenZFS that imports it must support.
    fn features(&self, pool: &str) -> Result<Vec<String>>;
    /// The dataset's own snapshots, not its children's, oldest first.
    fn snapshots(&self, dataset: &str) -> Result<Vec<Snapshot>>;
    /// Every imported pool's snapshots, by dataset and then oldest first.
    fn all_snapshots(&self) -> Result<Vec<Snapshot>>;
    /// Take the snapshot `dataset@name`.
    fn snapshot(&self, name: &str) -> Result<()>;
    /// Destroy the one snapshot `dataset@name`; anything else is refused.
    fn destroy_snapshot(&self, name: &str) -> Result<()>;
    /// Put a dataset back to the snapshot `dataset@name`, losing what was
    /// written since. Fails if the dataset has a later snapshot.
    fn rollback(&self, name: &str) -> Result<()>;
    /// The dataset's own snapshots and bookmarks, oldest first.
    fn points(&self, dataset: &str) -> Result<Vec<Point>>;
    /// Make the bookmark `dataset#name` of the snapshot `dataset@name`.
    fn bookmark(&self, snapshot: &str, bookmark: &str) -> Result<()>;
    /// Destroy the one bookmark `dataset#name`; anything else is refused.
    fn destroy_bookmark(&self, name: &str) -> Result<()>;
    /// Write the snapshot `dataset@name` to `out` as its blocks are on disk, so
    /// encrypted ones stay so: all of it, or what changed since `base`.
    fn send(&self, snapshot: &str, base: Option<&str>, out: &mut dyn Write) -> Result<()>;
    /// What [`Zfs::resume_send`] would send. Fails on a token that asks for
    /// anything but one snapshot.
    fn read_token(&self, token: &str) -> Result<Token>;
    /// Go on with a send where the receive that gave `token` was interrupted.
    /// ZFS looks for the token's snapshot in the whole pool if it has to, so
    /// check it with [`Zfs::read_token`] first.
    fn resume_send(&self, token: &str, out: &mut dyn Write) -> Result<()>;
    /// Receive a stream as the snapshot `dataset@name`, read-only and unmounted.
    /// It only ever adds: a dataset that was changed, or whose latest snapshot
    /// isn't what the stream builds on, is left alone. If the stream breaks off,
    /// `receive_resume_token` is set on the dataset. `volume` is whether it has
    /// one in it, which then gets no device.
    fn receive(&self, snapshot: &str, volume: bool, input: &mut dyn Read) -> Result<()>;
    /// Drop what an interrupted receive left.
    fn abandon_receive(&self, dataset: &str) -> Result<()>;
}

/// Why [`Zfs::unmounted`] says an encrypted dataset is left out.
pub const LOCKED: &str = "its key isn't loaded";

/// `token` if it can be one, and so isn't an option to `zfs`.
fn one_token(token: &str) -> Result<&str> {
    let ok = token.starts_with(|c: char| c.is_ascii_hexdigit())
        && token.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    ok.then_some(token)
        .ok_or_else(|| invalid("not a token to resume with".into()))
}

/// `name` if it names exactly one dataset or volume below a pool.
fn one_dataset(name: &str) -> Result<&str> {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"/_.:-".contains(&b);
    if name.contains('/') && name.bytes().all(plain) && !name.starts_with('-') {
        Ok(name)
    } else {
        Err(invalid(format!("{name:?} is not a dataset to destroy")))
    }
}

/// `name` if it names exactly one bookmark.
fn one_bookmark(name: &str) -> Result<&str> {
    match name.split_once('#') {
        Some((ds, mark))
            if !ds.is_empty()
                && !ds.contains('@')
                && !mark.is_empty()
                && !mark.contains(['@', '%', ',', '/', '#'])
                && !name.contains(char::is_whitespace) =>
        {
            Ok(name)
        }
        _ => Err(invalid(format!("{name:?} is not a single bookmark"))),
    }
}

fn invalid(m: String) -> Error {
    Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, m))
}

/// `name` if it names exactly one snapshot. `zfs destroy` would also take a
/// dataset, a range (`a@x%y`) or a list (`a@x,y`).
fn one_snapshot(name: &str) -> Result<&str> {
    match name.split_once('@') {
        Some((ds, snap))
            if !ds.is_empty()
                && !snap.is_empty()
                && !snap.contains(['@', '%', ',', '/'])
                && !snap.contains(char::is_whitespace) =>
        {
            Ok(name)
        }
        _ => Err(invalid(format!("{name:?} is not a single snapshot"))),
    }
}
