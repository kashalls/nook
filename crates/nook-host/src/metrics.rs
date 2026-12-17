//! Prometheus text exposition of pool, disk and workload health.

use std::collections::BTreeMap;
use std::fmt::Write;

use nook_config::{Keep, Pull};
use nook_disks::Inventory;
use nook_zfs::{Vdev, Zfs};

use crate::replicate::Copy;
use crate::smart::Reading;
use crate::workloads::{State, WorkloadInfo};
use crate::{IscsiShareInfo, NvmeShareInfo};

fn esc(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

fn labels(pairs: &[(&str, &str)]) -> String {
    if pairs.is_empty() {
        return String::new();
    }
    let inner: Vec<String> = pairs
        .iter()
        .map(|(k, v)| format!("{k}=\"{}\"", esc(v)))
        .collect();
    format!("{{{}}}", inner.join(","))
}

struct Out(String);

impl Out {
    fn help(&mut self, name: &str, help: &str) {
        let _ = writeln!(self.0, "# HELP {name} {help}\n# TYPE {name} gauge");
    }

    fn sample(&mut self, name: &str, l: &[(&str, &str)], v: impl std::fmt::Display) {
        let _ = writeln!(self.0, "{name}{} {v}", labels(l));
    }
}

const HEALTHY_LEAF: &[&str] = &["ONLINE", "AVAIL", "INUSE"];

fn leaf_rows<'a>(pool: &'a str, v: &'a Vdev, out: &mut Vec<(&'a str, &'a Vdev)>) {
    if v.children.is_empty() {
        out.push((pool, v));
    }
    for c in &v.children {
        leaf_rows(pool, c, out);
    }
}

/// Render metrics. Never fails: collection errors, and `workloads` being
/// `None`, become `nook_collector_error`.
/// How old a pull's copies get when all is well: the time between snapshots of
/// the most frequent kind it keeps, in seconds.
fn interval(keep: &Keep) -> u64 {
    let day = 24 * 60 * 60;
    let kinds = keep.kinds();
    match kinds.iter().find(|(_, n)| *n > 0).map(|(k, _)| *k) {
        Some("hourly") => 60 * 60,
        Some("daily") => day,
        Some("weekly") => 7 * day,
        _ => 31 * day,
    }
}

/// The copies this host keeps of other hosts' datasets.
pub fn replication(pulls: &[Pull], copies: &[Copy]) -> String {
    let mut o = Out(String::new());
    o.help(
        "nook_replication_interval_seconds",
        "The time between the snapshots a pull fetches.",
    );
    for p in pulls {
        o.sample(
            "nook_replication_interval_seconds",
            &[("pull", &p.name)],
            interval(&p.keep),
        );
    }
    o.help(
        "nook_replication_latest_timestamp_seconds",
        "When the latest snapshot of a copy was taken, or 0 before the first.",
    );
    for c in copies {
        o.sample(
            "nook_replication_latest_timestamp_seconds",
            &[("pull", &c.pull), ("dataset", &c.dataset)],
            c.snapshots.last().map_or(0, |p| p.created),
        );
    }
    o.0
}

/// Whether the volumes that other machines use can be used.
pub fn nvme(shares: &[NvmeShareInfo]) -> String {
    let mut o = Out(String::new());
    o.help(
        "nook_nvme_share_offered",
        "Whether a volume in shares.nvme can be connected to.",
    );
    for s in shares {
        o.sample(
            "nook_nvme_share_offered",
            &[("volume", &s.volume)],
            u8::from(s.offered),
        );
    }
    o.0
}

pub fn iscsi(shares: &[IscsiShareInfo]) -> String {
    let mut o = Out(String::new());
    o.help(
        "nook_iscsi_share_offered",
        "Whether a volume in shares.iscsi can be connected to.",
    );
    for s in shares {
        o.sample(
            "nook_iscsi_share_offered",
            &[("volume", &s.volume)],
            u8::from(s.offered),
        );
    }
    o.0
}

pub fn render(
    inv: &dyn Inventory,
    zfs: &dyn Zfs,
    smart: &BTreeMap<String, Reading>,
    workloads: Option<&[WorkloadInfo]>,
    snapshots_failing: usize,
    version: &str,
) -> String {
    let mut o = Out(String::new());
    o.help("nook_build_info", "Build information.");
    o.sample("nook_build_info", &[("version", version)], 1);

    let mut errors: BTreeMap<&str, u8> = [
        ("zfs", 0),
        ("disks", 0),
        ("workloads", u8::from(workloads.is_none())),
    ]
    .into();

    let pools = zfs.pools().unwrap_or_else(|e| {
        tracing::warn!("metrics: list pools: {e}");
        errors.insert("zfs", 1);
        Vec::new()
    });

    let mut members = BTreeMap::new();
    o.help("nook_pool_info", "Pool identity and current health.");
    for p in &pools {
        let guid = p.guid.to_string();
        o.sample(
            "nook_pool_info",
            &[("pool", &p.name), ("guid", &guid), ("health", &p.health)],
            1,
        );
        for path in p.status.device_paths() {
            if let Some(d) = inv.disk_for_path(std::path::Path::new(path)) {
                members.insert(d, p.name.clone());
            }
        }
    }
    o.help("nook_pool_healthy", "1 if the pool is ONLINE.");
    for p in &pools {
        o.sample(
            "nook_pool_healthy",
            &[("pool", &p.name)],
            u8::from(p.health == "ONLINE"),
        );
    }
    for (name, help, f) in [
        (
            "nook_pool_size_bytes",
            "Pool size.",
            (|p: &nook_zfs::Pool| p.size) as fn(&nook_zfs::Pool) -> u64,
        ),
        (
            "nook_pool_allocated_bytes",
            "Space allocated in the pool.",
            |p| p.allocated,
        ),
        ("nook_pool_free_bytes", "Free space in the pool.", |p| {
            p.free
        }),
        (
            "nook_pool_read_only",
            "1 if the pool is imported read-only.",
            |p| u64::from(p.read_only),
        ),
        (
            "nook_pool_spares_available",
            "Hot spares ready for use.",
            |p| {
                p.status
                    .spares()
                    .iter()
                    .filter(|s| s.state == "AVAIL")
                    .count() as u64
            },
        ),
    ] {
        o.help(name, help);
        for p in &pools {
            o.sample(name, &[("pool", &p.name)], f(p));
        }
    }

    let mut scans = Vec::new();
    for p in &pools {
        match zfs.scan(&p.name) {
            Ok(s) => scans.push((p.name.as_str(), s)),
            Err(e) => {
                tracing::warn!("metrics: scan of {}: {e}", p.name);
                errors.insert("zfs", 1);
            }
        }
    }
    for (name, help, function) in [
        (
            "nook_pool_scrub_in_progress",
            "1 while the pool is scrubbing.",
            "SCRUB",
        ),
        (
            "nook_pool_resilver_in_progress",
            "1 while the pool is resilvering.",
            "RESILVER",
        ),
    ] {
        o.help(name, help);
        for (pool, s) in &scans {
            let running = s
                .as_ref()
                .is_some_and(|s| s.function == function && s.state == "SCANNING");
            o.sample(name, &[("pool", pool)], u8::from(running));
        }
    }
    o.help(
        "nook_pool_last_scrub_end_timestamp_seconds",
        "When the pool's last scrub finished. Missing if unknown: never scrubbed, or resilvered since.",
    );
    for (pool, s) in &scans {
        if let Some(s) = s
            .as_ref()
            .filter(|s| s.function == "SCRUB" && s.state == "FINISHED")
        {
            o.sample(
                "nook_pool_last_scrub_end_timestamp_seconds",
                &[("pool", pool)],
                s.end_time,
            );
        }
    }
    o.help(
        "nook_pool_scan_errors",
        "Errors the pool's latest scrub or resilver ran into.",
    );
    for (pool, s) in &scans {
        if let Some(s) = s {
            o.sample(
                "nook_pool_scan_errors",
                &[("pool", pool), ("function", &s.function)],
                s.errors,
            );
        }
    }
    o.help(
        "nook_pool_scan_progress_ratio",
        "How much of a running scrub or resilver is done, from 0 to 1.",
    );
    for (pool, s) in &scans {
        if let Some(s) = s
            .as_ref()
            .filter(|s| s.state == "SCANNING" && s.to_examine > 0)
        {
            let ratio = s.issued as f64 / s.to_examine as f64;
            o.sample(
                "nook_pool_scan_progress_ratio",
                &[("pool", pool), ("function", &s.function)],
                ratio.min(1.0),
            );
        }
    }

    let mut leaves = Vec::new();
    for p in &pools {
        for v in p
            .status
            .vdevs
            .iter()
            .chain(p.status.groups.values().flatten())
        {
            leaf_rows(&p.name, v, &mut leaves);
        }
    }
    o.help(
        "nook_vdev_healthy",
        "1 if the device is ONLINE, or an available or in-use spare.",
    );
    for (pool, v) in &leaves {
        o.sample(
            "nook_vdev_healthy",
            &[("pool", pool), ("vdev", &v.name), ("state", &v.state)],
            u8::from(HEALTHY_LEAF.contains(&v.state.as_str())),
        );
    }
    o.help(
        "nook_vdev_errors",
        "Error counters since the pool was imported or cleared.",
    );
    for (pool, v) in &leaves {
        for (kind, n) in [
            ("read", v.read_errors),
            ("write", v.write_errors),
            ("checksum", v.checksum_errors),
        ] {
            o.sample(
                "nook_vdev_errors",
                &[("pool", pool), ("vdev", &v.name), ("type", kind)],
                n,
            );
        }
    }

    let disks = inv.disks().unwrap_or_else(|e| {
        tracing::warn!("metrics: list disks: {e}");
        errors.insert("disks", 1);
        Vec::new()
    });
    o.help(
        "nook_disk_info",
        "Attached disks and the pool each belongs to.",
    );
    for d in &disks {
        o.sample(
            "nook_disk_info",
            &[
                ("disk", &d.name),
                ("wwn", d.wwn.as_deref().unwrap_or("")),
                ("serial", d.serial.as_deref().unwrap_or("")),
                ("model", d.model.as_deref().unwrap_or("")),
                ("pool", members.get(&d.name).map_or("", String::as_str)),
            ],
            1,
        );
    }
    o.help("nook_disk_size_bytes", "Disk size.");
    for d in &disks {
        o.sample("nook_disk_size_bytes", &[("disk", &d.name)], d.size_bytes);
    }
    o.help(
        "nook_disk_smart_available",
        "1 if the disk's SMART data could be read; asleep disks keep their last reading.",
    );
    for d in &disks {
        o.sample(
            "nook_disk_smart_available",
            &[("disk", &d.name)],
            u8::from(smart.contains_key(&d.name)),
        );
    }
    let read: Vec<(&str, &Reading)> = disks
        .iter()
        .filter_map(|d| smart.get(&d.name).map(|r| (d.name.as_str(), r)))
        .collect();
    o.help(
        "nook_disk_smart_passed",
        "1 if the disk's own SMART assessment passes.",
    );
    for (disk, r) in &read {
        if let Some(p) = r.passed {
            o.sample("nook_disk_smart_passed", &[("disk", disk)], u8::from(p));
        }
    }
    o.help("nook_disk_temperature_celsius", "Disk temperature.");
    for (disk, r) in &read {
        if let Some(t) = r.temperature_celsius {
            o.sample("nook_disk_temperature_celsius", &[("disk", disk)], t);
        }
    }
    o.help(
        "nook_disk_power_on_hours",
        "Hours the disk has been powered on.",
    );
    for (disk, r) in &read {
        if let Some(h) = r.power_on_hours {
            o.sample("nook_disk_power_on_hours", &[("disk", disk)], h);
        }
    }
    o.help(
        "nook_disk_ata_attribute_raw",
        "Raw value of the ATA attributes that most often come before a failure: \
         5 reallocated, 187 reported uncorrectable, 188 command timeouts, \
         197 pending, 198 offline uncorrectable, 199 interface CRC errors.",
    );
    for (disk, r) in &read {
        for (id, (name, raw)) in &r.ata {
            o.sample(
                "nook_disk_ata_attribute_raw",
                &[("disk", disk), ("id", &id.to_string()), ("name", name)],
                raw,
            );
        }
    }
    for (name, help, f) in [
        (
            "nook_disk_nvme_critical_warning",
            "The NVMe critical warning bits; 0 when nothing is wrong.",
            (|n: &crate::smart::Nvme| n.critical_warning) as fn(&crate::smart::Nvme) -> u64,
        ),
        (
            "nook_disk_nvme_available_spare_percent",
            "Spare capacity left on the NVMe drive.",
            |n| n.available_spare,
        ),
        (
            "nook_disk_nvme_percentage_used",
            "Rated endurance used; can exceed 100.",
            |n| n.percentage_used,
        ),
        (
            "nook_disk_nvme_media_errors",
            "Unrecovered data integrity errors.",
            |n| n.media_errors,
        ),
    ] {
        o.help(name, help);
        for (disk, r) in &read {
            if let Some(n) = &r.nvme {
                o.sample(name, &[("disk", disk)], f(n));
            }
        }
    }

    let workloads = workloads.unwrap_or_default();
    o.help("nook_workload_info", "Workloads and what each is doing.");
    for w in workloads {
        o.sample(
            "nook_workload_info",
            &[
                ("workload", &w.name),
                ("image", &w.image),
                ("digest", &w.digest),
                ("state", w.status.state.name()),
            ],
            1,
        );
    }
    o.help("nook_workload_running", "1 if the workload is running.");
    for w in workloads {
        o.sample(
            "nook_workload_running",
            &[("workload", &w.name)],
            u8::from(w.status.state == State::Running),
        );
    }
    o.help(
        "nook_workload_restarts",
        "How often the workload was started again after it stopped by itself. Starts over when it is started on purpose.",
    );
    for w in workloads {
        o.sample(
            "nook_workload_restarts",
            &[("workload", &w.name)],
            w.status.restarts,
        );
    }

    o.help(
        "nook_workload_memory_bytes",
        "Memory the workload uses, its page cache included.",
    );
    for w in workloads {
        if let Some(n) = w.status.memory {
            o.sample("nook_workload_memory_bytes", &[("workload", &w.name)], n);
        }
    }

    o.help(
        "nook_snapshot_policy_failures",
        "Datasets whose snapshots the policies can't take or delete.",
    );
    o.sample("nook_snapshot_policy_failures", &[], snapshots_failing);

    o.help(
        "nook_collector_error",
        "1 if collecting from this source failed on this scrape.",
    );
    for (source, v) in errors {
        o.sample("nook_collector_error", &[("source", source)], v);
    }
    o.0
}

#[cfg(test)]
mod tests {
    use nook_disks::fake::FakeInventory;
    use nook_zfs::CreatePool;
    use nook_zfs::fake::FakeZfs;

    use super::*;

    #[test]
    fn renders_pools_disks_and_spares() {
        let inv = FakeInventory::new(vec![
            (FakeInventory::disk("sda", "0x1", "A\"x", 1 << 30), vec![]),
            (FakeInventory::disk("sdb", "0x2", "B", 1 << 30), vec![]),
        ]);
        let zfs = FakeZfs::new();
        zfs.create_pool(&CreatePool {
            name: "tank".into(),
            vdev_type: Some("mirror".into()),
            devices: vec!["/dev/disk/by-id/wwn-0x1".into()],
            spares: vec!["/dev/sdb".into()],
            properties: Default::default(),
            root_properties: Default::default(),
        })
        .unwrap();
        zfs.set_health("tank", "DEGRADED");
        let m = render(&inv, &zfs, &BTreeMap::new(), Some(&[]), 0, "0.1.0");
        for line in [
            "nook_pool_healthy{pool=\"tank\"} 0",
            "nook_pool_spares_available{pool=\"tank\"} 1",
            "nook_vdev_healthy{pool=\"tank\",vdev=\"/dev/disk/by-id/wwn-0x1\",state=\"ONLINE\"} 1",
            "nook_vdev_errors{pool=\"tank\",vdev=\"/dev/sdb\",type=\"checksum\"} 0",
            "nook_disk_info{disk=\"sda\",wwn=\"0x1\",serial=\"A\\\"x\",model=\"FAKE\",pool=\"tank\"} 1",
            "nook_collector_error{source=\"zfs\"} 0",
        ] {
            assert!(m.contains(line), "missing {line}\n{m}");
        }
    }

    #[test]
    fn renders_scrub_state() {
        let inv = FakeInventory::new(vec![]);
        let zfs = FakeZfs::new();
        for (name, dev) in [
            ("tank", "/dev/sda"),
            ("fresh", "/dev/sdb"),
            ("busy", "/dev/sdc"),
        ] {
            zfs.create_pool(&CreatePool {
                name: name.into(),
                vdev_type: None,
                devices: vec![dev.into()],
                spares: Vec::new(),
                properties: Default::default(),
                root_properties: Default::default(),
            })
            .unwrap();
        }
        let scan = |function: &str, state: &str, end: u64, issued: u64| nook_zfs::Scan {
            function: function.into(),
            state: state.into(),
            start_time: 100,
            end_time: end,
            to_examine: 400,
            issued,
            errors: 2,
        };
        zfs.set_scan("tank", Some(scan("SCRUB", "FINISHED", 1_800_000_000, 400)));
        zfs.set_scan("busy", Some(scan("RESILVER", "SCANNING", 0, 100)));
        let m = render(&inv, &zfs, &BTreeMap::new(), Some(&[]), 0, "0.1.0");
        for line in [
            "nook_pool_last_scrub_end_timestamp_seconds{pool=\"tank\"} 1800000000",
            "nook_pool_scrub_in_progress{pool=\"tank\"} 0",
            "nook_pool_resilver_in_progress{pool=\"busy\"} 1",
            "nook_pool_scan_progress_ratio{pool=\"busy\",function=\"RESILVER\"} 0.25",
            "nook_pool_scan_errors{pool=\"tank\",function=\"SCRUB\"} 2",
            "nook_pool_scrub_in_progress{pool=\"fresh\"} 0",
        ] {
            assert!(m.contains(line), "missing {line}\n{m}");
        }
        for absent in [
            "nook_pool_last_scrub_end_timestamp_seconds{pool=\"fresh\"}",
            "nook_pool_last_scrub_end_timestamp_seconds{pool=\"busy\"}",
            "nook_pool_scan_progress_ratio{pool=\"tank\"",
        ] {
            assert!(!m.contains(absent), "unexpected {absent}\n{m}");
        }
    }

    #[test]
    fn renders_smart_readings() {
        let inv = FakeInventory::new(vec![
            (FakeInventory::disk("sda", "0x1", "A", 1 << 30), vec![]),
            (FakeInventory::disk("nvme0n1", "0x2", "B", 1 << 30), vec![]),
            (FakeInventory::disk("sdc", "0x3", "C", 1 << 30), vec![]),
        ]);
        let zfs = FakeZfs::new();
        let smart = BTreeMap::from([
            (
                "sda".to_string(),
                Reading {
                    passed: Some(true),
                    temperature_celsius: Some(34),
                    power_on_hours: Some(100),
                    ata: BTreeMap::from([(5, ("Reallocated_Sector_Ct".to_string(), 3))]),
                    nvme: None,
                },
            ),
            (
                "nvme0n1".to_string(),
                Reading {
                    passed: Some(false),
                    nvme: Some(crate::smart::Nvme {
                        critical_warning: 4,
                        available_spare: 100,
                        percentage_used: 7,
                        media_errors: 0,
                    }),
                    ..Reading::default()
                },
            ),
        ]);
        let m = render(&inv, &zfs, &smart, Some(&[]), 0, "0.1.0");
        for line in [
            "nook_disk_smart_available{disk=\"sda\"} 1",
            "nook_disk_smart_available{disk=\"sdc\"} 0",
            "nook_disk_smart_passed{disk=\"nvme0n1\"} 0",
            "nook_disk_temperature_celsius{disk=\"sda\"} 34",
            "nook_disk_ata_attribute_raw{disk=\"sda\",id=\"5\",name=\"Reallocated_Sector_Ct\"} 3",
            "nook_disk_nvme_critical_warning{disk=\"nvme0n1\"} 4",
            "nook_disk_nvme_percentage_used{disk=\"nvme0n1\"} 7",
        ] {
            assert!(m.contains(line), "missing {line}\n{m}");
        }
        assert!(!m.contains("nook_disk_temperature_celsius{disk=\"sdc\"}"));
    }

    #[test]
    fn renders_workloads() {
        let (inv, zfs) = (FakeInventory::new(vec![]), FakeZfs::new());
        let workload = |name: &str, state, restarts| WorkloadInfo {
            name: name.into(),
            image: "ghcr.io/a/b:1".into(),
            digest: "sha256:1".into(),
            status: crate::workloads::Status {
                state,
                since: None,
                restarts,
                memory: (state == State::Running).then_some(4096),
            },
        };
        let all = [
            workload("web", State::Running, 0),
            workload("files", State::Retrying, 3),
        ];
        let m = render(&inv, &zfs, &BTreeMap::new(), Some(&all), 2, "0.1.0");
        for line in [
            "nook_workload_info{workload=\"files\",image=\"ghcr.io/a/b:1\",digest=\"sha256:1\",state=\"retrying\"} 1",
            "nook_workload_running{workload=\"web\"} 1",
            "nook_workload_running{workload=\"files\"} 0",
            "nook_workload_restarts{workload=\"files\"} 3",
            "nook_workload_memory_bytes{workload=\"web\"} 4096",
            "nook_snapshot_policy_failures 2",
            "nook_collector_error{source=\"workloads\"} 0",
        ] {
            assert!(m.contains(line), "missing {line}\n{m}");
        }
        let m = render(&inv, &zfs, &BTreeMap::new(), None, 0, "0.1.0");
        assert!(m.contains("nook_collector_error{source=\"workloads\"} 1"));
    }
}
