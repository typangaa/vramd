use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::os::fd::AsRawFd;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State as AxumState};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Version};
use axum::response::{IntoResponse, Response};
use axum::Router;
use http_body_util::BodyExt;
use hyper_util::client::legacy::{connect::HttpConnector, Client};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::config::Service;
use crate::service::{Handle, InFlight, State};

const MAX_PER_USER: usize = 8;
const CONNECTIONS: usize = 256;
const PER_CLIENT: usize = 128;
const HEAD: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 30 });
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
    pub counts: Arc<Mutex<HashMap<u32, usize>>>,
}

pub struct Clients {
    tcp: TcpListener,
    free: Arc<Semaphore>,
    peers: HashMap<IpAddr, Arc<()>>,
}

impl Clients {
    pub fn new(tcp: TcpListener) -> Self {
        Self {
            tcp,
            free: Arc::new(Semaphore::new(CONNECTIONS)),
            peers: HashMap::new(),
        }
    }

    fn share(&mut self, ip: IpAddr) -> Option<Arc<()>> {
        self.peers.retain(|_, p| Arc::strong_count(p) > 1);
        if ip.is_loopback() {
            return Some(Arc::default());
        }
        let ip = match ip {
            IpAddr::V6(ip) => Ipv6Addr::from_bits(ip.to_bits() >> 64 << 64).into(),
            ip => ip,
        };
        let peer = self.peers.entry(ip).or_default();
        (Arc::strong_count(peer) <= PER_CLIENT).then(|| peer.clone())
    }
}

/// Axum's own `serve` has no timer, so a client could sit on a connection
/// without ever finishing its request.
pub async fn serve_http<L>(mut listener: L, app: Router)
where
    L: axum::serve::Listener<Addr: Clone + Sync>,
{
    loop {
        let (io, from) = listener.accept().await;
        let app = app.clone().layer(axum::Extension(from.clone()));
        tokio::spawn(async move {
            let _open = from;
            let mut http = hyper::server::conn::http1::Builder::new();
            let http = http.timer(TokioTimer::new()).header_read_timeout(HEAD);
            let app = TowerToHyperService::new(app);
            let _ = http.serve_connection(TokioIo::new(io), app).await;
        });
    }
}

impl axum::serve::Listener for Clients {
    type Io = TcpStream;
    type Addr = Arc<(OwnedSemaphorePermit, Arc<()>)>;

    async fn accept(&mut self) -> (TcpStream, Self::Addr) {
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
                    return (stream, Arc::new((one, share)));
                }
                Err(e) => {
                    eprintln!("vramd: accept: {e}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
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
    reserved: Vec<String>,
    resident: bool,
    client: Client<HttpConnector, Body>,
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
    serve_http(Clients::new(listener), app).await;
    Ok(())
}

fn error(status: StatusCode, message: &str) -> Response {
    let body = serde_json::json!({ "error": { "message": message, "type": "vramd" } });
    (status, axum::Json(body)).into_response()
}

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

fn cross_site(headers: &HeaderMap) -> bool {
    let get = |name| headers.get(name).map(|v| v.to_str().unwrap_or(""));
    match get("origin") {
        Some(origin) => {
            let page = origin.split_once("://").map_or("", |o| o.1);
            // A page that had its own name rebound to us shows that name as host.
            let ip = crate::api::without_port(page).trim_matches(['[', ']']);
            let ours = get("host") == Some(page) && ip.parse::<IpAddr>().is_ok();
            !ours && !crate::api::is_local_name(page)
        }
        None => get("sec-fetch-site") == Some("cross-site"),
    }
}

async fn proxy(AxumState(gate): AxumState<Arc<Gate>>, request: Request) -> Response {
    let response = admitted(&gate, request).await;
    gate.handle.answered(response.status().as_u16());
    response
}

async fn admitted(gate: &Arc<Gate>, mut request: Request) -> Response {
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
    forward(gate, request, guard).await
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
    let limit = gate.handle.timeouts().response;
    let answer = tokio::time::timeout(limit, gate.client.request(request)).await;
    let Ok(answer) = answer else {
        return error(StatusCode::GATEWAY_TIMEOUT, "server did not answer in time");
    };
    match answer {
        Ok(response) => {
            let (mut parts, body) = response.into_parts();
            strip_hop_by_hop(&mut parts.headers);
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
        let mut clients = Clients::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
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
        let v6 = |n: u16| IpAddr::from([0x2001, 0xdb8, 0, 1, n, 0, 0, 1]);
        let _open: Vec<_> = (1..=PER_CLIENT)
            .map(|n| clients.share(v6(n as u16)))
            .collect();
        assert!(clients.share(v6(9999)).is_none());
        assert!(clients
            .share([0x2001, 0xdb8, 0, 2, 0, 0, 0, 1].into())
            .is_some());
    }

    #[test]
    fn a_name_rebound_to_this_machine_is_another_site() {
        let asked = |host: &str| {
            let mut headers = HeaderMap::new();
            headers.insert("host", host.parse().unwrap());
            let origin = format!("http://{host}").parse().unwrap();
            headers.insert("origin", origin);
            cross_site(&headers)
        };
        assert!(asked("evil.example:8080"));
        assert!(!asked("192.168.1.2:8080") && !asked("[fd00::1]:8080") && !asked("localhost"));
    }

    #[tokio::test]
    async fn a_client_that_never_finishes_its_request_is_dropped() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let clients = Clients::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
        let (at, free) = (clients.tcp.local_addr().unwrap(), clients.free.clone());
        tokio::spawn(serve_http(clients, Router::new()));
        let mut silent = TcpStream::connect(at).await.unwrap();
        let mut slow = TcpStream::connect(at).await.unwrap();
        let drip = async {
            while slow.write_all(b"GET / HTTP/1.1\r\nx: y\r\n").await.is_ok() {
                tokio::time::sleep(HEAD / 5).await;
            }
        };
        tokio::time::timeout(HEAD * 4, drip).await.unwrap();
        tokio::time::timeout(HEAD, silent.read_to_end(&mut Vec::new()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(free.available_permits(), CONNECTIONS);
    }
}
