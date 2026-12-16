//! A network of the workload's own, joined to the host's by one link, or the
//! host's itself.
//!
//! The namespace belongs to the host, so nothing in the container, not even
//! its root, can change how it is set up. The firewall is in place before the
//! link is, and the link before the host forwards anything.

use std::fs::{self, File};
use std::io::Write;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, ensure};
use nix::sched::{CloneFlags, setns};
use tarn_config::{Capability, Deployment, ID_BASE, Port, Protocol, WorkloadNetwork};
use tarn_oci::GATEWAY;

use crate::image::read;
use crate::linux::Paths;
use crate::mounts::command;
use crate::run::IDS;

/// Set aside for testing network equipment (RFC 2544), so no real network has it.
const SUBNET: &str = "198.18.0.0/15";
/// Every workload's link, by its name on the host.
const LINKS: &str = "\"tarn-w*\"";
/// The only name of the link in the container.
pub const CONTAINER_LINK: &str = "eth0";

/// What tells one workload's network from another's. Follows from its IDs,
/// which no two workloads share.
#[derive(Debug, PartialEq, Eq)]
struct Link {
    /// Its name on the host.
    name: String,
    /// The container's address.
    address: Ipv4Addr,
}

impl Link {
    fn new(id_base: u32) -> anyhow::Result<Self> {
        let offset = id_base
            .checked_sub(ID_BASE)
            .filter(|o| o % IDS == 0)
            .with_context(|| format!("{id_base} is not a workload's first ID"))?;
        let n = offset / IDS;
        Ok(Self {
            name: format!("tarn-w{n}"),
            address: Ipv4Addr::from_bits(Ipv4Addr::new(198, 18, 0, 1).to_bits() + n),
        })
    }
}

/// The container's `/etc/resolv.conf` on the host's network, where the resolver
/// is at another address than the one packed in images.
pub const HOST_RESOLVER: &str = "nameserver 127.0.0.53\n";

/// The container's `/etc/hosts`. Many programs look their own name up, and
/// without it here wait for a DNS server that doesn't know it.
pub fn hosts(network: WorkloadNetwork, name: &str, id_base: u32) -> anyhow::Result<String> {
    let address = match network {
        WorkloadNetwork::Private => Link::new(id_base)?.address,
        WorkloadNetwork::Host => Ipv4Addr::new(127, 0, 1, 1),
    };
    Ok(format!(
        "127.0.0.1 localhost\n::1 localhost\n{address} {name}\n"
    ))
}

/// What holds for all workloads: the host routes for them and nobody else, and
/// they reach nothing of the host's but its DNS resolver.
fn shared_rules() -> String {
    format!(
        "table inet tarn
flush table inet tarn
table inet tarn {{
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
    iifname {LINKS} drop
    iifname != \"lo\" ip daddr {SUBNET} drop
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
    let Link { name, address } = link;
    let ports = |from: &str| -> String {
        ports.iter().map(|p| {
            let protocol = match p.protocol {
                Protocol::Tcp => "tcp",
                Protocol::Udp => "udp",
            };
            format!(
                "    {from}ip daddr != {SUBNET} fib daddr type local {protocol} dport {} dnat ip to {address}:{}\n",
                p.host, p.container
            )
        })
        .collect()
    };
    let (outside, host) = (ports(""), ports("ip daddr != 127.0.0.0/8 "));
    // Workloads that use another's port, or their own, through the host's
    // address would otherwise get answers from an address they never asked.
    // What the host and workloads on its network send goes through `output`.
    format!(
        "{}table inet {table} {{
  chain source {{
    type filter hook prerouting priority raw; policy accept;
    iifname \"{name}\" meta nfproto ipv6 drop
    iifname \"{name}\" ip saddr != {address} drop
  }}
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
  }}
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
    format!("tarn-{}", paths.name)
}

fn namespace(paths: &Paths) -> PathBuf {
    Path::new("/run/netns").join(own(paths))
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
    let link = Link::new(id_base)?;
    let Link { name, address } = &link;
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
        let link = |n: u32| Link::new(ID_BASE + n * IDS).unwrap();
        assert_eq!(link(0).name, "tarn-w0");
        assert_eq!(link(0).address, Ipv4Addr::new(198, 18, 0, 1));
        assert_eq!(link(256).address, Ipv4Addr::new(198, 18, 1, 1));
        let last = link((u32::MAX - ID_BASE) / IDS);
        assert!(last.address < GATEWAY && last.name.len() < 16, "{last:?}");
        assert!(Link::new(0).is_err() && Link::new(ID_BASE + 1).is_err());
    }

    #[test]
    fn a_container_knows_its_own_name() {
        assert_eq!(
            hosts(WorkloadNetwork::Private, "files", ID_BASE + IDS).unwrap(),
            "127.0.0.1 localhost\n::1 localhost\n198.18.0.2 files\n"
        );
        assert_eq!(
            hosts(WorkloadNetwork::Host, "files", ID_BASE + IDS).unwrap(),
            "127.0.0.1 localhost\n::1 localhost\n127.0.1.1 files\n"
        );
    }

    #[test]
    fn only_listed_ports_lead_to_the_container() {
        let port = |host, container, protocol| Port {
            host,
            container,
            protocol,
        };
        let link = Link::new(ID_BASE).unwrap();
        let r = rules(
            "tarn-app",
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
                "udp dport 53 dnat ip to 198.18.0.1:5353"
            ]
            .repeat(2),
            "from outside, and from the host itself"
        );
        assert!(!rules("tarn-app", &link, &[]).contains("dnat ip to"));
    }
}
