//! Automatic snapshots: each kind is taken once a period, in UTC, and the
//! oldest are destroyed past the number to keep. Only snapshots named
//! `nook-<kind>-<time>` are ever destroyed here.

use std::collections::{BTreeMap, BTreeSet};

use nook_config::Keep;
use nook_plan::time::{DAY, civil, stamp};
use nook_zfs::Zfs;
use serde::{Deserialize, Serialize};

/// What a run did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub taken: Vec<String>,
    pub destroyed: Vec<String>,
    /// The first error of each dataset that had one.
    pub failed: BTreeMap<String, String>,
}

impl Outcome {
    pub(crate) fn fail(&mut self, dataset: &str, e: impl std::fmt::Display) {
        let error = e.to_string();
        tracing::warn!("snapshots: {dataset}: {error}");
        // zfs can follow its error with its whole usage.
        let first = error.lines().next().unwrap_or_default();
        self.failed
            .entry(dataset.into())
            .or_insert_with(|| first.into());
    }
}

/// What a run's failures are kept under if it couldn't get to any dataset.
pub(crate) const ALL: &str = "*";

/// What the policies did lately, for events and metrics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    /// The latest run that took or destroyed any, in Unix seconds.
    pub at: u64,
    pub taken: usize,
    pub destroyed: usize,
    /// What the latest run of all couldn't do: an error for each dataset.
    pub failing: BTreeMap<String, String>,
}

impl Report {
    pub(crate) fn record(&mut self, run: Outcome, now: u64) {
        if !(run.taken.is_empty() && run.destroyed.is_empty()) {
            self.at = now;
            self.taken = run.taken.len();
            self.destroyed = run.destroyed.len();
        }
        self.failing = run.failed;
    }
}

/// Take the snapshots that are due and prune each kind to its count. Datasets
/// on pools that aren't imported read-write are skipped.
pub fn run(zfs: &dyn Zfs, retention: &BTreeMap<String, Keep>, now: u64) -> Outcome {
    let mut out = Outcome::default();
    if retention.is_empty() {
        return out;
    }
    let writable: BTreeSet<String> = match zfs.pools() {
        Ok(pools) => pools
            .into_iter()
            .filter(|p| !p.read_only)
            .map(|p| p.name)
            .collect(),
        Err(e) => {
            out.fail(ALL, e);
            return out;
        }
    };
    for (dataset, keep) in retention {
        let pool = dataset.split('/').next().unwrap_or(dataset);
        if !writable.contains(pool) {
            continue;
        }
        let snaps = match zfs.snapshots(dataset) {
            Ok(s) => s,
            Err(e) => {
                out.fail(dataset, e);
                continue;
            }
        };
        for (kind, count) in keep.kinds() {
            if count == 0 {
                continue;
            }
            let prefix = format!("{dataset}@nook-{kind}-");
            let mut ours: Vec<String> = snaps
                .iter()
                .filter(|s| s.name.starts_with(&prefix))
                .map(|s| s.name.clone())
                .collect();
            let latest = snaps
                .iter()
                .filter(|s| s.name.starts_with(&prefix))
                .map(|s| s.created)
                .max();
            if latest.is_none_or(|t| t < period_start(kind, now)) {
                let name = format!("{prefix}{}", stamp(now));
                match zfs.snapshot(&name) {
                    Ok(()) => {
                        tracing::info!("snapshots: took {name}");
                        ours.push(name.clone());
                        out.taken.push(name);
                    }
                    Err(e) => out.fail(dataset, e),
                }
            }
            let excess = ours.len().saturating_sub(count as usize);
            for name in ours.into_iter().take(excess) {
                match zfs.destroy_snapshot(&name) {
                    Ok(()) => {
                        tracing::info!("snapshots: destroyed {name}");
                        out.destroyed.push(name);
                    }
                    // Another host is fetching it. It goes once that is done.
                    Err(nook_zfs::Error::Command { stderr, .. })
                        if stderr.ends_with("dataset is busy") => {}
                    Err(e) => out.fail(dataset, e),
                }
            }
        }
    }
    out
}

/// When the period of `kind` that contains `now` began. Weeks start on Monday.
fn period_start(kind: &str, now: u64) -> u64 {
    let day = now / DAY;
    match kind {
        "hourly" => now - now % 3600,
        "daily" => day * DAY,
        // 1970-01-01 was a Thursday, three days past a Monday.
        "weekly" => (day - (day + 3) % 7) * DAY,
        _ => (day - (u64::from(civil(day).2) - 1)) * DAY,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use nook_zfs::fake::FakeZfs;

    use super::*;

    /// 2026-12-13T05:30:15Z, a Sunday.
    const NOW: u64 = 1_797_139_815;

    #[test]
    fn periods_start_on_utc_boundaries() {
        assert_eq!(period_start("hourly", NOW), 1_797_138_000);
        assert_eq!(period_start("daily", NOW), 1_797_120_000);
        assert_eq!(period_start("weekly", NOW), 1_796_601_600, "Monday the 7th");
        assert_eq!(period_start("monthly", NOW), 1_796_083_200);
    }

    fn host() -> FakeZfs {
        let z = FakeZfs::new();
        z.add_exported_pool("tank", 1, vec!["/dev/sda".into()]);
        z.import(1, false).unwrap();
        z.create_dataset("tank/apps", &BTreeMap::new()).unwrap();
        z.create_dataset("tank/db", &BTreeMap::new()).unwrap();
        z
    }

    fn keep(hourly: u32, daily: u32) -> Keep {
        Keep {
            hourly,
            daily,
            ..Keep::default()
        }
    }

    #[test]
    fn takes_each_kind_once_a_period() {
        let z = host();
        let r = BTreeMap::from([("tank/apps".to_string(), keep(2, 1))]);
        let first = run(&z, &r, NOW);
        assert_eq!(
            first.taken,
            [
                "tank/apps@nook-hourly-20261213T053015Z",
                "tank/apps@nook-daily-20261213T053015Z"
            ]
        );
        z.add_snapshot("tank/apps@nook-hourly-20261213T053015Z", NOW);
        z.add_snapshot("tank/apps@nook-daily-20261213T053015Z", NOW);
        assert_eq!(run(&z, &r, NOW + 60), Outcome::default(), "nothing due yet");
        let next = run(&z, &r, NOW + 3600);
        assert_eq!(next.taken, ["tank/apps@nook-hourly-20261213T063015Z"]);
    }

    #[test]
    fn prunes_the_oldest_of_each_kind_and_nothing_else() {
        let z = host();
        for (i, h) in [1, 2, 3].iter().enumerate() {
            z.add_snapshot(&format!("tank/apps@nook-hourly-{h}"), NOW - 7200 + i as u64);
        }
        z.add_snapshot("tank/apps@before-upgrade", NOW - 99_999);
        z.add_snapshot("tank/apps@nook-daily-1", NOW - 99_999);
        let r = BTreeMap::from([("tank/apps".to_string(), keep(2, 0))]);
        let out = run(&z, &r, NOW);
        assert_eq!(out.taken.len(), 1);
        assert_eq!(
            out.destroyed,
            ["tank/apps@nook-hourly-1", "tank/apps@nook-hourly-2"]
        );
        let left: Vec<String> = z
            .snapshots("tank/apps")
            .unwrap()
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert!(left.contains(&"tank/apps@before-upgrade".to_string()));
        assert!(
            left.contains(&"tank/apps@nook-daily-1".to_string()),
            "daily not kept, so left alone"
        );
    }

    #[test]
    fn a_missing_dataset_or_read_only_pool_is_skipped() {
        let z = host();
        z.add_exported_pool("ro", 2, vec!["/dev/sdb".into()]);
        z.import(2, true).unwrap();
        let r = BTreeMap::from([
            ("ro/x".to_string(), keep(1, 0)),
            ("tank/gone".to_string(), keep(1, 0)),
            ("tank/db".to_string(), keep(1, 0)),
        ]);
        let out = run(&z, &r, NOW);
        assert_eq!(out.taken, ["tank/db@nook-hourly-20261213T053015Z"]);
        assert_eq!(
            out.failed,
            BTreeMap::from([(
                "tank/gone".to_string(),
                "dataset tank/gone does not exist".to_string()
            )]),
            "a read-only pool is no failure"
        );
    }

    #[test]
    fn the_report_keeps_the_last_change_and_only_current_failures() {
        let z = host();
        let r = BTreeMap::from([("tank/apps".to_string(), keep(1, 0))]);
        let mut report = Report::default();
        z.fail_next("snapshot");
        report.record(run(&z, &r, NOW), NOW);
        assert_eq!((report.at, report.taken), (0, 0));
        assert_eq!(report.failing.len(), 1);
        report.record(run(&z, &r, NOW + 60), NOW + 60);
        let took = Report {
            at: NOW + 60,
            taken: 1,
            ..Report::default()
        };
        assert_eq!(report, took);
        report.record(Outcome::default(), NOW + 120);
        assert_eq!(report, took);
    }
}
