//! HTTP on two sockets: full control on a private unix socket, and a read-only
//! dashboard on TCP.

use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use axum::body::{Body, Bytes};
use axum::extract::connect_info::{ConnectInfo, Connected};
use axum::extract::{DefaultBodyLimit, FromRequestParts, Path as UrlPath, Query, Request, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::serve::IncomingStream;
use axum::{Json, Router};
use tokio::net::{TcpListener, UnixListener, UnixStream};
use tokio::sync::mpsc;
use tokio_stream::wrappers::{ReceiverStream, UnboundedReceiverStream};
use tokio_stream::StreamExt;

use crate::daemon::{Caller, Daemon, CHUNK};
use crate::job_exec::MAX_SPEC;
use crate::proto::{Ask, Event, Kind};
use crate::store::Filter;

/// Connections one user may have open at once, in system mode. An attached
/// job holds one for as long as it lasts.
const PER_USER: usize = 128;

type App = State<Arc<Daemon>>;

/// The process at the other end of the control socket.
#[derive(Debug, Clone)]
struct Client {
    uid: u32,
    gid: u32,
    pid: Option<i32>,
    groups: Vec<u32>,
    /// Given back when the connection is over.
    _slot: Arc<Slot>,
}

impl Connected<IncomingStream<'_, Capped>> for Client {
    fn connect_info(stream: IncomingStream<'_, Capped>) -> Self {
        stream.remote_addr().clone()
    }
}

type Open = Arc<Mutex<HashMap<u32, usize>>>;

#[derive(Debug)]
struct Slot(Open, u32);

impl Drop for Slot {
    fn drop(&mut self) {
        let mut open = self.0.lock().expect("connection counts");
        if let Some(n) = open.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                open.remove(&self.1);
            }
        }
    }
}

/// The control socket, dropping what one user opens beyond `max`.
struct Capped {
    socket: UnixListener,
    max: usize,
    open: Open,
}

impl axum::serve::Listener for Capped {
    type Io = UnixStream;
    type Addr = Client;

    async fn accept(&mut self) -> (UnixStream, Client) {
        loop {
            let stream = match self.socket.accept().await {
                Ok((stream, _)) => stream,
                Err(e) => {
                    eprintln!("vramd: accept: {e}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };
            // Kernel-supplied, so it cannot be claimed.
            let Ok(cred) = stream.peer_cred() else {
                continue;
            };
            let uid = cred.uid();
            {
                let mut open = self.open.lock().expect("connection counts");
                let n = open.entry(uid).or_insert(0);
                if *n >= self.max {
                    continue;
                }
                *n += 1;
            }
            let client = Client {
                uid,
                gid: cred.gid(),
                pid: cred.pid(),
                groups: peer_groups(&stream),
                _slot: Arc::new(Slot(self.open.clone(), uid)),
            };
            return (stream, client);
        }
    }

    fn local_addr(&self) -> std::io::Result<Client> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

/// Supplementary groups of the peer, as they were when it connected.
fn peer_groups(stream: &UnixStream) -> Vec<u32> {
    let mut groups = vec![0u32; 1024];
    let mut len = std::mem::size_of_val(&groups[..]) as libc::socklen_t;
    // SAFETY: the kernel writes at most `len` bytes into the buffer.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERGROUPS,
            groups.as_mut_ptr().cast(),
            &mut len,
        )
    };
    groups.truncate(match result {
        0 => len as usize / std::mem::size_of::<u32>(),
        _ => 0,
    });
    groups
}

/// Every handler on the control socket learns who is asking this way.
impl FromRequestParts<Arc<Daemon>> for Caller {
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, d: &Arc<Daemon>) -> Result<Self, StatusCode> {
        let client = parts.extensions.get::<ConnectInfo<Client>>();
        let ConnectInfo(c) = client.ok_or(StatusCode::FORBIDDEN)?;
        // For tests, see `Daemon::caller`.
        let fake = parts.headers.get("x-vramd-uid");
        let fake = fake.and_then(|v| v.to_str().ok()?.parse().ok());
        Ok(d.caller(c.uid, c.gid, c.pid, &c.groups, fake))
    }
}

fn refuse(e: anyhow::Error) -> Response {
    let body = serde_json::json!({ "error": format!("{e:#}") });
    (StatusCode::BAD_REQUEST, Json(body)).into_response()
}

async fn status(State(d): App, who: Caller) -> Response {
    Json(d.status_for(&who)).into_response()
}

async fn submit(State(d): App, who: Caller, Json(ask): Json<Ask>) -> Response {
    if ask.kind != Kind::Submit {
        return refuse(anyhow::anyhow!("use /v1/lease for attached jobs"));
    }
    match d.submit(&who, ask, None) {
        Ok(id) => Json(serde_json::json!({ "id": id })).into_response(),
        Err(e) => refuse(e),
    }
}

async fn cancel(State(d): App, who: Caller, UrlPath(id): UrlPath<u64>) -> Response {
    match d.cancel(&who, id) {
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

async fn history(State(d): App, who: Caller, Query(page): Query<Page>) -> Response {
    let filter = Filter {
        uid: None,
        state: page.state,
        before: page.before,
        limit: page.limit.min(1000),
    };
    match d.history(&who, filter) {
        Ok(jobs) => Json(jobs).into_response(),
        Err(e) => refuse(e),
    }
}

fn reply<T: serde::Serialize>(result: Result<T>) -> Response {
    match result {
        Ok(value) => Json(value).into_response(),
        Err(e) => refuse(e),
    }
}

async fn why(State(d): App, who: Caller, UrlPath(id): UrlPath<u64>) -> Response {
    reply(d.why(&who, id))
}

#[derive(serde::Deserialize)]
struct Since {
    since: u64,
}

async fn usage(State(d): App, who: Caller, Query(q): Query<Since>) -> Response {
    reply(d.usage(&who, q.since))
}

async fn drains(State(d): App) -> Response {
    reply(d.drains())
}

/// `[card, reason]`.
async fn drain(State(d): App, who: Caller, Json((gpu, why)): Json<(String, String)>) -> Response {
    reply(d.set_drain(&who, &gpu, Some(why)))
}

async fn undrain(State(d): App, who: Caller, UrlPath(gpu): UrlPath<String>) -> Response {
    reply(d.set_drain(&who, &gpu, None))
}

#[derive(serde::Deserialize)]
struct Backup {
    path: std::path::PathBuf,
}

async fn backup(State(d): App, who: Caller, Json(to): Json<Backup>) -> Response {
    match d.backup(&who, &to.path) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => refuse(e),
    }
}

async fn key_new(State(d): App, who: Caller) -> Response {
    reply(d.new_key(&who))
}

async fn key_list(State(d): App, who: Caller) -> Response {
    reply(d.list_keys(&who))
}

async fn key_revoke(State(d): App, who: Caller, UrlPath(id): UrlPath<i64>) -> Response {
    reply(d.revoke_key(&who, id))
}

#[derive(serde::Deserialize)]
struct Exit {
    code: i32,
}

async fn exit(
    State(d): App,
    who: Caller,
    UrlPath(id): UrlPath<u64>,
    Json(e): Json<Exit>,
) -> Response {
    match d.exited(&who, id, e.code) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => refuse(e),
    }
}

/// A stream of events; dropping it gives the lease back.
#[derive(serde::Deserialize)]
struct Follow {
    #[serde(default)]
    follow: bool,
}

/// A submitted job's output so far; with `follow`, until it ends.
async fn log(
    State(d): App,
    who: Caller,
    UrlPath(id): UrlPath<u64>,
    Query(q): Query<Follow>,
) -> Response {
    let mut next = match d.log(&who, id, 0).await {
        Ok(first) => Ok(first),
        Err(e) => return refuse(e),
    };
    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(2);
    tokio::spawn(async move {
        let mut offset = 0;
        loop {
            match next {
                Ok((data, after, ended)) => {
                    offset = after;
                    let full = data.len() == CHUNK as usize;
                    let empty = data.is_empty();
                    if !empty && tx.send(Ok(data.into())).await.is_err() {
                        return;
                    }
                    if !full && !q.follow || empty && ended {
                        return;
                    }
                    if full {
                        next = d.log(&who, id, offset).await;
                        continue;
                    }
                }
                // Following rides out a restart of the helper.
                Err(e) if !q.follow || !crate::runner::unreachable(&e) => {
                    let _ = tx.send(Err(std::io::Error::other(e.to_string()))).await;
                    return;
                }
                Err(_) => {}
            }
            tokio::select! {
                () = tokio::time::sleep(Duration::from_millis(500)) => {}
                () = tx.closed() => return,
            }
            next = d.log(&who, id, offset).await;
        }
    });
    let kind = [(header::CONTENT_TYPE, "application/octet-stream")];
    (kind, Body::from_stream(ReceiverStream::new(rx))).into_response()
}

async fn lease(State(d): App, who: Caller, Json(mut ask): Json<Ask>) -> Response {
    if ask.kind == Kind::Submit {
        return refuse(anyhow::anyhow!("use /v1/jobs to submit"));
    }
    ask.env.clear();
    let (tx, rx) = mpsc::unbounded_channel();
    match d.submit(&who, ask, Some(tx)) {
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
    who: Caller,
    UrlPath(id): UrlPath<u64>,
    Json(again): Json<Again>,
) -> Response {
    let (tx, rx) = mpsc::unbounded_channel();
    match d.reattach(&who, id, again.waiting, tx) {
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
        .route("/v1/jobs/{id}/why", get(why))
        .route("/v1/usage", get(usage))
        .route("/v1/drains", get(drains).post(drain))
        .route("/v1/drains/{gpu}", delete(undrain))
        .route("/v1/jobs/{id}/log", get(log))
        .route("/v1/lease", post(lease))
        .route("/v1/lease/{id}", post(reattach))
        .route("/v1/keys", post(key_new).get(key_list))
        .route("/v1/keys/{id}", delete(key_revoke))
        // A job must fit one request to the helper.
        .layer(DefaultBodyLimit::max(MAX_SPEC as usize - 65536))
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
        .route(
            "/v1/status",
            get(|State(d): App| async move { Json(d.status_for(&d.visitor())) }),
        )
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
        let mode = if daemon.system() { 0o666 } else { 0o600 };
        std::fs::set_permissions(socket, std::fs::Permissions::from_mode(mode))?;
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
        let access = crate::gate::Access {
            keys: cfg.keyed(daemon.system()).then(|| daemon.keys.clone()),
            backend_key: cfg
                .backend_key_file
                .as_ref()
                .map(|f| {
                    anyhow::Ok(format!("Bearer {}", std::fs::read_to_string(f)?.trim()).parse()?)
                })
                .transpose()
                .context("backend_key_file")?,
        };
        tokio::spawn(crate::gate::serve(
            listener,
            cfg.backend,
            handle,
            cfg.health_path,
            [&cfg.resize, &cfg.restore]
                .into_iter()
                .flatten()
                .filter_map(|h| h.path_prefix())
                .collect(),
            Duration::from_secs(cfg.max_hold_s),
            Duration::from_secs(cfg.response_timeout_s),
            access,
        ));
    }

    tokio::spawn(daemon.clone().run());
    let app = control(daemon.clone()).into_make_service_with_connect_info::<Client>();
    let unix = Capped {
        socket: unix,
        max: if daemon.system() {
            PER_USER
        } else {
            usize::MAX
        },
        open: Open::default(),
    };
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
