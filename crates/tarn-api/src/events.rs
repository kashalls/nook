//! Events: what changed between two looks at a host's pools and disks.

use std::collections::BTreeMap;

use crate::v1alpha1::{Disk, Event, Pool, Severity, Vdev};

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
    }
    for (name, d) in old_d.iter().filter(|(n, _)| !new_d.contains_key(*n)) {
        let (severity, message) = if d.member_of.is_empty() {
            (Severity::Info, format!("disk {name} removed"))
        } else {
            (
                Severity::Critical,
                format!("disk {name} removed; it was in pool {}", d.member_of),
            )
        };
        out.push(event(severity, "disk.removed", name, message));
    }
    out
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
            vec![disk("sda", "tank"), disk("sdb", "")],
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
        assert_eq!(e[4].message, "disk sda removed; it was in pool tank");
    }

    #[test]
    fn utc_dates() {
        assert_eq!(utc(1_797_139_815), "2026-12-13 05:30:15Z");
        assert_eq!(utc(1_709_251_199), "2024-02-29 23:59:59Z");
        assert_eq!(utc(0), "1970-01-01 00:00:00Z");
    }
}
