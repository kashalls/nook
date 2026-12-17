//! The pages of a host with the fake disks and ZFS, asked for over its API.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use nook_api::pki::approval::{self, Verifier};
use nook_api::pki::{self, Role};
use nook_api::v1alpha1::{ApplyRequest, Approval, PlanRequest};
use nook_host::Local;
use nook_web::{App, Host, Password};
use nookd::replicate::Replicator;
use nookd::service::Service;
use nookd::store::Store;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tower::ServiceExt;

const PASSWORD: &str = "correct horse battery";
const CONFIG: &str = r#"
version: v1alpha1
storage:
  pools:
    - { name: tank, mode: create, layout: mirror, disks: [ { serial: FAKE0000 }, { serial: FAKE0001 } ] }
  datasets:
    - { name: tank/media, properties: { recordsize: 1M } }
shares:
  nfs:
    - { dataset: tank/media, clients: [ { hosts: 10.0.10.0/24, access: rw } ] }
"#;

struct Nas {
    pages: Router,
    _files: tempfile::TempDir,
}

async fn nas() -> Nas {
    let files = tempfile::tempdir().unwrap();
    let pki = pki::generate(&["127.0.0.1".into()], "admin", 30, 30).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let approvals = Verifier::new(pki.ca.cert.as_bytes(), "nas").unwrap();
    let host: Arc<dyn nook_host::Host> = Arc::new(Local::fake(approvals));
    let events = Arc::new(nookd::events::Hub::new());
    let service = Service {
        host: host.clone(),
        store: Arc::new(Store::open(files.path()).unwrap()),
        hostname: Some("nas".into()),
        events: events.clone(),
        log_request: files.path().join("client.csr"),
        replicator: Arc::new(Replicator::new(host, events, files.path())),
        sends: Arc::new(Semaphore::new(1)),
        toolbox: "/nonexistent".into(),
    };
    let tls = nook_api::server_tls(
        pki.server.cert.as_bytes(),
        pki.server.key.as_bytes(),
        pki.ca.cert.as_bytes(),
    );
    tokio::spawn(nookd::serve_api(
        listener,
        tls,
        service,
        std::future::pending(),
    ));

    let mut admin = nook_api::connect(
        &address,
        pki.ca.cert.as_bytes(),
        pki.client.cert.as_bytes(),
        pki.client.key.as_bytes(),
    )
    .await
    .unwrap();
    let request = PlanRequest {
        config_yaml: CONFIG.into(),
    };
    let plan = admin.plan(request).await.unwrap().into_inner().plan_json;
    let plan: nook_plan::Plan = serde_json::from_str(&plan).unwrap();
    let not_after = approval::deadline(approval::LIFETIME);
    let request = ApplyRequest {
        config_yaml: CONFIG.into(),
        approval: Some(Approval {
            signature: approval::sign(&pki.client.key, &plan.digest(), "nas", not_after).unwrap(),
            digest: plan.digest(),
            host: "nas".into(),
            not_after,
        }),
    };
    admin.apply(request).await.unwrap();

    let reader = pki::issue_client(&pki.ca.key, "web", Role::Read, 30).unwrap();
    let secrets = files.path().join("host");
    std::fs::create_dir(&secrets).unwrap();
    for (file, pem) in [
        ("ca.crt", &pki.ca.cert),
        ("tls.crt", &reader.cert),
        ("tls.key", &reader.key),
    ] {
        std::fs::write(secrets.join(file), pem).unwrap();
    }
    let app = App::new(Host::new(address, secrets), Password::new(PASSWORD));
    Nas {
        pages: app.router(),
        _files: files,
    }
}

impl Nas {
    async fn ask(&self, request: Request<Body>) -> (StatusCode, String) {
        let answer = self.pages.clone().oneshot(request).await.unwrap();
        let status = answer.status();
        let body = to_bytes(answer.into_body(), 1 << 20).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    async fn get(&self, path: &str) -> (StatusCode, String) {
        self.ask(with_password(path).body(Body::empty()).unwrap())
            .await
    }

    async fn plan(&self, config: &str) -> (StatusCode, String) {
        let escaped: String = config.bytes().map(|b| format!("%{b:02x}")).collect();
        let request = with_password("/config")
            .method("POST")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!("config={escaped}")));
        self.ask(request.unwrap()).await
    }
}

fn with_password(path: &str) -> axum::http::request::Builder {
    let basic = BASE64_STANDARD.encode(format!("me:{PASSWORD}"));
    Request::get(path).header(header::AUTHORIZATION, format!("Basic {basic}"))
}

#[tokio::test]
async fn every_page_shows_the_host() {
    let nas = nas().await;
    for (path, shown) in [
        ("/", "tank"),
        ("/storage", "FAKE0001"),
        ("/snapshots", "There are no snapshots."),
        ("/shares", "10.0.10.0/24"),
        ("/workloads", "There are none."),
        ("/events", "config generation 1 applied"),
        ("/config", "recordsize: 1M"),
        ("/style.css", "--accent"),
        ("/app.js", "data-live"),
    ] {
        let (status, page) = nas.get(path).await;
        assert_eq!(status, StatusCode::OK, "{path}: {page}");
        assert!(page.contains(shown), "{path} without {shown}: {page}");
    }
    for path in ["/nope", "/workloads/nope"] {
        assert_eq!(nas.get(path).await.0, StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn nothing_is_shown_without_the_password() {
    let nas = nas().await;
    for path in ["/", "/config", "/style.css", "/nope"] {
        let request = Request::get(path).body(Body::empty()).unwrap();
        assert_eq!(nas.ask(request).await.0, StatusCode::UNAUTHORIZED, "{path}");
    }
    let request = Request::get("/healthz").body(Body::empty()).unwrap();
    assert_eq!(nas.ask(request).await, (StatusCode::OK, "ok".into()));
}

#[tokio::test]
async fn a_config_is_planned_and_not_applied() {
    let nas = nas().await;
    let more = CONFIG.replace("shares:", "    - { name: tank/new }\nshares:");
    let (status, page) = nas.plan(&more).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(page.contains("create dataset tank/new"), "{page}");
    assert!(page.contains("nookctl apply -f nook.yaml"), "{page}");
    assert!(!nas.get("/config").await.1.contains("tank/new"));

    let (status, page) = nas.plan("<script>alert(1)</script>: 1").await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(page.contains("note bad"), "{page}");
    assert!(!page.contains("<script>alert"), "{page}");
}

#[tokio::test]
async fn a_host_that_is_gone_is_said_to_be() {
    let files = tempfile::tempdir().unwrap();
    let app = App::new(Host::new("127.0.0.1:1".into(), files.path().into()), None);
    let request = Request::get("/").body(Body::empty()).unwrap();
    let ask = app.router().oneshot(request);
    let answer = tokio::time::timeout(Duration::from_secs(20), ask).await;
    assert_eq!(answer.unwrap().unwrap().status(), StatusCode::BAD_GATEWAY);
}
