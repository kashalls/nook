use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use nook_api::events::event;
use nook_api::pki::Role;
use nook_api::pki::approval::{Approval, Change};
use nook_api::v1alpha1::{
    ActOnWorkloadRequest, ActOnWorkloadResponse, ApplyRequest, ApplyResponse,
    ChangeProvisionedRequest, ChangeProvisionedResponse, CopiesRequest, CopiesResponse, Copy,
    Device, DevicesRequest, DevicesResponse, DisksRequest, DisksResponse, Event, EventsRequest,
    GetConfigRequest, GetConfigResponse, IscsiInitiator, IscsiShare, IscsiSharesRequest,
    IscsiSharesResponse, LocateRequest, LocateResponse, LogCertificateRequestRequest,
    LogCertificateRequestResponse, LogLine, NvmeHost, NvmeProvisioner, NvmeShare,
    NvmeSharesRequest, NvmeSharesResponse, Offer, OffersRequest, OffersResponse, PlanRequest,
    PlanResponse, PlanRollbackRequest, Point, PoolsRequest, PoolsResponse, ProvisionedRequest,
    ProvisionedResponse, ProvisionedVolume, RebootRequest, RebootResponse,
    ReplicationCertificateRequestRequest, ReplicationCertificateRequestResponse, RollBackRequest,
    RollBackResponse, SendSnapshotRequest, SetIscsiSecretRequest, SetIscsiSecretResponse,
    SetNvmeKeyRequest, SetNvmeKeyResponse, SetPasswordRequest, SetPasswordResponse, Severity,
    Snapshot, SnapshotData, SnapshotsRequest, SystemRequest, SystemResponse, ToolboxImageRequest,
    ToolboxImageResponse, ToolboxInput, ToolboxOutput, UnlockRequest, UnlockResponse,
    UpdatesRequest, UpdatesResponse, UpgradeRequest, UpgradeResponse, User, UsersRequest,
    UsersResponse, VersionRequest, VersionResponse, WorkloadAction, WorkloadLogsRequest,
    WorkloadsRequest, WorkloadsResponse, send_snapshot_request as wire,
};
use nook_config::Config;
use nook_host::os::{IN_MAINTENANCE, in_maintenance};
use nook_host::workloads::MAX_LINES;
use nook_host::{Action, ErrorKind, Host, HostError, Part};
use nook_plan::Plan;
use sha2::{Digest, Sha256};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{Semaphore, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};

#[cfg(unix)]
use nook_api::v1alpha1::{OpenToolbox, toolbox_input};

use crate::events::Hub;
use crate::replicate::{QUEUE, Replicator};
use crate::store::Store;

/// How often a client following a workload's log gets what is new.
const LOG_CHECK: Duration = Duration::from_secs(1);

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const COMMIT: &str = match option_env!("NOOK_COMMIT") {
    Some(c) => c,
    None => "unknown",
};

fn image_version() -> String {
    ["/etc/os-release", "/usr/lib/os-release"]
        .iter()
        .find_map(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| nook_host::os::image_version(&s))
        .unwrap_or_default()
}

/// An approval from the wire, signed by the key of the caller's certificate.
fn approval_of<T>(req: &Request<T>, a: nook_api::v1alpha1::Approval) -> Approval {
    approval_by(certificate(req), a)
}

/// The caller's certificate, DER.
fn certificate<T>(req: &Request<T>) -> Vec<u8> {
    req.peer_certs()
        .and_then(|c| c.first().map(|c| c.to_vec()))
        .unwrap_or_default()
}

fn approval_by(cert: Vec<u8>, a: nook_api::v1alpha1::Approval) -> Approval {
    Approval {
        digest: a.digest,
        host: a.host,
        not_after: a.not_after,
        signature: a.signature,
        cert,
    }
}

pub struct Service {
    pub host: Arc<dyn Host>,
    pub store: Arc<Store>,
    /// A fixed name to report; `None` reports the host's current one, which
    /// the config can change.
    pub hostname: Option<String>,
    pub events: Arc<Hub>,
    /// Where nook-logship puts the request to sign its certificate.
    pub log_request: PathBuf,
    pub replicator: Arc<Replicator>,
    /// One for each stream that other hosts may fetch at once.
    pub sends: Arc<Semaphore>,
    /// Where the toolbox listens once it's open.
    pub toolbox: PathBuf,
}

/// How many snapshots other hosts may fetch at once.
pub const MAX_SENDS: usize = 8;

/// Passes a stream on in the pieces it is written in.
struct Pieces(mpsc::Sender<Result<SnapshotData, Status>>);

impl std::io::Write for Pieces {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let data = buf.to_vec();
        self.0
            .blocking_send(Ok(SnapshotData { data }))
            .map_err(|_| std::io::ErrorKind::BrokenPipe)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The name in the caller's certificate, if that has the role `needed`.
fn named<T>(req: &Request<T>, needed: Role) -> Result<String, Status> {
    allow(req, needed)?;
    req.peer_certs()
        .and_then(|c| nook_api::pki::name_of(c.first()?))
        .ok_or_else(|| Status::permission_denied("the client certificate has no name"))
}

/// Who made a request: a short fingerprint of the client certificate.
fn caller<T>(req: &Request<T>) -> String {
    req.peer_certs()
        .and_then(|c| {
            c.first()
                .map(|c| hex::encode(&Sha256::digest(c.as_ref())[..8]))
        })
        .unwrap_or_else(|| "unauthenticated".into())
}

/// Check the caller's role, and log refusals with who was refused.
fn allow<T>(req: &Request<T>, needed: Role) -> Result<(), Status> {
    nook_api::authorize(req, needed).inspect_err(|_| {
        tracing::warn!(caller = %caller(req), ?needed, "refused: role too low");
    })
}

fn internal(e: impl std::fmt::Display) -> Status {
    Status::internal(e.to_string())
}

fn status(e: HostError) -> Status {
    match e.kind {
        ErrorKind::Invalid => Status::invalid_argument(e.message),
        ErrorKind::Unavailable => Status::unavailable(e.message),
        ErrorKind::Precondition => Status::failed_precondition(e.message),
        ErrorKind::Denied => Status::permission_denied(e.message),
        ErrorKind::Aborted => Status::aborted(e.message),
        ErrorKind::Internal => Status::internal(e.message),
    }
}

impl Service {
    /// The users in the config last applied.
    async fn configured_users(&self) -> Result<Vec<nook_config::User>, Status> {
        let store = self.store.clone();
        let latest = tokio::task::spawn_blocking(move || store.latest())
            .await
            .map_err(internal)?
            .map_err(internal)?;
        let Some((_, yaml)) = latest else {
            return Ok(Vec::new());
        };
        Ok(Config::from_yaml(&yaml).map_err(internal)?.identity.users)
    }

    async fn blocking<T, F>(&self, f: F) -> Result<T, Status>
    where
        F: FnOnce(&dyn Host) -> Result<T, HostError> + Send + 'static,
        T: Send + 'static,
    {
        let host = self.host.clone();
        tokio::task::spawn_blocking(move || f(host.as_ref()))
            .await
            .map_err(internal)?
            .map_err(status)
    }
}

fn parse(yaml: &str) -> Result<Config, Status> {
    Config::from_yaml(yaml).map_err(|e| Status::invalid_argument(e.to_string()))
}

#[cfg(unix)]
use crate::images::pin as pin_images;

#[cfg(not(unix))]
fn pin_images(_: &mut Config) -> Vec<String> {
    Vec::new()
}

fn plan_json(p: &Plan) -> String {
    serde_json::to_string(p).expect("plan always serializes")
}

#[tonic::async_trait]
impl nook_api::Nook for Service {
    type EventsStream = ReceiverStream<Result<Event, Status>>;
    type SnapshotsStream = tokio_stream::Iter<std::vec::IntoIter<Result<Snapshot, Status>>>;
    type WorkloadLogsStream = ReceiverStream<Result<LogLine, Status>>;
    type ToolboxStream = ReceiverStream<Result<ToolboxOutput, Status>>;

    async fn events(
        &self,
        req: Request<EventsRequest>,
    ) -> Result<Response<Self::EventsStream>, Status> {
        allow(&req, Role::Read)?;
        let EventsRequest { after, follow } = req.into_inner();
        let (past, mut rx) = self.events.since(after);
        let (tx, out) = tokio::sync::mpsc::channel(64);
        tokio::spawn(async move {
            let mut last = after;
            for e in past {
                last = e.seq;
                if tx.send(Ok(e)).await.is_err() {
                    return;
                }
            }
            if !follow {
                return;
            }
            loop {
                let e = tokio::select! {
                    _ = tx.closed() => return,
                    e = rx.recv() => e,
                };
                match e {
                    Ok(e) if e.seq > last => {
                        last = e.seq;
                        if tx.send(Ok(e)).await.is_err() {
                            return;
                        }
                    }
                    Ok(_) => {}
                    Err(RecvError::Lagged(_)) => {
                        let _ = tx
                            .send(Err(Status::resource_exhausted(format!(
                                "fell behind the event stream; ask again with after {last}"
                            ))))
                            .await;
                        return;
                    }
                    Err(RecvError::Closed) => return,
                }
            }
        });
        Ok(Response::new(ReceiverStream::new(out)))
    }

    async fn system(
        &self,
        req: Request<SystemRequest>,
    ) -> Result<Response<SystemResponse>, Status> {
        allow(&req, Role::Read)?;
        let (host, store) = (self.host.clone(), self.store.clone());
        let r = tokio::task::spawn_blocking(move || {
            let mut r = crate::system::gather(std::path::Path::new("/"));
            let maintenance = in_maintenance();
            r.problems = crate::health::host_problems(
                std::path::Path::new("/sys"),
                &store,
                host.as_ref(),
                maintenance,
            );
            if maintenance {
                r.problems.push(IN_MAINTENANCE.into());
            }
            r
        })
        .await
        .map_err(internal)?;
        Ok(Response::new(r))
    }

    async fn version(
        &self,
        req: Request<VersionRequest>,
    ) -> Result<Response<VersionResponse>, Status> {
        allow(&req, Role::Read)?;
        Ok(Response::new(VersionResponse {
            version: VERSION.into(),
            commit: COMMIT.into(),
            hostname: self.hostname.clone().unwrap_or_else(nook_host::hostname),
            image_version: image_version(),
            maintenance: in_maintenance(),
        }))
    }

    async fn disks(&self, req: Request<DisksRequest>) -> Result<Response<DisksResponse>, Status> {
        allow(&req, Role::Read)?;
        let (disks, empty) = self.blocking(|h| Ok((h.disks()?, h.empty_bays()?))).await?;
        Ok(Response::new(DisksResponse {
            disks: disks.iter().map(crate::disk).collect(),
            empty_bays: empty.iter().map(crate::bay).collect(),
        }))
    }

    async fn devices(
        &self,
        req: Request<DevicesRequest>,
    ) -> Result<Response<DevicesResponse>, Status> {
        allow(&req, Role::Read)?;
        let found = self.blocking(|h| h.devices()).await?;
        Ok(Response::new(DevicesResponse {
            devices: found
                .into_iter()
                .map(|d| Device {
                    path: d.path,
                    kind: match d.kind {
                        nook_config::DeviceKind::Serial => "serial",
                        nook_config::DeviceKind::Gpu => "gpu",
                    }
                    .into(),
                    driver: d.driver,
                    workloads: d.workloads,
                })
                .collect(),
        }))
    }

    async fn locate(
        &self,
        req: Request<LocateRequest>,
    ) -> Result<Response<LocateResponse>, Status> {
        allow(&req, Role::Admin)?;
        let LocateRequest { disk, on } = req.into_inner();
        self.blocking(move |h| h.locate(&disk, on)).await?;
        Ok(Response::new(LocateResponse {}))
    }

    async fn pools(&self, req: Request<PoolsRequest>) -> Result<Response<PoolsResponse>, Status> {
        allow(&req, Role::Read)?;
        let p = self.blocking(|h| h.pools()).await?;
        Ok(Response::new(PoolsResponse {
            pools: p.pools.iter().map(nook_api::pool).collect(),
            importable: p.importable.iter().map(nook_api::importable).collect(),
        }))
    }

    async fn snapshots(
        &self,
        req: Request<SnapshotsRequest>,
    ) -> Result<Response<Self::SnapshotsStream>, Status> {
        allow(&req, Role::Read)?;
        let dataset = Some(req.into_inner().dataset).filter(|d| !d.is_empty());
        let all = self
            .blocking(move |h| h.snapshots(dataset.as_deref()))
            .await?;
        let all: Vec<_> = all.into_iter().map(|s| Ok(nook_api::snapshot(s))).collect();
        Ok(Response::new(tokio_stream::iter(all)))
    }

    async fn plan(&self, req: Request<PlanRequest>) -> Result<Response<PlanResponse>, Status> {
        allow(&req, Role::Read)?;
        let who = caller(&req);
        let mut cfg = parse(&req.get_ref().config_yaml)?;
        let plan = self
            .blocking(move |h| {
                let problems = pin_images(&mut cfg);
                let mut plan = h.plan(&cfg)?;
                plan.warnings.extend(problems);
                Ok(plan)
            })
            .await?;
        tracing::info!(
            caller = %who,
            plan = %plan.hash,
            steps = plan.steps.len(),
            blockers = plan.blockers.len(),
            "plan"
        );
        Ok(Response::new(PlanResponse {
            plan_json: plan_json(&plan),
        }))
    }

    async fn apply(&self, req: Request<ApplyRequest>) -> Result<Response<ApplyResponse>, Status> {
        allow(&req, Role::Admin)?;
        let who = caller(&req);
        let approval = req.get_ref().approval.clone().map(|a| approval_of(&req, a));
        let cfg = parse(&req.into_inner().config_yaml)?;

        let (mut c, w) = (cfg.clone(), who.clone());
        let store = self.store.clone();
        let yaml = cfg.to_yaml();
        // Together, because a client that goes away while it waits drops what
        // comes after the first.
        let result = self
            .blocking(move |h| {
                pin_images(&mut c);
                let applied = h.apply(&c, approval.as_ref(), &w)?;
                Ok((applied, store.save(&yaml)))
            })
            .await;
        let (applied, saved) = match result {
            Ok(a) => a,
            Err(e) => {
                tracing::warn!(caller = %who, error = %e.message(), "apply refused or failed");
                return Err(e);
            }
        };
        let generation =
            saved.map_err(|e| internal(format!("plan applied but saving config failed: {e}")))?;
        tracing::info!(
            caller = %who,
            plan = %applied.plan.hash,
            steps = applied.steps_run,
            generation,
            "apply succeeded"
        );
        if applied.steps_run > 0 {
            self.events.publish(event(
                Severity::Info,
                "config.applied",
                &format!("generation {generation}"),
                format!(
                    "config generation {generation} applied by {who}: {} step(s)",
                    applied.steps_run
                ),
            ));
        }
        Ok(Response::new(ApplyResponse {
            plan_json: plan_json(&applied.plan),
            steps_run: u32::try_from(applied.steps_run).unwrap_or(u32::MAX),
            generation,
        }))
    }

    async fn get_config(
        &self,
        req: Request<GetConfigRequest>,
    ) -> Result<Response<GetConfigResponse>, Status> {
        allow(&req, Role::Read)?;
        let store = self.store.clone();
        let latest = tokio::task::spawn_blocking(move || store.latest())
            .await
            .map_err(internal)?
            .map_err(internal)?;
        let (generation, config_yaml) = latest.unwrap_or_default();
        Ok(Response::new(GetConfigResponse {
            config_yaml,
            generation,
        }))
    }

    async fn updates(
        &self,
        req: Request<UpdatesRequest>,
    ) -> Result<Response<UpdatesResponse>, Status> {
        allow(&req, Role::Read)?;
        let check = !req.get_ref().offline;
        let u = self.blocking(move |h| h.updates(check)).await?;
        let (upgrade_version, upgrade_state) = u
            .upgrade
            .map(|up| {
                let state = match up.state {
                    nook_host::UpgradeState::Running => "running",
                    nook_host::UpgradeState::Done => "done",
                    nook_host::UpgradeState::Failed => "failed",
                };
                (up.version, state.to_string())
            })
            .unwrap_or_default();
        Ok(Response::new(UpdatesResponse {
            running: u.running,
            boot_id: u.boot_id,
            available: u.available.unwrap_or_default(),
            installed: u.installed,
            upgrade_version,
            upgrade_state,
        }))
    }

    async fn upgrade(
        &self,
        req: Request<UpgradeRequest>,
    ) -> Result<Response<UpgradeResponse>, Status> {
        allow(&req, Role::Admin)?;
        let who = caller(&req);
        let approval = req.get_ref().approval.clone().map(|a| approval_of(&req, a));
        let version = req.into_inner().version;
        let (v, w) = (version.clone(), who.clone());
        self.blocking(move |h| h.upgrade(&v, approval.as_ref(), &w))
            .await?;
        self.events.publish(event(
            Severity::Info,
            "os.upgrade",
            &version,
            format!("upgrade to {version} started by {who}"),
        ));
        Ok(Response::new(UpgradeResponse {}))
    }

    async fn reboot(
        &self,
        req: Request<RebootRequest>,
    ) -> Result<Response<RebootResponse>, Status> {
        allow(&req, Role::Admin)?;
        let who = caller(&req);
        let approval = req.get_ref().approval.clone().map(|a| approval_of(&req, a));
        let maintenance = req.get_ref().maintenance;
        let w = who.clone();
        self.blocking(move |h| h.reboot(maintenance, approval.as_ref(), &w))
            .await?;
        let what = if maintenance {
            "reboot into maintenance mode"
        } else {
            "reboot"
        };
        self.events.publish(event(
            Severity::Warning,
            "os.reboot",
            "host",
            format!("{what} requested by {who}"),
        ));
        Ok(Response::new(RebootResponse {}))
    }

    #[cfg(unix)]
    async fn toolbox_image(
        &self,
        req: Request<ToolboxImageRequest>,
    ) -> Result<Response<ToolboxImageResponse>, Status> {
        allow(&req, Role::Admin)?;
        let image = req.into_inner().image;
        let image = tokio::task::spawn_blocking(move || crate::images::toolbox(&image))
            .await
            .map_err(internal)?
            .map_err(Status::unavailable)?;
        Ok(Response::new(ToolboxImageResponse { image }))
    }

    #[cfg(unix)]
    async fn toolbox(
        &self,
        req: Request<Streaming<ToolboxInput>>,
    ) -> Result<Response<Self::ToolboxStream>, Status> {
        allow(&req, Role::Admin)?;
        let (who, cert) = (caller(&req), certificate(&req));
        let mut input = req.into_inner();
        let Some(ToolboxInput {
            part: Some(toolbox_input::Part::Open(open)),
        }) = input.message().await?
        else {
            return Err(Status::invalid_argument("no toolbox to open"));
        };
        let OpenToolbox {
            image,
            seconds,
            approval,
        } = open;
        let approval = approval.map(|a| approval_by(cert, a));
        let (i, w) = (image.clone(), who.clone());
        self.blocking(move |h| h.open_toolbox(&i, seconds, approval.as_ref(), &w))
            .await?;
        self.events.publish(event(
            Severity::Warning,
            "toolbox.opened",
            "host",
            format!("{who} opened a toolbox from {image} for {seconds} s"),
        ));
        let (tx, out) = mpsc::channel(QUEUE);
        let (host, events, socket) = (self.host.clone(), self.events.clone(), self.toolbox.clone());
        tokio::spawn(async move {
            let mut how = String::new();
            if let Err(e) = crate::toolbox::relay(host, &socket, input, &tx).await {
                how = format!(": {}", e.message());
                let _ = tx.send(Err(e)).await;
            }
            events.publish(event(
                Severity::Info,
                "toolbox.closed",
                "host",
                format!("the toolbox of {who} closed{how}"),
            ));
        });
        Ok(Response::new(ReceiverStream::new(out)))
    }

    #[cfg(not(unix))]
    async fn toolbox_image(
        &self,
        _: Request<ToolboxImageRequest>,
    ) -> Result<Response<ToolboxImageResponse>, Status> {
        Err(Status::unimplemented("a toolbox needs Linux"))
    }

    #[cfg(not(unix))]
    async fn toolbox(
        &self,
        _: Request<Streaming<ToolboxInput>>,
    ) -> Result<Response<Self::ToolboxStream>, Status> {
        Err(Status::unimplemented("a toolbox needs Linux"))
    }

    async fn workloads(
        &self,
        req: Request<WorkloadsRequest>,
    ) -> Result<Response<WorkloadsResponse>, Status> {
        allow(&req, Role::Read)?;
        let list = self.blocking(|h| h.workloads()).await?;
        let workloads = list.workloads.iter().map(crate::workload).collect();
        Ok(Response::new(WorkloadsResponse {
            workloads,
            boot_id: list.boot_id,
        }))
    }

    async fn act_on_workload(
        &self,
        req: Request<ActOnWorkloadRequest>,
    ) -> Result<Response<ActOnWorkloadResponse>, Status> {
        allow(&req, Role::Admin)?;
        let who = caller(&req);
        let approval = req.get_ref().approval.clone().map(|a| approval_of(&req, a));
        let action = match req.get_ref().action() {
            WorkloadAction::Start => Action::Start,
            WorkloadAction::Stop => Action::Stop,
            WorkloadAction::Restart => Action::Restart,
            WorkloadAction::Unspecified => {
                return Err(Status::invalid_argument("no action was given"));
            }
        };
        let name = req.into_inner().name;
        let (n, w) = (name.clone(), who.clone());
        self.blocking(move |h| h.act_on_workload(&n, action, approval.as_ref(), &w))
            .await?;
        self.events.publish(event(
            Severity::Info,
            "workload.action",
            &name,
            format!("{} of workload {name} asked for by {who}", action.verb()),
        ));
        Ok(Response::new(ActOnWorkloadResponse {}))
    }

    async fn plan_rollback(
        &self,
        req: Request<PlanRollbackRequest>,
    ) -> Result<Response<PlanResponse>, Status> {
        allow(&req, Role::Read)?;
        let name = req.into_inner().name;
        let plan = self.blocking(move |h| h.plan_rollback(&name)).await?;
        Ok(Response::new(PlanResponse {
            plan_json: plan_json(&plan),
        }))
    }

    async fn roll_back(
        &self,
        req: Request<RollBackRequest>,
    ) -> Result<Response<RollBackResponse>, Status> {
        allow(&req, Role::Admin)?;
        let who = caller(&req);
        let approval = req.get_ref().approval.clone().map(|a| approval_of(&req, a));
        let name = req.into_inner().name;
        let (n, w) = (name.clone(), who.clone());
        self.blocking(move |h| h.roll_back(&n, approval.as_ref(), &w))
            .await?;
        self.events.publish(event(
            Severity::Warning,
            "workload.rolled-back",
            &name,
            format!("workload {name} put back to before its last update by {who}"),
        ));
        Ok(Response::new(RollBackResponse {}))
    }

    async fn log_certificate_request(
        &self,
        req: Request<LogCertificateRequestRequest>,
    ) -> Result<Response<LogCertificateRequestResponse>, Status> {
        allow(&req, Role::Read)?;
        match tokio::fs::read_to_string(&self.log_request).await {
            Ok(pem) => Ok(Response::new(LogCertificateRequestResponse { pem })),
            Err(e) => Err(Status::unavailable(format!(
                "read {}: {e}; is nook-logship running?",
                self.log_request.display()
            ))),
        }
    }

    async fn replication_certificate_request(
        &self,
        req: Request<ReplicationCertificateRequestRequest>,
    ) -> Result<Response<ReplicationCertificateRequestResponse>, Status> {
        allow(&req, Role::Read)?;
        let replicator = self.replicator.clone();
        let host = self.hostname.clone().unwrap_or_else(nook_host::hostname);
        let (pem, _) = tokio::task::spawn_blocking(move || replicator.request(&host))
            .await
            .map_err(internal)?
            .map_err(internal)?;
        Ok(Response::new(ReplicationCertificateRequestResponse { pem }))
    }

    async fn copies(
        &self,
        req: Request<CopiesRequest>,
    ) -> Result<Response<CopiesResponse>, Status> {
        allow(&req, Role::Read)?;
        let copies = self.blocking(|h| h.copies()).await?;
        let copies = copies
            .into_iter()
            .map(|c| {
                let progress = self.replicator.progress_of(&c);
                let latest = c.snapshots.last();
                let (fetching, fetched_bytes) = progress.fetching.unwrap_or_default();
                Copy {
                    latest: latest.and_then(|p| p.snapshot()).unwrap_or_default().into(),
                    latest_time: latest.map_or(0, |p| p.created),
                    snapshots: c.snapshots.len() as u32,
                    error: progress.error.unwrap_or_default(),
                    fetching,
                    fetched_bytes,
                    pull: c.pull,
                    dataset: c.dataset,
                    copy: c.copy,
                }
            })
            .collect();
        Ok(Response::new(CopiesResponse { copies }))
    }

    async fn offers(
        &self,
        req: Request<OffersRequest>,
    ) -> Result<Response<OffersResponse>, Status> {
        let reader = named(&req, Role::Replicate)?;
        let offers = self.blocking(move |h| h.offers(&reader)).await?;
        let offers = offers
            .into_iter()
            .map(|o| Offer {
                dataset: o.dataset,
                points: o
                    .points
                    .into_iter()
                    .map(|p| Point {
                        name: p.name,
                        guid: p.guid,
                        txg: p.txg,
                        created: p.created,
                    })
                    .collect(),
                error: o.error.unwrap_or_default(),
            })
            .collect();
        Ok(Response::new(OffersResponse { offers }))
    }

    type SendSnapshotStream = ReceiverStream<Result<SnapshotData, Status>>;

    async fn send_snapshot(
        &self,
        req: Request<SendSnapshotRequest>,
    ) -> Result<Response<Self::SendSnapshotStream>, Status> {
        let reader = named(&req, Role::Replicate)?;
        let SendSnapshotRequest { dataset, part } = req.into_inner();
        let part = match part {
            Some(wire::Part::Snapshot(wire::Whole { name, since })) => {
                Part::Snapshot { name, since }
            }
            Some(wire::Part::ResumeToken(token)) => Part::Resume { token },
            None => return Err(Status::invalid_argument("no part of the dataset")),
        };
        let permit = self.sends.clone().try_acquire_owned().map_err(|_| {
            Status::resource_exhausted(format!("{MAX_SENDS} snapshots are being sent already"))
        })?;
        let host = self.host.clone();
        let (tx, out) = mpsc::channel(QUEUE);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut pieces = Pieces(tx);
            if let Err(e) = host.send_snapshot(&reader, &dataset, &part, &mut pieces) {
                tracing::warn!(%reader, %dataset, error = %e, "sending a snapshot failed");
                let _ = pieces.0.blocking_send(Err(status(e)));
            }
        });
        Ok(Response::new(ReceiverStream::new(out)))
    }

    async fn users(&self, req: Request<UsersRequest>) -> Result<Response<UsersResponse>, Status> {
        allow(&req, Role::Read)?;
        let mut passwords = self.blocking(|h| h.passwords()).await?;
        let mut users: Vec<_> = self
            .configured_users()
            .await?
            .into_iter()
            .map(|u| User {
                password_set: passwords.set.remove(&u.name).unwrap_or_default(),
                name: u.name,
                uid: u.uid,
            })
            .collect();
        users.extend(passwords.set.into_iter().map(|(name, at)| User {
            name,
            uid: 0,
            password_set: at,
        }));
        Ok(Response::new(UsersResponse {
            users,
            boot_id: passwords.boot_id,
        }))
    }

    async fn unlock(
        &self,
        req: Request<UnlockRequest>,
    ) -> Result<Response<UnlockResponse>, Status> {
        allow(&req, Role::Admin)?;
        let who = caller(&req);
        let approval = req.get_ref().approval.clone().map(|a| approval_of(&req, a));
        let UnlockRequest { dataset, key, .. } = req.into_inner();
        let (d, w) = (dataset.clone(), who.clone());
        self.blocking(move |h| h.unlock(&d, &key, approval.as_ref(), &w))
            .await?;
        self.events.publish(event(
            Severity::Info,
            "dataset.unlocked",
            &dataset,
            format!("{dataset} unlocked by {who}"),
        ));
        Ok(Response::new(UnlockResponse {}))
    }

    async fn set_password(
        &self,
        req: Request<SetPasswordRequest>,
    ) -> Result<Response<SetPasswordResponse>, Status> {
        allow(&req, Role::Admin)?;
        let who = caller(&req);
        let approval = req.get_ref().approval.clone().map(|a| approval_of(&req, a));
        let SetPasswordRequest { name, nt_hash, .. } = req.into_inner();
        let removed = nt_hash.is_empty();
        if !removed
            && !self
                .configured_users()
                .await?
                .iter()
                .any(|u| u.name == name)
        {
            return Err(Status::invalid_argument(format!(
                "the config has no user {name:?}"
            )));
        }
        let (n, w) = (name.clone(), who.clone());
        self.blocking(move |h| h.set_password(&n, &nt_hash, approval.as_ref(), &w))
            .await?;
        let verb = if removed { "removed" } else { "set" };
        self.events.publish(event(
            Severity::Info,
            "user.password",
            &name,
            format!("password of {name} {verb} by {who}"),
        ));
        Ok(Response::new(SetPasswordResponse {}))
    }

    async fn nvme_shares(
        &self,
        req: Request<NvmeSharesRequest>,
    ) -> Result<Response<NvmeSharesResponse>, Status> {
        allow(&req, Role::Read)?;
        let r = self.blocking(|h| h.nvme_shares()).await?;
        let host = |(name, key_set)| NvmeHost { name, key_set };
        let share = |s: nook_host::NvmeShareInfo| NvmeShare {
            nqn: s.nqn,
            volume: s.volume,
            offered: s.offered,
            hosts: s.hosts.into_iter().map(host).collect(),
        };
        Ok(Response::new(NvmeSharesResponse {
            shares: r.shares.into_iter().map(share).collect(),
            boot_id: r.boot_id,
            provisioners: (r.provisioners.into_iter())
                .map(|p| NvmeProvisioner {
                    name: p.name,
                    hosts: p.hosts.into_iter().map(host).collect(),
                })
                .collect(),
        }))
    }

    async fn provisioned(
        &self,
        req: Request<ProvisionedRequest>,
    ) -> Result<Response<ProvisionedResponse>, Status> {
        let who = named(&req, Role::Provision)?;
        let name = req.into_inner().name;
        let r = self
            .blocking(move |h| h.provisioned(&who, name.as_deref()))
            .await?;
        let volume = |v: nook_host::Provisioned| ProvisionedVolume {
            name: v.name,
            size: v.size,
            path: v.path,
            nqn: v.nqn,
            host: v.host,
        };
        Ok(Response::new(ProvisionedResponse {
            boot_id: r.boot_id,
            hostname: r.hostname,
            parent: r.parent,
            available: r.available,
            volumes: r.volumes.into_iter().map(volume).collect(),
        }))
    }

    async fn change_provisioned(
        &self,
        req: Request<ChangeProvisionedRequest>,
    ) -> Result<Response<ChangeProvisionedResponse>, Status> {
        let name = named(&req, Role::Provision)?;
        let who = caller(&req);
        let approval = req.get_ref().approval.clone().map(|a| approval_of(&req, a));
        let change = (req.into_inner().change)
            .and_then(|c| c.known())
            .ok_or_else(|| Status::invalid_argument("no change, or one this host doesn't know"))?;
        let (c, w) = (change.clone(), who.clone());
        self.blocking(move |h| h.change_provisioned(&c, approval.as_ref(), &w))
            .await?;
        let volume = change.name();
        let what = match &change {
            Change::CreateFiles { .. } | Change::CreateBlock { .. } => "created".to_string(),
            Change::Grow { .. } => "grown".into(),
            Change::Publish { host, .. } => format!("offered to {host}"),
            Change::Unpublish { host, .. } => format!("no longer offered to {host}"),
            Change::Destroy { .. } => "destroyed".into(),
        };
        self.events.publish(event(
            Severity::Info,
            "provisioning.changed",
            volume,
            format!("volume {volume} of {name} {what} by {who}"),
        ));
        Ok(Response::new(ChangeProvisionedResponse {}))
    }

    async fn set_nvme_key(
        &self,
        req: Request<SetNvmeKeyRequest>,
    ) -> Result<Response<SetNvmeKeyResponse>, Status> {
        allow(&req, Role::Admin)?;
        let who = caller(&req);
        let approval = req.get_ref().approval.clone().map(|a| approval_of(&req, a));
        let SetNvmeKeyRequest { host, key, .. } = req.into_inner();
        let verb = if key.is_empty() { "removed" } else { "set" };
        let (n, w) = (host.clone(), who.clone());
        self.blocking(move |h| h.set_nvme_key(&n, &key, approval.as_ref(), &w))
            .await?;
        self.events.publish(event(
            Severity::Info,
            "nvme.key",
            &host,
            format!("NVMe key of {host} {verb} by {who}"),
        ));
        Ok(Response::new(SetNvmeKeyResponse {}))
    }

    async fn iscsi_shares(
        &self,
        req: Request<IscsiSharesRequest>,
    ) -> Result<Response<IscsiSharesResponse>, Status> {
        allow(&req, Role::Read)?;
        let r = self.blocking(|h| h.iscsi_shares()).await?;
        let initiator = |(name, secret_set)| IscsiInitiator { name, secret_set };
        let share = |s: nook_host::IscsiShareInfo| IscsiShare {
            iqn: s.iqn,
            volume: s.volume,
            offered: s.offered,
            initiators: s.initiators.into_iter().map(initiator).collect(),
        };
        Ok(Response::new(IscsiSharesResponse {
            shares: r.shares.into_iter().map(share).collect(),
            boot_id: r.boot_id,
        }))
    }

    async fn set_iscsi_secret(
        &self,
        req: Request<SetIscsiSecretRequest>,
    ) -> Result<Response<SetIscsiSecretResponse>, Status> {
        allow(&req, Role::Admin)?;
        let who = caller(&req);
        let approval = req.get_ref().approval.clone().map(|a| approval_of(&req, a));
        let SetIscsiSecretRequest {
            initiator, secret, ..
        } = req.into_inner();
        let verb = if secret.is_empty() { "removed" } else { "set" };
        let (n, w) = (initiator.clone(), who.clone());
        self.blocking(move |h| h.set_iscsi_secret(&n, &secret, approval.as_ref(), &w))
            .await?;
        self.events.publish(event(
            Severity::Info,
            "iscsi.secret",
            &initiator,
            format!("iSCSI secret of {initiator} {verb} by {who}"),
        ));
        Ok(Response::new(SetIscsiSecretResponse {}))
    }

    async fn workload_logs(
        &self,
        req: Request<WorkloadLogsRequest>,
    ) -> Result<Response<Self::WorkloadLogsStream>, Status> {
        allow(&req, Role::Read)?;
        let WorkloadLogsRequest {
            name,
            lines,
            follow,
        } = req.into_inner();
        let lines = match lines {
            0 => 100,
            n => n.min(MAX_LINES),
        };
        let n = name.clone();
        let mut batch = self
            .blocking(move |h| h.workload_logs(&n, None, lines))
            .await?;
        let host = self.host.clone();
        let (tx, out) = tokio::sync::mpsc::channel(64);
        tokio::spawn(async move {
            let mut last = None;
            loop {
                for l in std::mem::take(&mut batch) {
                    last = Some(l.cursor);
                    let line = LogLine {
                        time: l.time,
                        message: l.message,
                    };
                    if tx.send(Ok(line)).await.is_err() {
                        return;
                    }
                }
                if !follow {
                    return;
                }
                tokio::select! {
                    _ = tx.closed() => return,
                    () = tokio::time::sleep(LOG_CHECK) => {}
                }
                let (host, name, after) = (host.clone(), name.clone(), last.clone());
                let next = tokio::task::spawn_blocking(move || {
                    // Without a line to go on from, anything there is new.
                    host.workload_logs(&name, after.as_deref(), MAX_LINES)
                })
                .await;
                batch = match next {
                    Ok(Ok(b)) => b,
                    Ok(Err(e)) => {
                        let _ = tx.send(Err(status(e))).await;
                        return;
                    }
                    Err(_) => return,
                };
            }
        });
        Ok(Response::new(ReceiverStream::new(out)))
    }
}
