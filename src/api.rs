//! HTTP on two sockets: full control on a private unix socket, and a read-only
//! dashboard on TCP.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use axum::body::{Body, Bytes};
use axum::extract::connect_info::{ConnectInfo, Connected};
use axum::extract::{Path as UrlPath, Query, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::serve::IncomingStream;
use axum::{Json, Router};
use tokio::net::{TcpListener, UnixListener, UnixStream};
use tokio::sync::mpsc;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tokio_stream::StreamExt;

use crate::daemon::Daemon;
use crate::proto::{Ask, Event, Kind};
use crate::store::Filter;

type App = State<Arc<Daemon>>;

/// The process at the other end of the control socket.
#[derive(Clone, Copy)]
struct Client(Option<i32>);

impl Connected<IncomingStream<'_, UnixListener>> for Client {
    fn connect_info(stream: IncomingStream<'_, UnixListener>) -> Self {
        Client(stream.io().peer_cred().ok().and_then(|c| c.pid()))
    }
}

fn refuse(e: anyhow::Error) -> Response {
    let body = serde_json::json!({ "error": format!("{e:#}") });
    (StatusCode::BAD_REQUEST, Json(body)).into_response()
}

async fn status(State(d): App) -> Response {
    Json(d.status()).into_response()
}

async fn submit(State(d): App, Json(ask): Json<Ask>) -> Response {
    if ask.kind != Kind::Submit {
        return refuse(anyhow::anyhow!("use /v1/lease for attached jobs"));
    }
    match d.submit(ask, None, None) {
        Ok(id) => Json(serde_json::json!({ "id": id })).into_response(),
        Err(e) => refuse(e),
    }
}

async fn cancel(State(d): App, UrlPath(id): UrlPath<u64>) -> Response {
    match d.cancel(id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => refuse(e),
    }
}

#[derive(serde::Deserialize)]
struct Page {
    state: Option<crate::store::State>,
    before: Option<u64>,
    limit: u32,
}

async fn history(State(d): App, Query(page): Query<Page>) -> Response {
    let filter = Filter {
        uid: None,
        state: page.state,
        before: page.before,
        limit: page.limit.min(1000),
    };
    match d.history(&filter) {
        Ok(jobs) => Json(jobs).into_response(),
        Err(e) => refuse(e),
    }
}

#[derive(serde::Deserialize)]
struct Backup {
    path: std::path::PathBuf,
}

async fn backup(State(d): App, Json(to): Json<Backup>) -> Response {
    match d.backup(&to.path) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => refuse(e),
    }
}

#[derive(serde::Deserialize)]
struct Exit {
    code: i32,
}

async fn exit(State(d): App, UrlPath(id): UrlPath<u64>, Json(e): Json<Exit>) -> Response {
    match d.exited(id, e.code) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => refuse(e),
    }
}

/// A stream of events; dropping it gives the lease back.
async fn lease(
    State(d): App,
    ConnectInfo(client): ConnectInfo<Client>,
    Json(mut ask): Json<Ask>,
) -> Response {
    if ask.kind == Kind::Submit {
        return refuse(anyhow::anyhow!("use /v1/jobs to submit"));
    }
    ask.env.clear();
    let (tx, rx) = mpsc::unbounded_channel();
    match d.submit(ask, Some(tx), client.0) {
        Ok(id) => stream(d, id, rx),
        Err(e) => refuse(e),
    }
}

#[derive(serde::Deserialize)]
struct Again {
    waiting: bool,
}

async fn reattach(
    State(d): App,
    ConnectInfo(client): ConnectInfo<Client>,
    UrlPath(id): UrlPath<u64>,
    Json(again): Json<Again>,
) -> Response {
    let (tx, rx) = mpsc::unbounded_channel();
    match d.reattach(id, client.0, again.waiting, tx) {
        Ok(()) => stream(d, id, rx),
        Err(e) => refuse(e),
    }
}

fn stream(d: Arc<Daemon>, id: u64, rx: mpsc::UnboundedReceiver<Event>) -> Response {
    // Release when the client goes away, noticed through the pings.
    let lease = Lease(d, id);
    let pings =
        tokio_stream::wrappers::IntervalStream::new(tokio::time::interval(Duration::from_secs(2)));
    let lines = UnboundedReceiverStream::new(rx)
        .merge(pings.map(|_| Event::Ping))
        .map(move |event| {
            let _held = &lease;
            let mut line = serde_json::to_vec(&event)?;
            line.push(b'\n');
            Ok::<_, serde_json::Error>(Bytes::from(line))
        });
    let kind = [(header::CONTENT_TYPE, "application/x-ndjson")];
    (kind, Body::from_stream(lines)).into_response()
}

struct Lease(Arc<Daemon>, u64);

impl Drop for Lease {
    fn drop(&mut self) {
        self.0.release(self.1);
    }
}

fn control(d: Arc<Daemon>) -> Router {
    Router::new()
        .route("/v1/status", get(status))
        .route("/v1/history", get(history))
        .route("/v1/admin/backup", post(backup))
        .route("/v1/jobs", post(submit))
        .route("/v1/jobs/{id}", delete(cancel))
        .route("/v1/jobs/{id}/exit", post(exit))
        .route("/v1/lease", post(lease))
        .route("/v1/lease/{id}", post(reattach))
        .with_state(d)
}

pub(crate) fn is_local_host(headers: &HeaderMap) -> bool {
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    let name = match host.rsplit_once(':') {
        Some((n, port)) if port.parse::<u16>().is_ok() => n,
        _ => host,
    };
    matches!(name, "127.0.0.1" | "localhost" | "[::1]")
}

/// Refuse other host names, so that a web page cannot read us by DNS rebinding.
async fn local_only(req: Request, next: Next) -> Response {
    if is_local_host(req.headers()) {
        next.run(req).await
    } else {
        StatusCode::FORBIDDEN.into_response()
    }
}

fn dashboard(d: Arc<Daemon>, loopback: bool) -> Router {
    let router = Router::new()
        .route("/", get(|| async { Html(crate::web::DASHBOARD) }))
        .route("/v1/status", get(status))
        .route(
            "/metrics",
            get(|State(d): App| async move { crate::web::metrics(&d.status()) }),
        )
        .with_state(d);
    if loopback {
        router.layer(middleware::from_fn(local_only))
    } else {
        router
    }
}

/// Bind everything, then schedule until SIGINT or SIGTERM.
pub async fn serve(daemon: Arc<Daemon>, socket: &Path) -> Result<()> {
    if UnixStream::connect(socket).await.is_ok() {
        bail!("another vramd is listening on {}", socket.display());
    }
    let _ = std::fs::remove_file(socket);
    let unix = UnixListener::bind(socket).with_context(|| socket.display().to_string())?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
    }

    let addr = daemon.config.daemon.dashboard.clone();
    if !addr.is_empty() {
        let tcp = TcpListener::bind(&addr)
            .await
            .with_context(|| addr.clone())?;
        let loopback = tcp.local_addr()?.ip().is_loopback();
        let app = dashboard(daemon.clone(), loopback);
        tokio::spawn(async move { axum::serve(tcp, app).await });
        eprintln!("vramd: dashboard on http://{addr}");
    }

    for (cfg, handle) in daemon.handles() {
        let listener = TcpListener::bind(&cfg.listen)
            .await
            .with_context(|| format!("service {}: {}", cfg.name, cfg.listen))?;
        eprintln!("vramd: {} on {} -> {}", cfg.name, cfg.listen, cfg.backend);
        tokio::spawn(crate::gate::serve(
            listener,
            cfg.backend,
            handle,
            cfg.health_path,
            Duration::from_secs(cfg.max_hold_s),
            Duration::from_secs(cfg.response_timeout_s),
        ));
    }

    tokio::spawn(daemon.clone().run());
    let app = control(daemon.clone()).into_make_service_with_connect_info::<Client>();
    tokio::spawn(async move { axum::serve(unix, app).await });
    eprintln!("vramd: control socket {}", socket.display());

    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
    daemon.close();
    let _ = std::fs::remove_file(socket);
    Ok(())
}
