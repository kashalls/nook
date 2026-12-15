//! The event stream: recent events kept in memory, new ones sent to followers
//! and logged, so they also reach the journal.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tarn_api::events::{WorkloadWatch, changes};
use tarn_api::v1alpha1::{Disk, Event, Pool, Severity, Workload};
use tarn_host::Host;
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

struct Look {
    pools: Vec<Pool>,
    disks: Vec<Disk>,
    /// `None` if they can't be listed, which `tarn_collector_error` reports.
    workloads: Option<Vec<Workload>>,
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
    })
}

/// Look at the host's pools, disks and workloads every `every` and publish
/// what changed.
pub async fn watch(host: Arc<dyn Host>, hub: Arc<Hub>, every: Duration) {
    let mut last: Option<Look> = None;
    let mut workloads = WorkloadWatch::default();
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
    use tarn_api::events::event;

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
