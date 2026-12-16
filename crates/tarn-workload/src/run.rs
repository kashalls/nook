//! Starting the container runtime without root.
//!
//! The runtimes have had bugs that let an image reach files of the host's. So
//! `crun` starts in a user namespace where root is an unprivileged user of the
//! host, in a mount namespace systemd made that holds only `/usr` and the
//! workload's bundle.

use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::{env, fs, io};

use anyhow::{Context, ensure};
use nix::sched::{CloneFlags, unshare};
use nix::unistd::{Gid, Uid, setgroups, setresgid, setresuid};

use crate::linux::Paths;
use crate::network::CONTAINER_LINK;

/// How many user and group IDs each workload has.
pub const IDS: u32 = 1 << 16;
/// In the bundle of a workload that is meant to have the host's network.
pub const HOST_NETWORK: &str = "host-network";
/// A directory of the unit's own, writable by anyone in it.
const STATE: &str = "/state";

fn mapping(base: u32) -> String {
    format!("0 {base} {IDS}")
}

pub fn run(paths: &Paths) -> anyhow::Result<()> {
    let base = fs::read_to_string(paths.bundle.join("ids"))?;
    let base: u32 = base.trim().parse().context("the workload's first ID")?;
    let host_network = paths.bundle.join(HOST_NETWORK).exists();
    // Only a process outside the namespace can map IDs that aren't its own.
    let mut mapper = Command::new(env::current_exe()?)
        .args([
            "map-ids",
            &std::process::id().to_string(),
            &base.to_string(),
        ])
        .stdin(Stdio::piped())
        .spawn()
        .context("start the mapper")?;
    unshare(CloneFlags::CLONE_NEWUSER).context("make a user namespace")?;
    mapper
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(b"\n")?;
    let status = mapper.wait()?;
    ensure!(status.success(), "mapping the workload's users: {status}");
    setgroups(&[]).context("drop the groups")?;
    setresgid(Gid::from_raw(0), Gid::from_raw(0), Gid::from_raw(0)).context("set the group")?;
    setresuid(Uid::from_raw(0), Uid::from_raw(0), Uid::from_raw(0)).context("set the user")?;

    for map in ["uid_map", "gid_map"] {
        let found = fs::read_to_string(format!("/proc/self/{map}"))?;
        let found: Vec<_> = found.split_whitespace().collect();
        ensure!(
            found.join(" ") == mapping(base),
            "{map} is {found:?}; not starting the container"
        );
    }
    // IDs read back as 0 only if they are the namespace's own root.
    let status = fs::read_to_string("/proc/self/status")?;
    ensure!(
        ids_are_root(&status),
        "still has another user's IDs; not starting the container"
    );

    // The container gets the network this process has.
    let dev = fs::read_to_string("/proc/self/net/dev")?;
    let found = interfaces(&dev);
    ensure!(
        host_network || found == [CONTAINER_LINK, "lo"],
        "has the network interfaces {found:?}; not starting the container"
    );

    let error = Command::new("crun")
        .arg(format!("--root={STATE}"))
        .args(["--cgroup-manager=disabled", "run"])
        .arg(format!("--bundle={}", paths.bundle.display()))
        .arg(&paths.name)
        .exec();
    Err(error).context("start crun")
}

/// The interfaces in a `/proc/PID/net/dev`, sorted.
fn interfaces(dev: &str) -> Vec<&str> {
    let mut names: Vec<_> = dev
        .lines()
        .skip(2)
        .filter_map(|l| Some(l.split_once(':')?.0.trim()))
        .collect();
    names.sort_unstable();
    names
}

/// Whether every user and group ID in a `/proc/PID/status` is 0, with no
/// further groups.
fn ids_are_root(status: &str) -> bool {
    let ids = |key: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .map(|l| l.split_whitespace().collect::<Vec<_>>())
    };
    ids("Uid:").is_some_and(|i| i == ["0"; 4])
        && ids("Gid:").is_some_and(|i| i == ["0"; 4])
        && ids("Groups:").is_some_and(|i| i.is_empty())
}

pub fn map_ids(pid: u32, base: u32) -> anyhow::Result<()> {
    let mut ready = [0];
    io::stdin()
        .read_exact(&mut ready)
        .context("the workload never made its namespace")?;
    for map in ["uid_map", "gid_map"] {
        // The kernel takes the whole map in one write.
        fs::write(format!("/proc/{pid}/{map}"), mapping(base))
            .with_context(|| format!("write {map}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interfaces_are_listed_by_name() {
        let dev = "Inter-|   Receive\n face |bytes\n    lo:  0 0\n  eth0: 5 1\n";
        assert_eq!(interfaces(dev), ["eth0", "lo"]);
    }

    #[test]
    fn leftover_ids_are_noticed() {
        let status = |uid: &str, gid: &str, groups: &str| {
            format!("Name:\tx\nUid:\t{uid}\nGid:\t{gid}\nFDSize:\t64\nGroups:\t{groups} \n")
        };
        let root = "0\t0\t0\t0";
        assert!(ids_are_root(&status(root, root, "")));
        for (uid, gid, groups) in [
            ("65534\t0\t0\t0", root, ""),
            (root, "0\t0\t65534\t0", ""),
            (root, root, "65534"),
        ] {
            assert!(
                !ids_are_root(&status(uid, gid, groups)),
                "{uid} {gid} {groups}"
            );
        }
        assert!(!ids_are_root(""));
    }
}
