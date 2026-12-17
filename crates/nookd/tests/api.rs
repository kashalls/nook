//! End-to-end tests of the API over real mTLS, backed by the fake disks and ZFS.

use std::sync::Arc;

use nook_api::pki::approval::{self, Change, Verifier};
use nook_api::pki::{self, Bundle};
use nook_api::v1alpha1::send_snapshot_request::{Part, Whole};
use nook_api::v1alpha1::{
    ActOnWorkloadRequest, ApplyRequest, ChangeProvisionedRequest, CopiesRequest, DiskUse,
    DisksRequest, EventsRequest, GetConfigRequest, LocateRequest, LogCertificateRequestRequest,
    OffersRequest, PlanRequest, PlanRollbackRequest, PoolsRequest, ProvisionedRequest,
    ReplicationCertificateRequestRequest, RollBackRequest, SendSnapshotRequest, SetPasswordRequest,
    SnapshotsRequest, SystemRequest, User, UsersRequest, VersionRequest, WorkloadAction,
    WorkloadLogsRequest, WorkloadsRequest,
};
use nook_disks::fake::FakeInventory;
use nook_host::{Host, Local};
use nook_plan::{FakeSystem, Plan, Step, System};
use nook_zfs::fake::FakeZfs;
use nook_zfs::{CreatePool, Zfs};
use nookd::Service;
use nookd::replicate::Replicator;
use nookd::store::Store;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, oneshot};
use tonic::Code;

struct Server {
    addr: String,
    pki: Bundle,
    zfs: Arc<FakeZfs>,
    local: Arc<Local>,
    sys: Arc<FakeSystem>,
    replicator: Arc<Replicator>,
    _stop: oneshot::Sender<()>,
    state: tempfile::TempDir,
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

/// The fake host, behind a real helper socket where there are Unix sockets, so
/// these tests cover the privilege split too.
fn host(
    dir: &std::path::Path,
    ca_pem: &str,
    zfs: Arc<FakeZfs>,
    sys: Arc<FakeSystem>,
) -> (Arc<dyn Host>, Arc<Local>) {
    let approvals = Verifier::new(ca_pem.as_bytes(), "test-host").unwrap();
    let local = Arc::new(
        Local::new(inventory(), zfs, approvals)
            .with_system(sys)
            .with_workloads(Arc::new(nook_host::workloads::FakeWorkloads::default())),
    );
    #[cfg(unix)]
    {
        let path = dir.join("helper.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let served = local.clone();
        std::thread::spawn(move || nook_host::serve(listener, served));
        (Arc::new(nook_host::Remote::new(path)), local)
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        (local.clone(), local)
    }
}

fn approve(key_pem: &str, digest: &str, host: &str) -> nook_api::v1alpha1::Approval {
    let not_after = approval::deadline(approval::LIFETIME);
    nook_api::v1alpha1::Approval {
        signature: approval::sign(key_pem, digest, host, not_after).unwrap(),
        digest: digest.into(),
        host: host.into(),
        not_after,
    }
}

async fn start() -> Server {
    let pki = pki::generate(&["localhost".into(), "127.0.0.1".into()], "admin", 30, 30).unwrap();
    let state = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let zfs = Arc::new(FakeZfs::new());
    let sys = Arc::new(FakeSystem::new("test-host"));
    let (host, local) = host(state.path(), &pki.ca.cert, zfs.clone(), sys.clone());
    let events = Arc::new(nookd::events::Hub::new());
    tokio::spawn(nookd::events::watch(
        host.clone(),
        events.clone(),
        std::time::Duration::from_millis(50),
    ));
    let replicator = Arc::new(Replicator::new(host.clone(), events.clone(), state.path()));
    let svc = Service {
        host,
        store: Arc::new(Store::open(state.path()).unwrap()),
        hostname: Some("test-host".into()),
        events,
        log_request: state.path().join("client.csr"),
        replicator: replicator.clone(),
        sends: Arc::new(Semaphore::new(2)),
        toolbox: "/nonexistent".into(),
    };
    let tls = nook_api::server_tls(
        pki.server.cert.as_bytes(),
        pki.server.key.as_bytes(),
        pki.ca.cert.as_bytes(),
    );
    let (tx, rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        nookd::serve_api(listener, tls, svc, async {
            let _ = rx.await;
        })
        .await
        .unwrap();
    });
    Server {
        addr,
        pki,
        zfs,
        local,
        sys,
        replicator,
        _stop: tx,
        state,
    }
}

async fn client(s: &Server) -> nook_api::NookClient<tonic::transport::Channel> {
    nook_api::connect(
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

#[cfg(target_os = "linux")]
#[tokio::test]
async fn system_reports_this_machine() {
    let s = start().await;
    let r = client(&s)
        .await
        .system(SystemRequest {})
        .await
        .unwrap()
        .into_inner();
    assert!(r.cpus > 0 && r.cpu_total_ticks > 0, "{r:?}");
    assert!(r.memory_total > 0 && r.memory_available <= r.memory_total);
    assert!(r.uptime_secs > 0 && r.tasks > 0);
    assert!(r.interfaces.iter().all(|i| i.name != "lo"));
}

#[tokio::test]
async fn gives_up_on_a_server_that_never_answers() {
    let pki = pki::generate(&["localhost".into()], "alice", 30, 30).unwrap();
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = silent.local_addr().unwrap().to_string();
    let _held = tokio::spawn(async move {
        let mut open = Vec::new();
        while let Ok((conn, _)) = silent.accept().await {
            open.push(conn);
        }
    });
    let err = nook_api::connect(
        &addr,
        pki.ca.cert.as_bytes(),
        pki.client.cert.as_bytes(),
        pki.client.key.as_bytes(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, nook_api::ConnectError::Timeout), "{err}");
}

#[tokio::test]
async fn rejects_clients_from_another_ca() {
    let s = start().await;
    let other = pki::generate(&["localhost".into()], "intruder", 30, 30).unwrap();
    let result = async {
        let mut c = nook_api::connect(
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
        let mut c = nook_api::connect(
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
        let channel = Endpoint::from_shared(nook_api::endpoint_url(&s.addr))
            .unwrap()
            .tls_config(tls)
            .unwrap()
            .connect()
            .await
            .map_err(|e| e.to_string())?;
        nook_api::NookClient::new(channel)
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
        let mut c = nook_api::connect(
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
            approval: None,
        })
        .await
        .unwrap_err();
    assert_eq!(refused.code(), Code::FailedPrecondition);
    assert!(
        refused.message().contains(&plan.hash),
        "{}",
        refused.message()
    );

    let other_plan = "0".repeat(64);
    let stale = c
        .apply(ApplyRequest {
            config_yaml: MIRROR.into(),
            approval: Some(approve(&s.pki.client.key, &other_plan, "test-host")),
        })
        .await
        .unwrap_err();
    assert_eq!(stale.code(), Code::FailedPrecondition);
    assert!(
        stale.message().contains("different plan"),
        "{}",
        stale.message()
    );

    let elsewhere = c
        .apply(ApplyRequest {
            config_yaml: MIRROR.into(),
            approval: Some(approve(&s.pki.client.key, &plan.digest(), "other-host")),
        })
        .await
        .unwrap_err();
    assert_eq!(elsewhere.code(), Code::PermissionDenied, "{elsewhere}");

    let other = pki::generate(&["localhost".into()], "admin", 30, 30).unwrap();
    let not_ours = c
        .apply(ApplyRequest {
            config_yaml: MIRROR.into(),
            approval: Some(approve(&other.client.key, &plan.digest(), "test-host")),
        })
        .await
        .unwrap_err();
    assert_eq!(not_ours.code(), Code::PermissionDenied, "{not_ours}");
    assert!(
        not_ours.message().contains("signature"),
        "{}",
        not_ours.message()
    );

    let mut follow = c
        .events(EventsRequest {
            after: 0,
            follow: true,
        })
        .await
        .unwrap()
        .into_inner();
    let done = c
        .apply(ApplyRequest {
            config_yaml: MIRROR.into(),
            approval: Some(approve(&s.pki.client.key, &plan.digest(), "test-host")),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(done.steps_run, 2);
    assert_eq!(done.generation, 1);

    let mut seen = Vec::new();
    let has = |seen: &[String], k: &str| seen.iter().any(|s| s == k);
    while !(has(&seen, "disk.pool") && has(&seen, "config.applied")) {
        let e = tokio::time::timeout(std::time::Duration::from_secs(5), follow.message())
            .await
            .expect("no event within 5s")
            .unwrap()
            .expect("the stream ended");
        seen.push(e.kind);
    }
    assert!(seen.contains(&"config.applied".to_string()), "{seen:?}");
    assert!(seen.contains(&"pool.imported".to_string()), "{seen:?}");
    let mut past = c
        .events(EventsRequest {
            after: 0,
            follow: false,
        })
        .await
        .unwrap()
        .into_inner();
    let mut n = 0;
    while let Some(e) = past.message().await.unwrap() {
        n += 1;
        assert_eq!(e.seq, n, "numbered from 1 with no gaps");
    }
    assert!(n >= 3);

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
    let used: Vec<_> = disks.iter().map(|d| d.r#use()).collect();
    assert_eq!(used, [DiskUse::Pool, DiskUse::Pool, DiskUse::Unused]);

    let pools = c.pools(PoolsRequest {}).await.unwrap().into_inner();
    assert_eq!(pools.pools.len(), 1);
    assert_eq!(pools.pools[0].vdevs[0].name, "mirror-0");
    for (d, v) in disks.iter().zip(&pools.pools[0].vdevs[0].children) {
        assert_eq!(d.member_devices, std::slice::from_ref(&v.name));
    }

    let again = c
        .apply(ApplyRequest {
            config_yaml: MIRROR.into(),
            approval: None,
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(again.steps_run, 0, "converged config is a no-op");
    assert_eq!(again.generation, 1);
}

#[tokio::test]
async fn snapshots_are_listed_and_policy_runs_are_events() {
    use nook_api::v1alpha1::snapshot::MadeBy;
    let s = start().await;
    let yaml = format!(
        "{MIRROR}  snapshotPolicies: [ {{ name: all, datasets: [tank/media, tank/gone], keep: {{ hourly: 2 }} }} ]\n"
    );
    let mut c = client(&s).await;
    let plan = c
        .plan(PlanRequest {
            config_yaml: yaml.clone(),
        })
        .await
        .unwrap()
        .into_inner();
    let plan: Plan = serde_json::from_str(&plan.plan_json).unwrap();
    let mut events = c
        .events(EventsRequest {
            after: 0,
            follow: true,
        })
        .await
        .unwrap()
        .into_inner();
    c.apply(ApplyRequest {
        config_yaml: yaml,
        approval: Some(approve(&s.pki.client.key, &plan.digest(), "test-host")),
    })
    .await
    .unwrap();
    let mut wait_for = async |kind: &str| loop {
        let e = tokio::time::timeout(std::time::Duration::from_secs(5), events.message())
            .await
            .expect("no event within 5s")
            .unwrap()
            .expect("the stream ended");
        if e.kind == kind {
            return e.message;
        }
    };
    // nookd has looked at the host before this, so what follows is new to it.
    wait_for("pool.imported").await;
    let local = s.local.clone();
    tokio::task::spawn_blocking(move || local.run_snapshot_policies(1_797_139_815))
        .await
        .unwrap();
    assert_eq!(
        wait_for("snapshot.policy").await,
        "the snapshot policies took 1 and deleted 0 snapshot(s)"
    );
    assert_eq!(
        wait_for("snapshot.failing").await,
        "the snapshot policies are failing: dataset tank/gone does not exist"
    );

    s.zfs.add_snapshot("tank@mine", 1);
    let viewer = pki::issue_client(&s.pki.ca.key, "viewer", pki::Role::Read, 30).unwrap();
    let mut c = nook_api::connect(
        &s.addr,
        s.pki.ca.cert.as_bytes(),
        viewer.cert.as_bytes(),
        viewer.key.as_bytes(),
    )
    .await
    .unwrap();
    let mut list = async |dataset: &str| {
        let mut stream = c
            .snapshots(SnapshotsRequest {
                dataset: dataset.into(),
            })
            .await?
            .into_inner();
        let mut all = Vec::new();
        while let Some(s) = stream.message().await? {
            all.push(s);
        }
        Ok::<_, tonic::Status>(all)
    };
    let all = list("").await.unwrap();
    let hourly = "tank/media@nook-hourly-20261213T053015Z";
    let names: Vec<_> = all.iter().map(|s| &s.name[..]).collect();
    assert_eq!(names, ["tank@mine", hourly]);
    assert_eq!(all[0].made_by, None);
    assert_eq!(all[1].made_by, Some(MadeBy::Policy("hourly".into())));
    assert!(all[1].used > 0 && all[1].referenced > all[1].used);
    assert_eq!(list("tank/media").await.unwrap(), all[1..]);
    assert_eq!(list("tank").await.unwrap(), all[..1], "not its children's");
    for bad in ["-r", "tank/gone", "tank/media@x"] {
        let err = list(bad).await.unwrap_err();
        assert_eq!(err.code(), Code::InvalidArgument, "{bad}: {err}");
    }

    // More than fits in one gRPC message, which is 4 MiB at most.
    let long = "x".repeat(200);
    for i in 0..25_000 {
        s.zfs.add_snapshot(&format!("tank/media@{long}{i}"), i);
    }
    assert_eq!(list("tank/media").await.unwrap().len(), 25_001);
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

async fn scrape(
    addr: std::net::SocketAddr,
    ca: &str,
    cert: &str,
    key: &str,
) -> std::io::Result<String> {
    scrape_with(nook_api::crypto_provider(), addr, ca, cert, key).await
}

async fn scrape_with(
    provider: rustls::crypto::CryptoProvider,
    addr: std::net::SocketAddr,
    ca: &str,
    cert: &str,
    key: &str,
) -> std::io::Result<String> {
    use rustls_pki_types::pem::PemObject;
    use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName};
    let provider = Arc::new(provider);
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_slice(ca.as_bytes()).unwrap())
        .unwrap();
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots);
    let cfg = if cert.is_empty() {
        builder.with_no_client_auth()
    } else {
        builder
            .with_client_auth_cert(
                vec![CertificateDer::from_pem_slice(cert.as_bytes()).unwrap()],
                PrivateKeyDer::from_pem_slice(key.as_bytes()).unwrap(),
            )
            .unwrap()
    };
    let tcp = tokio::net::TcpStream::connect(addr).await?;
    let mut conn = tokio_rustls::TlsConnector::from(Arc::new(cfg))
        .connect(ServerName::try_from("localhost").unwrap(), tcp)
        .await?;
    conn.write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await?;
    let mut body = String::new();
    conn.read_to_string(&mut body).await?;
    Ok(body)
}

#[tokio::test]
async fn metrics_need_a_metrics_or_admin_certificate() {
    let pki = pki::generate(&["localhost".into()], "admin", 30, 30).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let tls = nookd::metrics_tls(
        pki.server.cert.as_bytes(),
        pki.server.key.as_bytes(),
        pki.ca.cert.as_bytes(),
    )
    .unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    let dir = tempfile::tempdir().unwrap();
    tokio::spawn(nookd::serve_metrics(
        listener,
        tls,
        host(
            dir.path(),
            &pki.ca.cert,
            Arc::new(FakeZfs::new()),
            Arc::new(FakeSystem::new("test-host")),
        )
        .0,
        async {
            let _ = rx.await;
        },
    ));
    let ca = &pki.ca.cert;

    let prom = pki::issue_client(&pki.ca.key, "prometheus", pki::Role::Metrics, 30).unwrap();
    let viewer = pki::issue_client(&pki.ca.key, "viewer", pki::Role::Read, 30).unwrap();
    for (who, pem) in [
        ("metrics", &prom),
        ("read", &viewer),
        ("admin", &pki.client),
    ] {
        let body = scrape(addr, ca, &pem.cert, &pem.key).await.unwrap();
        assert!(body.starts_with("HTTP/1.1 200"), "{who}: {body}");
        assert!(body.contains("nook_disk_info{disk=\"sda\""), "{body}");
        assert!(
            body.contains("nook_collector_error{source=\"zfs\"} 0"),
            "{body}"
        );
    }

    let other = pki::generate(&["localhost".into()], "intruder", 30, 30).unwrap();
    let refused = [
        ("no certificate", String::new(), String::new()),
        (
            "another CA",
            other.client.cert.clone(),
            other.client.key.clone(),
        ),
        (
            "server certificate",
            pki.server.cert.clone(),
            pki.server.key.clone(),
        ),
    ];
    for (who, cert, key) in refused {
        let r = scrape(addr, ca, &cert, &key).await;
        assert!(
            !r.as_deref().is_ok_and(|b| b.contains("nook_")),
            "{who} must not get metrics: {r:?}"
        );
    }

    // A client that offers only classical key exchange can't connect at all.
    let classical = rustls::crypto::CryptoProvider {
        kx_groups: vec![
            rustls::crypto::aws_lc_rs::kx_group::X25519,
            rustls::crypto::aws_lc_rs::kx_group::SECP256R1,
        ],
        ..rustls::crypto::aws_lc_rs::default_provider()
    };
    let r = scrape_with(classical, addr, ca, &prom.cert, &prom.key).await;
    assert!(r.is_err(), "classical key exchange must be refused: {r:?}");
    drop(tx);
}

#[tokio::test]
async fn read_certificates_can_look_but_not_apply() {
    let s = start().await;
    let viewer = pki::issue_client(&s.pki.ca.key, "viewer", pki::Role::Read, 30).unwrap();
    let mut c = nook_api::connect(
        &s.addr,
        s.pki.ca.cert.as_bytes(),
        viewer.cert.as_bytes(),
        viewer.key.as_bytes(),
    )
    .await
    .unwrap();
    c.version(VersionRequest {}).await.unwrap();
    c.disks(DisksRequest {}).await.unwrap();
    c.pools(PoolsRequest {}).await.unwrap();
    c.get_config(GetConfigRequest {}).await.unwrap();
    let plan = c
        .plan(PlanRequest {
            config_yaml: MIRROR.into(),
        })
        .await
        .unwrap()
        .into_inner();
    let plan: Plan = serde_json::from_str(&plan.plan_json).unwrap();
    let err = c
        .apply(ApplyRequest {
            config_yaml: MIRROR.into(),
            approval: Some(approve(&viewer.key, &plan.digest(), "test-host")),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied, "{err}");
    assert!(err.message().contains("admin"), "{err}");
    let err = c
        .locate(LocateRequest {
            disk: "sda".into(),
            on: true,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied, "{err}");
}

#[tokio::test]
async fn metrics_certificates_cannot_use_the_api() {
    let s = start().await;
    let prom = pki::issue_client(&s.pki.ca.key, "prometheus", pki::Role::Metrics, 30).unwrap();
    let mut c = nook_api::connect(
        &s.addr,
        s.pki.ca.cert.as_bytes(),
        prom.cert.as_bytes(),
        prom.key.as_bytes(),
    )
    .await
    .unwrap();
    let err = c.version(VersionRequest {}).await.unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied, "{err}");
}

#[tokio::test]
async fn workloads_are_listed_stopped_and_read() {
    let s = start().await;
    let mut c = client(&s).await;
    let yaml = format!(
        "version: v1alpha1\nworkloads: [ {{ name: web, image: \"ghcr.io/a/b:1@sha256:{:064}\" }} ]\n",
        1
    );
    let plan = c
        .plan(PlanRequest {
            config_yaml: yaml.clone(),
        })
        .await
        .unwrap()
        .into_inner();
    let plan: Plan = serde_json::from_str(&plan.plan_json).unwrap();
    c.apply(ApplyRequest {
        config_yaml: yaml,
        approval: Some(approve(&s.pki.client.key, &plan.digest(), "test-host")),
    })
    .await
    .unwrap();

    let boot_id = c
        .workloads(WorkloadsRequest {})
        .await
        .unwrap()
        .into_inner()
        .boot_id;
    let digest = approval::workload_digest("stop", "web", &boot_id);
    let mut stop = ActOnWorkloadRequest {
        name: "web".into(),
        action: WorkloadAction::Stop.into(),
        approval: None,
    };
    let err = c.act_on_workload(stop.clone()).await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    stop.approval = Some(approve(&s.pki.client.key, &digest, "test-host"));
    c.act_on_workload(stop).await.unwrap();
    let w = c
        .workloads(WorkloadsRequest {})
        .await
        .unwrap()
        .into_inner()
        .workloads;
    assert_eq!(
        (&w[0].name[..], &w[0].image[..], &w[0].state[..]),
        ("web", "ghcr.io/a/b:1", "stopped")
    );

    // Following shows each line once, the new ones as they come.
    let mut logs = c
        .workload_logs(WorkloadLogsRequest {
            name: "web".into(),
            lines: 1,
            follow: true,
        })
        .await
        .unwrap()
        .into_inner();
    let mut next = async || logs.message().await.unwrap().unwrap().message;
    assert_eq!(next().await, "web line 1");
    let digest = approval::workload_digest("start", "web", &boot_id);
    c.act_on_workload(ActOnWorkloadRequest {
        name: "web".into(),
        action: WorkloadAction::Start.into(),
        approval: Some(approve(&s.pki.client.key, &digest, "test-host")),
    })
    .await
    .unwrap();
    assert_eq!(next().await, "web line 2");
}

#[tokio::test]
async fn passwords_are_set_for_users_in_the_config() {
    let s = start().await;
    let mut c = client(&s).await;
    let hash = "ab".repeat(16);
    let boot_id = c.users(UsersRequest {}).await.unwrap().into_inner().boot_id;
    let request = |name: &str, hash: &str| SetPasswordRequest {
        name: name.into(),
        nt_hash: hash.into(),
        approval: Some(approve(
            &s.pki.client.key,
            &approval::password_digest(name, hash, &boot_id),
            "test-host",
        )),
    };
    let err = c.set_password(request("alice", &hash)).await.unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument);

    let yaml = "version: v1alpha1\nidentity:\n  users: [ { name: alice, uid: 2001 }, { name: bob, uid: 2002 } ]\n";
    c.apply(ApplyRequest {
        config_yaml: yaml.into(),
        approval: None,
    })
    .await
    .unwrap();
    c.set_password(request("alice", &hash)).await.unwrap();
    let mut users = async || c.users(UsersRequest {}).await.unwrap().into_inner().users;
    let now = users().await;
    let found: Vec<_> = now
        .iter()
        .map(|u: &User| (&u.name[..], u.uid, u.password_set > 0))
        .collect();
    assert_eq!(found, [("alice", 2001, true), ("bob", 2002, false)]);
}

#[tokio::test]
async fn a_workloads_update_is_undone_only_with_approval() {
    let s = start().await;
    let mut c = client(&s).await;
    for image in [1, 2] {
        let yaml = format!(
            "version: v1alpha1\nworkloads: [ {{ name: web, image: \"ghcr.io/a/b:{image}@sha256:{image:064}\" }} ]\n"
        );
        let plan = c
            .plan(PlanRequest {
                config_yaml: yaml.clone(),
            })
            .await
            .unwrap()
            .into_inner();
        let plan: Plan = serde_json::from_str(&plan.plan_json).unwrap();
        c.apply(ApplyRequest {
            config_yaml: yaml,
            approval: Some(approve(&s.pki.client.key, &plan.digest(), "test-host")),
        })
        .await
        .unwrap();
    }

    let plan = c
        .plan_rollback(PlanRollbackRequest { name: "web".into() })
        .await
        .unwrap()
        .into_inner();
    let plan: Plan = serde_json::from_str(&plan.plan_json).unwrap();
    assert!(plan.needs_approval());
    let mut undo = RollBackRequest {
        name: "web".into(),
        approval: None,
    };
    let err = c.roll_back(undo.clone()).await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{err}");
    let viewer = pki::issue_client(&s.pki.ca.key, "viewer", pki::Role::Read, 30).unwrap();
    undo.approval = Some(approve(&s.pki.client.key, &plan.digest(), "test-host"));
    let mut reader = nook_api::connect(
        &s.addr,
        s.pki.ca.cert.as_bytes(),
        viewer.cert.as_bytes(),
        viewer.key.as_bytes(),
    )
    .await
    .unwrap();
    let err = reader.roll_back(undo.clone()).await.unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied, "{err}");
    c.roll_back(undo).await.unwrap();
    let w = c
        .workloads(WorkloadsRequest {})
        .await
        .unwrap()
        .into_inner()
        .workloads;
    assert_eq!(w[0].image, "ghcr.io/a/b:1");
}

#[tokio::test]
async fn the_log_certificate_request_is_what_nook_logship_left() {
    let s = start().await;
    let mut c = client(&s).await;
    let mut ask = async || {
        c.log_certificate_request(LogCertificateRequestRequest {})
            .await
            .map(|r| r.into_inner().pem)
    };
    assert_eq!(ask().await.unwrap_err().code(), Code::Unavailable);
    std::fs::write(s.state.path().join("client.csr"), "a request").unwrap();
    assert_eq!(ask().await.unwrap(), "a request");
}

fn add_pool(zfs: &FakeZfs, name: &str, datasets: &[&str]) {
    zfs.create_pool(&CreatePool {
        name: name.into(),
        vdev_type: None,
        devices: vec![format!("/dev/{name}").into()],
        spares: vec![],
        properties: Default::default(),
        root_properties: Default::default(),
    })
    .unwrap();
    for d in datasets {
        zfs.create_dataset(d, &Default::default()).unwrap();
    }
}

#[tokio::test]
async fn a_provisioner_makes_volumes_and_nothing_else() {
    let s = start().await;
    add_pool(&s.zfs, "tank", &["tank/k8s", "tank/media"]);
    let hosts = vec!["nqn.node".to_string()];
    s.sys
        .set_provisioners(&[nook_config::Provisioner {
            name: "k8s".into(),
            parent: "tank/k8s".into(),
            hosts,
        }])
        .unwrap();
    let cert = pki::issue_client(&s.pki.ca.key, "k8s", pki::Role::Provision, 30).unwrap();
    let mut k8s = nook_api::connect(
        &s.addr,
        s.pki.ca.cert.as_bytes(),
        cert.cert.as_bytes(),
        cert.key.as_bytes(),
    )
    .await
    .unwrap();
    let mut admin = client(&s).await;

    let denied = |e: tonic::Status| assert_eq!(e.code(), Code::PermissionDenied, "{e}");
    denied(k8s.version(VersionRequest {}).await.unwrap_err());
    denied(k8s.offers(OffersRequest {}).await.unwrap_err());
    let all = ProvisionedRequest { name: None };
    denied(admin.provisioned(all.clone()).await.unwrap_err());

    let is = k8s.provisioned(all.clone()).await.unwrap().into_inner();
    assert_eq!((is.parent.as_str(), is.volumes.len()), ("tank/k8s", 0));
    let change = |c: Change, key: &str| ChangeProvisionedRequest {
        approval: Some(approve(
            key,
            &approval::change_digest(&c, &is.boot_id),
            &is.hostname,
        )),
        change: Some(c.into()),
    };
    let create = Change::CreateBlock {
        name: "pvc-1".into(),
        size: 1 << 30,
        sparse: true,
    };
    denied(
        k8s.change_provisioned(change(create.clone(), &s.pki.client.key))
            .await
            .unwrap_err(),
    );
    // Signed for one volume, sent for another.
    let mut other = change(create.clone(), &cert.key);
    let twin = Change::CreateBlock {
        name: "pvc-2".into(),
        size: 1 << 30,
        sparse: true,
    };
    other.change = Some(twin.into());
    let e = k8s.change_provisioned(other).await.unwrap_err();
    assert_eq!(e.code(), Code::FailedPrecondition, "{e}");

    k8s.change_provisioned(change(create, &cert.key))
        .await
        .unwrap();
    let now = k8s.provisioned(all).await.unwrap().into_inner().volumes;
    assert_eq!(now.len(), 1);
    assert_eq!((now[0].name.as_str(), now[0].size), ("pvc-1", 1 << 30));
    assert!(now[0].nqn.as_ref().unwrap().ends_with(":tank:k8s:pvc-1"));
    assert!(now[0].path.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn one_host_keeps_a_copy_of_anothers_dataset() {
    let (source, backup) = (start().await, start().await);
    add_pool(&source.zfs, "tank", &["tank/apps", "tank/secret"]);
    add_pool(&backup.zfs, "vault", &["vault/home"]);
    for ds in ["tank/apps", "tank/secret"] {
        source.zfs.add_snapshot(&format!("{ds}@nook-daily-1"), 1000);
    }

    // The backup host asks, and the source's admin signs.
    let request = client(&backup)
        .await
        .replication_certificate_request(ReplicationCertificateRequestRequest {})
        .await
        .unwrap()
        .into_inner()
        .pem;
    let sign = |name| {
        pki::sign_client(&source.pki.ca.key, &request, name, pki::Role::Replicate, 30).unwrap()
    };
    let cert = sign("backup-01");
    let allow = |datasets: &[&str]| nook_config::Replication {
        allow: vec![nook_config::Reader {
            name: "backup-01".into(),
            datasets: datasets.iter().map(|d| d.to_string()).collect(),
        }],
        pull: vec![],
    };
    source.sys.set_replication(&allow(&["tank/apps"])).unwrap();

    // That certificate is good for nothing else, and others not for that.
    let (_, key) = backup.replicator.request("backup").unwrap();
    let connect = |cert: String, key: String| {
        let (addr, ca) = (source.addr.clone(), source.pki.ca.cert.clone());
        async move {
            nook_api::connect(&addr, ca.as_bytes(), cert.as_bytes(), key.as_bytes())
                .await
                .unwrap()
        }
    };
    let mut reader = connect(cert.clone(), key.clone()).await;
    let denied = |e: tonic::Status| assert_eq!(e.code(), Code::PermissionDenied, "{e}");
    denied(reader.version(VersionRequest {}).await.unwrap_err());
    denied(reader.pools(PoolsRequest {}).await.unwrap_err());
    denied(
        client(&source)
            .await
            .offers(OffersRequest {})
            .await
            .unwrap_err(),
    );
    let offers = reader.offers(OffersRequest {}).await.unwrap().into_inner();
    let names: Vec<_> = offers.offers.iter().map(|o| &o.dataset[..]).collect();
    assert_eq!(names, ["tank/apps"]);
    let ask = |dataset: &str| SendSnapshotRequest {
        dataset: dataset.into(),
        part: Some(Part::Snapshot(Whole {
            name: "nook-daily-1".into(),
            since: None,
        })),
    };
    let mut refused = reader
        .send_snapshot(ask("tank/secret"))
        .await
        .unwrap()
        .into_inner();
    denied(refused.message().await.unwrap_err());
    let mut other = connect(sign("other"), key).await;
    let offers = other.offers(OffersRequest {}).await.unwrap().into_inner();
    assert!(offers.offers.is_empty());

    let pull = nook_config::Pull {
        name: "home".into(),
        from: source.addr.clone(),
        ca: source.pki.ca.cert.clone(),
        cert,
        datasets: vec!["tank/apps".into(), "tank/secret".into()],
        into: "vault/home".into(),
        keep: nook_config::Keep {
            daily: 2,
            ..Default::default()
        },
    };
    backup
        .sys
        .set_replication(&nook_config::Replication {
            allow: vec![],
            pull: vec![pull],
        })
        .unwrap();
    let every = std::time::Duration::from_millis(50);
    tokio::spawn(backup.replicator.clone().run(every));

    let mut c = client(&backup).await;
    let mut wait_for = async |dataset: &str, latest: &str| {
        for _ in 0..200 {
            let r = c.copies(CopiesRequest {}).await.unwrap().into_inner();
            let copy = r.copies.into_iter().find(|c| c.dataset == dataset).unwrap();
            if copy.latest == latest && (!copy.error.is_empty() || !latest.is_empty()) {
                return copy;
            }
            tokio::time::sleep(every).await;
        }
        panic!("{dataset} never got {latest:?}")
    };
    let copy = wait_for("tank/apps", "nook-daily-1").await;
    assert_eq!((copy.copy.as_str(), copy.snapshots), ("vault/home/apps", 1));
    let secret = wait_for("tank/secret", "").await;
    assert!(secret.error.contains("doesn't allow"), "{}", secret.error);

    source
        .zfs
        .destroy_snapshot("tank/apps@nook-daily-1")
        .unwrap();
    source.zfs.add_snapshot("tank/apps@nook-daily-2", 2000);
    source.zfs.add_snapshot("tank/apps@nook-daily-3", 3000);
    let mut left = wait_for("tank/apps", "nook-daily-3").await.snapshots;
    // The oldest goes once the latest is there.
    for _ in 0..200 {
        if left == 2 {
            break;
        }
        tokio::time::sleep(every).await;
        left = wait_for("tank/apps", "nook-daily-3").await.snapshots;
    }
    assert_eq!(left, 2, "the oldest was past the number to keep");

    let metrics = backup.local.metrics().unwrap();
    for line in [
        r#"nook_replication_interval_seconds{pull="home"} 86400"#,
        r#"nook_replication_latest_timestamp_seconds{pull="home",dataset="tank/secret"} 0"#,
    ] {
        assert!(metrics.contains(line), "{metrics}");
    }
    let mut kinds: Vec<String> = Vec::new();
    for _ in 0..200 {
        kinds.clear();
        let all = EventsRequest::default();
        let mut events = c.events(all).await.unwrap().into_inner();
        while let Some(e) = events.message().await.unwrap() {
            kinds.push(e.kind);
        }
        if kinds.iter().any(|k| k == "replication.failing") {
            break;
        }
        tokio::time::sleep(every).await;
    }
    let count = |kind: &str| kinds.iter().filter(|k| *k == kind).count();
    assert_eq!(count("replication.copied"), 3, "{kinds:?}");
    assert_eq!(count("replication.failing"), 1, "{kinds:?}");
}
