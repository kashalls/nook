//! The status screen on a host's console: what someone at the machine needs to
//! reach it with tarnctl, and whether it is well.

use std::fmt::Write;
use std::net::IpAddr;

use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::PemObject;
use sha2::{Digest, Sha256};

pub struct Address {
    pub interface: String,
    pub ip: IpAddr,
}

pub struct PoolLine {
    pub name: String,
    pub health: String,
    pub size: u64,
    pub allocated: u64,
}

pub struct Status {
    pub version: Option<String>,
    pub hostname: String,
    pub uptime_secs: u64,
    pub addresses: Vec<Address>,
    pub api_port: u16,
    pub fingerprint: Result<String, String>,
    pub pools: Result<Vec<PoolLine>, String>,
    pub problems: Vec<String>,
}

/// Addresses someone on the network could use: no loopback or link-local ones.
pub fn reachable(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => !v4.is_loopback() && !v4.is_link_local(),
        IpAddr::V6(v6) => !v6.is_loopback() && (v6.segments()[0] & 0xffc0) != 0xfe80,
    }
}

/// The SHA-256 fingerprint of the first certificate in `pem`, as
/// `openssl x509 -noout -fingerprint -sha256` prints it.
pub fn fingerprint(pem: &[u8]) -> Result<String, String> {
    let cert = CertificateDer::pem_slice_iter(pem)
        .next()
        .ok_or("no certificate")?
        .map_err(|e| e.to_string())?;
    let digest = Sha256::digest(cert.as_ref());
    Ok(digest
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":"))
}

fn bytes(n: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

fn duration(secs: u64) -> String {
    let (d, h, m) = (secs / 86400, secs / 3600 % 24, secs / 60 % 60);
    match (d, h) {
        (0, 0) => format!("{m}m"),
        (0, _) => format!("{h}h {m}m"),
        _ => format!("{d}d {h}h"),
    }
}

fn endpoint(ip: &IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V4(v4) => format!("{v4}:{port}"),
        IpAddr::V6(v6) => format!("[{v6}]:{port}"),
    }
}

const LABEL: usize = 10;

/// Write `label` and the first of `lines`, then the rest indented under it.
fn section(out: &mut String, label: &str, lines: &[String]) {
    for (i, l) in lines.iter().enumerate() {
        let label = if i == 0 { label } else { "" };
        let _ = writeln!(out, "{label:LABEL$}{l}");
    }
}

pub fn render(s: &Status) -> String {
    let mut out = String::new();
    let version = s.version.as_deref().unwrap_or("(unknown version)");
    let _ = writeln!(
        out,
        "Tarn {version} on {}, up {}\n",
        s.hostname,
        duration(s.uptime_secs)
    );

    let mut status = vec![if s.problems.is_empty() {
        "healthy".to_string()
    } else {
        "NOT HEALTHY".to_string()
    }];
    status.extend(s.problems.iter().map(|p| format!("- {p}")));
    section(&mut out, "Status", &status);
    out.push('\n');

    let net: Vec<String> = if s.addresses.is_empty() {
        vec!["no address yet".to_string()]
    } else {
        let w = s
            .addresses
            .iter()
            .map(|a| a.interface.len())
            .max()
            .unwrap_or(0);
        s.addresses
            .iter()
            .map(|a| format!("{:w$}  {}", a.interface, a.ip))
            .collect()
    };
    section(&mut out, "Network", &net);
    if let Some(a) = s.addresses.first() {
        section(
            &mut out,
            "Connect",
            &[format!("tarnctl -e {}", endpoint(&a.ip, s.api_port))],
        );
    }
    let server = match &s.fingerprint {
        // 32 bytes as AB:CD:...: two lines of 16 fit an 80-column console.
        Ok(f) if f.len() == 95 => vec![
            format!("SHA-256 {}", &f[..47]),
            format!("        {}", &f[48..]),
        ],
        Ok(f) => vec![format!("SHA-256 {f}")],
        Err(e) => vec![format!("no certificate: {e}")],
    };
    section(&mut out, "Server", &server);
    out.push('\n');

    let pools = match &s.pools {
        Err(e) => vec![format!("can't list pools: {e}")],
        Ok(p) if p.is_empty() => vec!["none yet: apply a config with tarnctl".to_string()],
        Ok(p) => {
            let w = p.iter().map(|p| p.name.len()).max().unwrap_or(0);
            p.iter()
                .map(|p| {
                    format!(
                        "{:w$}  {:8}  {} of {} used",
                        p.name,
                        p.health,
                        bytes(p.allocated),
                        bytes(p.size)
                    )
                })
                .collect()
        }
    };
    section(&mut out, "Pools", &pools);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status() -> Status {
        Status {
            version: Some("0.1.0".into()),
            hostname: "tarn".into(),
            uptime_secs: 2 * 3600 + 13 * 60,
            addresses: vec![
                Address {
                    interface: "enp1s0".into(),
                    ip: "10.0.2.15".parse().unwrap(),
                },
                Address {
                    interface: "enp1s0".into(),
                    ip: "fd00::5".parse().unwrap(),
                },
            ],
            api_port: 51000,
            fingerprint: Ok(["AB"; 32].join(":")),
            pools: Ok(vec![PoolLine {
                name: "tank".into(),
                health: "ONLINE".into(),
                size: 4 << 40,
                allocated: 1 << 40,
            }]),
            problems: vec![],
        }
    }

    #[test]
    fn renders_a_healthy_host() {
        let ab = ["AB"; 16].join(":");
        assert_eq!(
            render(&status()),
            format!(
                "Tarn 0.1.0 on tarn, up 2h 13m

Status    healthy

Network   enp1s0  10.0.2.15
          enp1s0  fd00::5
Connect   tarnctl -e 10.0.2.15:51000
Server    SHA-256 {ab}
                  {ab}

Pools     tank  ONLINE    1.0 TiB of 4.0 TiB used
"
            )
        );
    }

    #[test]
    fn says_what_is_wrong() {
        let mut s = status();
        s.problems = vec!["pool tank isn't imported".into()];
        s.addresses.clear();
        s.pools = Ok(vec![]);
        s.fingerprint = Err("missing".into());
        let out = render(&s);
        assert!(out.contains("Status    NOT HEALTHY\n          - pool tank isn't imported\n"));
        assert!(out.contains("Network   no address yet\nServer    no certificate: missing\n"));
        assert!(out.contains("Pools     none yet"));
    }

    #[test]
    fn v6_endpoints_are_bracketed() {
        let mut s = status();
        s.addresses.remove(0);
        assert!(render(&s).contains("tarnctl -e [fd00::5]:51000"));
    }

    #[test]
    fn only_reachable_addresses_count() {
        for ip in ["127.0.0.1", "::1", "169.254.1.1", "fe80::1"] {
            assert!(!reachable(&ip.parse().unwrap()), "{ip}");
        }
        for ip in ["10.0.0.5", "fd00::5", "2001:db8::1"] {
            assert!(reachable(&ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn fingerprints_match_openssl() {
        let pem = "-----BEGIN CERTIFICATE-----\nAAEC\n-----END CERTIFICATE-----\n";
        // sha256 of the bytes 00 01 02
        assert_eq!(
            fingerprint(pem.as_bytes()).unwrap(),
            "AE:4B:32:80:E5:6E:2F:AF:83:F4:14:A6:E3:DA:BE:9D:5F:BE:18:97:65:44:C0:5F:ED:12:1A:CC:B8:5B:53:FC"
        );
        assert!(fingerprint(b"").is_err());
    }

    #[test]
    fn durations_are_short() {
        assert_eq!(duration(59), "0m");
        assert_eq!(duration(3 * 86400 + 5 * 3600), "3d 5h");
    }
}
