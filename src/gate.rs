//! Reverse proxy in front of a server that may be stopped. See `service::Handle`.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{Request, State as AxumState};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Version};
use axum::response::{IntoResponse, Response};
use axum::Router;
use hyper_util::client::legacy::{connect::HttpConnector, Client};
use hyper_util::rt::TokioExecutor;
use tokio::net::TcpListener;

use crate::service::{Handle, InFlight, State};

const MAX_PER_USER: usize = 8;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub type Keys = Arc<RwLock<HashMap<String, u32>>>;

pub fn hash_key(key: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(key.as_bytes()))
}

pub struct Access {
    pub keys: Option<Keys>,
    pub backend_key: Option<HeaderValue>,
}

struct Slot(Option<(Arc<Gate>, u32)>);

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some((gate, uid)) = &self.0 {
            *gate.counts.lock().expect("lock").entry(*uid).or_default() -= 1;
        }
    }
}

struct Gate {
    backend: String,
    handle: Arc<Handle>,
    health_path: String,
    /// Control routes of the server, which only the daemon may call.
    reserved: Vec<String>,
    max_hold: Duration,
    /// Longest wait for the server to begin its answer.
    response_timeout: Duration,
    client: Client<HttpConnector, Body>,
    /// Listening on loopback: refuse other host names (DNS rebinding).
    local_only: bool,
    access: Access,
    counts: Mutex<HashMap<u32, usize>>,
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
        let mut counts = self.counts.lock().expect("lock");
        let n = counts.entry(uid).or_default();
        if *n >= MAX_PER_USER {
            return Err(error(StatusCode::TOO_MANY_REQUESTS, "too many requests"));
        }
        *n += 1;
        Ok(Slot(Some((self.clone(), uid))))
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn serve(
    listener: TcpListener,
    backend: String,
    handle: Arc<Handle>,
    health_path: String,
    reserved: Vec<String>,
    max_hold: Duration,
    response_timeout: Duration,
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
        backend,
        handle,
        health_path,
        reserved: (reserved.into_iter())
            .map(|r| canonical(&r).unwrap_or(r))
            .collect(),
        max_hold,
        response_timeout,
        client,
        access,
        counts: Mutex::default(),
    });
    axum::serve(listener, Router::new().fallback(proxy).with_state(gate)).await
}

fn error(status: StatusCode, message: &str) -> Response {
    let body = serde_json::json!({ "error": { "message": message, "type": "vramd" } });
    (status, axum::Json(body)).into_response()
}

/// The path as a lenient server might route it: decoded and in lower case.
/// `None` when that is anyone's guess (empty or dot segments, `\`, `;`,
/// a bad or double escape, other than printable ASCII).
fn canonical(path: &str) -> Option<String> {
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

async fn proxy(AxumState(gate): AxumState<Arc<Gate>>, request: Request) -> Response {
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
            return error(StatusCode::FORBIDDEN, "reserved for vramd");
        }
    }
    let health = matches!(*request.method(), Method::GET | Method::HEAD)
        && request.uri().path() == gate.health_path;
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
        None
    } else {
        let slot = match gate.admit(request.headers()) {
            Ok(slot) => slot,
            Err(r) => return r,
        };
        match gate.handle.enter(gate.max_hold).await {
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

async fn forward(gate: &Gate, mut request: Request, guard: Option<(InFlight, Slot)>) -> Response {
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
    let answer = tokio::time::timeout(gate.response_timeout, gate.client.request(request)).await;
    let Ok(answer) = answer else {
        return error(StatusCode::GATEWAY_TIMEOUT, "server did not answer in time");
    };
    match answer {
        Ok(response) => {
            let (mut parts, body) = response.into_parts();
            strip_hop_by_hop(&mut parts.headers);
            let body = Counted {
                body: Body::new(body),
                _guard: guard,
            };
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

/// Keeps the request counted until its response has been sent or abandoned.
struct Counted {
    body: Body,
    _guard: Option<(InFlight, Slot)>,
}

impl HttpBody for Counted {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Bytes>, axum::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.body.size_hint()
    }
}
