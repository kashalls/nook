//! Fetches the snapshots that the config asks for from other Nook hosts.
//! nookd only connects and moves the bytes: what to fetch, where it goes and
//! whether it may are nook-helper's to say.

use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use nook_api::events::event;
use nook_api::pki;
use nook_api::v1alpha1::send_snapshot_request::{self as wire, Whole};
use nook_api::v1alpha1::{Event, OffersRequest, SendSnapshotRequest, Severity, SnapshotData};
use nook_api::{NookClient, connect};
use nook_config::Pull;
use nook_host::replicate::next;
use nook_host::{Copy, Host, HostError, Next, Offer, Part};
use nook_zfs::Point;
use tokio::sync::mpsc;
use tonic::transport::Channel;

use crate::events::Hub;

/// How often to look for new snapshots on the other hosts.
pub const EVERY: Duration = Duration::from_secs(5 * 60);
/// How often to look for changes in the config.
const CONFIG_CHECK: Duration = Duration::from_secs(10);
/// How long a stream may stand still before it is broken off, to be resumed.
const STALL: Duration = Duration::from_secs(5 * 60);
/// How many pieces of a stream wait in memory for the slower side.
pub const QUEUE: usize = 8;

/// The file with the key this host fetches with, in the state directory.
const KEY: &str = "replicate-key.pem";

/// A copy, by its pull's name and its dataset on the other host.
type Id = (String, String);

/// How fetching a copy is going.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Progress {
    /// Why the last try failed, if it did.
    pub error: Option<String>,
    /// The snapshot being fetched, and how many bytes of it have come so far.
    pub fetching: Option<(String, u64)>,
}

/// What the other host offers and what there is here. Listing them reads every
/// dataset, so one listing serves until something is fetched or abandoned.
struct Listing {
    offers: Vec<nook_api::v1alpha1::Offer>,
    copies: Vec<Copy>,
}

pub struct Replicator {
    host: Arc<dyn Host>,
    events: Arc<Hub>,
    state_dir: PathBuf,
    progress: Mutex<BTreeMap<Id, Progress>>,
}

impl Replicator {
    pub fn new(host: Arc<dyn Host>, events: Arc<Hub>, state_dir: impl Into<PathBuf>) -> Self {
        Self {
            host,
            events,
            state_dir: state_dir.into(),
            progress: Mutex::default(),
        }
    }

    fn progress(&self) -> MutexGuard<'_, BTreeMap<Id, Progress>> {
        self.progress.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn set(&self, id: &Id, f: impl FnOnce(&mut Progress)) {
        f(self.progress().entry(id.clone()).or_default());
    }

    pub fn progress_of(&self, copy: &Copy) -> Progress {
        let id = (copy.pull.clone(), copy.dataset.clone());
        self.progress().get(&id).cloned().unwrap_or_default()
    }

    /// The request to sign a certificate for `host`, and the key it is for,
    /// which is made on first use.
    pub fn request(&self, host: &str) -> io::Result<(String, String)> {
        let file = self.state_dir.join(KEY);
        let old = match std::fs::read_to_string(&file) {
            Ok(pem) => Some(pem),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let (request, key) = pki::client_request(host, old.as_deref()).map_err(io::Error::other)?;
        if old.is_none() {
            let tmp = self.state_dir.join(format!("{KEY}.new"));
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            let mut f = options.open(&tmp)?;
            f.write_all(key.as_bytes())?;
            f.sync_all()?;
            std::fs::rename(&tmp, &file)?;
        }
        Ok((request, key))
    }

    async fn blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce(&dyn Host) -> Result<T, HostError> + Send + 'static,
    ) -> Result<T, String> {
        let host = self.host.clone();
        match tokio::task::spawn_blocking(move || f(host.as_ref())).await {
            Ok(r) => r.map_err(|e| e.message),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Follow the config: one task for each pull, so that a first copy that
    /// takes days holds up no other.
    pub async fn run(self: Arc<Self>, every: Duration) {
        let mut running: Vec<(Pull, Task)> = Vec::new();
        loop {
            match self.blocking(|h| h.pulls()).await {
                Ok(pulls) => {
                    running.retain(|(p, _)| pulls.contains(p));
                    self.progress()
                        .retain(|(name, _), _| pulls.iter().any(|p| p.name == *name));
                    for pull in pulls {
                        if !running.iter().any(|(p, _)| *p == pull) {
                            let task = self.clone().follow(pull.clone(), every);
                            running.push((pull, Task(tokio::spawn(task))));
                        }
                    }
                }
                Err(e) => tracing::warn!("replication: read the config: {e}"),
            }
            tokio::time::sleep(CONFIG_CHECK.min(every)).await;
        }
    }

    async fn follow(self: Arc<Self>, pull: Pull, every: Duration) {
        let mut watch = Watch::default();
        loop {
            let result = self.fetch(&pull).await;
            if let Some(e) = watch.look(&pull.name, result, every) {
                self.events.publish(e);
            }
            tokio::time::sleep(every).await;
        }
    }

    /// Fetch what is new of each of the pull's datasets, and return the first
    /// error.
    async fn fetch(&self, pull: &Pull) -> Result<(), String> {
        let ids: Vec<Id> = pull
            .datasets
            .iter()
            .map(|d| (pull.name.clone(), d.clone()))
            .collect();
        let mut client = match self.connect(pull).await {
            Ok(c) => c,
            Err(e) => {
                for id in &ids {
                    self.set(id, |p| p.error = Some(e.clone()));
                }
                return Err(e);
            }
        };
        let mut first = Ok(());
        let mut listed = None;
        for id in &ids {
            let result = self.fetch_one(&mut client, pull, id, &mut listed).await;
            let error = result.err().map(|e| format!("{}: {e}", id.1));
            self.set(id, |p| {
                p.fetching = None;
                p.error = error.clone();
            });
            if let (Some(e), Ok(())) = (error, &first) {
                first = Err(e);
            }
        }
        first
    }

    async fn connect(&self, pull: &Pull) -> Result<NookClient<Channel>, String> {
        let (_, key) = self
            .request(&nook_host::hostname())
            .map_err(|e| format!("read this host's key: {e}"))?;
        connect(
            &pull.from,
            pull.ca.as_bytes(),
            pull.cert.as_bytes(),
            key.as_bytes(),
        )
        .await
        .map_err(|e| {
            let mut why = e.to_string();
            let mut source = std::error::Error::source(&e);
            while let Some(e) = source {
                why = format!("{why}: {e}");
                source = e.source();
            }
            format!("connect to {}: {why}", pull.from)
        })
    }

    async fn list(&self, client: &mut NookClient<Channel>) -> Result<Listing, String> {
        let offers = client.offers(OffersRequest {}).await;
        let offers = offers.map_err(|e| e.message().to_string())?.into_inner();
        Ok(Listing {
            offers: offers.offers,
            copies: self.blocking(|h| h.copies()).await?,
        })
    }

    async fn fetch_one(
        &self,
        client: &mut NookClient<Channel>,
        pull: &Pull,
        id: &Id,
        listed: &mut Option<Listing>,
    ) -> Result<(), String> {
        let dataset = &id.1;
        loop {
            let listing = match listed {
                Some(l) => l,
                None => listed.insert(self.list(client).await?),
            };
            let offer = (listing.offers.iter())
                .find(|o| o.dataset == *dataset)
                .map(|o| offer(o.clone()))
                .ok_or_else(|| format!("{} doesn't allow this host to fetch it", pull.from))?;
            let copy = (listing.copies.iter())
                .find(|c| c.pull == id.0 && c.dataset == *dataset)
                .cloned()
                .ok_or("the config no longer asks for it")?;
            match next(&offer, &copy, &pull.keep)? {
                Next::Nothing => return Ok(()),
                Next::Abandon => {
                    *listed = None;
                    let (p, d) = id.clone();
                    self.blocking(move |h| h.abandon_copy(&p, &d)).await?;
                }
                Next::Fetch { snapshot, part } => {
                    // Whether or not it works, things aren't as listed after.
                    *listed = None;
                    let bytes = self.transfer(client, id, &snapshot, part).await?;
                    self.events.publish(event(
                        Severity::Info,
                        "replication.copied",
                        &pull.name,
                        format!(
                            "copied {dataset}@{snapshot} to {} ({bytes} bytes)",
                            copy.copy
                        ),
                    ));
                }
            }
        }
    }

    /// Fetch `part` and receive it as `snapshot`; returns how many bytes it was.
    async fn transfer(
        &self,
        client: &mut NookClient<Channel>,
        id: &Id,
        snapshot: &str,
        part: Part,
    ) -> Result<u64, String> {
        let request = SendSnapshotRequest {
            dataset: id.1.clone(),
            part: Some(match part {
                Part::Snapshot { name, since } => wire::Part::Snapshot(Whole { name, since }),
                Part::Resume { token } => wire::Part::ResumeToken(token),
            }),
        };
        self.set(id, |p| p.fetching = Some((snapshot.into(), 0)));
        let mut stream = client
            .send_snapshot(request)
            .await
            .map_err(|e| e.message().to_string())?
            .into_inner();

        let (tx, rx) = mpsc::channel::<Vec<u8>>(QUEUE);
        let host = self.host.clone();
        let ((pull, dataset), name) = (id.clone(), snapshot.to_string());
        let receiver = tokio::task::spawn_blocking(move || {
            let mut input = Pieces {
                rx,
                piece: VecDeque::new(),
            };
            host.receive_snapshot(&pull, &dataset, &name, &mut input)
        });
        let mut bytes = 0;
        let sent = loop {
            match tokio::time::timeout(STALL, stream.message()).await {
                Err(_) => break Err(format!("nothing came for {}s", STALL.as_secs())),
                Ok(Err(e)) => break Err(e.message().to_string()),
                Ok(Ok(None)) => break Ok(()),
                Ok(Ok(Some(SnapshotData { data }))) => {
                    bytes += data.len() as u64;
                    self.set(id, |p| p.fetching = Some((snapshot.into(), bytes)));
                    if tx.send(data).await.is_err() {
                        // The receiver gave up, and says why.
                        break Ok(());
                    }
                }
            }
        };
        // The end of its input, wherever that is: what came is kept.
        drop(tx);
        match receiver.await.map_err(|e| e.to_string())? {
            Ok(()) => Ok(bytes),
            Err(e) => Err(sent.err().unwrap_or(e.message)),
        }
    }
}

/// Stops when dropped. What it was receiving can then be resumed.
struct Task(tokio::task::JoinHandle<()>);

impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A stream from the pieces it arrives in.
struct Pieces {
    rx: mpsc::Receiver<Vec<u8>>,
    piece: VecDeque<u8>,
}

impl Read for Pieces {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.piece.is_empty() {
            match self.rx.blocking_recv() {
                Some(p) => self.piece = p.into(),
                None => return Ok(0),
            }
        }
        self.piece.read(buf)
    }
}

fn offer(o: nook_api::v1alpha1::Offer) -> Offer {
    Offer {
        points: o
            .points
            .into_iter()
            .map(|p| Point {
                name: p.name,
                guid: p.guid,
                txg: p.txg,
                created: p.created,
            })
            .collect(),
        error: (!o.error.is_empty()).then_some(o.error),
        dataset: o.dataset,
    }
}

/// How many tries have to fail before it is worth an event: a host that
/// restarts or a network that blinks is neither.
const TRIES: u32 = 3;
const REMINDER: Duration = Duration::from_secs(24 * 60 * 60);

/// One event when a pull starts failing, a day later if it still does, and when
/// that is over.
#[derive(Default)]
struct Watch {
    failed: u32,
}

impl Watch {
    fn look(&mut self, pull: &str, result: Result<(), String>, every: Duration) -> Option<Event> {
        let Err(e) = result else {
            return (std::mem::take(&mut self.failed) >= TRIES).then(|| {
                event(
                    Severity::Info,
                    "replication.recovered",
                    pull,
                    format!("{pull} fetches its snapshots again"),
                )
            });
        };
        self.failed += 1;
        tracing::warn!("replication: {pull}: {e}");
        let reminder = (REMINDER.as_secs() / every.as_secs().max(1)).max(1);
        let since = self.failed.checked_sub(TRIES)?;
        (u64::from(since) % reminder == 0).then(|| {
            event(
                Severity::Warning,
                "replication.failing",
                pull,
                format!("{pull} can't fetch its snapshots: {e}"),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn says_once_a_day_that_a_pull_fails() {
        let mut w = Watch::default();
        let hour = Duration::from_secs(60 * 60);
        let kinds = |w: &mut Watch, n: usize, ok: bool| -> Vec<(usize, String)> {
            (0..n)
                .filter_map(|i| {
                    let result = if ok { Ok(()) } else { Err("no route".into()) };
                    Some((i, w.look("home", result, hour)?.kind))
                })
                .collect()
        };
        assert!(kinds(&mut w, 2, false).is_empty());
        assert!(kinds(&mut w, 1, true).is_empty());
        let failing = |i| (i, "replication.failing".to_string());
        assert_eq!(kinds(&mut w, 40, false), [failing(2), failing(26)]);
        assert_eq!(
            kinds(&mut w, 3, true),
            [(0, "replication.recovered".to_string())]
        );
    }
}
