//! The half that mounts volumes where pods find them.

use std::collections::{BTreeSet, HashMap};
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{Seek, SeekFrom};
use std::net::{IpAddr, ToSocketAddrs};
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nook_disks::{Signature, probe};
use rustix::mount::{MountFlags, UnmountFlags};
use tonic::{Request, Response, Status};

use crate::controller::needs;
use crate::csi::node_server;
use crate::csi::node_service_capability::rpc::Type as Rpc;
use crate::csi::node_service_capability::{self, Type};
use crate::csi::volume_capability::AccessType;
use crate::csi::volume_usage::Unit;
use crate::csi::{
    NodeExpandVolumeRequest, NodeExpandVolumeResponse, NodeGetCapabilitiesRequest,
    NodeGetCapabilitiesResponse, NodeGetInfoRequest, NodeGetInfoResponse,
    NodeGetVolumeStatsRequest, NodeGetVolumeStatsResponse, NodePublishVolumeRequest,
    NodePublishVolumeResponse, NodeServiceCapability, NodeStageVolumeRequest,
    NodeStageVolumeResponse, NodeUnpublishVolumeRequest, NodeUnpublishVolumeResponse,
    NodeUnstageVolumeRequest, NodeUnstageVolumeResponse, VolumeCapability, VolumeUsage,
};
use crate::nvme::{self, Devices};
use crate::{NQN, PATH, host_nqn};

/// How long the kernel may take to show a device it connected to.
const DEVICE_TIME: Duration = Duration::from_secs(30);

pub struct Node {
    /// The host's name or address, without a port.
    host: String,
    name: String,
    keys: PathBuf,
    busy: Arc<Mutex<BTreeSet<String>>>,
}

/// A volume that is being worked on.
struct Busy(Arc<Mutex<BTreeSet<String>>>, String);

impl Drop for Busy {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.1);
    }
}

fn internal(e: impl std::fmt::Display) -> Status {
    Status::internal(e.to_string())
}

fn failed<E: std::fmt::Display>(what: impl std::fmt::Display) -> impl FnOnce(E) -> Status {
    move |e| Status::internal(format!("{what}: {e}"))
}

/// `host` without its port or scheme.
fn address_part(host: &str) -> String {
    let host = host.split_once("://").map_or(host, |(_, h)| h);
    if let Some((inside, _)) = host.strip_prefix('[').and_then(|h| h.split_once(']')) {
        return inside.into();
    }
    match host.split_once(':') {
        Some((name, port)) if !port.contains(':') => name.into(),
        _ => host.into(),
    }
}

impl Node {
    pub fn new(host: &str, name: &str, keys: PathBuf) -> Self {
        Self {
            host: address_part(host),
            name: name.into(),
            keys,
            busy: Arc::default(),
        }
    }

    /// Do `work` on the volume `id` away from the async threads, and nothing
    /// else on that volume meanwhile.
    async fn on<T: Send + 'static>(
        &self,
        id: &str,
        work: impl FnOnce() -> Result<T, Status> + Send + 'static,
    ) -> Result<T, Status> {
        needs(id, "volume_id")?;
        let free = (self.busy.lock().unwrap_or_else(|e| e.into_inner())).insert(id.into());
        if !free {
            return Err(Status::aborted(format!("{id} is being worked on already")));
        }
        let busy = Busy(self.busy.clone(), id.into());
        tokio::task::spawn_blocking(move || {
            let _busy = busy;
            work()
        })
        .await
        .map_err(internal)?
    }

    fn key(&self) -> Result<String, Status> {
        let file = self.keys.join(&self.name);
        let key = fs::read_to_string(&file)
            .map_err(|e| Status::failed_precondition(format!("read {}: {e}", file.display())))?;
        let key = key.trim().to_string();
        if !nook_config::valid_nvme_key(&key) {
            return Err(Status::failed_precondition(format!(
                "{} has no key from nookctl nvme-key",
                file.display()
            )));
        }
        Ok(key)
    }
}

fn resolve(host: &str) -> Result<IpAddr, Status> {
    (host, 0)
        .to_socket_addrs()
        .map_err(|e| Status::unavailable(format!("look up {host}: {e}")))?
        .next()
        .map(|a| a.ip())
        .ok_or_else(|| Status::unavailable(format!("{host} has no address")))
}

/// What is mounted at `path`, as the kernel lists it.
fn mounted(path: &Path) -> Result<bool, Status> {
    let list = fs::read_to_string("/proc/self/mountinfo").map_err(internal)?;
    let path = path
        .to_str()
        .ok_or_else(|| Status::invalid_argument("the path is not text"))?;
    Ok(list
        .lines()
        .filter_map(|l| l.split(' ').nth(4))
        .any(|p| unescaped(p) == path))
}

/// A path in mountinfo, which has spaces and such as `\040`.
fn unescaped(p: &str) -> String {
    let mut out = Vec::new();
    let mut rest = p.as_bytes();
    while let [first, tail @ ..] = rest {
        let code = (*first == b'\\')
            .then(|| tail.get(..3))
            .flatten()
            .and_then(|o| std::str::from_utf8(o).ok())
            .and_then(|o| u8::from_str_radix(o, 8).ok());
        match code {
            Some(c) => {
                out.push(c);
                rest = &tail[3..];
            }
            None => {
                out.push(*first);
                rest = tail;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `mountOptions` as the flags that the kernel has for them, and the rest.
fn options(all: &[String]) -> (MountFlags, Vec<&str>) {
    let mut flags = MountFlags::empty();
    let mut rest = Vec::new();
    for o in all.iter().flat_map(|o| o.split(',')) {
        match o {
            "" | "rw" | "defaults" => {}
            "ro" => flags |= MountFlags::RDONLY,
            "noatime" => flags |= MountFlags::NOATIME,
            "nodiratime" => flags |= MountFlags::NODIRATIME,
            "relatime" => flags |= MountFlags::RELATIME,
            "nodev" => flags |= MountFlags::NODEV,
            "noexec" => flags |= MountFlags::NOEXEC,
            "nosuid" => flags |= MountFlags::NOSUID,
            "sync" => flags |= MountFlags::SYNCHRONOUS,
            o => rest.push(o),
        }
    }
    (flags, rest)
}

fn mount(
    source: &str,
    target: &Path,
    filesystem: &str,
    flags: MountFlags,
    data: &[&str],
) -> Result<(), Status> {
    let data = CString::new(data.join(","))
        .map_err(|_| Status::invalid_argument("a mount option has a zero byte"))?;
    rustix::mount::mount(source, target, filesystem, flags, data.as_c_str())
        .map_err(failed(format!("mount {source} at {}", target.display())))
}

/// Run a program of e2fsprogs. Its exit code has to be at most `worst`.
fn run(program: &str, args: &[&str], device: &Path, worst: i32) -> Result<(), Status> {
    let out = Command::new(program)
        .args(args)
        .arg(device)
        .output()
        .map_err(failed(format!("run {program}")))?;
    if out.status.code().is_some_and(|c| c <= worst) {
        return Ok(());
    }
    Err(Status::internal(format!(
        "{program} {} failed: {} {}",
        device.display(),
        String::from_utf8_lossy(&out.stdout).trim(),
        String::from_utf8_lossy(&out.stderr).trim()
    )))
}

/// Make a filesystem on a device that is blank, and check one that is there.
/// Anything else stays as it is.
fn prepare(device: &Path) -> Result<(), Status> {
    let mut f = File::open(device).map_err(internal)?;
    let size = f.seek(SeekFrom::End(0)).map_err(internal)?;
    let found = probe(&mut f, size).map_err(failed("look for a filesystem"))?;
    drop(f);
    match found[..] {
        [] => run("mkfs.ext4", &["-q", "-m", "0"], device, 0),
        // 1: there was something to repair, and it was.
        [Signature::Ext] => run("e2fsck", &["-p"], device, 1),
        _ => Err(Status::failed_precondition(format!(
            "the volume has something other than an ext4 filesystem on it: {found:?}"
        ))),
    }
}

fn umount(path: &Path) -> Result<(), Status> {
    while mounted(path)? {
        rustix::mount::unmount(path, UnmountFlags::empty())
            .map_err(failed(format!("unmount {}", path.display())))?;
    }
    Ok(())
}

struct Stage {
    at: PathBuf,
    /// Whether a pod gets the device itself.
    raw: bool,
    options: Vec<String>,
}

impl Stage {
    fn new(at: &str, capability: Option<&VolumeCapability>) -> Result<Self, Status> {
        needs(at, "staging_target_path")?;
        let (raw, options) = match capability.and_then(|c| c.access_type.as_ref()) {
            Some(AccessType::Block(_)) => (true, Vec::new()),
            Some(AccessType::Mount(m)) => (false, m.mount_flags.clone()),
            None => return Err(Status::invalid_argument("volume_capability is missing")),
        };
        Ok(Self {
            at: at.into(),
            raw,
            options,
        })
    }

    fn files(&self, host: &str, path: &str) -> Result<(), Status> {
        if mounted(&self.at)? {
            return Ok(());
        }
        fs::create_dir_all(&self.at).map_err(internal)?;
        let address = resolve(host)?;
        let (flags, mut data) = options(&self.options);
        let addr = format!("addr={address}");
        if !data
            .iter()
            .any(|o| o.starts_with("vers=") || o.starts_with("nfsvers="))
        {
            data.push("vers=4.2");
        }
        data.push(&addr);
        let source = match address {
            IpAddr::V4(a) => format!("{a}:{path}"),
            IpAddr::V6(a) => format!("[{a}]:{path}"),
        };
        mount(&source, &self.at, "nfs4", flags, &data)
    }

    fn block(&self, target: &nvme::Target) -> Result<(), Status> {
        let devices = Devices::default();
        if devices.find(target.nqn).is_none() {
            nvme::connect(target).map_err(internal)?;
        }
        let device = (devices.wait_for(target.nqn, 1, DEVICE_TIME)).map_err(internal)?;
        if self.raw || mounted(&self.at)? {
            return Ok(());
        }
        prepare(&device)?;
        fs::create_dir_all(&self.at).map_err(internal)?;
        let (flags, data) = options(&self.options);
        mount(&device.to_string_lossy(), &self.at, "ext4", flags, &data)?;
        // The volume may have grown while no machine used it.
        run("resize2fs", &[], &device, 0)
    }
}

fn context(of: &HashMap<String, String>, key: &str) -> Option<String> {
    of.get(key).filter(|v| !v.is_empty()).cloned()
}

#[tonic::async_trait]
impl node_server::Node for Node {
    async fn node_stage_volume(
        &self,
        req: Request<NodeStageVolumeRequest>,
    ) -> Result<Response<NodeStageVolumeResponse>, Status> {
        let r = req.into_inner();
        needs(&r.volume_id, "volume_id")?;
        let stage = Stage::new(&r.staging_target_path, r.volume_capability.as_ref())?;
        let host = self.host.clone();
        match context(&r.publish_context, NQN) {
            Some(nqn) => {
                let (key, name) = (self.key()?, host_nqn(&self.name));
                self.on(&r.volume_id, move || {
                    stage.block(&nvme::Target {
                        address: resolve(&host)?,
                        nqn: &nqn,
                        host: &name,
                        key: &key,
                    })
                })
                .await?;
            }
            None => {
                let path = context(&r.volume_context, PATH).ok_or_else(|| {
                    Status::invalid_argument("the volume has neither a path nor a target")
                })?;
                self.on(&r.volume_id, move || stage.files(&host, &path))
                    .await?;
            }
        }
        Ok(Response::new(NodeStageVolumeResponse {}))
    }

    async fn node_unstage_volume(
        &self,
        req: Request<NodeUnstageVolumeRequest>,
    ) -> Result<Response<NodeUnstageVolumeResponse>, Status> {
        let r = req.into_inner();
        needs(&r.staging_target_path, "staging_target_path")?;
        let id = r.volume_id.clone();
        self.on(&r.volume_id, move || {
            umount(Path::new(&r.staging_target_path))?;
            let devices = Devices::default();
            match devices.target_of(&id) {
                Some(nqn) => devices.disconnect(&nqn).map_err(failed("disconnect")),
                None => Ok(()),
            }
        })
        .await?;
        Ok(Response::new(NodeUnstageVolumeResponse {}))
    }

    async fn node_publish_volume(
        &self,
        req: Request<NodePublishVolumeRequest>,
    ) -> Result<Response<NodePublishVolumeResponse>, Status> {
        let r = req.into_inner();
        needs(&r.target_path, "target_path")?;
        let stage = Stage::new(&r.staging_target_path, r.volume_capability.as_ref())?;
        let nqn = context(&r.publish_context, NQN);
        self.on(&r.volume_id, move || {
            let target = Path::new(&r.target_path);
            if mounted(target)? {
                return Ok(());
            }
            let source = if stage.raw {
                let nqn =
                    nqn.ok_or_else(|| Status::invalid_argument("the volume has no target"))?;
                let (device, _) = (Devices::default().find(&nqn))
                    .ok_or_else(|| Status::failed_precondition("the volume isn't connected"))?;
                if let Some(dir) = target.parent() {
                    fs::create_dir_all(dir).map_err(internal)?;
                }
                File::create(target).map_err(internal)?;
                device
            } else {
                if !mounted(&stage.at)? {
                    return Err(Status::failed_precondition("the volume isn't staged"));
                }
                fs::create_dir_all(target).map_err(internal)?;
                stage.at
            };
            rustix::mount::mount_bind(&source, target)
                .map_err(failed(format!("mount at {}", target.display())))?;
            if r.readonly {
                let flags = MountFlags::BIND | MountFlags::RDONLY;
                rustix::mount::mount_remount(target, flags, "").map_err(|e| {
                    let _ = umount(target);
                    Status::internal(format!("make {} read-only: {e}", target.display()))
                })?;
            }
            Ok(())
        })
        .await?;
        Ok(Response::new(NodePublishVolumeResponse {}))
    }

    async fn node_unpublish_volume(
        &self,
        req: Request<NodeUnpublishVolumeRequest>,
    ) -> Result<Response<NodeUnpublishVolumeResponse>, Status> {
        let r = req.into_inner();
        needs(&r.target_path, "target_path")?;
        self.on(&r.volume_id, move || {
            let target = Path::new(&r.target_path);
            umount(target)?;
            // Never what is in it: it would be the volume's if unmounting failed.
            match fs::symlink_metadata(target) {
                Ok(m) if m.is_dir() => fs::remove_dir(target),
                Ok(_) => fs::remove_file(target),
                Err(_) => Ok(()),
            }
            .map_err(failed(format!("remove {}", target.display())))
        })
        .await?;
        Ok(Response::new(NodeUnpublishVolumeResponse {}))
    }

    async fn node_get_volume_stats(
        &self,
        req: Request<NodeGetVolumeStatsRequest>,
    ) -> Result<Response<NodeGetVolumeStatsResponse>, Status> {
        let r = req.into_inner();
        needs(&r.volume_id, "volume_id")?;
        needs(&r.volume_path, "volume_path")?;
        let usage = tokio::task::spawn_blocking(move || stats(Path::new(&r.volume_path)))
            .await
            .map_err(internal)??;
        Ok(Response::new(NodeGetVolumeStatsResponse { usage }))
    }

    async fn node_expand_volume(
        &self,
        req: Request<NodeExpandVolumeRequest>,
    ) -> Result<Response<NodeExpandVolumeResponse>, Status> {
        let r = req.into_inner();
        needs(&r.volume_path, "volume_path")?;
        let size = r.capacity_range.map_or(1, |c| c.required_bytes.max(1));
        let raw = matches!(
            r.volume_capability.and_then(|c| c.access_type),
            Some(AccessType::Block(_))
        );
        let id = r.volume_id.clone();
        self.on(&r.volume_id, move || {
            let path = Path::new(&r.volume_path);
            if !path.exists() {
                return Err(Status::not_found(format!("there is no {}", r.volume_path)));
            }
            let devices = Devices::default();
            let Some(nqn) = devices.target_of(&id) else {
                return Ok(());
            };
            let device = (devices.wait_for(&nqn, size as u64, DEVICE_TIME)).map_err(internal)?;
            if raw {
                return Ok(());
            }
            run("resize2fs", &[], &device, 0)
        })
        .await?;
        Ok(Response::new(NodeExpandVolumeResponse {
            capacity_bytes: size,
        }))
    }

    async fn node_get_capabilities(
        &self,
        _: Request<NodeGetCapabilitiesRequest>,
    ) -> Result<Response<NodeGetCapabilitiesResponse>, Status> {
        let capabilities = [
            Rpc::StageUnstageVolume,
            Rpc::GetVolumeStats,
            Rpc::ExpandVolume,
        ]
        .map(|t| NodeServiceCapability {
            r#type: Some(Type::Rpc(node_service_capability::Rpc { r#type: t.into() })),
        });
        Ok(Response::new(NodeGetCapabilitiesResponse {
            capabilities: capabilities.into(),
        }))
    }

    async fn node_get_info(
        &self,
        _: Request<NodeGetInfoRequest>,
    ) -> Result<Response<NodeGetInfoResponse>, Status> {
        Ok(Response::new(NodeGetInfoResponse {
            node_id: host_nqn(&self.name),
            ..Default::default()
        }))
    }
}

fn stats(path: &Path) -> Result<Vec<VolumeUsage>, Status> {
    let meta = fs::metadata(path).map_err(|e| Status::not_found(format!("{e}")))?;
    let usage = |unit: Unit, total: u64, available: u64, used: u64| VolumeUsage {
        unit: unit.into(),
        total: total as i64,
        available: available as i64,
        used: used as i64,
    };
    if meta.file_type().is_block_device() {
        let size =
            (File::open(path).and_then(|mut f| f.seek(SeekFrom::End(0)))).map_err(internal)?;
        return Ok(vec![usage(Unit::Bytes, size, 0, 0)]);
    }
    if !mounted(path)? {
        return Err(Status::not_found(format!(
            "no volume is mounted at {}",
            path.display()
        )));
    }
    let s = rustix::fs::statvfs(path).map_err(internal)?;
    let bytes = |blocks: u64| blocks * s.f_frsize;
    Ok(vec![
        usage(
            Unit::Bytes,
            bytes(s.f_blocks),
            bytes(s.f_bavail),
            bytes(s.f_blocks - s.f_bfree),
        ),
        usage(Unit::Inodes, s.f_files, s.f_favail, s.f_files - s.f_ffree),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_addresses_mount_options_and_mountinfo() {
        for (given, address) in [
            ("nas.lan", "nas.lan"),
            ("nas.lan:51000", "nas.lan"),
            ("https://nas.lan:51000", "nas.lan"),
            ("[fd00::1]:51000", "fd00::1"),
            ("fd00::1", "fd00::1"),
        ] {
            assert_eq!(address_part(given), address);
        }
        let given = ["noatime,discard".to_string(), "ro".into(), "rw".into()];
        let (flags, rest) = options(&given);
        assert_eq!(flags, MountFlags::NOATIME | MountFlags::RDONLY);
        assert_eq!(rest, ["discard"]);
        assert_eq!(unescaped(r"/a\040b\134c"), r"/a b\c");
        assert!(mounted(Path::new("/proc")).unwrap());
        assert!(!mounted(Path::new("/proc/self")).unwrap());
    }

    #[test]
    fn never_formats_a_device_with_something_on_it() {
        let dir = tempfile::tempdir().unwrap();
        let device = dir.path().join("disk");
        let mut data = vec![0; 4 << 20];
        data[..4].copy_from_slice(b"XFSB");
        fs::write(&device, &data).unwrap();
        let e = prepare(&device).unwrap_err();
        assert_eq!(e.code(), tonic::Code::FailedPrecondition, "{e}");
        assert_eq!(fs::read(&device).unwrap(), data);
    }

    #[tokio::test]
    async fn one_thing_at_a_time_for_each_volume() {
        let node = Node::new("nas.lan", "worker-1", "/none".into());
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let first = node.on("a", move || {
            rx.recv().unwrap();
            Ok(())
        });
        let others = async {
            let twice = node.on("a", || Ok(())).await.unwrap_err();
            assert_eq!(twice.code(), tonic::Code::Aborted);
            node.on("b", || Ok(())).await.unwrap();
            tx.send(()).unwrap();
        };
        let (first, ()) = tokio::join!(first, others);
        first.unwrap();
        node.on("a", || Ok(())).await.unwrap();
    }
}
