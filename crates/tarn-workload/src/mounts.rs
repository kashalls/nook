//! Showing a workload its image and datasets, and nothing else.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use tarn_config::{Access, Capability, Deployment, FileOwner, WantedImage};
use tarn_oci::{Container, Mount, User};

use crate::image::{Packed, packed, read};
use crate::linux::Paths;
use crate::run::IDS;

const VERITYSETUP: &str = "/usr/lib/systemd/systemd-veritysetup";

pub fn command(program: &str, args: &[&str]) -> anyhow::Result<()> {
    let out = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("run {program}"))?;
    ensure!(
        out.status.success(),
        "{program} {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}

fn text(path: &Path) -> anyhow::Result<&str> {
    path.to_str().context("a path isn't text")
}

/// A line of `/proc/self/mountinfo`.
#[derive(Debug, PartialEq, Eq)]
struct MountInfo {
    /// What part of the filesystem is mounted; `/` is all of it.
    root: String,
    at: String,
    options: Vec<String>,
    kind: String,
    source: String,
}

/// Undo the kernel's `\040` style escapes.
fn unescape(s: &str) -> String {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let code = (b[i] == b'\\')
            .then(|| s.get(i + 1..i + 4))
            .flatten()
            .and_then(|o| u8::from_str_radix(o, 8).ok());
        match code {
            Some(c) => {
                out.push(c);
                i += 4;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_mounts(mountinfo: &str) -> Vec<MountInfo> {
    mountinfo
        .lines()
        .filter_map(|line| {
            let (mount, filesystem) = line.split_once(" - ")?;
            let mount: Vec<_> = mount.split(' ').collect();
            let mut filesystem = filesystem.split(' ');
            Some(MountInfo {
                root: unescape(mount.get(3)?),
                at: unescape(mount.get(4)?),
                options: mount.get(5)?.split(',').map(String::from).collect(),
                kind: filesystem.next()?.into(),
                source: unescape(filesystem.next()?),
            })
        })
        .collect()
}

fn mounts() -> anyhow::Result<Vec<MountInfo>> {
    Ok(parse_mounts(
        &fs::read_to_string("/proc/self/mountinfo").context("read the mounts")?,
    ))
}

/// How files look through a dataset's mount: those of the workload's user are
/// the container user's, and its groups' are the container's groups'. Anyone
/// else's belong to nobody.
fn id_map(base: u32, user: &User, owner: &FileOwner) -> String {
    let mut map = format!(
        "X-mount.idmap=u:{}:{}:1 g:{}:{}:1",
        owner.uid,
        base + user.uid,
        owner.gid,
        base + user.gid
    );
    for g in shared_groups(user, owner) {
        map += &format!(" g:{g}:{}:1", base + g);
    }
    map
}

/// The owner's further groups, which keep their numbers in the container.
fn shared_groups<'a>(user: &'a User, owner: &'a FileOwner) -> impl Iterator<Item = u32> + 'a {
    owner
        .groups
        .iter()
        .copied()
        .filter(move |g| *g < IDS && *g != user.gid && *g != owner.gid)
}

fn bind_dataset(dataset: &str, access: Access, map: &str, at: &Path) -> anyhow::Result<()> {
    let bundles = Path::new("/run/tarn-workloads");
    let found = mounts()?
        .into_iter()
        .find(|m| {
            m.kind == "zfs"
                && m.source == dataset
                && m.root == "/"
                && !Path::new(&m.at).starts_with(bundles)
        })
        .with_context(|| format!("dataset {dataset} isn't mounted"))?;
    let write = match access {
        Access::Ro => "ro",
        Access::Rw => "rw",
    };
    let options = format!("{write},nosuid,nodev,{map}");
    fs::create_dir_all(at)?;
    command("mount", &["--bind", "-o", &options, &found.at, text(at)?])?;
    // The path could have led elsewhere by the time it was mounted.
    let made = mounts()?
        .into_iter()
        .rev()
        .find(|m| Path::new(&m.at) == at)
        .with_context(|| format!("{} isn't mounted", at.display()))?;
    let has = |o: &str| made.options.iter().any(|x| x == o);
    ensure!(
        made.kind == "zfs" && made.source == dataset && made.root == "/",
        "{} shows {} of {}, not dataset {dataset}",
        at.display(),
        made.root,
        made.source
    );
    ensure!(
        has(write) && has("nosuid") && has("nodev") && has("idmapped"),
        "{dataset} is mounted with {}",
        made.options.join(",")
    );
    Ok(())
}

/// The image's environment, with the config's variables replacing its own.
fn environment(image: &[String], config: &BTreeMap<String, String>) -> Vec<String> {
    image
        .iter()
        .filter(|e| !config.contains_key(e.split('=').next().unwrap_or_default()))
        .cloned()
        .chain(config.iter().map(|(k, v)| format!("{k}={v}")))
        .collect()
}

pub fn prepare(paths: &Paths) -> anyhow::Result<()> {
    release(paths)?;
    let Deployment {
        workload,
        id_base: base,
        owner,
        ..
    } = read(&paths.deployment)?;
    let wanted: WantedImage = read(&paths.wanted)?;
    let Packed {
        root_hash,
        hash_offset,
        mut user,
        config: mut image,
        ..
    } = packed(&paths.packed, &wanted).context("its image isn't packed")?;
    ensure!(
        user.uid < IDS && user.gid < IDS && base.checked_add(IDS).is_some(),
        "its IDs are out of range"
    );

    let dir = |name: &str| paths.bundle.join(name);
    fs::create_dir_all(dir("image"))?;
    fs::create_dir_all(dir("rootfs"))?;
    let file = paths.packed.join("image.erofs");
    let device = device(paths);
    command(
        VERITYSETUP,
        &[
            "attach",
            &device,
            text(&file)?,
            text(&file)?,
            &root_hash.hex(),
            &format!("hash-offset={hash_offset}"),
        ],
    )?;
    command(
        "mount",
        &[
            "-t",
            "erofs",
            "-o",
            "ro,nosuid,nodev",
            &format!("/dev/mapper/{device}"),
            text(&dir("image"))?,
        ],
    )?;
    command(
        "mount",
        &[
            "--bind",
            "-o",
            &format!("ro,nosuid,nodev,X-mount.idmap=b:0:{base}:{IDS}"),
            text(&dir("image"))?,
            text(&dir("rootfs"))?,
        ],
    )?;

    let mut shown = Vec::new();
    if !workload.bind.is_empty() {
        let owner = owner.context("it binds datasets but names no owner")?;
        let map = id_map(base, &user, &owner);
        for (i, b) in workload.bind.iter().enumerate() {
            let at = dir("data").join(i.to_string());
            bind_dataset(&b.dataset, b.access, &map, &at)?;
            shown.push(Mount {
                source: at,
                target: b.path.clone(),
                read_only: b.access == Access::Ro,
            });
        }
        let shared: Vec<_> = shared_groups(&user, &owner).collect();
        user.groups.extend(shared);
        user.groups.sort_unstable();
        user.groups.dedup();
    }
    image.env = environment(&image.env, &workload.env);
    let capabilities: Vec<_> = workload
        .capabilities
        .iter()
        .map(|c| match c {
            Capability::NetBindService => tarn_oci::Capability::NetBindService,
        })
        .collect();
    let spec = Container {
        name: &workload.name,
        image: &image,
        user: &user,
        mounts: &shown,
        capabilities: &capabilities,
        architecture: crate::image::ARCHITECTURE,
    }
    .spec()?;
    fs::write(dir("ids"), base.to_string())?;
    // The environment can hold passwords, and only the container's root needs it.
    let config = dir("config.json");
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o400)
        .open(&config)?
        .write_all(&serde_json::to_vec(&spec)?)?;
    std::os::unix::fs::chown(&config, Some(base), Some(base))?;

    // Everything `fetch` downloaded is in the image now.
    for entry in fs::read_dir(&paths.fetched).into_iter().flatten() {
        fs::remove_file(entry?.path())?;
    }
    Ok(())
}

fn device(paths: &Paths) -> String {
    format!("tarn-{}", paths.name)
}

pub fn release(paths: &Paths) -> anyhow::Result<()> {
    let below: Vec<_> = mounts()?
        .into_iter()
        .filter(|m| Path::new(&m.at).starts_with(&paths.bundle))
        .collect();
    for m in below.iter().rev() {
        command("umount", &["--lazy", &m.at])?;
    }
    if Path::new("/dev/mapper").join(device(paths)).exists() {
        // The kernel takes apart the container's own mounts a moment after its
        // last process is gone, and the device is busy until then.
        let mut tries = 20;
        while let Err(e) = command(VERITYSETUP, &["detach", &device(paths)]) {
            tries -= 1;
            if tries == 0 {
                return Err(e);
            }
            thread::sleep(Duration::from_millis(250));
        }
    }
    // Never recursively: a dataset that is still mounted would be emptied.
    for name in ["config.json", "ids"] {
        remove(fs::remove_file(paths.bundle.join(name)))?;
    }
    let data = paths.bundle.join("data");
    for entry in fs::read_dir(&data).into_iter().flatten() {
        remove(fs::remove_dir(entry?.path()))?;
    }
    for dir in [
        data,
        paths.bundle.join("rootfs"),
        paths.bundle.join("image"),
        paths.bundle.clone(),
    ] {
        remove(fs::remove_dir(dir))?;
    }
    if paths.bundle.exists() {
        bail!("{} isn't empty", paths.bundle.display());
    }
    Ok(())
}

fn remove(result: io::Result<()>) -> io::Result<()> {
    result.or_else(|e| match e.kind() {
        io::ErrorKind::NotFound => Ok(()),
        _ => Err(e),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mounts_are_read_from_the_kernel() {
        let m = parse_mounts(
            "36 35 0:50 / /tank/my\\040media rw,nosuid shared:1 master:2 - zfs tank/my\\040media rw,xattr\n\
             37 35 0:51 /sub /x ro - erofs /dev/dm-0 ro\n",
        );
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].at, "/tank/my media");
        assert_eq!(m[0].source, "tank/my media");
        assert_eq!(m[0].options, ["rw", "nosuid"]);
        assert_eq!((&m[1].root[..], &m[1].kind[..]), ("/sub", "erofs"));
        assert_eq!(unescape("a\\b\\0"), "a\\b\\0");
    }

    #[test]
    fn only_the_owners_files_are_mapped() {
        let user = User {
            uid: 1000,
            gid: 1001,
            groups: vec![],
        };
        let owner = FileOwner {
            uid: 2000,
            gid: 2000,
            groups: vec![2000, 2100, 1001, 70000],
        };
        assert_eq!(
            id_map(1 << 30, &user, &owner),
            "X-mount.idmap=u:2000:1073742824:1 g:2000:1073742825:1 g:2100:1073743924:1"
        );
    }

    #[test]
    fn the_configs_environment_wins() {
        let image = ["PATH=/bin".into(), "TZ=UTC".into()];
        let config = BTreeMap::from([("TZ".into(), "Etc/GMT".into())]);
        assert_eq!(environment(&image, &config), ["PATH=/bin", "TZ=Etc/GMT"]);
    }
}
