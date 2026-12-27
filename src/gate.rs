//! Reverse proxy in front of a server that may be stopped. See `service::Handle`.

use std::collections::HashMap;
use std::net::IpAddr;
use std::os::fd::AsRawFd;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State as AxumState};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Version};
use axum::response::{IntoResponse, Response};
use axum::serve::IncomingStream;
use axum::Router;
use http_body_util::BodyExt;
use hyper_util::client::legacy::{connect::HttpConnector, Client};
use hyper_util::rt::TokioExecutor;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::config::Service;
use crate::service::{Handle, InFlight, State};

const MAX_PER_USER: usize = 8;
/// Open connections per address: whoever opens more, without a key even, must
/// not use up the files of the whole daemon.
const CONNECTIONS: usize = 256;
/// As many of them for one other machine, so that it cannot take them all.
const PER_CLIENT: usize = 128;
/// A client that takes nothing for this long is gone (asleep, perhaps), and its
/// request no longer keeps the server from resizing.
const STALLED: Duration = Duration::from_secs(300);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub type Keys = Arc<RwLock<HashMap<String, u32>>>;

pub fn hash_key(key: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(key.as_bytes()))
}

#[derive(Clone, Default)]
pub struct Access {
    pub keys: Option<Keys>,
    pub backend_key: Option<HeaderValue>,
    /// Requests per user, over all addresses of the service.
    pub counts: Arc<Mutex<HashMap<u32, usize>>>,
}

struct Clients {
    tcp: TcpListener,
    free: Arc<Semaphore>,
    /// Shared by the open connections of each other machine.
    peers: HashMap<IpAddr, Arc<()>>,
}

impl Clients {
    /// `None` when `ip` has its share. Everyone on this machine has the same one.
    fn share(&mut self, ip: IpAddr) -> Option<Arc<()>> {
        self.peers.retain(|_, p| Arc::strong_count(p) > 1);
        if ip.is_loopback() {
            return Some(Arc::default());
        }
        let peer = self.peers.entry(ip).or_default();
        (Arc::strong_count(peer) <= PER_CLIENT).then(|| peer.clone())
    }
}

/// Held for as long as the connection is open.
#[derive(Clone, Debug)]
struct Open {
    _one: Arc<(OwnedSemaphorePermit, Arc<()>)>,
}

impl axum::extract::connect_info::Connected<IncomingStream<'_, Clients>> for Open {
    fn connect_info(stream: IncomingStream<'_, Clients>) -> Self {
        stream.remote_addr().clone()
    }
}

impl axum::serve::Listener for Clients {
    type Io = TcpStream;
    type Addr = Open;

    async fn accept(&mut self) -> (TcpStream, Open) {
        loop {
            match self.tcp.accept().await {
                Ok((stream, from)) => {
                    let Some(share) = self.share(from.ip().to_canonical()) else {
                        continue;
                    };
                    let Ok(one) = self.free.clone().try_acquire_owned() else {
                        continue;
                    };
                    drop_when_stalled(&stream);
                    let _one = Arc::new((one, share));
                    return (stream, Open { _one });
                }
                Err(e) => {
                    eprintln!("vramd: accept: {e}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Open> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

fn drop_when_stalled(stream: &TcpStream) {
    let set = |level, name, value: libc::c_int| {
        let len = std::mem::size_of_val(&value) as libc::socklen_t;
        // SAFETY: the pointer is to `len` readable bytes.
        unsafe {
            libc::setsockopt(
                stream.as_raw_fd(),
                level,
                name,
                (&raw const value).cast(),
                len,
            )
        }
    };
    set(libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1);
    set(libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, 60);
    let ms = STALLED.as_millis() as libc::c_int;
    set(libc::IPPROTO_TCP, libc::TCP_USER_TIMEOUT, ms);
}

struct Slot(Option<(Arc<Gate>, u32)>);

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some((gate, uid)) = &self.0 {
            *gate
                .access
                .counts
                .lock()
                .expect("lock")
                .entry(*uid)
                .or_default() -= 1;
        }
    }
}

struct Gate {
    backend: String,
    handle: Arc<Handle>,
    health_path: String,
    /// Routes of the server that clients may not call.
    reserved: Vec<String>,
    /// Comes back by itself: a request that only looks need not ask for it.
    resident: bool,
    client: Client<HttpConnector, Body>,
    /// Listening on loopback: refuse other host names (DNS rebinding).
    local_only: bool,
    access: Access,
}

impl Gate {
    fn admit(self: &Arc<Self>, headers: &HeaderMap) -> Result<Slot, Response> {
        let Some(keys) = &self.access.keys else {
            return Ok(Slot(None));
        };
        let auth = headers
            .get(header::AUTHORIZATION)
            .map_or("", |v| v.to_str().unwrap_or(""));
        let hash = hash_key(auth.strip_prefix("Bearer ").unwrap_or("").trim());
        let Some(uid) = keys.read().expect("lock").get(&hash).copied() else {
            return Err(error(StatusCode::UNAUTHORIZED, "a key is needed (Bearer)"));
        };
        let mut counts = self.access.counts.lock().expect("lock");
        let n = counts.entry(uid).or_default();
        if *n >= MAX_PER_USER {
            return Err(error(StatusCode::TOO_MANY_REQUESTS, "too many requests"));
        }
        *n += 1;
        Ok(Slot(Some((self.clone(), uid))))
    }
}

pub async fn serve(
    listener: TcpListener,
    cfg: Service,
    handle: Arc<Handle>,
    access: Access,
) -> std::io::Result<()> {
    let mut connector = HttpConnector::new();
    connector.set_connect_timeout(Some(CONNECT_TIMEOUT));
    // No idle connections are kept: the server comes and goes.
    let client = Client::builder(TokioExecutor::new())
        .pool_max_idle_per_host(0)
        .build(connector);
    let local_only = listener.local_addr()?.ip().is_loopback();
    let gate = Arc::new(Gate {
        local_only,
        handle,
        reserved: ([&cfg.resize, &cfg.restore].into_iter().flatten())
            .filter_map(|h| h.path_prefix())
            .chain(cfg.block_paths)
            .filter_map(|r| canonical(&r)) // all: the configuration is checked
            .collect(),
        backend: cfg.backend,
        health_path: cfg.health_path,
        resident: cfg.resident,
        client,
        access,
    });
    let app = Router::new().fallback(proxy).with_state(gate);
    let free = Arc::new(Semaphore::new(CONNECTIONS));
    let clients = Clients {
        tcp: listener,
        free,
        peers: HashMap::new(),
    };
    axum::serve(clients, app.into_make_service_with_connect_info::<Open>()).await
}

fn error(status: StatusCode, message: &str) -> Response {
    let body = serde_json::json!({ "error": { "message": message, "type": "vramd" } });
    (status, axum::Json(body)).into_response()
}

/// The path as a lenient server might route it: decoded and in lower case.
/// `None` when that is anyone's guess (empty or dot segments, `\`, `;`,
/// a bad or double escape, other than printable ASCII).
pub(crate) fn canonical(path: &str) -> Option<String> {
    let mut out = String::new();
    let mut bytes = path.bytes();
    while let Some(mut b) = bytes.next() {
        if b == b'%' {
            let mut hex = || char::from(bytes.next()?).to_digit(16);
            b = (hex()? * 16 + hex()?) as u8;
        }
        if !(b' '..0x7f).contains(&b) || matches!(b, b'%' | b'\\' | b';') {
            return None;
        }
        out.push(b.to_ascii_lowercase().into());
    }
    let mut segments = out.strip_prefix('/')?.split('/').peekable();
    while let Some(s) = segments.next() {
        if matches!(s, "." | "..") || s.is_empty() && segments.peek().is_some() {
            return None;
        }
    }
    Some(out)
}

/// A browser sent this for a page that is neither the gate's nor this machine's.
fn cross_site(headers: &HeaderMap) -> bool {
    let get = |name| headers.get(name).map(|v| v.to_str().unwrap_or(""));
    match get("origin") {
        Some(origin) => {
            let page = origin.split_once("://").map_or("", |o| o.1);
            get("host") != Some(page) && !crate::api::is_local_name(page)
        }
        None => get("sec-fetch-site") == Some("cross-site"),
    }
}

async fn proxy(AxumState(gate): AxumState<Arc<Gate>>, mut request: Request) -> Response {
    if gate.local_only && !crate::api::is_local_host(request.headers()) {
        return error(StatusCode::FORBIDDEN, "unexpected Host header");
    }
    if request.headers().contains_key(header::UPGRADE) || request.method() == Method::CONNECT {
        return error(
            StatusCode::NOT_IMPLEMENTED,
            "protocol upgrades are not supported",
        );
    }
    // With keys a page has none to send; without, this is all that stops it.
    if gate.access.keys.is_none() && cross_site(request.headers()) {
        return error(StatusCode::FORBIDDEN, "cross-site browser request");
    }
    if !gate.reserved.is_empty() {
        let Some(path) = canonical(request.uri().path()) else {
            return error(StatusCode::BAD_REQUEST, "ambiguous path");
        };
        if gate.reserved.iter().any(|r| path.starts_with(r.as_str())) {
            return error(StatusCode::FORBIDDEN, "not for clients of this gate");
        }
    }
    let looks = matches!(*request.method(), Method::GET | Method::HEAD);
    let health = looks && request.uri().path() == gate.health_path;
    // A health check must not wake the server, and needs no key.
    let guard = if health {
        let state = gate.handle.state();
        if state != State::Running {
            let status = if state == State::Resizing {
                "resizing"
            } else {
                "stopped"
            };
            return axum::Json(serde_json::json!({ "status": status })).into_response();
        }
        // Nor does it have a body, which could be sent for ever.
        *request.body_mut() = Body::empty();
        for name in [header::CONTENT_LENGTH, header::EXPECT] {
            request.headers_mut().remove(name);
        }
        None
    } else {
        let slot = match gate.admit(request.headers()) {
            Ok(slot) => slot,
            Err(r) => return r,
        };
        let (handle, hold) = (&gate.handle, gate.handle.timeouts().max_hold);
        // A page that polls the server is not using it: it must neither keep
        // jobs away from the cards nor be waited for.
        let entered = if looks && (gate.resident || handle.state() == State::Running) {
            handle.up(hold).await.then_some(None)
        } else {
            handle.enter(hold).await.map(Some)
        };
        match entered {
            Some(guard) => Some((guard, slot)),
            None => {
                let mut r = error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "the server is busy elsewhere",
                );
                r.headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from_static("30"));
                return r;
            }
        }
    };
    forward(&gate, request, guard).await
}

async fn forward(
    gate: &Gate,
    mut request: Request,
    guard: Option<(Option<InFlight>, Slot)>,
) -> Response {
    let path = request.uri().path_and_query().map_or("/", |p| p.as_str());
    let Ok(uri) = format!("http://{}{path}", gate.backend).parse() else {
        return error(StatusCode::BAD_GATEWAY, "bad backend address");
    };
    *request.uri_mut() = uri;
    *request.version_mut() = Version::HTTP_11;
    strip_hop_by_hop(request.headers_mut());
    if gate.access.keys.is_some() || gate.access.backend_key.is_some() {
        request.headers_mut().remove(header::AUTHORIZATION);
    }
    if let Some(v) = &gate.access.backend_key {
        request
            .headers_mut()
            .insert(header::AUTHORIZATION, v.clone());
    }
    if let Ok(host) = HeaderValue::from_str(&gate.backend) {
        request.headers_mut().insert(header::HOST, host);
    }
    // Only up to the response headers: a stream may last as long as it likes.
    let limit = gate.handle.timeouts().response;
    let answer = tokio::time::timeout(limit, gate.client.request(request)).await;
    let Ok(answer) = answer else {
        return error(StatusCode::GATEWAY_TIMEOUT, "server did not answer in time");
    };
    match answer {
        Ok(response) => {
            let (mut parts, body) = response.into_parts();
            strip_hop_by_hop(&mut parts.headers);
            // Keeps the request counted until its response has been sent or abandoned.
            let body = body.map_frame(move |frame| {
                let _held = &guard;
                frame
            });
            Response::from_parts(parts, Body::new(body))
        }
        Err(e) => error(StatusCode::BAD_GATEWAY, &format!("server unreachable: {e}")),
    }
}

fn strip_hop_by_hop(headers: &mut HeaderMap) {
    let named: Vec<HeaderName> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|n| n.trim().parse().ok())
        .collect();
    for name in named {
        headers.remove(name);
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn one_machine_cannot_take_all_connections() {
        let mut clients = Clients {
            tcp: TcpListener::bind("127.0.0.1:0").await.unwrap(),
            free: Arc::new(Semaphore::new(CONNECTIONS)),
            peers: HashMap::new(),
        };
        let (a, b) = ([10, 0, 0, 1].into(), [10, 0, 0, 2].into());
        let mut open: Vec<_> = (0..PER_CLIENT).map(|_| clients.share(a).unwrap()).collect();
        assert!(clients.share(a).is_none());
        assert!(clients.share(b).is_some());
        open.pop();
        assert!(clients.share(a).is_some());
        drop(open);
        clients.share(b);
        assert!(!clients.peers.contains_key(&a));
        let local = [127, 0, 0, 1].into();
        let open: Vec<_> = (0..CONNECTIONS).map(|_| clients.share(local)).collect();
        assert!(open.iter().all(Option::is_some));
    }
}
