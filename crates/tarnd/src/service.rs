use std::sync::Arc;

use sha2::{Digest, Sha256};
use tarn_api::pki::Role;
use tarn_api::pki::approval::Approval;
use tarn_api::v1alpha1::{
    ApplyRequest, ApplyResponse, DisksRequest, DisksResponse, GetConfigRequest, GetConfigResponse,
    PlanRequest, PlanResponse, PoolsRequest, PoolsResponse, VersionRequest, VersionResponse,
};
use tarn_config::Config;
use tarn_host::{ErrorKind, Host, HostError};
use tarn_plan::Plan;
use tonic::{Request, Response, Status};

use crate::store::Store;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const COMMIT: &str = match option_env!("TARN_COMMIT") {
    Some(c) => c,
    None => "unknown",
};

/// The `IMAGE_VERSION` field of an os-release file.
fn image_version_in(os_release: &str) -> Option<String> {
    os_release.lines().find_map(|l| {
        let v = l.strip_prefix("IMAGE_VERSION=")?;
        Some(v.trim_matches(|c| c == '"' || c == '\'').to_string())
    })
}

fn image_version() -> String {
    ["/etc/os-release", "/usr/lib/os-release"]
        .iter()
        .find_map(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| image_version_in(&s))
        .unwrap_or_default()
}

pub struct Service {
    pub host: Arc<dyn Host>,
    pub store: Arc<Store>,
    pub hostname: String,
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
            image_version: image_version(),
        }))
    }

    async fn disks(&self, req: Request<DisksRequest>) -> Result<Response<DisksResponse>, Status> {
        allow(&req, Role::Read)?;
        let disks = self
            .blocking(|h| h.disks())
            .await?
            .iter()
            .map(|d| tarn_api::disk(&d.disk, d.member_of.as_deref()))
            .collect();
        Ok(Response::new(DisksResponse { disks }))
    }

    async fn pools(&self, req: Request<PoolsRequest>) -> Result<Response<PoolsResponse>, Status> {
        allow(&req, Role::Read)?;
        let p = self.blocking(|h| h.pools()).await?;
        Ok(Response::new(PoolsResponse {
            pools: p.pools.iter().map(tarn_api::pool).collect(),
            importable: p.importable.iter().map(tarn_api::importable).collect(),
        }))
    }

    async fn plan(&self, req: Request<PlanRequest>) -> Result<Response<PlanResponse>, Status> {
        allow(&req, Role::Read)?;
        let who = caller(&req);
        let cfg = parse(&req.get_ref().config_yaml)?;
        let plan = self.blocking(move |h| h.plan(&cfg)).await?;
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
        let cert = req
            .peer_certs()
            .and_then(|c| c.first().map(|c| c.to_vec()))
            .unwrap_or_default();
        let ApplyRequest {
            config_yaml,
            approval,
        } = req.into_inner();
        let cfg = parse(&config_yaml)?;
        let approval = approval.map(|a| Approval {
            digest: a.digest,
            host: a.host,
            not_after: a.not_after,
            signature: a.signature,
            cert,
        });

        let (c, w) = (cfg.clone(), who.clone());
        let result = self
            .blocking(move |h| h.apply(&c, approval.as_ref(), &w))
            .await;
        let applied = match result {
            Ok(a) => a,
            Err(e) => {
                tracing::warn!(caller = %who, error = %e.message(), "apply refused or failed");
                return Err(e);
            }
        };
        let store = self.store.clone();
        let yaml = cfg.to_yaml();
        let generation = tokio::task::spawn_blocking(move || store.save(&yaml))
            .await
            .map_err(internal)?
            .map_err(|e| internal(format!("plan applied but saving config failed: {e}")))?;
        tracing::info!(
            caller = %who,
            plan = %applied.plan.hash,
            steps = applied.steps_run,
            generation,
            "apply succeeded"
        );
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_version_comes_from_os_release() {
        let os = "ID=debian\nIMAGE_ID=\"tarn\"\nIMAGE_VERSION=\"0.2.0\"\n";
        assert_eq!(image_version_in(os).as_deref(), Some("0.2.0"));
        assert_eq!(image_version_in("IMAGE_VERSION=1\n").as_deref(), Some("1"));
        assert_eq!(image_version_in("ID=debian\n"), None);
    }
}
