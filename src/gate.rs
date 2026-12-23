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

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// SHA-256 of each key to its owner's uid; the daemon keeps it current.
pub type Keys = Arc<RwLock<HashMap<String, u32>>>;

pub fn hash_key(key: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(key.as_bytes()))
}

/// Who may use the gate (`keys`: `None` is everyone) and how much each may.
pub struct Access {
    pub keys: Option<Keys>,
    pub backend_key: Option<String>,
    pub max_in_flight: usize,
    pub max_held: usize,
}

type Counts = Arc<Mutex<HashMap<(u32, usize), usize>>>;

/// A user's request counted as held (0) or in flight (1) until dropped.
struct Slot(Counts, (u32, usize));

impl Drop for Slot {
    fn drop(&mut self) {
        *self.0.lock().expect("lock").entry(self.1).or_default() -= 1;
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
    counts: Counts,
}

impl Gate {
    fn slot(&self, uid: Option<u32>, kind: usize, max: usize) -> Result<Option<Slot>, Response> {
        let Some(uid) = uid else { return Ok(None) };
        let mut counts = self.counts.lock().expect("lock");
        let n = counts.entry((uid, kind)).or_default();
        if *n >= max {
            return Err(error(StatusCode::TOO_MANY_REQUESTS, "too many requests"));
        }
        *n += 1;
        Ok(Some(Slot(self.counts.clone(), (uid, kind))))
    }

    /// The key owner, `None` when no key is needed. Err: the 401.
    fn who(&self, headers: &HeaderMap) -> Result<Option<u32>, Response> {
        let Some(keys) = &self.access.keys else {
            return Ok(None);
        };
        let token = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        let uid = token.and_then(|t| keys.read().expect("lock").get(&hash_key(t.trim())).copied());
        let msg = "a key is needed: Authorization: Bearer";
        uid.map(Some)
            .ok_or_else(|| error(StatusCode::UNAUTHORIZED, msg))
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
        reserved,
        max_hold,
        response_timeout,
        client,
        access,
        counts: Arc::default(),
    });
    axum::serve(listener, Router::new().fallback(proxy).with_state(gate)).await
}

fn error(status: StatusCode, message: &str) -> Response {
    let body = serde_json::json!({ "error": { "message": message, "type": "vramd" } });
    (status, axum::Json(body)).into_response()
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
    let path = request.uri().path();
    if gate.reserved.iter().any(|r| path.starts_with(r.as_str())) {
        return error(StatusCode::FORBIDDEN, "reserved for vramd");
    }
    let health = matches!(*request.method(), Method::GET | Method::HEAD)
        && request.uri().path() == gate.health_path;
    // Health stays open for monitoring; it neither wakes the server nor costs it.
    let uid = match gate.who(request.headers()) {
        Ok(uid) => uid,
        Err(_) if health => None,
        Err(r) => return r,
    };
    // A health check must not wake the server.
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
        let held = match gate.slot(uid, 0, gate.access.max_held) {
            Ok(slot) => slot,
            Err(r) => return r,
        };
        let entered = gate.handle.enter(gate.max_hold).await;
        drop(held);
        match entered {
            Ok(guard) => match gate.slot(uid, 1, gate.access.max_in_flight) {
                Ok(slot) => Some((guard, slot)),
                Err(r) => return r,
            },
            Err(busy) => {
                let mut r = error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "the server is busy elsewhere",
                );
                r.headers_mut()
                    .insert(header::RETRY_AFTER, busy.retry_after_s.into());
                return r;
            }
        }
    };
    forward(&gate, request, guard).await
}

async fn forward(
    gate: &Gate,
    mut request: Request,
    guard: Option<(InFlight, Option<Slot>)>,
) -> Response {
    let path = request.uri().path_and_query().map_or("/", |p| p.as_str());
    let Ok(uri) = format!("http://{}{path}", gate.backend).parse() else {
        return error(StatusCode::BAD_GATEWAY, "bad backend address");
    };
    *request.uri_mut() = uri;
    *request.version_mut() = Version::HTTP_11;
    strip_hop_by_hop(request.headers_mut());
    // The client's key is for us; the server gets its own, if it wants one.
    if gate.access.keys.is_some() || gate.access.backend_key.is_some() {
        request.headers_mut().remove(header::AUTHORIZATION);
    }
    if let Some(k) = &gate.access.backend_key {
        let bearer = HeaderValue::from_str(&format!("Bearer {k}"));
        request
            .headers_mut()
            .extend(bearer.map(|v| (header::AUTHORIZATION, v)));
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
    _guard: Option<(InFlight, Option<Slot>)>,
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
