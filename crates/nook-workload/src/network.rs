//! A network of the workload's own, joined to the host's by one link, or the
//! host's itself.
//!
//! The namespace belongs to the host, so nothing in the container, not even
//! its root, can change how it is set up. The firewall is in place before the
//! link is, and the link before the host forwards anything.

use std::fs::{self, File};
use std::io::Write;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, ensure};
use nix::sched::{CloneFlags, setns};
use nook_config::{Capability, Deployment, ID_BASE, Port, Protocol, Workload, WorkloadNetwork};
use nook_oci::GATEWAY;

use crate::image::read;
use crate::linux::Paths;
use crate::mounts::command;
use crate::run::IDS;

/// Set aside for testing network equipment (RFC 2544), so no real network has it.
const SUBNET: &str = "198.18.0.0/15";
/// Unique local addresses (RFC 4193). They never leave the host, so it doesn't
/// matter that every Nook host uses the same ones.
const SUBNET6: &str = "fd4e:6f6f:6b77::/64";
/// The host's address on every container's link.
const GATEWAY6: &str = "fe80::1";
/// How neighbours find each other's hardware address, as ARP does for IPv4.
const NEIGHBOURS: &str = "icmpv6 type { nd-neighbor-solicit, nd-neighbor-advert }";
/// Every workload's link, by its name on the host.
const LINKS: &str = "\"nook-w*\"";
/// The only name of the link in the container.
pub const CONTAINER_LINK: &str = "eth0";

/// What tells one workload's network from another's. Follows from its IDs,
/// which no two workloads share.
#[derive(Debug, PartialEq, Eq)]
struct Link {
    /// Its name on the host.
    name: String,
    /// The container's addresses.
    address: Ipv4Addr,
    /// None if the workload has IPv6 turned off.
    address6: Option<Ipv6Addr>,
}

impl Link {
    fn new(id_base: u32, ipv6: bool) -> anyhow::Result<Self> {
        let offset = id_base
            .checked_sub(ID_BASE)
            .filter(|o| o % IDS == 0)
            .with_context(|| format!("{id_base} is not a workload's first ID"))?;
        let n = offset / IDS;
        Ok(Self {
            name: format!("nook-w{n}"),
            address: Ipv4Addr::from_bits(Ipv4Addr::new(198, 18, 0, 1).to_bits() + n),
            address6: ipv6.then(|| {
                let first = Ipv6Addr::new(0xfd4e, 0x6f6f, 0x6b77, 0, 0, 0, 0, 1);
                Ipv6Addr::from_bits(first.to_bits() + u128::from(n))
            }),
        })
    }
}

/// The container's `/etc/resolv.conf` on the host's network, where the resolver
/// is at another address than the one packed in images.
pub const HOST_RESOLVER: &str = "nameserver 127.0.0.53\n";

/// The container's `/etc/hosts`. Many programs look their own name up, and
/// without it here wait for a DNS server that doesn't know it.
pub fn hosts(workload: &Workload, id_base: u32) -> anyhow::Result<String> {
    let name = &workload.name;
    let own = match workload.network {
        WorkloadNetwork::Private => {
            let link = Link::new(id_base, workload.ipv6)?;
            let own6 = link.address6.map(|a| format!("{a} {name}\n"));
            format!("{} {name}\n{}", link.address, own6.unwrap_or_default())
        }
        WorkloadNetwork::Host => format!("127.0.1.1 {name}\n"),
    };
    Ok(format!("127.0.0.1 localhost\n::1 localhost\n{own}"))
}

/// What holds for all workloads: the host routes for them and nobody else, and
/// they reach nothing of the host's but its DNS resolver.
fn shared_rules() -> String {
    format!(
        "table inet nook
flush table inet nook
table inet nook {{
  chain forward {{
    type filter hook forward priority filter; policy drop;
    iifname {LINKS} accept
    oifname {LINKS} accept
  }}
  chain input {{
    type filter hook input priority filter; policy accept;
    iifname {LINKS} ct state established,related accept
    iifname {LINKS} ip daddr {GATEWAY} udp dport 53 accept
    iifname {LINKS} ip daddr {GATEWAY} tcp dport 53 accept
    iifname {LINKS} {NEIGHBOURS} accept
    iifname {LINKS} drop
    iifname != \"lo\" ip daddr {SUBNET} drop
    iifname != \"lo\" ip6 daddr {SUBNET6} drop
  }}
}}
"
    )
}

/// What makes a table go away, whether or not it is there.
fn no_table(table: &str) -> String {
    format!("table inet {table}\ndelete table inet {table}\n")
}

/// A workload's own rules. A packet passes only if no table drops it, so these
/// can't allow what [`shared_rules`] doesn't.
fn rules(table: &str, link: &Link, ports: &[Port]) -> String {
    let Link {
        name,
        address,
        address6,
    } = link;
    // Nobody on the LAN can be answered from behind a link-local address.
    let ports = |from: &str, from6: &str| -> String {
        ports.iter().map(|p| {
            let protocol = match p.protocol {
                Protocol::Tcp => "tcp",
                Protocol::Udp => "udp",
            };
            let to = format!("fib daddr type local {protocol} dport {} dnat", p.host);
            let container = p.container;
            let mut rules =
                format!("    {from}ip daddr != {SUBNET} {to} ip to {address}:{container}\n");
            if let Some(a) = address6 {
                rules += &format!("    {from6}ip6 daddr != {{ {SUBNET6}, fe80::/10 }} {to} ip6 to [{a}]:{container}\n");
            }
            rules
        })
        .collect()
    };
    let outside = ports("", "");
    let host = ports("ip daddr != 127.0.0.0/8 ", "ip6 daddr != ::1 ");
    let (source6, workloads6) = match address6 {
        Some(a) => (
            format!(
                "    iifname \"{name}\" {NEIGHBOURS} accept
    iifname \"{name}\" ip6 saddr != {a} drop\n"
            ),
            format!(
                "    ip6 daddr {a} ct status dnat accept
    ip6 daddr {a} meta skuid >= {ID_BASE} drop\n"
            ),
        ),
        None => (
            format!("    iifname \"{name}\" meta nfproto ipv6 drop\n"),
            String::new(),
        ),
    };
    // Workloads that use another's port, or their own, through the host's
    // address would otherwise get answers from an address they never asked.
    // What the host and workloads on its network send goes through `output`.
    format!(
        "{}table inet {table} {{
  chain source {{
    type filter hook prerouting priority raw; policy accept;
    iifname \"{name}\" ip saddr != {address} drop
{source6}  }}
  chain forward {{
    type filter hook forward priority filter; policy accept;
    oifname \"{name}\" ct state established,related accept
    oifname \"{name}\" ct status dnat accept
    oifname \"{name}\" drop
  }}
  chain prerouting {{
    type nat hook prerouting priority dstnat; policy accept;
{outside}  }}
  chain output {{
    type nat hook output priority -100; policy accept;
{host}  }}
  chain workloads {{
    type filter hook output priority filter; policy accept;
    ip daddr {address} ct status dnat accept
    ip daddr {address} meta skuid >= {ID_BASE} drop
{workloads6}  }}
  chain postrouting {{
    type nat hook postrouting priority srcnat; policy accept;
    iifname \"{name}\" oifname != {LINKS} masquerade
    iifname {LINKS} oifname \"{name}\" ct status dnat masquerade
  }}
}}
",
        no_table(table)
    )
}

/// Load `rules`, all at once or not at all.
fn nft(rules: &str) -> anyhow::Result<()> {
    let mut child = Command::new("nft")
        .args(["-f", "-"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("run nft")?;
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(rules.as_bytes())?;
    let out = child.wait_with_output()?;
    ensure!(
        out.status.success(),
        "nft: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}

/// The name of the workload's namespace and of its table.
fn own(paths: &Paths) -> String {
    format!("nook-{}", paths.name)
}

fn namespace(paths: &Paths) -> PathBuf {
    Path::new("/run/netns").join(own(paths))
}

/// Let the kernel forward IPv6, unless the host has it turned off.
fn forward_ipv6() -> anyhow::Result<bool> {
    let conf = Path::new("/proc/sys/net/ipv6/conf");
    let is = |path: &Path, value: &str| fs::read_to_string(path).is_ok_and(|v| v.trim() == value);
    if !is(&conf.join("default/disable_ipv6"), "0") {
        return Ok(false);
    }
    // A host that forwards doesn't listen to routers, so one whose kernel does
    // that itself would lose its own addresses.
    for link in fs::read_dir(conf)? {
        let accept = link?.path().join("accept_ra");
        if is(&accept, "1") {
            fs::write(&accept, "2").with_context(|| accept.display().to_string())?;
        }
    }
    fs::write(conf.join("all/forwarding"), "1").context("turn on IPv6 forwarding")?;
    Ok(true)
}

pub fn connect(paths: &Paths) -> anyhow::Result<()> {
    disconnect(paths)?;
    let Deployment {
        workload, id_base, ..
    } = read(&paths.deployment)?;
    if workload.network == WorkloadNetwork::Host {
        // The workload's unit joins whatever network has this name.
        let this = std::process::id().to_string();
        return command("ip", &["netns", "attach", &own(paths), &this]);
    }
    let link = Link::new(id_base, workload.ipv6)?;
    let Link {
        name,
        address,
        address6,
    } = &link;
    let (own, address) = (own(paths), format!("{address}/32"));
    let gateway = format!("{GATEWAY}/32");

    nft(&shared_rules())?;
    nft(&rules(&own, &link, &workload.ports))?;
    let ip = |args: &str| command("ip", &args.split(' ').collect::<Vec<_>>());
    // The kernel removes a link a while after its namespace.
    if Path::new("/sys/class/net").join(name).exists() {
        ip(&format!("link delete {name}"))?;
    }
    // Kernels with tunnels built in otherwise put one of each kind in it.
    fs::write("/proc/sys/net/core/fb_tunnels_only_for_init_net", "1")
        .context("keep tunnels out of new networks")?;
    ip(&format!("netns add {own}"))?;
    ip(&format!(
        "link add {name} type veth peer name {CONTAINER_LINK} netns {own}"
    ))?;
    ip(&format!("address add {gateway} dev {name}"))?;
    ip(&format!("link set {name} up"))?;
    ip(&format!("route add {address} dev {name}"))?;
    for args in [
        "link set lo up",
        &format!("address add {address} dev {CONTAINER_LINK}"),
        &format!("link set {CONTAINER_LINK} up"),
        &format!("route add {gateway} dev {CONTAINER_LINK}"),
        &format!("route add default via {GATEWAY}"),
    ] {
        ip(&format!("-n {own} {args}"))?;
    }
    fs::write("/proc/sys/net/ipv4/ip_forward", "1").context("turn on forwarding")?;
    if let Some(address6) = address6
        && forward_ipv6()?
    {
        // Nobody else is on the link, so there is no need to wait and see
        // whether an address is taken.
        for args in [
            format!("address add {GATEWAY6}/64 dev {name} nodad"),
            format!("route add {address6}/128 dev {name}"),
            format!("-n {own} address add {address6}/128 dev {CONTAINER_LINK} nodad"),
            format!("-n {own} route add default via {GATEWAY6} dev {CONTAINER_LINK}"),
        ] {
            ip(&args)?;
        }
    }

    // The capability itself means nothing here: the kernel wants it in the
    // namespace the network belongs to, the host's.
    if workload.capabilities.contains(&Capability::NetBindService) {
        setns(File::open(namespace(paths))?, CloneFlags::CLONE_NEWNET)
            .context("enter the workload's network")?;
        fs::write("/proc/sys/net/ipv4/ip_unprivileged_port_start", "0")
            .context("open the ports below 1024")?;
    }
    Ok(())
}

pub fn disconnect(paths: &Paths) -> anyhow::Result<()> {
    let own = own(paths);
    if namespace(paths).exists() {
        command("ip", &["netns", "delete", &own])?;
    }
    nft(&no_table(&own))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_workload_has_its_own_link() {
        let link = |n: u32| Link::new(ID_BASE + n * IDS, true).unwrap();
        assert_eq!(link(0).name, "nook-w0");
        assert_eq!(link(0).address, Ipv4Addr::new(198, 18, 0, 1));
        assert_eq!(link(0).address6.unwrap().to_string(), "fd4e:6f6f:6b77::1");
        assert_eq!(link(256).address, Ipv4Addr::new(198, 18, 1, 1));
        assert_eq!(
            link(256).address6.unwrap().to_string(),
            "fd4e:6f6f:6b77::101"
        );
        let last = link((u32::MAX - ID_BASE) / IDS);
        assert!(last.address < GATEWAY && last.name.len() < 16, "{last:?}");
        assert!(Link::new(0, true).is_err() && Link::new(ID_BASE + 1, true).is_err());
    }

    #[test]
    fn a_container_knows_its_own_name() {
        for (network, own) in [
            (
                r#""network": "private""#,
                "198.18.0.2 files\nfd4e:6f6f:6b77::2 files\n",
            ),
            (r#""ipv6": false"#, "198.18.0.2 files\n"),
            (r#""network": "host""#, "127.0.1.1 files\n"),
        ] {
            let workload = format!(r#"{{ "name": "files", "image": "a", {network} }}"#);
            assert_eq!(
                hosts(&serde_json::from_str(&workload).unwrap(), ID_BASE + IDS).unwrap(),
                format!("127.0.0.1 localhost\n::1 localhost\n{own}")
            );
        }
    }

    #[test]
    fn only_listed_ports_lead_to_the_container() {
        let port = |host, container, protocol| Port {
            host,
            container,
            protocol,
        };
        let link = Link::new(ID_BASE, true).unwrap();
        let r = rules(
            "nook-app",
            &link,
            &[port(8080, 80, Protocol::Tcp), port(53, 5353, Protocol::Udp)],
        );
        let dnat: Vec<_> = r
            .lines()
            .filter_map(|l| l.split_once("type local ").map(|(_, r)| r))
            .collect();
        assert_eq!(
            dnat,
            [
                "tcp dport 8080 dnat ip to 198.18.0.1:80",
                "tcp dport 8080 dnat ip6 to [fd4e:6f6f:6b77::1]:80",
                "udp dport 53 dnat ip to 198.18.0.1:5353",
                "udp dport 53 dnat ip6 to [fd4e:6f6f:6b77::1]:5353"
            ]
            .repeat(2),
            "from outside, and from the host itself"
        );
        assert!(!rules("nook-app", &link, &[]).contains("dnat ip"));

        let link = Link::new(ID_BASE, false).unwrap();
        let r = rules("nook-app", &link, &[port(8080, 80, Protocol::Tcp)]);
        assert!(
            r.contains("dnat ip to 198.18.0.1:80") && !r.contains("ip6"),
            "{r}"
        );
        assert!(
            r.contains("iifname \"nook-w0\" meta nfproto ipv6 drop"),
            "{r}"
        );
    }
}
