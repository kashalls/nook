//! End-to-end tests of the API over real mTLS, backed by the fake disks and ZFS.

use std::sync::Arc;

use tarn_api::pki::{self, Bundle};
use tarn_api::v1alpha1::{
    ApplyRequest, DisksRequest, GetConfigRequest, PlanRequest, PoolsRequest, VersionRequest,
};
use tarn_disks::fake::FakeInventory;
use tarn_plan::{Plan, Step};
use tarn_zfs::fake::FakeZfs;
use tarnd::Service;
use tarnd::store::Store;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tonic::Code;

struct Server {
    addr: String,
    pki: Bundle,
    _stop: oneshot::Sender<()>,
    _state: tempfile::TempDir,
}

fn inventory() -> Arc<FakeInventory> {
    Arc::new(FakeInventory::new(
        ["a", "b", "c"]
            .iter()
            .map(|n| {
                (
                    FakeInventory::disk(
                        &format!("sd{n}"),
                        &format!("0x500000000000000{n}"),
                        &n.to_uppercase(),
                        1 << 40,
                    ),
                    vec![],
                )
            })
            .collect(),
    ))
}

async fn start() -> Server {
    let pki = pki::generate(&["localhost".into(), "127.0.0.1".into()], "admin", 30, 30).unwrap();
    let state = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let svc = Service {
        inv: inventory(),
        zfs: Arc::new(FakeZfs::new()),
        store: Arc::new(Store::open(state.path()).unwrap()),
        hostname: "test-host".into(),
        lock: Arc::default(),
    };
    let tls = tarn_api::server_tls(
        pki.server.cert.as_bytes(),
        pki.server.key.as_bytes(),
        pki.ca.cert.as_bytes(),
    );
    let (tx, rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        tarnd::serve_api(listener, tls, svc, async {
            let _ = rx.await;
        })
        .await
        .unwrap();
    });
    Server {
        addr,
        pki,
        _stop: tx,
        _state: state,
    }
}

async fn client(s: &Server) -> tarn_api::TarnClient<tonic::transport::Channel> {
    tarn_api::connect(
        &s.addr,
        s.pki.ca.cert.as_bytes(),
        s.pki.client.cert.as_bytes(),
        s.pki.client.key.as_bytes(),
    )
    .await
    .unwrap()
}

const MIRROR: &str = r#"
version: v1alpha1
storage:
  pools:
    - name: tank
      mode: create
      layout: mirror
      disks: [ { serial: A }, { serial: B } ]
  datasets:
    - name: tank/media
      properties: { recordsize: 1M }
"#;

#[tokio::test]
async fn version_over_mtls() {
    let s = start().await;
    let v = client(&s)
        .await
        .version(VersionRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(v.hostname, "test-host");
    assert_eq!(v.version, env!("CARGO_PKG_VERSION"));
}

#[tokio::test]
async fn rejects_clients_from_another_ca() {
    let s = start().await;
    let other = pki::generate(&["localhost".into()], "intruder", 30, 30).unwrap();
    let result = async {
        let mut c = tarn_api::connect(
            &s.addr,
            s.pki.ca.cert.as_bytes(),
            other.client.cert.as_bytes(),
            other.client.key.as_bytes(),
        )
        .await
        .map_err(|e| e.to_string())?;
        c.version(VersionRequest {})
            .await
            .map_err(|e| e.to_string())
    }
    .await;
    assert!(
        result.is_err(),
        "a client cert from another CA must be refused"
    );
}

#[tokio::test]
async fn rejects_server_certs_used_as_client_certs() {
    let s = start().await;
    let result = async {
        let mut c = tarn_api::connect(
            &s.addr,
            s.pki.ca.cert.as_bytes(),
            s.pki.server.cert.as_bytes(),
            s.pki.server.key.as_bytes(),
        )
        .await
        .map_err(|e| e.to_string())?;
        c.version(VersionRequest {})
            .await
            .map_err(|e| e.to_string())
    }
    .await;
    assert!(
        result.is_err(),
        "a certificate without the clientAuth EKU must be refused"
    );
}

#[tokio::test]
async fn rejects_clients_without_a_certificate() {
    use tonic::transport::{Certificate, ClientTlsConfig, Endpoint};
    let s = start().await;
    let result = async {
        let tls =
            ClientTlsConfig::new().ca_certificate(Certificate::from_pem(s.pki.ca.cert.as_bytes()));
        let channel = Endpoint::from_shared(tarn_api::endpoint_url(&s.addr))
            .unwrap()
            .tls_config(tls)
            .unwrap()
            .connect()
            .await
            .map_err(|e| e.to_string())?;
        tarn_api::TarnClient::new(channel)
            .version(VersionRequest {})
            .await
            .map_err(|e| e.to_string())
    }
    .await;
    assert!(result.is_err(), "anonymous clients must be refused");
}

#[tokio::test]
async fn rejects_servers_from_another_ca() {
    let s = start().await;
    let other = pki::generate(&["localhost".into()], "admin", 30, 30).unwrap();
    let result = async {
        let mut c = tarn_api::connect(
            &s.addr,
            other.ca.cert.as_bytes(),
            s.pki.client.cert.as_bytes(),
            s.pki.client.key.as_bytes(),
        )
        .await
        .map_err(|e| e.to_string())?;
        c.version(VersionRequest {})
            .await
            .map_err(|e| e.to_string())
    }
    .await;
    assert!(
        result.is_err(),
        "a server the client's CA didn't sign must be refused"
    );
}

#[tokio::test]
async fn plan_approve_apply_roundtrip() {
    let s = start().await;
    let mut c = client(&s).await;

    let plan: Plan = serde_json::from_str(
        &c.plan(PlanRequest {
            config_yaml: MIRROR.into(),
        })
        .await
        .unwrap()
        .into_inner()
        .plan_json,
    )
    .unwrap();
    assert!(plan.needs_approval());
    assert!(matches!(plan.steps[0], Step::CreatePool { .. }));

    let refused = c
        .apply(ApplyRequest {
            config_yaml: MIRROR.into(),
            approval: String::new(),
        })
        .await
        .unwrap_err();
    assert_eq!(refused.code(), Code::FailedPrecondition);
    assert!(
        refused.message().contains(&plan.hash),
        "{}",
        refused.message()
    );

    let stale = c
        .apply(ApplyRequest {
            config_yaml: MIRROR.into(),
            approval: "0000000000000000".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(stale.code(), Code::FailedPrecondition);
    assert!(
        stale.message().contains("does not match"),
        "{}",
        stale.message()
    );

    let done = c
        .apply(ApplyRequest {
            config_yaml: MIRROR.into(),
            approval: plan.hash.clone(),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(done.steps_run, 2);
    assert_eq!(done.generation, 1);

    let cfg = c
        .get_config(GetConfigRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(cfg.generation, 1);
    assert!(cfg.config_yaml.contains("tank/media"));

    let disks = c.disks(DisksRequest {}).await.unwrap().into_inner().disks;
    let member: Vec<(&str, &str)> = disks
        .iter()
        .map(|d| (d.name.as_str(), d.member_of.as_str()))
        .collect();
    assert_eq!(member, [("sda", "tank"), ("sdb", "tank"), ("sdc", "")]);

    let pools = c.pools(PoolsRequest {}).await.unwrap().into_inner();
    assert_eq!(pools.pools.len(), 1);
    assert_eq!(pools.pools[0].vdevs[0].name, "mirror-0");

    let again = c
        .apply(ApplyRequest {
            config_yaml: MIRROR.into(),
            approval: String::new(),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(again.steps_run, 0, "converged config is a no-op");
    assert_eq!(again.generation, 1);
}

#[tokio::test]
async fn invalid_config_is_invalid_argument() {
    let s = start().await;
    let err = client(&s)
        .await
        .plan(PlanRequest {
            config_yaml: "version: v9\n".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument);
    assert!(
        err.message().contains("unsupported version"),
        "{}",
        err.message()
    );
}

#[tokio::test]
async fn metrics_endpoint() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    tokio::spawn(tarnd::serve_metrics(
        listener,
        inventory(),
        Arc::new(FakeZfs::new()),
        async {
            let _ = rx.await;
        },
    ));
    let mut conn = tokio::net::TcpStream::connect(addr).await.unwrap();
    conn.write_all(b"GET /metrics HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut body = String::new();
    conn.read_to_string(&mut body).await.unwrap();
    assert!(body.starts_with("HTTP/1.1 200"), "{body}");
    assert!(body.contains("tarn_disk_info{disk=\"sda\""), "{body}");
    assert!(
        body.contains("tarn_collector_error{source=\"zfs\"} 0"),
        "{body}"
    );
    drop(tx);
}
