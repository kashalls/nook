//! The event stream: recent events kept in memory, new ones sent to followers
//! and logged, so they also reach the journal.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tarn_api::events::{WorkloadWatch, changes, event};
use tarn_api::v1alpha1::{Disk, Event, Pool, Severity, Workload};
use tarn_host::Host;
use tarn_host::snapshots::Report;
use tokio::sync::broadcast;

/// How many recent events a client can ask for.
const KEEP: usize = 1000;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub struct Hub {
    inner: Mutex<Inner>,
    tx: broadcast::Sender<Event>,
}

struct Inner {
    next: u64,
    recent: VecDeque<Event>,
}

impl Default for Hub {
    fn default() -> Self {
        Self {
            inner: Mutex::new(Inner {
                next: 1,
                recent: VecDeque::new(),
            }),
            tx: broadcast::channel(256).0,
        }
    }
}

impl Hub {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number, stamp, keep, log and send `e`.
    pub fn publish(&self, mut e: Event) {
        e.time = now();
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        e.seq = inner.next;
        inner.next += 1;
        let (seq, kind, subject, message) = (e.seq, &e.kind, &e.subject, &e.message);
        match e.severity() {
            Severity::Critical => {
                tracing::error!(target: "tarn::event", seq, kind, subject, "{message}")
            }
            Severity::Warning => {
                tracing::warn!(target: "tarn::event", seq, kind, subject, "{message}")
            }
            _ => tracing::info!(target: "tarn::event", seq, kind, subject, "{message}"),
        }
        inner.recent.push_back(e.clone());
        if inner.recent.len() > KEEP {
            inner.recent.pop_front();
        }
        // Sent under the lock, so followers get events in order and none is
        // both in `since`'s list and sent again.
        let _ = self.tx.send(e);
    }

    /// The kept events after `after`, and a receiver for those that follow.
    pub fn since(&self, after: u64) -> (Vec<Event>, broadcast::Receiver<Event>) {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let after = if after >= inner.next { 0 } else { after };
        let past = inner
            .recent
            .iter()
            .filter(|e| e.seq > after)
            .cloned()
            .collect();
        (past, self.tx.subscribe())
    }
}

/// How often to say again that snapshots are failing.
const SNAPSHOT_REMINDER: u64 = 24 * 60 * 60;
/// How long a dataset's snapshots have to go without failing, in seconds, to
/// count as working again.
const SNAPSHOT_SETTLED: u64 = 10 * 60;

/// One event for each run of the snapshot policies that did something, and one
/// when they start failing, a day later if they still do, and when that is over.
#[derive(Default)]
struct SnapshotWatch {
    /// The last run seen; `None` before the first look.
    run: Option<u64>,
    /// Datasets already said to be failing, and when they last did.
    failing: BTreeMap<String, u64>,
    said: u64,
}

impl SnapshotWatch {
    /// What the policies did since the last look, at the Unix time `now`.
    fn look(&mut self, r: &Report, now: u64) -> Vec<Event> {
        let mut out = Vec::new();
        let mut push = |severity, kind, message| {
            out.push(event(severity, kind, "snapshots", message));
        };
        if self.run.replace(r.at).is_some_and(|last| last != r.at) && r.at != 0 {
            push(
                Severity::Info,
                "snapshot.policy",
                format!(
                    "the snapshot policies took {} and deleted {} snapshot(s)",
                    r.taken, r.destroyed
                ),
            );
        }
        let was_failing = !self.failing.is_empty();
        let mut tell = None;
        if now.saturating_sub(self.said) >= SNAPSHOT_REMINDER {
            tell = r.failing.values().next();
        }
        for (dataset, error) in &r.failing {
            if self.failing.insert(dataset.clone(), now).is_none() {
                tell = Some(error);
            }
        }
        if let Some(error) = tell {
            self.said = now;
            let others = match r.failing.len() - 1 {
                0 => String::new(),
                n => format!(" (and {n} more dataset(s))"),
            };
            push(
                Severity::Warning,
                "snapshot.failing",
                format!("the snapshot policies are failing: {error}{others}"),
            );
        }
        self.failing
            .retain(|_, at| now.saturating_sub(*at) < SNAPSHOT_SETTLED);
        if was_failing && self.failing.is_empty() {
            push(
                Severity::Info,
                "snapshot.recovered",
                "the snapshot policies no longer fail".into(),
            );
        }
        out
    }
}

struct Look {
    pools: Vec<Pool>,
    disks: Vec<Disk>,
    /// `None` if they can't be listed, which `tarn_collector_error` reports.
    workloads: Option<Vec<Workload>>,
    snapshots: Option<Report>,
}

fn look(host: &dyn Host) -> Result<Look, String> {
    let disks = host.disks().map_err(|e| e.message)?;
    let pools = host.pools().map_err(|e| e.message)?;
    Ok(Look {
        pools: pools.pools.iter().map(tarn_api::pool).collect(),
        disks: disks.iter().map(crate::disk).collect(),
        workloads: host
            .workloads()
            .ok()
            .map(|l| l.workloads.iter().map(crate::workload).collect()),
        snapshots: host.snapshot_report().ok(),
    })
}

/// Look at the host's pools, disks, workloads and snapshot policies every
/// `every` and publish what changed.
pub async fn watch(host: Arc<dyn Host>, hub: Arc<Hub>, every: Duration) {
    let mut last: Option<Look> = None;
    let mut workloads = WorkloadWatch::default();
    let mut snapshots = SnapshotWatch::default();
    let mut failing = false;
    let mut tick = tokio::time::interval(every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let h = host.clone();
        let seen = match tokio::task::spawn_blocking(move || look(h.as_ref())).await {
            Ok(r) => r,
            Err(e) => Err(e.to_string()),
        };
        match seen {
            Ok(seen) => {
                if failing {
                    failing = false;
                    hub.publish(tarn_api::events::event(
                        Severity::Info,
                        "tarnd.helper",
                        "tarn-helper",
                        "tarn-helper answers again".into(),
                    ));
                }
                if let Some(old) = &last {
                    for e in changes(&old.pools, &old.disks, &seen.pools, &seen.disks) {
                        hub.publish(e);
                    }
                }
                if let Some(w) = &seen.workloads {
                    for e in workloads.look(w, now()) {
                        hub.publish(e);
                    }
                }
                if let Some(r) = &seen.snapshots {
                    for e in snapshots.look(r, now()) {
                        hub.publish(e);
                    }
                }
                last = Some(seen);
            }
            Err(e) if !failing => {
                failing = true;
                hub.publish(tarn_api::events::event(
                    Severity::Critical,
                    "tarnd.helper",
                    "tarn-helper",
                    format!("can't read pools and disks from tarn-helper: {e}"),
                ));
            }
            Err(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(msg: &str) -> Event {
        event(Severity::Info, "test", "x", msg.into())
    }

    #[test]
    fn events_are_numbered_and_kept_and_followers_get_new_ones() {
        let hub = Hub::new();
        hub.publish(info("a"));
        hub.publish(info("b"));
        let (past, mut rx) = hub.since(1);
        assert_eq!(past.len(), 1);
        assert_eq!((past[0].seq, past[0].message.as_str()), (2, "b"));
        assert!(past[0].time > 0);
        hub.publish(info("c"));
        assert_eq!(rx.try_recv().unwrap().seq, 3);
        let (all, _) = hub.since(99);
        assert_eq!(all.len(), 3, "a restarted tarnd sends everything it has");
    }

    #[test]
    fn a_policy_run_is_one_event() {
        let mut watch = SnapshotWatch::default();
        let mut look = |at, taken, destroyed| {
            let r = Report {
                at,
                taken,
                destroyed,
                ..Report::default()
            };
            let events = watch.look(&r, 1000);
            events.into_iter().map(|e| e.message).collect::<Vec<_>>()
        };
        assert!(look(90, 4, 4).is_empty(), "from before tarnd started");
        assert!(look(90, 4, 4).is_empty());
        assert_eq!(
            look(100, 40, 3),
            ["the snapshot policies took 40 and deleted 3 snapshot(s)"]
        );
        assert!(look(100, 40, 3).is_empty());
        assert!(look(0, 0, 0).is_empty(), "tarn-helper restarted");
        assert_eq!(look(160, 1, 0).len(), 1);
    }

    #[test]
    fn failing_snapshots_are_reported_daily_until_they_settle() {
        const HOUR: u64 = 60 * 60;
        let mut watch = SnapshotWatch::default();
        let mut look = |now: u64, failing: &[&str]| {
            let r = Report {
                failing: failing
                    .iter()
                    .map(|d| (d.to_string(), format!("{d}: out of space")))
                    .collect(),
                ..Report::default()
            };
            let events = watch.look(&r, now);
            assert!(events.len() < 2, "{events:?}");
            events.into_iter().next().map(|e| (e.severity(), e.message))
        };
        let failing = |what: &str| {
            let message = format!("the snapshot policies are failing: {what}");
            Some((Severity::Warning, message))
        };
        let a = failing("a: out of space");
        assert_eq!(look(0, &["a"]), a, "also right after a start");
        assert_eq!(look(60, &["a"]), None);
        let both = failing("b: out of space (and 1 more dataset(s))");
        assert_eq!(look(120, &["a", "b"]), both);
        // Comes and goes, but never stays away for long.
        assert_eq!(look(180, &[]), None);
        assert_eq!(look(240, &["b"]), None);
        for t in (300..120 + 24 * HOUR).step_by(60) {
            assert_eq!(look(t, &["b"]), None, "{t}");
        }
        let day = 120 + 24 * HOUR;
        let b = failing("b: out of space");
        assert_eq!(look(day, &["b"]), b);
        assert_eq!(look(day + 540, &[]), None);
        let over = Some((
            Severity::Info,
            "the snapshot policies no longer fail".to_string(),
        ));
        assert_eq!(look(day + 600, &[]), over);
        assert_eq!(look(day + 660, &[]), None);
        assert_eq!(look(day + 720, &["b"]), b);
    }

    #[test]
    fn only_the_most_recent_are_kept() {
        let hub = Hub::new();
        for i in 0..KEEP + 5 {
            hub.publish(info(&i.to_string()));
        }
        let (past, _) = hub.since(0);
        assert_eq!(past.len(), KEEP);
        assert_eq!(past[0].seq, 6);
    }
}
