//! Uses the volumes of a real host from this machine. Needs root, e2fsprogs and
//! the module nvme-tcp, so it only runs where CI sets one up, with
//!   NOOK_CSI_HOST    the host, whose config has a provisioner with this
//!                    machine as `nook_csi::host_nqn("ci")`
//!   NOOK_CSI_PKI     the provisioner's certificate
//!   NOOK_CSI_KEYS    a folder with the NVMe key `ci`
#![cfg(target_os = "linux")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use nook_csi::controller::{Controller, Host};
use nook_csi::csi::controller_server::Controller as _;
use nook_csi::csi::node_server::Node as _;
use nook_csi::csi::volume_capability::access_mode::Mode;
use nook_csi::csi::volume_capability::{AccessMode, AccessType, BlockVolume, MountVolume};
use nook_csi::csi::*;
use nook_csi::node::Node;
use tonic::{Code, Request, Status};

const M: i64 = 1 << 20;

struct Cluster {
    controller: Controller,
    node: Node,
    dir: PathBuf,
}

/// One volume on its way to a pod.
struct Claim<'a> {
    cluster: &'a Cluster,
    volume: Volume,
    capability: VolumeCapability,
    published: std::collections::HashMap<String, String>,
}

fn env(name: &str) -> PathBuf {
    std::env::var_os(name)
        .unwrap_or_else(|| panic!("{name} isn't set"))
        .into()
}

fn mounted(mode: Mode) -> VolumeCapability {
    VolumeCapability {
        access_mode: Some(AccessMode { mode: mode.into() }),
        access_type: Some(AccessType::Mount(MountVolume::default())),
    }
}

fn raw() -> VolumeCapability {
    VolumeCapability {
        access_mode: Some(AccessMode {
            mode: Mode::SingleNodeWriter.into(),
        }),
        access_type: Some(AccessType::Block(BlockVolume {})),
    }
}

fn size(bytes: i64) -> Option<CapacityRange> {
    Some(CapacityRange {
        required_bytes: bytes,
        limit_bytes: 0,
    })
}

impl Cluster {
    async fn create(
        &self,
        name: &str,
        kind: &str,
        bytes: i64,
        capability: VolumeCapability,
    ) -> Result<Claim<'_>, Status> {
        let mut parameters = std::collections::HashMap::from([("type".into(), kind.into())]);
        if kind == "block" {
            parameters.insert("sparse".into(), "true".into());
        }
        let r = CreateVolumeRequest {
            name: name.into(),
            capacity_range: size(bytes),
            volume_capabilities: vec![capability.clone()],
            parameters,
            ..Default::default()
        };
        let r = self.controller.create_volume(Request::new(r)).await?;
        Ok(Claim {
            cluster: self,
            volume: r.into_inner().volume.unwrap(),
            capability,
            published: Default::default(),
        })
    }

    async fn publish(
        &self,
        id: &str,
        capability: &VolumeCapability,
    ) -> Result<std::collections::HashMap<String, String>, Status> {
        let r = ControllerPublishVolumeRequest {
            volume_id: id.into(),
            node_id: nook_csi::host_nqn("ci"),
            volume_capability: Some(capability.clone()),
            ..Default::default()
        };
        let r = self.controller.controller_publish_volume(Request::new(r));
        Ok(r.await?.into_inner().publish_context)
    }
}

impl Claim<'_> {
    fn id(&self) -> String {
        self.volume.volume_id.clone()
    }

    fn staged(&self) -> String {
        format!("{}/{}/stage", self.cluster.dir.display(), self.id())
    }

    fn target(&self) -> String {
        format!("{}/{}/pod", self.cluster.dir.display(), self.id())
    }

    /// Everything up to the pod, with each step asked for twice, as Kubernetes
    /// does when it missed an answer.
    async fn up(&mut self, readonly: bool) -> Result<(), Status> {
        for _ in 0..2 {
            self.published = self.cluster.publish(&self.id(), &self.capability).await?;
            let r = NodeStageVolumeRequest {
                volume_id: self.id(),
                publish_context: self.published.clone(),
                staging_target_path: self.staged(),
                volume_capability: Some(self.capability.clone()),
                volume_context: self.volume.volume_context.clone(),
                ..Default::default()
            };
            (self.cluster.node.node_stage_volume(Request::new(r))).await?;
            let r = NodePublishVolumeRequest {
                volume_id: self.id(),
                publish_context: self.published.clone(),
                staging_target_path: self.staged(),
                target_path: self.target(),
                volume_capability: Some(self.capability.clone()),
                readonly,
                volume_context: self.volume.volume_context.clone(),
                ..Default::default()
            };
            (self.cluster.node.node_publish_volume(Request::new(r))).await?;
        }
        Ok(())
    }

    async fn down(&self) {
        for _ in 0..2 {
            let r = NodeUnpublishVolumeRequest {
                volume_id: self.id(),
                target_path: self.target(),
            };
            (self.cluster.node.node_unpublish_volume(Request::new(r)))
                .await
                .unwrap();
            let r = NodeUnstageVolumeRequest {
                volume_id: self.id(),
                staging_target_path: self.staged(),
            };
            (self.cluster.node.node_unstage_volume(Request::new(r)))
                .await
                .unwrap();
            let r = ControllerUnpublishVolumeRequest {
                volume_id: self.id(),
                node_id: nook_csi::host_nqn("ci"),
                ..Default::default()
            };
            (self.cluster.controller)
                .controller_unpublish_volume(Request::new(r))
                .await
                .unwrap();
        }
        assert!(!Path::new(&self.target()).exists());
    }

    async fn grow(&self, bytes: i64) {
        let r = ControllerExpandVolumeRequest {
            volume_id: self.id(),
            capacity_range: size(bytes),
            ..Default::default()
        };
        let r = (self.cluster.controller)
            .controller_expand_volume(Request::new(r))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(r.capacity_bytes, bytes);
        if r.node_expansion_required {
            let r = NodeExpandVolumeRequest {
                volume_id: self.id(),
                volume_path: self.target(),
                capacity_range: size(bytes),
                volume_capability: Some(self.capability.clone()),
                ..Default::default()
            };
            (self.cluster.node.node_expand_volume(Request::new(r)))
                .await
                .unwrap();
        }
    }

    async fn total(&self) -> i64 {
        let r = NodeGetVolumeStatsRequest {
            volume_id: self.id(),
            volume_path: self.target(),
            ..Default::default()
        };
        let r = (self.cluster.node.node_get_volume_stats(Request::new(r))).await;
        r.unwrap().into_inner().usage[0].total
    }

    async fn delete(self) -> Result<(), Status> {
        let delete = || {
            let r = DeleteVolumeRequest {
                volume_id: self.id(),
                ..Default::default()
            };
            self.cluster.controller.delete_volume(Request::new(r))
        };
        delete().await?;
        delete().await?;
        Ok(())
    }
}

/// Write `text` as a pod would, and have it on the host before this returns.
fn write(file: &str, text: &str) {
    let f = fs::File::create(file).unwrap();
    std::io::Write::write_all(&mut &f, text.as_bytes()).unwrap();
    f.sync_all().unwrap();
}

#[tokio::test]
async fn volumes_go_to_pods_and_back() {
    if std::env::var_os("NOOK_CSI_HOST").is_none() {
        eprintln!("skipping: set NOOK_CSI_HOST to run against a real host (needs root)");
        return;
    }
    let host = env("NOOK_CSI_HOST").to_str().unwrap().to_string();
    let dir = tempfile::tempdir().unwrap();
    let cluster = Cluster {
        controller: Controller::new(Host::new(host.clone(), env("NOOK_CSI_PKI"))),
        node: Node::new(&host, "ci", env("NOOK_CSI_KEYS")),
        dir: dir.path().into(),
    };
    let refused = |r: Result<Claim, Status>| r.err().expect("it was made").code();

    // Files, which many machines can use at once.
    let shared = || mounted(Mode::MultiNodeMultiWriter);
    let mut files = cluster
        .create("pvc-files", "files", 32 * M, shared())
        .await
        .unwrap();
    let again = cluster
        .create("pvc-files", "files", 32 * M, shared())
        .await
        .unwrap();
    assert_eq!(again.volume, files.volume);
    let other = cluster.create("pvc-files", "files", 64 * M, shared()).await;
    assert_eq!(refused(other), Code::AlreadyExists);
    files.up(false).await.unwrap();
    let hello = format!("{}/hello", files.target());
    write(&hello, "hello");
    assert_eq!(files.total().await, 32 * M);
    files.grow(64 * M).await;
    files.down().await;
    files.up(true).await.unwrap();
    assert_eq!(fs::read_to_string(&hello).unwrap(), "hello");
    assert!(fs::write(&hello, "no").is_err(), "it isn't read-only");
    assert_eq!(files.total().await, 64 * M);
    files.down().await;
    files.delete().await.unwrap();

    // A block device with a filesystem, which only one can.
    let several = cluster.create("pvc-no", "block", 64 * M, shared()).await;
    assert_eq!(refused(several), Code::InvalidArgument);
    let alone = || mounted(Mode::SingleNodeWriter);
    let mut disk = cluster
        .create("pvc-disk", "block", 64 * M, alone())
        .await
        .unwrap();
    disk.up(false).await.unwrap();
    let hello = format!("{}/hello", disk.target());
    write(&hello, "hello");
    let before = disk.total().await;
    assert!(before > 40 * M && before <= 64 * M, "{before}");
    disk.grow(128 * M).await;
    let after = disk.total().await;
    assert!(after > 100 * M && after <= 128 * M, "{after}");
    // Not while it is in use.
    let r = DeleteVolumeRequest {
        volume_id: disk.id(),
        ..Default::default()
    };
    let e = (cluster.controller.delete_volume(Request::new(r)))
        .await
        .unwrap_err();
    assert_eq!(e.code(), Code::FailedPrecondition, "{e}");
    disk.down().await;
    // It grows while no machine has it, and keeps what is on it.
    let r = ControllerExpandVolumeRequest {
        volume_id: disk.id(),
        capacity_range: size(192 * M),
        ..Default::default()
    };
    (cluster.controller.controller_expand_volume(Request::new(r)))
        .await
        .unwrap();
    disk.up(false).await.unwrap();
    assert_eq!(fs::read_to_string(&hello).unwrap(), "hello");
    assert!(disk.total().await > 160 * M);
    disk.down().await;

    // The same one as a device, which is never formatted.
    disk.capability = raw();
    disk.up(false).await.unwrap();
    assert_eq!(disk.total().await, 192 * M);
    let checked = Command::new("e2fsck")
        .args(["-fn", &disk.target()])
        .status();
    assert!(checked.unwrap().success());
    disk.down().await;
    disk.delete().await.unwrap();

    let gone = cluster.publish("pvc-disk", &alone()).await.unwrap_err();
    assert_eq!(gone.code(), Code::NotFound, "{gone}");
}
