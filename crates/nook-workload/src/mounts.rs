//! Showing a workload its image and datasets, and nothing else.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use nix::sys::stat::{Mode, SFlag, mknod};
use nook_config::{
    Access, Account, Capability, Deployment, FileOwner, PASSWORD_FILE, Passwords, SHARES_FILE,
    WantedImage, Workload, WorkloadNetwork, device_kind,
};
use nook_oci::{Config, Container, Digest, Mount, User};

use crate::accounts;
use crate::image::{Packed, packed, read};
use crate::linux::Paths;
use crate::network;
use crate::run::{HOST_NETWORK, IDS};

/// Where the helper keeps every user's password.
const PASSWORDS: &str = "/etc/nook/passwords.json";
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
fn owner_map(base: u32, user: &User, owner: &FileOwner) -> String {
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

/// The same for a workload that acts as several users: they and their groups
/// have the same IDs in the container.
fn accounts_map(base: u32, users: &[Account]) -> String {
    let same = |kind: &str, id: u32| format!("{kind}:{id}:{}:1", base + id);
    let ids: Vec<_> = users
        .iter()
        .map(|u| same("u", u.uid))
        .chain(accounts::groups(users).iter().map(|g| same("g", g.gid)))
        .collect();
    format!("X-mount.idmap={}", ids.join(" "))
}

/// The owner's further groups, which keep their numbers in the container.
fn shared_groups<'a>(user: &'a User, owner: &'a FileOwner) -> impl Iterator<Item = u32> + 'a {
    owner
        .groups
        .iter()
        .copied()
        .filter(move |g| *g < IDS && *g != user.gid && *g != owner.gid)
}

fn bind_dataset(
    dataset: &str,
    access: Access,
    base: u32,
    map: &str,
    at: &Path,
) -> anyhow::Result<()> {
    let bundles = Path::new("/run/nook-workloads");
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
    let top = fs::metadata(at)?;
    let known = |id: u32| (base..base + IDS).contains(&id);
    if access == Access::Rw && !(known(top.uid()) && known(top.gid())) {
        eprintln!(
            "nothing can be created in {dataset} itself: its owner or group is neither the \
             workload's user nor one of its groups"
        );
    }
    Ok(())
}

/// Make a node of the workload's own for each of its devices, so that only it
/// can open that one, and the host's keeps its owner. Its filesystem is the only
/// one a container gets where nodes work.
fn devices(
    workload: &Workload,
    owner: (u32, u32),
    dir: &Path,
) -> anyhow::Result<Vec<(PathBuf, String)>> {
    if workload.devices.is_empty() {
        return Ok(Vec::new());
    }
    fs::create_dir(dir)?;
    command(
        "mount",
        &[
            "-t",
            "tmpfs",
            "-o",
            "nosuid,noexec,mode=0755,size=64k",
            "tmpfs",
            text(dir)?,
        ],
    )?;
    let mut shown = Vec::new();
    for (i, d) in workload.devices.iter().enumerate() {
        let kind = device_kind(&d.device)
            .with_context(|| format!("{} is not a device to give away", d.device))?;
        let node =
            fs::canonicalize(&d.device).with_context(|| format!("{} isn't attached", d.device))?;
        let found = fs::symlink_metadata(&node)?;
        ensure!(
            kind.has_node(text(&node)?) && found.file_type().is_char_device(),
            "{} is {}, which is something else",
            d.device,
            node.display()
        );
        let at = dir.join(i.to_string());
        mknod(
            &at,
            SFlag::S_IFCHR,
            Mode::S_IRUSR | Mode::S_IWUSR,
            found.rdev(),
        )
        .with_context(|| format!("make a node for {}", d.device))?;
        std::os::unix::fs::chown(&at, Some(owner.0), Some(owner.1))?;
        shown.push((at, d.path.clone()));
    }
    Ok(shown)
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

/// What the image runs, with the config's command and arguments instead of its own.
fn set_command(image: &mut Config, workload: &Workload) {
    if !workload.command.is_empty() {
        image.entrypoint = Some(workload.command.clone());
        image.cmd = None;
    }
    if !workload.args.is_empty() {
        image.cmd = Some(workload.args.clone());
    }
}

/// The workload's `shares` as Samba reads them. The config was checked for
/// names and paths that would mean something else there.
fn shares(workload: &Workload) -> String {
    workload
        .shares
        .iter()
        .map(|s| {
            let write = workload
                .binding_at(&s.path)
                .is_some_and(|b| b.access == Access::Rw);
            let read_only = if write { "no" } else { "yes" };
            format!(
                "[{}]\n    path = {}\n    read only = {read_only}\n",
                s.name, s.path
            )
        })
        .collect()
}

/// Mount the packed image at `at`, read-only, every block checked against
/// `root_hash` as it's read.
fn mount_image(
    paths: &Paths,
    root_hash: &Digest,
    hash_offset: u64,
    at: &Path,
) -> anyhow::Result<()> {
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
            text(at)?,
        ],
    )
}

/// Mount the toolbox's image, with the rest of it left to the caller.
pub fn image(paths: &Paths, image: &Packed) -> anyhow::Result<PathBuf> {
    let at = paths.bundle.join("image");
    fs::create_dir_all(&at)?;
    mount_image(paths, &image.root_hash, image.hash_offset, &at)?;
    Ok(at)
}

pub fn prepare(paths: &Paths) -> anyhow::Result<()> {
    release(paths)?;
    let Deployment {
        workload,
        id_base: base,
        owner,
        accounts: users,
        ..
    } = read(&paths.deployment)?;
    let wanted: WantedImage = read(&paths.wanted)?;
    let Packed {
        root_hash,
        hash_offset,
        mut user,
        passwd,
        group,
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
    mount_image(paths, &root_hash, hash_offset, &dir("image"))?;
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
        let map = if users.is_empty() {
            let owner = owner.context("it binds datasets but names no owner")?;
            let map = owner_map(base, &user, &owner);
            let shared: Vec<_> = shared_groups(&user, &owner).collect();
            user.groups.extend(shared);
            user.groups.sort_unstable();
            user.groups.dedup();
            map
        } else {
            accounts_map(base, &users)
        };
        for (i, b) in workload.bind.iter().enumerate() {
            let at = dir("data").join(i.to_string());
            bind_dataset(&b.dataset, b.access, base, &map, &at)?;
            shown.push(Mount {
                source: at,
                target: b.path.clone(),
                read_only: b.access == Access::Ro,
            });
        }
    }
    let hosts = network::hosts(&workload, base)?;
    let mut files = vec![("hosts", hosts)];
    if workload.network == WorkloadNetwork::Host {
        files.push(("resolv.conf", network::HOST_RESOLVER.into()));
        fs::write(dir(HOST_NETWORK), "")?;
    }
    if !users.is_empty() {
        files.push(("passwd", accounts::passwd(&users, &passwd)));
        files.push(("group", accounts::group(&users, &group)));
    }
    for (name, text) in files {
        let source = dir(name);
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o444)
            .open(&source)?
            .write_all(text.as_bytes())?;
        shown.push(Mount {
            source,
            target: format!("/etc/{name}"),
            read_only: true,
        });
    }
    if workload.reads_passwords() {
        fs::create_dir(dir("passwords"))?;
        passwords(paths)?;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o444)
            .open(dir("passwords").join(file_name(SHARES_FILE)))?
            .write_all(shares(&workload).as_bytes())?;
        shown.push(Mount {
            source: dir("passwords"),
            target: text(
                Path::new(PASSWORD_FILE)
                    .parent()
                    .expect("it is in a folder"),
            )?
            .into(),
            read_only: true,
        });
    }
    let devices = devices(
        &workload,
        (base + user.uid, base + user.gid),
        &dir("devices"),
    )?;
    set_command(&mut image, &workload);
    image.env = environment(&image.env, &workload.env);
    let switching: &[_] = if users.is_empty() {
        &[]
    } else {
        // Samba closes a share as root, even one that only its users can enter.
        // Opening their files is no more than switching to them allows.
        &[
            nook_oci::Capability::SetUid,
            nook_oci::Capability::SetGid,
            nook_oci::Capability::DacOverride,
        ]
    };
    let capabilities: Vec<_> = workload
        .capabilities
        .iter()
        .filter_map(|c| match c {
            Capability::NetBindService => Some(nook_oci::Capability::NetBindService),
            Capability::SmbPasswords => None,
        })
        .chain(switching.iter().copied())
        .collect();
    let spec = Container {
        name: &workload.name,
        image: &image,
        user: &user,
        mounts: &shown,
        devices: &devices,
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

/// Write the container's [`PASSWORD_FILE`], which only its root can read.
pub fn passwords(paths: &Paths) -> anyhow::Result<()> {
    let d: Deployment = read(&paths.deployment)?;
    if !d.workload.reads_passwords() {
        return Ok(());
    }
    let all = match fs::read(PASSWORDS) {
        Ok(json) => serde_json::from_slice(&json).context(PASSWORDS)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Passwords::new(),
        Err(e) => return Err(e).context(PASSWORDS),
    };
    let dir = paths.bundle.join("passwords");
    let new = dir.join("new");
    remove(fs::remove_file(&new))?;
    // Samba refuses the file with any other mode, even a stricter one.
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&new)?
        .write_all(accounts::smbpasswd(&d.accounts, &all).as_bytes())?;
    std::os::unix::fs::chown(&new, Some(d.id_base), Some(d.id_base))?;
    fs::rename(&new, dir.join(file_name(PASSWORD_FILE)))?;
    Ok(())
}

fn file_name(path: &str) -> &OsStr {
    Path::new(path).file_name().expect("it is a file")
}

fn device(paths: &Paths) -> String {
    format!("nook-{}", paths.name)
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
    for name in [
        "config.json",
        "ids",
        HOST_NETWORK,
        "hosts",
        "resolv.conf",
        "passwd",
        "group",
    ] {
        remove(fs::remove_file(paths.bundle.join(name)))?;
    }
    let passwords = paths.bundle.join("passwords");
    for name in ["new", "smbpasswd", "shares.conf"] {
        remove(fs::remove_file(passwords.join(name)))?;
    }
    let data = paths.bundle.join("data");
    for entry in fs::read_dir(&data).into_iter().flatten() {
        remove(fs::remove_dir(entry?.path()))?;
    }
    for dir in [
        data,
        passwords,
        paths.bundle.join("devices"),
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
    use nook_config::Group;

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
            owner_map(1 << 30, &user, &owner),
            "X-mount.idmap=u:2000:1073742824:1 g:2000:1073742825:1 g:2100:1073743924:1"
        );
    }

    #[test]
    fn the_config_can_replace_what_an_image_runs() {
        let list = |s: &str| -> Vec<String> { s.split_whitespace().map(Into::into).collect() };
        for (command, args, runs) in [
            ("", "", "/init --default"),
            ("", "--mine", "/init --mine"),
            ("sh -c", "", "sh -c"),
            ("sh -c", "true", "sh -c true"),
        ] {
            let mut image = Config {
                entrypoint: Some(list("/init")),
                cmd: Some(list("--default")),
                ..Config::default()
            };
            let mut workload: Workload =
                serde_json::from_str(r#"{ "name": "a", "image": "ghcr.io/a/b:1" }"#).unwrap();
            workload.command = list(command);
            workload.args = list(args);
            set_command(&mut image, &workload);
            let all = [image.entrypoint, image.cmd];
            assert_eq!(
                all.into_iter().flatten().flatten().collect::<Vec<_>>(),
                list(runs)
            );
        }
    }

    #[test]
    fn several_users_keep_their_ids() {
        let group = |name: &str, gid| Group {
            name: name.into(),
            gid,
        };
        let account = |uid, groups| Account {
            name: format!("u{uid}"),
            uid,
            groups,
        };
        let users = [
            account(2001, vec![group("a", 2000), group("b", 2100)]),
            account(2002, vec![group("a", 2000)]),
        ];
        assert_eq!(
            accounts_map(1 << 30, &users),
            "X-mount.idmap=u:2001:1073743825:1 u:2002:1073743826:1 g:2000:1073743824:1 g:2100:1073743924:1"
        );
    }

    #[test]
    fn shares_can_only_be_written_where_the_binding_can() {
        let workload: Workload = serde_json::from_value(serde_json::json!({
            "name": "files", "image": "ghcr.io/a/b:1",
            "bind": [
                { "dataset": "tank/a", "path": "/shares/a", "access": "rw" },
                { "dataset": "tank/b", "path": "/shares/b" }
            ],
            "shares": [
                { "name": "Photos 2026", "path": "/shares/a/photos" },
                { "name": "b", "path": "/shares/b" }
            ]
        }))
        .unwrap();
        assert_eq!(
            shares(&workload),
            "[Photos 2026]\n    path = /shares/a/photos\n    read only = no\n\
             [b]\n    path = /shares/b\n    read only = yes\n"
        );
    }

    #[test]
    fn the_configs_environment_wins() {
        let image = ["PATH=/bin".into(), "TZ=UTC".into()];
        let config = BTreeMap::from([("TZ".into(), "Etc/GMT".into())]);
        assert_eq!(environment(&image, &config), ["PATH=/bin", "TZ=Etc/GMT"]);
    }
}
