//! What the pages need from the host.

use std::path::PathBuf;
use std::time::Duration;

use nook_api::NookClient;
use nook_api::v1alpha1::{
    CopiesRequest, Copy, DisksRequest, DisksResponse, Event, EventsRequest, GetConfigRequest,
    GetConfigResponse, IscsiSharesRequest, IscsiSharesResponse, LogLine, NvmeSharesRequest,
    NvmeSharesResponse, PlanRequest, PoolsRequest, PoolsResponse, Snapshot, SnapshotsRequest,
    SystemRequest, SystemResponse, UpdatesRequest, UpdatesResponse, VersionRequest,
    VersionResponse, Workload, WorkloadLogsRequest, WorkloadsRequest,
};
use nook_config::Config;
use nook_plan::Plan;
use tokio::sync::Mutex;
use tonic::transport::Channel;
use tonic::{Code, Status, Streaming};

const TIMEOUT: Duration = Duration::from_secs(15);
const LOG_LINES: u32 = 500;

pub struct Host {
    endpoint: String,
    pki: PathBuf,
    client: Mutex<Option<NookClient<Channel>>>,
}

pub struct Overview {
    pub version: VersionResponse,
    pub system: SystemResponse,
    pub updates: UpdatesResponse,
    pub pools: PoolsResponse,
    pub disks: DisksResponse,
    pub workloads: Vec<Workload>,
    pub events: Vec<Event>,
}

pub struct Shares {
    /// `None` while no config that this version understands is applied.
    pub config: Option<Config>,
    pub nvme: NvmeSharesResponse,
    pub iscsi: IscsiSharesResponse,
    pub copies: Vec<Copy>,
}

async fn all<T>(mut from: Streaming<T>) -> Result<Vec<T>, Status> {
    let mut items = Vec::new();
    while let Some(item) = from.message().await? {
        items.push(item);
    }
    Ok(items)
}

impl Host {
    pub fn new(endpoint: String, pki: PathBuf) -> Self {
        Self {
            endpoint,
            pki,
            client: Mutex::default(),
        }
    }

    pub fn name(&self) -> &str {
        &self.endpoint
    }

    async fn connect(&self) -> Result<NookClient<Channel>, Status> {
        let read = |f: &str| {
            let path = self.pki.join(f);
            std::fs::read(&path)
                .map_err(|e| Status::internal(format!("read {}: {e}", path.display())))
        };
        let (ca, cert, key) = (read("ca.crt")?, read("tls.crt")?, read("tls.key")?);
        nook_api::connect(&self.endpoint, &ca, &cert, &key)
            .await
            .map_err(|e| Status::unavailable(e.to_string()))
    }

    /// Ask the host something, over the connection that is there. After an
    /// error, the next one gets a new connection, with the certificate read again.
    async fn ask<T>(
        &self,
        what: impl AsyncFnOnce(NookClient<Channel>) -> Result<T, Status>,
    ) -> Result<T, Status> {
        let answer = tokio::time::timeout(TIMEOUT, async {
            let mut kept = self.client.lock().await;
            let client = match &*kept {
                Some(c) => c.clone(),
                None => kept.insert(self.connect().await?).clone(),
            };
            drop(kept);
            what(client).await
        });
        let answer = (answer.await).unwrap_or_else(|_| {
            let secs = TIMEOUT.as_secs();
            Err(Status::deadline_exceeded(format!(
                "no answer within {secs}s"
            )))
        });
        if let Err(e) = &answer
            && e.code() != Code::InvalidArgument
        {
            tracing::warn!(host = %self.endpoint, error = %e, "asking the host failed");
            *self.client.lock().await = None;
        }
        answer
    }

    pub async fn overview(&self) -> Result<Overview, Status> {
        self.ask(async |mut c| {
            Ok(Overview {
                version: c.version(VersionRequest {}).await?.into_inner(),
                system: c.system(SystemRequest {}).await?.into_inner(),
                // A host that isn't an image has none.
                updates: (c.updates(UpdatesRequest { offline: true }).await)
                    .map(|u| u.into_inner())
                    .unwrap_or_default(),
                pools: c.pools(PoolsRequest {}).await?.into_inner(),
                disks: c.disks(DisksRequest {}).await?.into_inner(),
                workloads: c
                    .workloads(WorkloadsRequest {})
                    .await?
                    .into_inner()
                    .workloads,
                events: past_events(&mut c).await?,
            })
        })
        .await
    }

    pub async fn storage(&self) -> Result<(PoolsResponse, DisksResponse), Status> {
        self.ask(async |mut c| {
            Ok((
                c.pools(PoolsRequest {}).await?.into_inner(),
                c.disks(DisksRequest {}).await?.into_inner(),
            ))
        })
        .await
    }

    pub async fn snapshots(&self) -> Result<Vec<Snapshot>, Status> {
        self.ask(async |mut c| {
            let request = SnapshotsRequest::default();
            all(c.snapshots(request).await?.into_inner()).await
        })
        .await
    }

    pub async fn shares(&self) -> Result<Shares, Status> {
        self.ask(async |mut c| {
            let config = c.get_config(GetConfigRequest {}).await?.into_inner();
            Ok(Shares {
                config: Config::from_yaml(&config.config_yaml).ok(),
                nvme: c.nvme_shares(NvmeSharesRequest {}).await?.into_inner(),
                iscsi: c.iscsi_shares(IscsiSharesRequest {}).await?.into_inner(),
                copies: c.copies(CopiesRequest {}).await?.into_inner().copies,
            })
        })
        .await
    }

    pub async fn workloads(&self) -> Result<Vec<Workload>, Status> {
        self.ask(async |mut c| {
            Ok((c.workloads(WorkloadsRequest {}).await?)
                .into_inner()
                .workloads)
        })
        .await
    }

    pub async fn logs(&self, name: &str) -> Result<Vec<LogLine>, Status> {
        self.ask(async |mut c| {
            let request = WorkloadLogsRequest {
                name: name.into(),
                lines: LOG_LINES,
                follow: false,
            };
            all(c.workload_logs(request).await?.into_inner()).await
        })
        .await
    }

    pub async fn events(&self) -> Result<Vec<Event>, Status> {
        self.ask(async |mut c| past_events(&mut c).await).await
    }

    pub async fn config(&self) -> Result<GetConfigResponse, Status> {
        self.ask(async |mut c| Ok(c.get_config(GetConfigRequest {}).await?.into_inner()))
            .await
    }

    pub async fn plan(&self, config: &str) -> Result<Plan, Status> {
        self.ask(async |mut c| {
            let request = PlanRequest {
                config_yaml: config.into(),
            };
            let json = c.plan(request).await?.into_inner().plan_json;
            serde_json::from_str(&json).map_err(|e| {
                Status::internal(format!("this version doesn't understand the plan: {e}"))
            })
        })
        .await
    }
}

/// The newest first.
async fn past_events(c: &mut NookClient<Channel>) -> Result<Vec<Event>, Status> {
    let request = EventsRequest {
        after: 0,
        follow: false,
    };
    let mut events = all(c.events(request).await?.into_inner()).await?;
    events.reverse();
    Ok(events)
}
