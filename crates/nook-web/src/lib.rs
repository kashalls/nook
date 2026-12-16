//! A Nook host in the browser. It is a client of the API like `nookctl`, with a
//! certificate that can only read. Changes need an admin's signature, whose key
//! stays with the admin, so a plan made here is applied with `nookctl`.

mod host;
mod password;
mod views;

use std::sync::Arc;

use axum::Router;
use axum::extract::{Form, Path, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use maud::Html;
use tonic::Code;

pub use host::Host;
pub use password::Password;

/// Nothing from elsewhere, nothing inline, and no page of another site around it.
const POLICY: &str = "default-src 'none'; style-src 'self'; script-src 'self'; \
     connect-src 'self'; img-src 'self'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'";

pub struct App {
    host: Host,
    password: Option<Password>,
}

type Shared = State<Arc<App>>;

impl App {
    pub fn new(host: Host, password: Option<Password>) -> Self {
        Self { host, password }
    }

    pub fn router(self) -> Router {
        let app = Arc::new(self);
        Router::new()
            .route("/", get(overview))
            .route("/storage", get(storage))
            .route("/snapshots", get(snapshots))
            .route("/shares", get(shares))
            .route("/workloads", get(workloads))
            .route("/workloads/{name}", get(logs))
            .route("/events", get(events))
            .route("/config", get(config).post(plan))
            .route("/style.css", get(style))
            .route("/app.js", get(script))
            .fallback(missing)
            .layer(middleware::from_fn_with_state(app.clone(), guard))
            .route("/healthz", get(|| async { "ok" }))
            .with_state(app)
    }
}

/// Asks for the password, and says what browsers may do with the answer.
async fn guard(State(app): Shared, req: Request, next: Next) -> Response {
    if let Some(password) = &app.password {
        let given = req.headers().get(header::AUTHORIZATION);
        if !password.matches(given.map(HeaderValue::as_bytes)).await {
            let ask = [(header::WWW_AUTHENTICATE, "Basic realm=\"Nook\"")];
            return (StatusCode::UNAUTHORIZED, ask, "a password is needed\n").into_response();
        }
    }
    let mut r = next.run(req).await;
    let h = r.headers_mut();
    for (name, value) in [
        (header::CONTENT_SECURITY_POLICY, POLICY),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::CACHE_CONTROL, "no-store"),
    ] {
        h.insert(name, HeaderValue::from_static(value));
    }
    r
}

/// A page, or why the host didn't give what is on it.
fn page(app: &App, place: &str, title: &str, body: Result<Html, tonic::Status>) -> Response {
    match body {
        Ok(body) => views::page(app.host.name(), place, title, body).into_response(),
        Err(e) => {
            let (status, body) = match e.code() {
                // The name of something that isn't there.
                Code::InvalidArgument => (StatusCode::NOT_FOUND, views::missing(e.message())),
                _ => (StatusCode::BAD_GATEWAY, views::unreachable(e.message())),
            };
            (status, views::page(app.host.name(), place, title, body)).into_response()
        }
    }
}

async fn overview(State(app): Shared) -> Response {
    let body = app.host.overview().await.map(|o| views::overview(&o));
    page(&app, "/", "Overview", body)
}

async fn storage(State(app): Shared) -> Response {
    let body = app.host.storage().await;
    let body = body.map(|(pools, disks)| views::storage(&pools, &disks));
    page(&app, "/storage", "Storage", body)
}

async fn snapshots(State(app): Shared) -> Response {
    let body = app.host.snapshots().await.map(|s| views::snapshots(&s));
    page(&app, "/snapshots", "Snapshots", body)
}

async fn shares(State(app): Shared) -> Response {
    let body = app.host.shares().await.map(|s| views::shares(&s));
    page(&app, "/shares", "Shares and copies", body)
}

async fn workloads(State(app): Shared) -> Response {
    let body = app.host.workloads().await.map(|w| views::workloads(&w));
    page(&app, "/workloads", "Workloads", body)
}

async fn logs(State(app): Shared, Path(name): Path<String>) -> Response {
    let body = app.host.logs(&name).await.map(|l| views::logs(&l));
    page(&app, "/workloads", &format!("Log of {name}"), body)
}

async fn events(State(app): Shared) -> Response {
    let body = app.host.events().await.map(|e| views::events(&e));
    page(&app, "/events", "Events", body)
}

async fn config(State(app): Shared) -> Response {
    let body = app.host.config().await.map(|c| views::config(&c, None));
    page(&app, "/config", "Config", body)
}

#[derive(serde::Deserialize)]
struct Wanted {
    config: String,
}

async fn plan(State(app): Shared, Form(wanted): Form<Wanted>) -> Response {
    let body = async {
        let mut now = app.host.config().await?;
        let plan = match app.host.plan(&wanted.config).await {
            Ok(p) => Ok(p),
            // What is wrong with the config, not with the host.
            Err(e) if e.code() == Code::InvalidArgument => Err(e.message().to_string()),
            Err(e) => return Err(e),
        };
        now.config_yaml = wanted.config.replace("\r\n", "\n");
        Ok(views::config(&now, Some(&plan)))
    };
    page(&app, "/config", "Plan", body.await)
}

async fn missing(State(app): Shared) -> Response {
    let page = views::page(
        app.host.name(),
        "",
        "Not found",
        views::missing("There is no such page."),
    );
    (StatusCode::NOT_FOUND, page).into_response()
}

async fn style() -> Response {
    let kind = [(header::CONTENT_TYPE, "text/css; charset=utf-8")];
    (kind, include_str!("../assets/style.css")).into_response()
}

async fn script() -> Response {
    let kind = [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")];
    (kind, include_str!("../assets/app.js")).into_response()
}
