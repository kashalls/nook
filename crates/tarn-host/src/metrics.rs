//! Prometheus text exposition of pool and disk health.

use std::collections::BTreeMap;
use std::fmt::Write;

use tarn_disks::Inventory;
use tarn_zfs::{Vdev, Zfs};

fn esc(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

fn labels(pairs: &[(&str, &str)]) -> String {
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

/// Render metrics. Never fails: collection errors become `tarn_collector_error`.
pub fn render(inv: &dyn Inventory, zfs: &dyn Zfs, version: &str) -> String {
    let mut o = Out(String::new());
    o.help("tarn_build_info", "Build information.");
    o.sample("tarn_build_info", &[("version", version)], 1);

    let mut errors: BTreeMap<&str, u8> = [("zfs", 0), ("disks", 0)].into();

    let pools = zfs.pools().unwrap_or_else(|e| {
        tracing::warn!("metrics: list pools: {e}");
        errors.insert("zfs", 1);
        Vec::new()
    });

    let mut members = BTreeMap::new();
    o.help("tarn_pool_info", "Pool identity and current health.");
    for p in &pools {
        let guid = p.guid.to_string();
        o.sample(
            "tarn_pool_info",
            &[("pool", &p.name), ("guid", &guid), ("health", &p.health)],
            1,
        );
        for path in p.status.device_paths() {
            if let Some(d) = inv.disk_for_path(std::path::Path::new(path)) {
                members.insert(d, p.name.clone());
            }
        }
    }
    o.help("tarn_pool_healthy", "1 if the pool is ONLINE.");
    for p in &pools {
        o.sample(
            "tarn_pool_healthy",
            &[("pool", &p.name)],
            u8::from(p.health == "ONLINE"),
        );
    }
    for (name, help, f) in [
        (
            "tarn_pool_size_bytes",
            "Pool size.",
            (|p: &tarn_zfs::Pool| p.size) as fn(&tarn_zfs::Pool) -> u64,
        ),
        (
            "tarn_pool_allocated_bytes",
            "Space allocated in the pool.",
            |p| p.allocated,
        ),
        ("tarn_pool_free_bytes", "Free space in the pool.", |p| {
            p.free
        }),
        (
            "tarn_pool_read_only",
            "1 if the pool is imported read-only.",
            |p| u64::from(p.read_only),
        ),
        (
            "tarn_pool_spares_available",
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
            "tarn_pool_scrub_in_progress",
            "1 while the pool is scrubbing.",
            "SCRUB",
        ),
        (
            "tarn_pool_resilver_in_progress",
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
        "tarn_pool_last_scrub_end_timestamp_seconds",
        "When the pool's last scrub finished. Missing if unknown: never scrubbed, or resilvered since.",
    );
    for (pool, s) in &scans {
        if let Some(s) = s
            .as_ref()
            .filter(|s| s.function == "SCRUB" && s.state == "FINISHED")
        {
            o.sample(
                "tarn_pool_last_scrub_end_timestamp_seconds",
                &[("pool", pool)],
                s.end_time,
            );
        }
    }
    o.help(
        "tarn_pool_scan_errors",
        "Errors the pool's latest scrub or resilver ran into.",
    );
    for (pool, s) in &scans {
        if let Some(s) = s {
            o.sample(
                "tarn_pool_scan_errors",
                &[("pool", pool), ("function", &s.function)],
                s.errors,
            );
        }
    }
    o.help(
        "tarn_pool_scan_progress_ratio",
        "How much of a running scrub or resilver is done, from 0 to 1.",
    );
    for (pool, s) in &scans {
        if let Some(s) = s
            .as_ref()
            .filter(|s| s.state == "SCANNING" && s.to_examine > 0)
        {
            let ratio = s.issued as f64 / s.to_examine as f64;
            o.sample(
                "tarn_pool_scan_progress_ratio",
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
        "tarn_vdev_healthy",
        "1 if the device is ONLINE, or an available or in-use spare.",
    );
    for (pool, v) in &leaves {
        o.sample(
            "tarn_vdev_healthy",
            &[("pool", pool), ("vdev", &v.name), ("state", &v.state)],
            u8::from(HEALTHY_LEAF.contains(&v.state.as_str())),
        );
    }
    o.help(
        "tarn_vdev_errors",
        "Error counters since the pool was imported or cleared.",
    );
    for (pool, v) in &leaves {
        for (kind, n) in [
            ("read", v.read_errors),
            ("write", v.write_errors),
            ("checksum", v.checksum_errors),
        ] {
            o.sample(
                "tarn_vdev_errors",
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
        "tarn_disk_info",
        "Attached disks and the pool each belongs to.",
    );
    for d in &disks {
        o.sample(
            "tarn_disk_info",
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
    o.help("tarn_disk_size_bytes", "Disk size.");
    for d in &disks {
        o.sample("tarn_disk_size_bytes", &[("disk", &d.name)], d.size_bytes);
    }

    o.help(
        "tarn_collector_error",
        "1 if collecting from this source failed on this scrape.",
    );
    for (source, v) in errors {
        o.sample("tarn_collector_error", &[("source", source)], v);
    }
    o.0
}

#[cfg(test)]
mod tests {
    use tarn_disks::fake::FakeInventory;
    use tarn_zfs::CreatePool;
    use tarn_zfs::fake::FakeZfs;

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
        let m = render(&inv, &zfs, "0.1.0");
        for line in [
            "tarn_pool_healthy{pool=\"tank\"} 0",
            "tarn_pool_spares_available{pool=\"tank\"} 1",
            "tarn_vdev_healthy{pool=\"tank\",vdev=\"/dev/disk/by-id/wwn-0x1\",state=\"ONLINE\"} 1",
            "tarn_vdev_errors{pool=\"tank\",vdev=\"/dev/sdb\",type=\"checksum\"} 0",
            "tarn_disk_info{disk=\"sda\",wwn=\"0x1\",serial=\"A\\\"x\",model=\"FAKE\",pool=\"tank\"} 1",
            "tarn_collector_error{source=\"zfs\"} 0",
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
        let scan = |function: &str, state: &str, end: u64, issued: u64| tarn_zfs::Scan {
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
        let m = render(&inv, &zfs, "0.1.0");
        for line in [
            "tarn_pool_last_scrub_end_timestamp_seconds{pool=\"tank\"} 1800000000",
            "tarn_pool_scrub_in_progress{pool=\"tank\"} 0",
            "tarn_pool_resilver_in_progress{pool=\"busy\"} 1",
            "tarn_pool_scan_progress_ratio{pool=\"busy\",function=\"RESILVER\"} 0.25",
            "tarn_pool_scan_errors{pool=\"tank\",function=\"SCRUB\"} 2",
            "tarn_pool_scrub_in_progress{pool=\"fresh\"} 0",
        ] {
            assert!(m.contains(line), "missing {line}\n{m}");
        }
        for absent in [
            "tarn_pool_last_scrub_end_timestamp_seconds{pool=\"fresh\"}",
            "tarn_pool_last_scrub_end_timestamp_seconds{pool=\"busy\"}",
            "tarn_pool_scan_progress_ratio{pool=\"tank\"",
        ] {
            assert!(!m.contains(absent), "unexpected {absent}\n{m}");
        }
    }
}
