//! HTTP on two sockets: full control on a private unix socket, and the web
//! interface on TCP.

use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use axum::body::{Body, Bytes};
use axum::extract::connect_info::{ConnectInfo, Connected};
use axum::extract::{DefaultBodyLimit, FromRequestParts, Path as UrlPath, Query, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::serve::IncomingStream;
use axum::{Json, Router};
use tokio::net::{TcpListener, UnixListener, UnixStream};
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};
use tokio_stream::wrappers::{ReceiverStream, UnboundedReceiverStream};
use tokio_stream::StreamExt;

use crate::daemon::{Caller, Daemon, CHUNK};
use crate::job_exec::MAX_SPEC;
use crate::proto::{Ask, Edit, Event, Kind};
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
    _slot: Arc<OwnedSemaphorePermit>,
}

impl Connected<IncomingStream<'_, Capped>> for Client {
    fn connect_info(stream: IncomingStream<'_, Capped>) -> Self {
        stream.remote_addr().clone()
    }
}

/// The control socket, dropping what one user opens beyond `max`.
struct Capped {
    socket: UnixListener,
    max: usize,
    /// One semaphore of `max` slots for each user seen.
    open: HashMap<u32, Arc<Semaphore>>,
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
            let slots = self.open.entry(uid);
            let slots = slots.or_insert_with(|| Arc::new(Semaphore::new(self.max)));
            let Ok(slot) = slots.clone().try_acquire_owned() else {
                continue;
            };
            let client = Client {
                uid,
                gid: cred.gid(),
                pid: cred.pid(),
                groups: peer_groups(&stream),
                _slot: Arc::new(slot),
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
    reply(
        d.submit(&who, ask, None)
            .map(|id| serde_json::json!({ "id": id })),
    )
}

/// 204, or why not.
fn done(result: Result<()>) -> Response {
    match result {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => refuse(e),
    }
}

#[derive(serde::Deserialize)]
struct Whole {
    #[serde(default)]
    array: bool,
}

async fn cancel(
    State(d): App,
    who: Caller,
    UrlPath(id): UrlPath<u64>,
    Query(q): Query<Whole>,
) -> Response {
    done(match q.array {
        true => d.cancel_array(&who, id),
        false => d.cancel(&who, id),
    })
}

async fn edit(
    State(d): App,
    who: Caller,
    UrlPath(id): UrlPath<u64>,
    Query(q): Query<Whole>,
    Json(e): Json<Edit>,
) -> Response {
    done(d.edit(&who, id, q.array, &e))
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
    reply(d.history(&who, filter))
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
struct Wait {
    array: bool,
}

/// Answers at once: the client asks again.
async fn wait(
    State(d): App,
    who: Caller,
    UrlPath(id): UrlPath<u64>,
    Query(q): Query<Wait>,
) -> Response {
    reply(d.ended(&who, id, q.array))
}

#[derive(serde::Deserialize)]
struct Since {
    since: u64,
}

async fn usage(State(d): App, who: Caller, Query(q): Query<Since>) -> Response {
    reply(d.usage(&who, q.since))
}

async fn drains(State(d): App, who: Caller) -> Response {
    reply(d.drains(&who))
}

/// `[card, reason, preempt]`; answers with the jobs that `preempt` left there.
async fn drain(
    State(d): App,
    who: Caller,
    Json((gpu, why, preempt)): Json<(String, String, bool)>,
) -> Response {
    reply(d.set_drain(&who, &gpu, Some(why), preempt))
}

async fn undrain(State(d): App, who: Caller, UrlPath(gpu): UrlPath<String>) -> Response {
    reply(d.set_drain(&who, &gpu, None, false))
}

#[derive(serde::Deserialize)]
struct Backup {
    path: std::path::PathBuf,
}

async fn backup(State(d): App, who: Caller, Json(to): Json<Backup>) -> Response {
    done(d.backup(&who, &to.path))
}

async fn reload(State(d): App, who: Caller) -> Response {
    if !who.admin {
        return refuse(anyhow::anyhow!("only an admin may do that"));
    }
    // It asks a directory service about every user.
    let result = tokio::task::spawn_blocking(move || d.reload()).await;
    done(result.unwrap_or_else(|e| Err(e.into())))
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
    done(d.exited(&who, id, e.code))
}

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

/// A stream of events; dropping it gives the lease back.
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
        .route("/v1/admin/reload", post(reload))
        .route("/v1/jobs", post(submit))
        .route("/v1/jobs/{id}", delete(cancel))
        .route("/v1/jobs/{id}/edit", post(edit))
        .route("/v1/jobs/{id}/exit", post(exit))
        .route("/v1/jobs/{id}/why", get(why))
        .route("/v1/jobs/{id}/wait", get(wait))
        .route("/v1/usage", get(usage))
        .route("/v1/drains", get(drains).post(drain))
        .route("/v1/drains/{gpu}", delete(undrain))
        .route("/v1/jobs/{id}/log", get(log))
        .route("/v1/web/code", post(crate::web::code))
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
    is_local_name(host)
}

/// Whether `host[:port]` names this machine.
pub(crate) fn is_local_name(host: &str) -> bool {
    matches!(without_port(host), "127.0.0.1" | "localhost" | "[::1]")
}

pub(crate) fn without_port(host: &str) -> &str {
    match host.rsplit_once(':') {
        Some((name, port)) if port.parse::<u16>().is_ok() => name,
        _ => host,
    }
}

/// Serve on `addr` once it is ours: another program holding it, perhaps another
/// user's, costs only what listens there, and `status` says so.
async fn listen<F, S>(d: &Arc<Daemon>, addr: String, serve: S)
where
    S: FnOnce(TcpListener) -> F + Send + 'static,
    F: std::future::IntoFuture<IntoFuture: Send> + Send + 'static,
{
    let mut bound = TcpListener::bind(&addr).await;
    if let Err(e) = &bound {
        eprintln!("vramd: cannot listen on {addr}, will keep trying: {e}");
        d.unbound.lock().expect("lock").insert(addr.clone());
    }
    let d = d.clone();
    tokio::spawn(async move {
        while bound.is_err() {
            tokio::time::sleep(Duration::from_secs(5)).await;
            bound = TcpListener::bind(&addr).await;
        }
        d.unbound.lock().expect("lock").remove(&addr);
        eprintln!("vramd: listening on {addr}");
        let _ = serve(bound.expect("bound")).into_future().await;
    });
}

/// Bind everything, then schedule until SIGINT or SIGTERM. SIGHUP reloads the
/// configuration.
pub async fn serve(daemon: Arc<Daemon>, socket: &Path) -> Result<()> {
    use tokio::signal::unix::{signal, SignalKind};
    // From here on it no longer ends us.
    let mut hangup = signal(SignalKind::hangup())?;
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

    let addr = daemon.config().daemon.dashboard.clone();
    if !addr.is_empty() {
        let app = crate::web::router(daemon.clone());
        listen(&daemon, addr, |tcp| axum::serve(tcp, app)).await;
    }

    for (cfg, handle) in daemon.handles() {
        eprintln!("vramd: {} on {} -> {}", cfg.name, cfg.listen, cfg.backend);
        let access = crate::gate::Access {
            keys: cfg.keyed(daemon.system()).then(|| daemon.keys.clone()),
            backend_key: cfg.backend_key.clone(),
            ..Default::default()
        };
        let remote = crate::gate::Access {
            keys: Some(daemon.keys.clone()),
            ..access.clone()
        };
        let reserved: Vec<_> = [&cfg.resize, &cfg.restore]
            .into_iter()
            .flatten()
            .filter_map(|h| h.path_prefix())
            .collect();
        let addresses = [(Some(cfg.listen), access), (cfg.remote_listen, remote)];
        for (addr, access) in addresses {
            let Some(addr) = addr else { continue };
            let (backend, health) = (cfg.backend.clone(), cfg.health_path.clone());
            let (handle, reserved) = (handle.clone(), reserved.clone());
            listen(&daemon, addr, move |tcp| {
                crate::gate::serve(tcp, backend, handle, health, reserved, access)
            })
            .await;
        }
    }

    tokio::spawn(daemon.clone().run());
    let app = control(daemon.clone()).into_make_service_with_connect_info::<Client>();
    let unix = Capped {
        socket: unix,
        max: if daemon.system() {
            PER_USER
        } else {
            Semaphore::MAX_PERMITS
        },
        open: HashMap::new(),
    };
    tokio::spawn(async move { axum::serve(unix, app).await });
    let version = env!("CARGO_PKG_VERSION");
    eprintln!("vramd: {version}, control socket {}", socket.display());
    crate::daemon::notify("READY=1");

    let mut term = signal(SignalKind::terminate())?;
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = term.recv() => break,
            _ = hangup.recv() => {
                let daemon = daemon.clone();
                tokio::task::spawn_blocking(move || daemon.reload());
            }
        }
    }
    eprintln!("vramd: stopping; jobs keep running");
    daemon.close();
    let _ = std::fs::remove_file(socket);
    Ok(())
}
