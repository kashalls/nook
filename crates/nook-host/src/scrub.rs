//! Scrub each pool once its last scrub is [`EVERY`] old.

use std::time::Duration;

use nook_zfs::{Pool, Scan, Zfs};

pub const EVERY: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Whether `pool`, whose latest scan is `scan`, should start a scrub at `now`
/// (Unix seconds).
pub fn due(pool: &Pool, scan: Option<&Scan>, now: u64, every: Duration) -> bool {
    if pool.read_only || !matches!(pool.health.as_str(), "ONLINE" | "DEGRADED") {
        return false;
    }
    let Some(scan) = scan else {
        return true;
    };
    if scan.state != "FINISHED" && scan.state != "CANCELED" {
        return false;
    }
    // ZFS keeps only the latest scan, so after a resilver the last scrub's
    // time is unknown; scrubbing then also checks what the resilver wrote.
    if scan.function != "SCRUB" {
        return true;
    }
    // A cancelled scrub counts from its start, so cancelling one doesn't make
    // it start again within the hour.
    let last = if scan.state == "FINISHED" {
        scan.end_time
    } else {
        scan.start_time
    };
    now.saturating_sub(last) >= every.as_secs()
}

/// Start a scrub on every pool that is due; returns the pools started.
pub fn run_due(zfs: &dyn Zfs, now: u64, every: Duration) -> Vec<String> {
    let pools = match zfs.pools() {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("scrubs: list pools: {e}");
            return Vec::new();
        }
    };
    let mut started = Vec::new();
    for p in pools {
        let scan = match zfs.scan(&p.name) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(pool = %p.name, "scrubs: read the last scan: {e}");
                continue;
            }
        };
        if !due(&p, scan.as_ref(), now, every) {
            continue;
        }
        match zfs.scrub(&p.name) {
            Ok(()) => {
                tracing::info!(pool = %p.name, "started a scrub");
                started.push(p.name);
            }
            Err(e) => tracing::warn!(pool = %p.name, "scrubs: start: {e}"),
        }
    }
    started
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use nook_zfs::CreatePool;
    use nook_zfs::fake::FakeZfs;

    use super::*;

    const DAY: u64 = 24 * 60 * 60;
    const NOW: u64 = 1_800_000_000;

    fn scan(function: &str, state: &str, start: u64, end: u64) -> Scan {
        Scan {
            function: function.into(),
            state: state.into(),
            start_time: start,
            end_time: end,
            to_examine: 0,
            issued: 0,
            errors: 0,
        }
    }

    fn pool(health: &str, read_only: bool) -> Pool {
        let zfs = FakeZfs::new();
        zfs.create_pool(&CreatePool {
            name: "tank".into(),
            vdev_type: None,
            devices: vec![PathBuf::from("/dev/sda")],
            spares: Vec::new(),
            properties: Default::default(),
            root_properties: Default::default(),
        })
        .unwrap();
        let mut p = zfs.pools().unwrap().remove(0);
        p.health = health.into();
        p.read_only = read_only;
        p
    }

    #[test]
    fn a_pool_is_due_a_month_after_its_last_scrub_finished() {
        let p = pool("ONLINE", false);
        let ended = |days_ago: u64| scan("SCRUB", "FINISHED", 0, NOW - days_ago * DAY);
        assert!(!due(&p, Some(&ended(29)), NOW, EVERY));
        assert!(due(&p, Some(&ended(30)), NOW, EVERY));
        assert!(due(&p, None, NOW, EVERY), "never scrubbed");
    }

    #[test]
    fn a_running_scan_is_left_alone() {
        let p = pool("DEGRADED", false);
        assert!(!due(&p, Some(&scan("SCRUB", "SCANNING", 0, 0)), NOW, EVERY));
        assert!(!due(
            &p,
            Some(&scan("RESILVER", "SCANNING", 0, 0)),
            NOW,
            EVERY
        ));
    }

    #[test]
    fn a_finished_resilver_is_followed_by_a_scrub() {
        let p = pool("ONLINE", false);
        let resilvered = scan("RESILVER", "FINISHED", NOW - DAY, NOW - 1);
        assert!(due(&p, Some(&resilvered), NOW, EVERY));
    }

    #[test]
    fn a_cancelled_scrub_counts_from_when_it_started() {
        let p = pool("ONLINE", false);
        let cancelled = scan("SCRUB", "CANCELED", NOW - DAY, NOW - 1);
        assert!(!due(&p, Some(&cancelled), NOW, EVERY));
    }

    #[test]
    fn unhealthy_or_read_only_pools_are_skipped() {
        assert!(!due(&pool("FAULTED", false), None, NOW, EVERY));
        assert!(!due(&pool("SUSPENDED", false), None, NOW, EVERY));
        assert!(!due(&pool("ONLINE", true), None, NOW, EVERY));
    }

    #[test]
    fn run_due_scrubs_only_the_pools_that_are_due() {
        let zfs = FakeZfs::new();
        for (name, dev) in [("tank", "/dev/sda"), ("fresh", "/dev/sdb")] {
            zfs.create_pool(&CreatePool {
                name: name.into(),
                vdev_type: None,
                devices: vec![PathBuf::from(dev)],
                spares: Vec::new(),
                properties: Default::default(),
                root_properties: Default::default(),
            })
            .unwrap();
        }
        // The fake stamps a scrub with the real clock.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        zfs.set_scan(
            "fresh",
            Some(scan("SCRUB", "FINISHED", now - DAY, now - DAY)),
        );
        assert_eq!(run_due(&zfs, now, EVERY), ["tank"]);
        assert_eq!(
            run_due(&zfs, now, EVERY),
            Vec::<String>::new(),
            "tank is scrubbed now"
        );
    }
}
