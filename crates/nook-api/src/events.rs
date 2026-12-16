//! Events: what changed between looks at a host's pools, disks and workloads.

use std::collections::BTreeMap;

use crate::v1alpha1::{Disk, Event, Pool, Severity, SmartHealth, Vdev, Workload};

/// An event not yet published: no sequence number or time.
pub fn event(severity: Severity, kind: &str, subject: &str, message: String) -> Event {
    Event {
        seq: 0,
        time: 0,
        severity: severity as i32,
        kind: kind.into(),
        subject: subject.into(),
        message,
    }
}

/// How serious it is for a pool or vdev to be in `state`.
fn state_severity(state: &str) -> Severity {
    match state {
        "ONLINE" | "AVAIL" => Severity::Info,
        "FAULTED" | "UNAVAIL" | "REMOVED" | "SUSPENDED" => Severity::Critical,
        // Includes INUSE: a spare took over from a failed disk.
        _ => Severity::Warning,
    }
}

/// A scan line such as `scrub repaired 0B in ...` in a few words:
/// `scrub finished`, `resilver in progress` and so on.
pub fn scan_phase(scan: &str) -> String {
    let kind = scan.split_whitespace().next().unwrap_or_default();
    let kind = if kind == "resilvered" {
        "resilver"
    } else {
        kind
    };
    if scan.contains("in progress") {
        format!("{kind} in progress")
    } else if scan.contains("canceled") {
        format!("{kind} canceled")
    } else if scan.starts_with("scrub repaired") || scan.starts_with("resilvered") {
        format!("{kind} finished")
    } else {
        kind.to_string()
    }
}

#[derive(Debug, PartialEq)]
struct VdevState {
    state: String,
    errors: [u64; 3],
}

/// Every vdev of every pool by path, such as `tank/mirror-0/sda`.
fn vdevs(pools: &[Pool]) -> BTreeMap<String, VdevState> {
    fn walk(prefix: &str, v: &Vdev, out: &mut BTreeMap<String, VdevState>) {
        let path = format!("{prefix}/{}", v.name);
        for c in &v.children {
            walk(&path, c, out);
        }
        out.insert(
            path,
            VdevState {
                state: v.state.clone(),
                errors: [v.read_errors, v.write_errors, v.checksum_errors],
            },
        );
    }
    let mut out = BTreeMap::new();
    for p in pools {
        for v in &p.vdevs {
            walk(&p.name, v, &mut out);
        }
        for g in &p.groups {
            for v in &g.vdevs {
                walk(&format!("{}/{}", p.name, g.name), v, &mut out);
            }
        }
    }
    out
}

/// What changed between two looks at the pools and disks.
pub fn changes(
    old_pools: &[Pool],
    old_disks: &[Disk],
    new_pools: &[Pool],
    new_disks: &[Disk],
) -> Vec<Event> {
    let mut out = Vec::new();

    let old_p: BTreeMap<&str, &Pool> = old_pools.iter().map(|p| (p.name.as_str(), p)).collect();
    let new_p: BTreeMap<&str, &Pool> = new_pools.iter().map(|p| (p.name.as_str(), p)).collect();
    for (name, p) in &new_p {
        match old_p.get(name) {
            None => out.push(event(
                state_severity(&p.health),
                "pool.imported",
                name,
                format!("pool {name} imported ({})", p.health),
            )),
            Some(o) => {
                if o.health != p.health {
                    out.push(event(
                        state_severity(&p.health),
                        "pool.health",
                        name,
                        format!("pool {name}: {} -> {}", o.health, p.health),
                    ));
                }
                let (was, now) = (scan_phase(&o.scan), scan_phase(&p.scan));
                if was != now && !now.is_empty() {
                    out.push(event(
                        Severity::Info,
                        "pool.scan",
                        name,
                        format!("pool {name}: {now}"),
                    ));
                }
                if o.errors != p.errors && !p.errors.is_empty() {
                    let severity = if p.errors.starts_with("No known data errors") {
                        Severity::Info
                    } else {
                        Severity::Critical
                    };
                    out.push(event(
                        severity,
                        "pool.errors",
                        name,
                        format!("pool {name}: {}", p.errors),
                    ));
                }
            }
        }
    }
    for name in old_p.keys().filter(|n| !new_p.contains_key(*n)) {
        out.push(event(
            Severity::Warning,
            "pool.exported",
            name,
            format!("pool {name} is no longer imported"),
        ));
    }

    let (old_v, new_v) = (vdevs(old_pools), vdevs(new_pools));
    for (path, v) in &new_v {
        let Some(o) = old_v.get(path) else { continue };
        if o.state != v.state {
            out.push(event(
                state_severity(&v.state),
                "vdev.state",
                path,
                format!("{path}: {} -> {}", o.state, v.state),
            ));
        }
        for (i, kind) in ["read", "write", "checksum"].iter().enumerate() {
            if v.errors[i] > o.errors[i] {
                out.push(event(
                    Severity::Warning,
                    "vdev.errors",
                    path,
                    format!("{path}: +{} {kind} errors", v.errors[i] - o.errors[i]),
                ));
            }
        }
    }

    let old_d: BTreeMap<&str, &Disk> = old_disks.iter().map(|d| (d.name.as_str(), d)).collect();
    let new_d: BTreeMap<&str, &Disk> = new_disks.iter().map(|d| (d.name.as_str(), d)).collect();
    for (name, d) in &new_d {
        match old_d.get(name) {
            None => out.push(event(
                Severity::Info,
                "disk.attached",
                name,
                format!(
                    "disk {name} attached ({}, {})",
                    bytes(d.size_bytes),
                    if d.model.is_empty() {
                        "unknown model"
                    } else {
                        &d.model
                    }
                ),
            )),
            Some(o) if o.member_of != d.member_of => out.push(event(
                Severity::Info,
                "disk.pool",
                name,
                match (o.member_of.as_str(), d.member_of.as_str()) {
                    ("", now) => format!("disk {name} joined pool {now}"),
                    (was, "") => format!("disk {name} left pool {was}"),
                    (was, now) => format!("disk {name} moved from pool {was} to {now}"),
                },
            )),
            Some(_) => {}
        }
        if let (Some(o), Some(h)) = (old_d.get(name).and_then(|o| o.smart.as_ref()), &d.smart) {
            smart_changes(name, o, h, &mut out);
        }
    }
    for (name, d) in old_d.iter().filter(|(n, _)| !new_d.contains_key(*n)) {
        let bay = match &d.bay {
            Some(b) if !b.slot.is_empty() => format!(" from bay {}", b.slot),
            _ => String::new(),
        };
        let (severity, message) = if d.member_of.is_empty() {
            (Severity::Info, format!("disk {name} removed{bay}"))
        } else {
            (
                Severity::Critical,
                format!("disk {name} removed{bay}; it was in pool {}", d.member_of),
            )
        };
        out.push(event(severity, "disk.removed", name, message));
    }
    out
}

/// How long a workload has to run, in seconds, to count as working again.
const SETTLED: u64 = 60;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Trouble {
    Retrying,
    Failed,
}

/// Says when a workload gets into trouble and when that is over, but not each
/// time it is started again in between.
#[derive(Default)]
pub struct WorkloadWatch(BTreeMap<String, Trouble>);

impl WorkloadWatch {
    /// What changed since the last look, at the Unix time `now`.
    pub fn look(&mut self, workloads: &[Workload], now: u64) -> Vec<Event> {
        // One that was stopped or removed on purpose is nobody's trouble.
        self.0.retain(|name, _| {
            workloads
                .iter()
                .any(|w| w.name == *name && w.state != "stopped")
        });
        let mut out = Vec::new();
        for w in workloads {
            let name = &w.name;
            let settled = w.state == "running" && now.saturating_sub(w.since) >= SETTLED;
            let trouble = match w.state.as_str() {
                "failed" => Trouble::Failed,
                "retrying" => Trouble::Retrying,
                "running" if w.restarts > 0 && !settled => Trouble::Retrying,
                _ => {
                    if settled && self.0.remove(name).is_some() {
                        out.push(event(
                            Severity::Info,
                            "workload.running",
                            name,
                            format!("workload {name} is running again"),
                        ));
                    }
                    continue;
                }
            };
            if self.0.get(name).is_some_and(|known| *known >= trouble) {
                continue;
            }
            self.0.insert(name.clone(), trouble);
            let (severity, what) = match trouble {
                Trouble::Retrying => (
                    Severity::Warning,
                    "stopped by itself or can't start, and is being tried again",
                ),
                Trouble::Failed => (Severity::Critical, "failed and won't be tried again"),
            };
            out.push(event(
                severity,
                "workload.failing",
                name,
                format!("workload {name} {what}; see nookctl workload logs {name}"),
            ));
        }
        out
    }
}

/// The temperature a disk should stay under, as the alert rules have it.
pub fn hot(h: &SmartHealth) -> i64 {
    if h.nvme { 70 } else { 55 }
}

fn smart_changes(name: &str, o: &SmartHealth, h: &SmartHealth, out: &mut Vec<Event>) {
    let mut push = |severity, kind, message| out.push(event(severity, kind, name, message));
    match (o.passed, h.passed) {
        (Some(true), Some(false)) => push(
            Severity::Critical,
            "disk.smart",
            format!("disk {name} failed its SMART health check"),
        ),
        (Some(false), Some(true)) => push(
            Severity::Info,
            "disk.smart",
            format!("disk {name} passes its SMART health check again"),
        ),
        _ => {}
    }
    if h.unreadable_sectors > o.unreadable_sectors {
        push(
            Severity::Warning,
            "disk.sectors",
            format!(
                "disk {name} has {} unreadable sectors (was {})",
                h.unreadable_sectors, o.unreadable_sectors
            ),
        );
    }
    if h.reallocated_sectors > o.reallocated_sectors {
        push(
            Severity::Warning,
            "disk.sectors",
            format!(
                "disk {name} has reallocated {} sectors (was {})",
                h.reallocated_sectors, o.reallocated_sectors
            ),
        );
    }
    match (o.nvme_critical_warning, h.nvme_critical_warning) {
        (0, w) if w != 0 => push(
            Severity::Critical,
            "disk.smart",
            format!("disk {name} reports NVMe critical warning {w:#04x}"),
        ),
        (w, 0) if w != 0 => push(
            Severity::Info,
            "disk.smart",
            format!("disk {name} no longer reports an NVMe critical warning"),
        ),
        _ => {}
    }
    if h.nvme_media_errors > o.nvme_media_errors {
        push(
            Severity::Warning,
            "disk.sectors",
            format!(
                "disk {name} has {} media errors (was {})",
                h.nvme_media_errors, o.nvme_media_errors
            ),
        );
    }
    if let (Some(was), Some(now)) = (o.temperature_celsius, h.temperature_celsius) {
        let limit = hot(h);
        if was < limit && now >= limit {
            push(
                Severity::Warning,
                "disk.temperature",
                format!("disk {name} is at {now}°C"),
            );
        } else if was >= limit && now < limit {
            push(
                Severity::Info,
                "disk.temperature",
                format!("disk {name} is back to {now}°C"),
            );
        }
    }
}

/// A disk's health in a few characters, such as `ok 38°C`, `WARN` or `FAILED`.
pub fn health(h: Option<&SmartHealth>) -> String {
    let Some(h) = h else {
        return "-".into();
    };
    let state = if h.passed == Some(false) {
        "FAILED"
    } else if h.nvme_critical_warning != 0 || h.unreadable_sectors != 0 {
        "WARN"
    } else if h.passed == Some(true) {
        "ok"
    } else {
        "?"
    };
    match h.temperature_celsius {
        Some(t) => format!("{state} {t}°C"),
        None => state.into(),
    }
}

/// A byte count in binary units, such as `1.5 TiB`.
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

/// Unix seconds as `2026-12-13 05:30:15Z`.
pub fn utc(secs: u64) -> String {
    let day = secs / 86_400;
    let s = secs % 86_400;
    // Howard Hinnant's civil_from_days.
    let z = day + 719_468;
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + u64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}Z",
        s / 3600,
        s / 60 % 60,
        s % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v1alpha1::Bay;

    fn pool(health: &str, disk_state: &str, read_errors: u64) -> Pool {
        Pool {
            name: "tank".into(),
            health: health.into(),
            vdevs: vec![Vdev {
                name: "mirror-0".into(),
                state: health.into(),
                children: vec![Vdev {
                    name: "sda".into(),
                    state: disk_state.into(),
                    read_errors,
                    ..Vdev::default()
                }],
                ..Vdev::default()
            }],
            ..Pool::default()
        }
    }

    fn disk(name: &str, member_of: &str) -> Disk {
        Disk {
            name: name.into(),
            member_of: member_of.into(),
            ..Disk::default()
        }
    }

    #[test]
    fn a_pulled_disk_is_critical() {
        let before = (
            vec![pool("ONLINE", "ONLINE", 0)],
            vec![
                Disk {
                    bay: Some(Bay {
                        slot: "5".into(),
                        ..Bay::default()
                    }),
                    ..disk("sda", "tank")
                },
                disk("sdb", ""),
            ],
        );
        let after = (vec![pool("DEGRADED", "REMOVED", 2)], vec![]);
        let e = changes(&before.0, &before.1, &after.0, &after.1);
        let got: Vec<(i32, &str, &str)> = e
            .iter()
            .map(|e| (e.severity, e.kind.as_str(), e.subject.as_str()))
            .collect();
        let (w, c, i) = (
            Severity::Warning as i32,
            Severity::Critical as i32,
            Severity::Info as i32,
        );
        assert_eq!(
            got,
            [
                (w, "pool.health", "tank"),
                (w, "vdev.state", "tank/mirror-0"),
                (c, "vdev.state", "tank/mirror-0/sda"),
                (w, "vdev.errors", "tank/mirror-0/sda"),
                (c, "disk.removed", "sda"),
                (i, "disk.removed", "sdb"),
            ]
        );
        assert_eq!(
            e[4].message,
            "disk sda removed from bay 5; it was in pool tank"
        );
    }

    #[test]
    fn a_crashing_workload_is_reported_once_until_it_recovers() {
        let mut watch = WorkloadWatch::default();
        let mut look = |now: u64, state: &str, since: u64, restarts: u32| {
            let w = Workload {
                name: "web".into(),
                state: state.into(),
                since,
                restarts,
                ..Workload::default()
            };
            let events = watch.look(&[w], now);
            assert!(events.len() < 2, "{events:?}");
            events.first().map(|e| (e.severity(), e.kind.clone()))
        };
        let failing = |s| Some((s, "workload.failing".to_string()));
        let running = Some((Severity::Info, "workload.running".to_string()));

        assert_eq!(look(1000, "downloading", 0, 0), None);
        assert_eq!(look(1010, "running", 1005, 0), None);
        assert_eq!(look(1100, "retrying", 0, 0), failing(Severity::Warning));
        assert_eq!(look(1110, "running", 1108, 1), None);
        assert_eq!(look(1120, "retrying", 0, 1), None);
        assert_eq!(look(1130, "running", 1128, 2), None);
        assert_eq!(look(1190, "running", 1128, 2), running);
        assert_eq!(look(1200, "running", 1128, 2), None);

        // Down and up again between two looks.
        assert_eq!(look(1300, "running", 1295, 3), failing(Severity::Warning));
        assert_eq!(look(1310, "failed", 0, 3), failing(Severity::Critical));
        assert_eq!(look(1320, "failed", 0, 3), None);
        // Stopped on purpose, so starting it isn't a recovery.
        assert_eq!(look(1330, "stopped", 0, 0), None);
        assert_eq!(look(1400, "running", 1335, 0), None);
    }

    #[test]
    fn utc_dates() {
        assert_eq!(utc(1_797_139_815), "2026-12-13 05:30:15Z");
        assert_eq!(utc(1_709_251_199), "2024-02-29 23:59:59Z");
        assert_eq!(utc(0), "1970-01-01 00:00:00Z");
    }

    #[test]
    fn smart_changes_are_events() {
        let read = |passed, temp, pending| Disk {
            smart: Some(SmartHealth {
                passed: Some(passed),
                temperature_celsius: Some(temp),
                unreadable_sectors: pending,
                ..SmartHealth::default()
            }),
            ..disk("sda", "tank")
        };
        let kinds = |old: Disk, new: Disk| -> Vec<(i32, String)> {
            changes(&[], &[old], &[], &[new])
                .into_iter()
                .map(|e| (e.severity, e.message))
                .collect()
        };
        assert_eq!(kinds(read(true, 40, 0), read(true, 41, 0)), []);
        assert_eq!(
            kinds(read(true, 40, 0), read(false, 56, 8)),
            [
                (
                    Severity::Critical as i32,
                    "disk sda failed its SMART health check".into()
                ),
                (
                    Severity::Warning as i32,
                    "disk sda has 8 unreadable sectors (was 0)".into()
                ),
                (Severity::Warning as i32, "disk sda is at 56°C".into()),
            ]
        );
        assert_eq!(
            kinds(read(true, 56, 8), read(true, 50, 8)),
            [(Severity::Info as i32, "disk sda is back to 50°C".into())]
        );
        assert_eq!(kinds(disk("sda", "tank"), read(false, 80, 9)), []);
    }
}
