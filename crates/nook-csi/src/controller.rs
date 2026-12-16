//! The half that asks the host for volumes.

use std::path::PathBuf;
use std::time::Duration;

use nook_api::pki::approval::{self, Change};
use nook_api::v1alpha1::{
    Approval, ChangeProvisionedRequest, ProvisionedRequest, ProvisionedResponse, ProvisionedVolume,
};
use sha2::{Digest, Sha256};
use tonic::{Request, Response, Status};

use crate::csi::controller_server;
use crate::csi::controller_service_capability::rpc::Type as Rpc;
use crate::csi::controller_service_capability::{self, Type};
use crate::csi::validate_volume_capabilities_response::Confirmed;
use crate::csi::volume_capability::AccessType;
use crate::csi::volume_capability::access_mode::Mode;
use crate::csi::{
    CapacityRange, ControllerExpandVolumeRequest, ControllerExpandVolumeResponse,
    ControllerGetCapabilitiesRequest, ControllerGetCapabilitiesResponse,
    ControllerPublishVolumeRequest, ControllerPublishVolumeResponse, ControllerServiceCapability,
    ControllerUnpublishVolumeRequest, ControllerUnpublishVolumeResponse, CreateVolumeRequest,
    CreateVolumeResponse, DeleteVolumeRequest, DeleteVolumeResponse, GetCapacityRequest,
    GetCapacityResponse, ValidateVolumeCapabilitiesRequest, ValidateVolumeCapabilitiesResponse,
    Volume, VolumeCapability,
};
use crate::{NQN, PATH};

/// How long a signed change is good for. It is sent right away.
const LIFETIME: Duration = Duration::from_secs(60);
const DEFAULT_SIZE: u64 = 1 << 30;
const BLOCK: u64 = nook_config::Volume::BLOCK;

/// The Nook host that has the volumes.
pub struct Host {
    endpoint: String,
    pki: PathBuf,
}

impl Host {
    pub fn new(endpoint: String, pki: PathBuf) -> Self {
        Self { endpoint, pki }
    }

    fn read(&self, file: &str) -> Result<String, Status> {
        let path = self.pki.join(file);
        std::fs::read_to_string(&path)
            .map_err(|e| Status::internal(format!("read {}: {e}", path.display())))
    }

    /// Reads the certificate each time, so a renewed one is used at once.
    async fn connect(&self) -> Result<nook_api::NookClient<tonic::transport::Channel>, Status> {
        let [ca, cert, key] = ["ca.crt", "tls.crt", "tls.key"].map(|f| self.read(f));
        nook_api::connect(
            &self.endpoint,
            ca?.as_bytes(),
            cert?.as_bytes(),
            key?.as_bytes(),
        )
        .await
        .map_err(|e| Status::unavailable(format!("connect to {}: {e}", self.endpoint)))
    }

    async fn look(&self, name: Option<&str>) -> Result<ProvisionedResponse, Status> {
        let name = name.map(Into::into);
        let mut c = self.connect().await?;
        Ok(c.provisioned(ProvisionedRequest { name })
            .await
            .map_err(passed_on)?
            .into_inner())
    }

    async fn volume(&self, name: &str) -> Result<Option<ProvisionedVolume>, Status> {
        Ok(self.look(Some(name)).await?.volumes.pop())
    }

    async fn change(&self, change: Change) -> Result<(), Status> {
        let key = self.read("tls.key")?;
        let now = self.look(Some(change.name())).await?;
        let digest = approval::change_digest(&change, &now.boot_id);
        let not_after = approval::deadline(LIFETIME);
        let signature = approval::sign(&key, &digest, &now.hostname, not_after)
            .map_err(|e| Status::internal(format!("sign the change: {e}")))?;
        tracing::info!(?change, "asking the host");
        let request = ChangeProvisionedRequest {
            change: Some(change.into()),
            approval: Some(Approval {
                digest,
                host: now.hostname,
                not_after,
                signature,
            }),
        };
        let mut c = self.connect().await?;
        c.change_provisioned(request).await.map_err(passed_on)?;
        Ok(())
    }
}

/// The host's answer without the details that only its own clients know.
fn passed_on(s: Status) -> Status {
    Status::new(s.code(), format!("the host says: {}", s.message()))
}

pub struct Controller {
    host: Host,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Files,
    Block,
}

impl Controller {
    pub fn new(host: Host) -> Self {
        Self { host }
    }

    async fn existing(&self, id: &str) -> Result<ProvisionedVolume, Status> {
        needs(id, "volume_id")?;
        self.host
            .volume(id)
            .await?
            .ok_or_else(|| Status::not_found(format!("there is no volume {id}")))
    }
}

pub(crate) fn needs(value: &str, field: &str) -> Result<(), Status> {
    if value.is_empty() {
        return Err(Status::invalid_argument(format!("{field} is missing")));
    }
    Ok(())
}

/// The name on the host for what Kubernetes calls `name`, usually the same.
fn volume_name(name: &str) -> String {
    let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
    if name.len() <= 63 && !name.starts_with('-') && name.bytes().all(plain) {
        return name.into();
    }
    let hash = Sha256::digest(name.as_bytes());
    let hex: String = hash.iter().take(16).map(|b| format!("{b:02x}")).collect();
    format!("csi-{hex}")
}

/// The smallest size in `range` that the host takes.
fn size(range: Option<&CapacityRange>, kind: Kind) -> Result<u64, Status> {
    let (at_least, at_most) = range.map_or((0, 0), |r| (r.required_bytes, r.limit_bytes));
    let parse =
        |n: i64| u64::try_from(n).map_err(|_| Status::invalid_argument("a size can't be negative"));
    let (at_least, at_most) = (parse(at_least)?, parse(at_most)?);
    let wanted = match (at_least, at_most) {
        (0, 0) => DEFAULT_SIZE,
        (0, most) => DEFAULT_SIZE.min(most / BLOCK * BLOCK),
        (least, _) => least,
    };
    let size = match kind {
        Kind::Files => wanted,
        Kind::Block => wanted.next_multiple_of(BLOCK),
    };
    if size == 0 || (at_most != 0 && size > at_most) {
        return Err(Status::out_of_range(format!(
            "no size from {at_least} to {at_most} is possible"
        )));
    }
    Ok(size)
}

fn fits(size: u64, range: Option<&CapacityRange>) -> bool {
    range.is_none_or(|r| {
        let size = i64::try_from(size).unwrap_or(i64::MAX);
        size >= r.required_bytes && (r.limit_bytes == 0 || size <= r.limit_bytes)
    })
}

fn many_nodes(c: &VolumeCapability) -> bool {
    use Mode::{MultiNodeMultiWriter, MultiNodeReaderOnly, MultiNodeSingleWriter};
    let mode = c.access_mode.as_ref().map(|m| m.mode());
    matches!(
        mode,
        Some(MultiNodeMultiWriter | MultiNodeReaderOnly | MultiNodeSingleWriter)
    )
}

/// Why a volume of `kind` can't be used like this.
fn unfit(kind: Kind, capabilities: &[VolumeCapability]) -> Option<String> {
    for c in capabilities {
        match (kind, &c.access_type) {
            (Kind::Files, Some(AccessType::Block(_))) => {
                return Some("only volumes of type block can be raw block devices".into());
            }
            (Kind::Block, _) if many_nodes(c) => {
                return Some("only volumes of type files can be used by several nodes".into());
            }
            (Kind::Block, Some(AccessType::Mount(m))) if !matches!(&m.fs_type[..], "" | "ext4") => {
                return Some(format!(
                    "the filesystem can only be ext4, not {}",
                    m.fs_type
                ));
            }
            _ => {}
        }
    }
    None
}

fn checked(capabilities: &[VolumeCapability]) -> Result<(), Status> {
    if capabilities.is_empty() {
        return Err(Status::invalid_argument("volume_capabilities is missing"));
    }
    if capabilities.iter().any(|c| c.access_type.is_none()) {
        return Err(Status::invalid_argument("a capability has no access type"));
    }
    Ok(())
}

fn kind_of(v: &ProvisionedVolume) -> Kind {
    match v.path {
        Some(_) => Kind::Files,
        None => Kind::Block,
    }
}

fn answer(v: ProvisionedVolume) -> Volume {
    Volume {
        capacity_bytes: v.size as i64,
        volume_id: v.name,
        volume_context: v.path.map(|p| (PATH.to_string(), p)).into_iter().collect(),
        ..Default::default()
    }
}

#[tonic::async_trait]
impl controller_server::Controller for Controller {
    async fn create_volume(
        &self,
        req: Request<CreateVolumeRequest>,
    ) -> Result<Response<CreateVolumeResponse>, Status> {
        let r = req.into_inner();
        needs(&r.name, "name")?;
        checked(&r.volume_capabilities)?;
        if r.volume_content_source.is_some() {
            return Err(Status::invalid_argument(
                "volumes can't be made from snapshots or other volumes",
            ));
        }
        let (mut kind, mut sparse) = (Kind::Files, false);
        for (key, value) in &r.parameters {
            match (&key[..], &value[..]) {
                ("type", "files") => kind = Kind::Files,
                ("type", "block") => kind = Kind::Block,
                ("sparse", "true") => sparse = true,
                ("sparse", "false") => sparse = false,
                _ => {
                    return Err(Status::invalid_argument(format!(
                        "the StorageClass has the parameter {key}: {value}; possible are type: \
                         files or block, and sparse: true or false"
                    )));
                }
            }
        }
        if let Some(why) = unfit(kind, &r.volume_capabilities) {
            return Err(Status::invalid_argument(why));
        }

        let name = volume_name(&r.name);
        let range = r.capacity_range.as_ref();
        let size = size(range, kind)?;
        if let Some(v) = self.host.volume(&name).await? {
            if kind_of(&v) != kind || !fits(v.size, range) {
                return Err(Status::already_exists(format!(
                    "{name} exists already, and is different"
                )));
            }
            return Ok(Response::new(CreateVolumeResponse {
                volume: Some(answer(v)),
            }));
        }
        let change = match kind {
            Kind::Files => Change::CreateFiles {
                name: name.clone(),
                size,
            },
            Kind::Block => Change::CreateBlock {
                name: name.clone(),
                size,
                sparse,
            },
        };
        self.host.change(change).await?;
        let made = self.existing(&name).await?;
        Ok(Response::new(CreateVolumeResponse {
            volume: Some(answer(made)),
        }))
    }

    async fn delete_volume(
        &self,
        req: Request<DeleteVolumeRequest>,
    ) -> Result<Response<DeleteVolumeResponse>, Status> {
        let name = req.into_inner().volume_id;
        needs(&name, "volume_id")?;
        self.host.change(Change::Destroy { name }).await?;
        Ok(Response::new(DeleteVolumeResponse {}))
    }

    async fn controller_publish_volume(
        &self,
        req: Request<ControllerPublishVolumeRequest>,
    ) -> Result<Response<ControllerPublishVolumeResponse>, Status> {
        let r = req.into_inner();
        needs(&r.volume_id, "volume_id")?;
        needs(&r.node_id, "node_id")?;
        let capability = r.volume_capability.as_slice();
        checked(capability)?;
        let v = self.existing(&r.volume_id).await?;
        if let Some(why) = unfit(kind_of(&v), capability) {
            return Err(Status::invalid_argument(why));
        }
        let Some(nqn) = v.nqn else {
            return Ok(Response::new(ControllerPublishVolumeResponse::default()));
        };
        self.host
            .change(Change::Publish {
                name: r.volume_id,
                host: r.node_id,
            })
            .await?;
        Ok(Response::new(ControllerPublishVolumeResponse {
            publish_context: [(NQN.to_string(), nqn)].into(),
        }))
    }

    async fn controller_unpublish_volume(
        &self,
        req: Request<ControllerUnpublishVolumeRequest>,
    ) -> Result<Response<ControllerUnpublishVolumeResponse>, Status> {
        let r = req.into_inner();
        needs(&r.volume_id, "volume_id")?;
        let done = Response::new(ControllerUnpublishVolumeResponse {});
        let Some(v) = self.host.volume(&r.volume_id).await? else {
            return Ok(done);
        };
        // No node means all of them, and there is only ever one.
        let host = Some(r.node_id).filter(|n| !n.is_empty()).or(v.host);
        if let (Some(_), Some(host)) = (v.nqn, host) {
            let name = r.volume_id;
            self.host.change(Change::Unpublish { name, host }).await?;
        }
        Ok(done)
    }

    async fn validate_volume_capabilities(
        &self,
        req: Request<ValidateVolumeCapabilitiesRequest>,
    ) -> Result<Response<ValidateVolumeCapabilitiesResponse>, Status> {
        let r = req.into_inner();
        needs(&r.volume_id, "volume_id")?;
        checked(&r.volume_capabilities)?;
        let v = self.existing(&r.volume_id).await?;
        Ok(Response::new(
            match unfit(kind_of(&v), &r.volume_capabilities) {
                Some(message) => ValidateVolumeCapabilitiesResponse {
                    confirmed: None,
                    message,
                },
                None => ValidateVolumeCapabilitiesResponse {
                    confirmed: Some(Confirmed {
                        volume_context: r.volume_context,
                        volume_capabilities: r.volume_capabilities,
                        parameters: r.parameters,
                        ..Default::default()
                    }),
                    message: String::new(),
                },
            },
        ))
    }

    async fn get_capacity(
        &self,
        _: Request<GetCapacityRequest>,
    ) -> Result<Response<GetCapacityResponse>, Status> {
        // A name that no volume has, to not read them all.
        let room = self.host.look(Some("none")).await?.available;
        Ok(Response::new(GetCapacityResponse {
            available_capacity: i64::try_from(room).unwrap_or(i64::MAX),
            ..Default::default()
        }))
    }

    async fn controller_expand_volume(
        &self,
        req: Request<ControllerExpandVolumeRequest>,
    ) -> Result<Response<ControllerExpandVolumeResponse>, Status> {
        let r = req.into_inner();
        let v = self.existing(&r.volume_id).await?;
        let kind = kind_of(&v);
        if r.capacity_range.is_none() {
            return Err(Status::invalid_argument("capacity_range is missing"));
        }
        let mut size = size(r.capacity_range.as_ref(), kind)?;
        if size > v.size {
            let name = r.volume_id;
            self.host.change(Change::Grow { name, size }).await?;
        } else {
            size = v.size;
        }
        Ok(Response::new(ControllerExpandVolumeResponse {
            capacity_bytes: size as i64,
            node_expansion_required: kind == Kind::Block,
        }))
    }

    async fn controller_get_capabilities(
        &self,
        _: Request<ControllerGetCapabilitiesRequest>,
    ) -> Result<Response<ControllerGetCapabilitiesResponse>, Status> {
        let capabilities = [
            Rpc::CreateDeleteVolume,
            Rpc::PublishUnpublishVolume,
            Rpc::ExpandVolume,
            Rpc::GetCapacity,
        ]
        .map(|t| ControllerServiceCapability {
            r#type: Some(Type::Rpc(controller_service_capability::Rpc {
                r#type: t.into(),
            })),
        });
        Ok(Response::new(ControllerGetCapabilitiesResponse {
            capabilities: capabilities.into(),
        }))
    }
}
