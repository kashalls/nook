//! Load, memory and network figures from /proc and /sys, for the `System` RPC
//! and the console.

use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::Path;

use tarn_api::v1alpha1::{Interface, SystemResponse};

fn read(root: &Path, path: &str) -> String {
    std::fs::read_to_string(root.join(path)).unwrap_or_default()
}

/// Busy and total ticks from the aggregate `cpu` line of /proc/stat, and the
/// number of CPUs.
pub fn parse_stat(stat: &str) -> (u64, u64, u32) {
    let mut ticks = (0, 0);
    let mut cpus = 0;
    for line in stat.lines() {
        let mut f = line.split_whitespace();
        match f.next() {
            Some("cpu") => {
                // user nice system idle iowait irq softirq steal; guest time is
                // already counted in user.
                let v: Vec<u64> = f.take(8).filter_map(|x| x.parse().ok()).collect();
                let total: u64 = v.iter().sum();
                let idle = v.get(3).copied().unwrap_or(0) + v.get(4).copied().unwrap_or(0);
                ticks = (total - idle, total);
            }
            Some(c) if c.starts_with("cpu") => cpus += 1,
            _ => {}
        }
    }
    (ticks.0, ticks.1, cpus)
}

/// MemTotal and MemAvailable from /proc/meminfo, in bytes.
pub fn parse_meminfo(meminfo: &str) -> (u64, u64) {
    let kib = |key: &str| {
        meminfo
            .lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))
            .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
            .unwrap_or(0)
            * 1024
    };
    (kib("MemTotal"), kib("MemAvailable"))
}

/// The three load averages and the number of tasks from /proc/loadavg.
pub fn parse_loadavg(loadavg: &str) -> ([f64; 3], u32) {
    let f: Vec<&str> = loadavg.split_whitespace().collect();
    let load = |i: usize| f.get(i).and_then(|v| v.parse().ok()).unwrap_or(0.0);
    let tasks = f
        .get(3)
        .and_then(|v| v.split_once('/')?.1.parse().ok())
        .unwrap_or(0);
    ([load(0), load(1), load(2)], tasks)
}

/// Default gateways, as "ADDRESS (INTERFACE)", from /proc/net/route and
/// /proc/net/ipv6_route.
pub fn parse_gateways(route: &str, ipv6_route: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in route.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        let [iface, dest, gw, _, _, _, _, mask, ..] = f[..] else {
            continue;
        };
        if dest != "00000000" || mask != "00000000" {
            continue;
        }
        if let Ok(gw) = u32::from_str_radix(gw, 16) {
            // The kernel prints the address in host byte order.
            out.push(format!("{} ({iface})", Ipv4Addr::from(gw.to_le_bytes())));
        }
    }
    for line in ipv6_route.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        let [dest, prefix, _, _, next_hop, .., iface] = f[..] else {
            continue;
        };
        if dest.chars().any(|c| c != '0') || prefix != "00" || iface == "lo" {
            continue;
        }
        if let Ok(hop) = u128::from_str_radix(next_hop, 16)
            && hop != 0
        {
            out.push(format!("{} ({iface})", Ipv6Addr::from(hop)));
        }
    }
    out
}

/// The nameservers in a resolv.conf.
pub fn parse_resolv(resolv: &str) -> Vec<String> {
    resolv
        .lines()
        .filter_map(|l| l.strip_prefix("nameserver"))
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .collect()
}

fn dns(root: &Path) -> Vec<String> {
    // resolved's own upstream servers, rather than its local stub.
    let upstream = parse_resolv(&read(root, "run/systemd/resolve/resolv.conf"));
    if upstream.is_empty() {
        parse_resolv(&read(root, "etc/resolv.conf"))
    } else {
        upstream
    }
}

/// The kernel creates bond0, sit0 and the like whether or not anything uses them,
/// so an interface without hardware counts only when it isn't down. The links that
/// `tarn-workload` gives containers never do: nobody can connect to the host there.
fn interfaces(root: &Path) -> Vec<Interface> {
    let Ok(dir) = std::fs::read_dir(root.join("sys/class/net")) else {
        return Vec::new();
    };
    let mut out: Vec<Interface> = dir
        .flatten()
        // bonding_masters is a plain file.
        .filter(|e| e.path().is_dir())
        .filter(|e| {
            e.path().join("device").exists()
                || std::fs::read_to_string(e.path().join("operstate"))
                    .is_ok_and(|s| s.trim() != "down")
        })
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n != "lo" && !n.starts_with("tarn-w"))
        .map(|name| {
            let attr = |a: &str| {
                read(root, &format!("sys/class/net/{name}/{a}"))
                    .trim()
                    .to_string()
            };
            Interface {
                mac: attr("address"),
                state: attr("operstate"),
                speed_mbps: attr("speed").parse().unwrap_or(0),
                addresses: Vec::new(),
                rx_bytes: attr("statistics/rx_bytes").parse().unwrap_or(0),
                tx_bytes: attr("statistics/tx_bytes").parse().unwrap_or(0),
                name,
            }
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

#[cfg(unix)]
fn add_addresses(ifaces: &mut [Interface]) {
    let mut addrs = if_addrs::get_if_addrs().unwrap_or_default();
    addrs.sort_by_key(|a| (a.ip().is_ipv6(), a.ip()));
    for a in addrs {
        let (ip, prefix) = match &a.addr {
            if_addrs::IfAddr::V4(v) => (std::net::IpAddr::V4(v.ip), v.prefixlen),
            if_addrs::IfAddr::V6(v) => (std::net::IpAddr::V6(v.ip), v.prefixlen),
        };
        if !crate::console::reachable(&ip) {
            continue;
        }
        if let Some(i) = ifaces.iter_mut().find(|i| i.name == a.name) {
            i.addresses.push(format!("{ip}/{prefix}"));
        }
    }
}

#[cfg(not(unix))]
fn add_addresses(_: &mut [Interface]) {}

/// Everything but `problems`, read from the filesystem under `root`.
pub fn gather(root: &Path) -> SystemResponse {
    let (busy, total, cpus) = parse_stat(&read(root, "proc/stat"));
    let (memory_total, memory_available) = parse_meminfo(&read(root, "proc/meminfo"));
    let ([load1, load5, load15], tasks) = parse_loadavg(&read(root, "proc/loadavg"));
    let mut interfaces = interfaces(root);
    add_addresses(&mut interfaces);
    SystemResponse {
        uptime_secs: read(root, "proc/uptime")
            .split('.')
            .next()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0),
        cpus,
        cpu_model: read(root, "proc/cpuinfo")
            .lines()
            .find_map(|l| l.strip_prefix("model name")?.split_once(':'))
            .map(|(_, m)| m.trim().to_string())
            .unwrap_or_default(),
        cpu_busy_ticks: busy,
        cpu_total_ticks: total,
        memory_total,
        memory_available,
        load1,
        load5,
        load15,
        tasks,
        interfaces,
        gateways: parse_gateways(
            &read(root, "proc/net/route"),
            &read(root, "proc/net/ipv6_route"),
        ),
        dns: dns(root),
        problems: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat() {
        let s = "cpu  100 5 50 800 40 3 2 0 10 0\ncpu0 50 2 25 400 20 1 1 0 5 0\ncpu1 50 3 25 400 20 2 1 0 5 0\nintr 1 2\n";
        assert_eq!(parse_stat(s), (160, 1000, 2));
    }

    #[test]
    fn meminfo_and_load() {
        let m = "MemTotal:       32768000 kB\nMemFree:  100 kB\nMemAvailable:   16384000 kB\n";
        assert_eq!(parse_meminfo(m), (32_768_000 * 1024, 16_384_000 * 1024));
        assert_eq!(
            parse_loadavg("0.52 0.61 0.70 2/213 12345\n"),
            ([0.52, 0.61, 0.70], 213)
        );
    }

    #[test]
    fn gateways() {
        let v4 = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
                  enp1s0\t00000000\t010A0A0A\t0003\t0\t0\t1024\t00000000\t0\t0\t0\n\
                  enp1s0\t000A0A0A\t00000000\t0001\t0\t0\t1024\t00FFFFFF\t0\t0\t0\n";
        let v6 = "00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe800000000000000000000000000001 00000400 00000001 00000000 00000003 enp1s0\n\
                  00000000000000000000000000000000 00 00000000000000000000000000000000 00 00000000000000000000000000000000 ffffffff 00000001 00000000 00200200 lo\n\
                  fd000000000000000000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000001 00000000 00000001 enp1s0\n";
        assert_eq!(
            parse_gateways(v4, v6),
            ["10.10.10.1 (enp1s0)", "fe80::1 (enp1s0)"]
        );
    }

    #[test]
    fn resolv_and_sysfs() {
        assert_eq!(
            parse_resolv("# x\nnameserver 10.0.10.1\nnameserver  1.1.1.1\nsearch lan\n"),
            ["10.0.10.1", "1.1.1.1"]
        );
        let root = tempfile::tempdir().unwrap();
        let w = |p: &str, v: &str| {
            let p = root.path().join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, v).unwrap();
        };
        w("sys/class/net/lo/address", "00:00:00:00:00:00\n");
        w("sys/class/net/enp1s0/address", "52:54:00:12:34:56\n");
        w("sys/class/net/enp1s0/operstate", "up\n");
        w("sys/class/net/enp1s0/speed", "1000\n");
        w("sys/class/net/enp1s0/statistics/rx_bytes", "1234\n");
        w("sys/class/net/enp1s0/statistics/tx_bytes", "99\n");
        w("sys/class/net/enp2s0/device/vendor", "0x8086\n");
        w("sys/class/net/enp2s0/operstate", "down\n");
        w("sys/class/net/bond0/operstate", "down\n");
        w("sys/class/net/tarn-w0/operstate", "up\n");
        w("sys/class/net/bonding_masters", "bond0\n");
        w("etc/resolv.conf", "nameserver 127.0.0.53\n");
        w("run/systemd/resolve/resolv.conf", "nameserver 10.0.2.3\n");
        w("proc/uptime", "3600.25 100.0\n");
        let s = gather(root.path());
        assert_eq!(s.uptime_secs, 3600);
        assert_eq!(s.dns, ["10.0.2.3"]);
        let names: Vec<_> = s.interfaces.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["enp1s0", "enp2s0"]);
        let i = &s.interfaces[0];
        assert_eq!(
            (
                i.name.as_str(),
                i.mac.as_str(),
                i.state.as_str(),
                i.speed_mbps,
                i.rx_bytes,
                i.tx_bytes
            ),
            ("enp1s0", "52:54:00:12:34:56", "up", 1000, 1234, 99)
        );
    }
}
