use std::sync::Arc;

use sha2::{Digest, Sha256};
use tarn_api::pki::Role;
use tarn_api::v1alpha1::{
    ApplyRequest, ApplyResponse, DisksRequest, DisksResponse, GetConfigRequest, GetConfigResponse,
    PlanRequest, PlanResponse, PoolsRequest, PoolsResponse, VersionRequest, VersionResponse,
};
use tarn_config::Config;
use tarn_disks::Inventory;
use tarn_plan::{ApplyError, Plan};
use tarn_zfs::Zfs;
use tokio::sync::Mutex;
use tonic::{Request, Response, Status};

use crate::store::Store;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const COMMIT: &str = match option_env!("TARN_COMMIT") {
    Some(c) => c,
    None => "unknown",
};

pub struct Service {
    pub inv: Arc<dyn Inventory>,
    pub zfs: Arc<dyn Zfs>,
    pub store: Arc<Store>,
    pub hostname: String,
    /// Serializes plan and apply so an apply always acts on the state it observed.
    pub lock: Arc<Mutex<()>>,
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
    tarn_api::authorize(req, needed).inspect_err(|_| {
        tracing::warn!(caller = %caller(req), ?needed, "refused: role too low");
    })
}

fn internal(e: impl std::fmt::Display) -> Status {
    Status::internal(e.to_string())
}

impl Service {
    async fn blocking<T, F>(&self, f: F) -> Result<T, Status>
    where
        F: FnOnce(Arc<dyn Inventory>, Arc<dyn Zfs>) -> Result<T, Status> + Send + 'static,
        T: Send + 'static,
    {
        let (inv, zfs) = (self.inv.clone(), self.zfs.clone());
        tokio::task::spawn_blocking(move || f(inv, zfs))
            .await
            .map_err(internal)?
    }

    async fn plan_for(&self, cfg: Config) -> Result<Plan, Status> {
        self.blocking(move |inv, zfs| {
            let obs = tarn_plan::observe(&cfg, inv.as_ref(), zfs.as_ref())
                .map_err(|e| Status::unavailable(format!("observe host: {e}")))?;
            Ok(tarn_plan::plan(&cfg, &obs))
        })
        .await
    }
}

fn parse(yaml: &str) -> Result<Config, Status> {
    Config::from_yaml(yaml).map_err(|e| Status::invalid_argument(e.to_string()))
}

fn plan_json(p: &Plan) -> String {
    serde_json::to_string(p).expect("plan always serializes")
}

#[tonic::async_trait]
impl tarn_api::Tarn for Service {
    async fn version(
        &self,
        req: Request<VersionRequest>,
    ) -> Result<Response<VersionResponse>, Status> {
        allow(&req, Role::Read)?;
        Ok(Response::new(VersionResponse {
            version: VERSION.into(),
            commit: COMMIT.into(),
            hostname: self.hostname.clone(),
        }))
    }

    async fn disks(&self, req: Request<DisksRequest>) -> Result<Response<DisksResponse>, Status> {
        allow(&req, Role::Read)?;
        let disks = self
            .blocking(|inv, zfs| {
                let pools = zfs.pools().map_err(internal)?;
                let mut members = std::collections::BTreeMap::new();
                for p in &pools {
                    for path in p.status.device_paths() {
                        if let Some(d) = inv.disk_for_path(std::path::Path::new(path)) {
                            members.insert(d, p.name.clone());
                        }
                    }
                }
                let disks = inv.disks().map_err(internal)?;
                Ok(disks
                    .iter()
                    .map(|d| tarn_api::disk(d, members.get(&d.name).map(String::as_str)))
                    .collect())
            })
            .await?;
        Ok(Response::new(DisksResponse { disks }))
    }

    async fn pools(&self, req: Request<PoolsRequest>) -> Result<Response<PoolsResponse>, Status> {
        allow(&req, Role::Read)?;
        let (pools, importable) = self
            .blocking(|_, zfs| {
                Ok((
                    zfs.pools().map_err(internal)?,
                    zfs.importable().map_err(internal)?,
                ))
            })
            .await?;
        Ok(Response::new(PoolsResponse {
            pools: pools.iter().map(tarn_api::pool).collect(),
            importable: importable.iter().map(tarn_api::importable).collect(),
        }))
    }

    async fn plan(&self, req: Request<PlanRequest>) -> Result<Response<PlanResponse>, Status> {
        allow(&req, Role::Read)?;
        let who = caller(&req);
        let cfg = parse(&req.get_ref().config_yaml)?;
        let _guard = self.lock.lock().await;
        let plan = self.plan_for(cfg).await?;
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
        let ApplyRequest {
            config_yaml,
            approval,
        } = req.into_inner();
        let cfg = parse(&config_yaml)?;
        let approval = (!approval.is_empty()).then_some(approval);

        let _guard = self.lock.lock().await;
        let plan = self.plan_for(cfg.clone()).await?;
        let hash = plan.hash.clone();
        let p = plan.clone();
        let result = self
            .blocking(move |inv, zfs| {
                Ok(tarn_plan::apply(
                    &p,
                    approval.as_deref(),
                    inv.as_ref(),
                    zfs.as_ref(),
                ))
            })
            .await?;

        match result {
            Ok(n) => {
                let store = self.store.clone();
                let yaml = cfg.to_yaml();
                let generation = tokio::task::spawn_blocking(move || store.save(&yaml))
                    .await
                    .map_err(internal)?
                    .map_err(|e| internal(format!("plan applied but saving config failed: {e}")))?;
                tracing::info!(caller = %who, plan = %hash, steps = n, generation, "apply succeeded");
                Ok(Response::new(ApplyResponse {
                    plan_json: plan_json(&plan),
                    steps_run: u32::try_from(n).unwrap_or(u32::MAX),
                    generation,
                }))
            }
            Err(e) => {
                tracing::warn!(caller = %who, plan = %hash, error = %e, "apply refused or failed");
                Err(match e {
                    ApplyError::StepFailed { .. } => Status::aborted(e.to_string()),
                    _ => Status::failed_precondition(e.to_string()),
                })
            }
        }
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
}
