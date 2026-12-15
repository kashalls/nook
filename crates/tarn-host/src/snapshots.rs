//! Automatic snapshots: each kind is taken once a period, in UTC, and the
//! oldest are destroyed past the number to keep. Only snapshots named
//! `tarn-<kind>-<time>` are ever destroyed here.

use std::collections::{BTreeMap, BTreeSet};

use tarn_config::Keep;
use tarn_plan::time::{DAY, civil, stamp};
use tarn_plan::{LocalSystem, System};
use tarn_zfs::Zfs;

/// What a run did, for logs and tests.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub taken: Vec<String>,
    pub destroyed: Vec<String>,
}

/// Follow the policies the last apply wrote to /etc.
pub fn run_configured(zfs: &dyn Zfs, now: u64) -> Outcome {
    match LocalSystem::new("/").snapshot_retention() {
        Ok(keep) => run(zfs, &keep, now),
        Err(e) => {
            tracing::warn!("snapshots: read the policies: {e}");
            Outcome::default()
        }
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
            tracing::warn!("snapshots: list pools: {e}");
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
                tracing::warn!("snapshots: list {dataset}: {e}");
                continue;
            }
        };
        for (kind, count) in keep.kinds() {
            if count == 0 {
                continue;
            }
            let prefix = format!("{dataset}@tarn-{kind}-");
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
                    Err(e) => tracing::warn!("snapshots: take {name}: {e}"),
                }
            }
            let excess = ours.len().saturating_sub(count as usize);
            for name in ours.into_iter().take(excess) {
                match zfs.destroy_snapshot(&name) {
                    Ok(()) => {
                        tracing::info!("snapshots: destroyed {name}");
                        out.destroyed.push(name);
                    }
                    Err(e) => tracing::warn!("snapshots: destroy {name}: {e}"),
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

    use tarn_zfs::fake::FakeZfs;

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
                "tank/apps@tarn-hourly-20261213T053015Z",
                "tank/apps@tarn-daily-20261213T053015Z"
            ]
        );
        z.add_snapshot("tank/apps@tarn-hourly-20261213T053015Z", NOW);
        z.add_snapshot("tank/apps@tarn-daily-20261213T053015Z", NOW);
        assert_eq!(run(&z, &r, NOW + 60), Outcome::default(), "nothing due yet");
        let next = run(&z, &r, NOW + 3600);
        assert_eq!(next.taken, ["tank/apps@tarn-hourly-20261213T063015Z"]);
    }

    #[test]
    fn prunes_the_oldest_of_each_kind_and_nothing_else() {
        let z = host();
        for (i, h) in [1, 2, 3].iter().enumerate() {
            z.add_snapshot(&format!("tank/apps@tarn-hourly-{h}"), NOW - 7200 + i as u64);
        }
        z.add_snapshot("tank/apps@before-upgrade", NOW - 99_999);
        z.add_snapshot("tank/apps@tarn-daily-1", NOW - 99_999);
        let r = BTreeMap::from([("tank/apps".to_string(), keep(2, 0))]);
        let out = run(&z, &r, NOW);
        assert_eq!(out.taken.len(), 1);
        assert_eq!(
            out.destroyed,
            ["tank/apps@tarn-hourly-1", "tank/apps@tarn-hourly-2"]
        );
        let left: Vec<String> = z
            .snapshots("tank/apps")
            .unwrap()
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert!(left.contains(&"tank/apps@before-upgrade".to_string()));
        assert!(
            left.contains(&"tank/apps@tarn-daily-1".to_string()),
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
        assert_eq!(
            run(&z, &r, NOW).taken,
            ["tank/db@tarn-hourly-20261213T053015Z"]
        );
    }
}
