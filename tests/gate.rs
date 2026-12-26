use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use vramd::gate::{hash_key, Access, Keys};
use vramd::service::{Handle, State};

/// Answers every request; `/stream` keeps its body open until told to finish.
async fn backend() -> (String, oneshot::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let (finish, finished) = oneshot::channel();
    let mut finished = Some(finished);
    tokio::spawn(async move {
        loop {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0; 4096];
            let n = s.read(&mut buf).await.unwrap();
            if buf[..n].starts_with(b"POST /echo") {
                // Say which Authorization header arrived.
                let text = String::from_utf8_lossy(&buf[..n]).to_lowercase();
                let auth = text.lines().find(|l| l.starts_with("authorization:"));
                let body = format!("auth=[{}]", auth.unwrap_or("none"));
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                s.write_all(reply.as_bytes()).await.unwrap();
            } else if buf[..n].starts_with(b"POST /stream") {
                let done = finished.take().unwrap();
                tokio::spawn(async move {
                    let head = "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n";
                    s.write_all(head.as_bytes()).await.unwrap();
                    s.write_all(b"5\r\nfirst\r\n").await.unwrap();
                    done.await.unwrap();
                    s.write_all(b"0\r\n\r\n").await.unwrap();
                });
            } else {
                let reply = "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok";
                s.write_all(reply.as_bytes()).await.unwrap();
            }
        }
    });
    (addr, finish)
}

fn open() -> Access {
    Access::default()
}

async fn gate(backend: String, state: State, max_hold: Duration) -> (String, Arc<Handle>) {
    gate_with(backend, state, max_hold, open()).await
}

async fn gate_with(
    backend: String,
    state: State,
    max_hold: Duration,
    access: Access,
) -> (String, Arc<Handle>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let handle = Handle::new("t", state);
    handle.set_timeouts(vramd::service::Timeouts {
        max_hold,
        response: Duration::from_secs(1),
    });
    let h = handle.clone();
    let config = format!(
        "[[service]]\nname = 't'\ngpus = [0]\nvram = '8G'\nlisten = '{addr}'\nbackend = '{backend}'\n\
         block_paths = ['/v1/vram']\ncontrol = {{ systemd = 't.service' }}\n"
    );
    let cfg = vramd::config::Config::parse(&config)
        .unwrap()
        .services
        .remove(0);
    tokio::spawn(vramd::gate::serve(listener, cfg, h, access));
    (addr, handle)
}

async fn send(addr: &str, path: &str) -> TcpStream {
    send_with(addr, path, "").await
}

async fn send_with(addr: &str, path: &str, extra: &str) -> TcpStream {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let method = if path == "/health" { "GET" } else { "POST" };
    let req =
        format!("{method} {path} HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n{extra}\r\n");
    s.write_all(req.as_bytes()).await.unwrap();
    s
}

async fn read_all(mut s: TcpStream) -> String {
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    out
}

#[tokio::test]
async fn holds_while_stopped_then_forwards() {
    let (backend, _finish) = backend().await;
    let (addr, handle) = gate(backend, State::Stopped, Duration::from_secs(10)).await;
    let health = read_all(send(&addr, "/health").await).await;
    assert!(health.contains("stopped"), "{health}");
    assert_eq!(handle.waiting(), 0);
    // Not resident, so somebody has to ask for it: a request that only looks will do.
    let mut request = TcpStream::connect(&addr).await.unwrap();
    let look = b"GET /v1/models HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n";
    request.write_all(look).await.unwrap();
    while handle.waiting() == 0 {
        tokio::task::yield_now().await;
    }
    handle.set_state(State::Running);
    let answer = read_all(request).await;
    assert!(
        answer.starts_with("HTTP/1.1 200") && answer.ends_with("ok"),
        "{answer}"
    );
}

#[tokio::test]
async fn gives_503_after_max_hold() {
    let (backend, _finish) = backend().await;
    let (addr, _handle) = gate(backend, State::Stopped, Duration::from_millis(50)).await;
    let answer = read_all(send(&addr, "/v1/chat").await).await;
    assert!(answer.starts_with("HTTP/1.1 503"), "{answer}");
    assert!(
        answer.to_lowercase().contains("retry-after: 30"),
        "{answer}"
    );
}

#[tokio::test]
async fn a_stream_is_in_flight_until_it_ends() {
    let (backend, finish) = backend().await;
    let (addr, handle) = gate(backend, State::Running, Duration::from_secs(1)).await;
    let mut s = send(&addr, "/stream").await;
    let mut seen = Vec::new();
    while !String::from_utf8_lossy(&seen).contains("first") {
        let mut buf = [0; 256];
        let n = s.read(&mut buf).await.unwrap();
        seen.extend_from_slice(&buf[..n]);
    }
    assert_eq!(handle.in_flight(), 1);
    // Longer than the response timeout: that one ends with the headers.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    finish.send(()).unwrap();
    read_all(s).await;
    for _ in 0..100 {
        if handle.in_flight() == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("still in flight");
}

#[tokio::test]
async fn gives_504_when_the_server_never_answers() {
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend = silent.local_addr().unwrap().to_string();
    let (addr, handle) = gate(backend, State::Running, Duration::from_secs(1)).await;
    let request = read_all(send(&addr, "/v1/chat").await);
    let answer = tokio::time::timeout(Duration::from_secs(5), request)
        .await
        .expect("still waiting");
    assert!(answer.starts_with("HTTP/1.1 504"), "{answer}");
    assert_eq!(handle.in_flight(), 0);
}

fn keyed(keys: &Keys, backend_key: Option<&str>) -> Access {
    Access {
        keys: Some(keys.clone()),
        backend_key: backend_key.map(|k| format!("Bearer {k}").parse().unwrap()),
        ..Default::default()
    }
}

fn bearer(key: &str) -> String {
    format!("authorization: Bearer {key}\r\n")
}

#[tokio::test]
async fn a_key_is_needed_and_not_forwarded() {
    let (backend, _finish) = backend().await;
    let keys = Keys::default();
    keys.write().unwrap().insert(hash_key("k1"), 1000);
    let access = keyed(&keys, Some("secret"));
    let (addr, _h) = gate_with(backend, State::Running, Duration::from_secs(1), access).await;
    let no = read_all(send(&addr, "/echo").await).await;
    assert!(no.starts_with("HTTP/1.1 401"), "{no}");
    let bad = read_all(send_with(&addr, "/echo", &bearer("nope")).await).await;
    assert!(bad.starts_with("HTTP/1.1 401"), "{bad}");
    // Health stays open.
    let health = read_all(send(&addr, "/health").await).await;
    assert!(health.starts_with("HTTP/1.1 200"), "{health}");
    let ok = read_all(send_with(&addr, "/echo", &bearer("k1")).await).await;
    assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
    // The backend sees its own key, never the client's.
    assert!(ok.ends_with("auth=[authorization: bearer secret]"), "{ok}");
    assert!(!ok.contains("k1"), "{ok}");
    keys.write().unwrap().clear();
    let revoked = read_all(send_with(&addr, "/echo", &bearer("k1")).await).await;
    assert!(revoked.starts_with("HTTP/1.1 401"), "{revoked}");
}

#[tokio::test]
async fn without_a_backend_key_none_is_sent() {
    let (backend, _finish) = backend().await;
    let keys = Keys::default();
    keys.write().unwrap().insert(hash_key("k1"), 1000);
    let access = keyed(&keys, None);
    let (addr, _h) = gate_with(backend, State::Running, Duration::from_secs(1), access).await;
    let ok = read_all(send_with(&addr, "/echo", &bearer("k1")).await).await;
    assert!(ok.ends_with("auth=[none]"), "{ok}");
}

#[tokio::test]
async fn one_users_cap_leaves_the_others_alone() {
    let (backend, _finish) = backend().await;
    let keys = Keys::default();
    keys.write().unwrap().insert(hash_key("a"), 1000);
    keys.write().unwrap().insert(hash_key("b"), 1001);
    let access = keyed(&keys, None);
    let (addr, handle) = gate_with(backend, State::Stopped, Duration::from_secs(10), access).await;
    // A's eight requests are held.
    let mut held = Vec::new();
    for _ in 0..8 {
        held.push(send_with(&addr, "/v1/chat", &bearer("a")).await);
    }
    while handle.waiting() < 8 {
        tokio::task::yield_now().await;
    }
    let more = read_all(send_with(&addr, "/v1/chat", &bearer("a")).await).await;
    assert!(more.starts_with("HTTP/1.1 429"), "{more}");
    // B is let in, and everyone is served once the server runs.
    let other = send_with(&addr, "/v1/chat", &bearer("b")).await;
    while handle.waiting() < 9 {
        tokio::task::yield_now().await;
    }
    handle.set_state(State::Running);
    assert!(read_all(other).await.starts_with("HTTP/1.1 200"));
    for s in held {
        assert!(read_all(s).await.starts_with("HTTP/1.1 200"));
    }
    let after = read_all(send_with(&addr, "/v1/chat", &bearer("a")).await).await;
    assert!(after.starts_with("HTTP/1.1 200"), "{after}");
}

#[tokio::test]
async fn the_cap_counts_all_addresses_of_a_service() {
    let keys = Keys::default();
    keys.write().unwrap().insert(hash_key("a"), 1000);
    let access = keyed(&keys, None);
    let wait = Duration::from_secs(10);
    let (one, first) = gate_with("-".into(), State::Stopped, wait, access.clone()).await;
    let (two, _h) = gate_with("-".into(), State::Stopped, wait, access).await;
    let mut held = Vec::new();
    for _ in 0..8 {
        held.push(send_with(&one, "/v1/chat", &bearer("a")).await);
    }
    while first.waiting() < 8 {
        tokio::task::yield_now().await;
    }
    let more = read_all(send_with(&two, "/v1/chat", &bearer("a")).await).await;
    assert!(more.starts_with("HTTP/1.1 429"), "{more}");
}

#[tokio::test]
async fn no_spelling_reaches_a_reserved_path() {
    let (backend, _finish) = backend().await;
    let (addr, _h) = gate(backend, State::Running, Duration::from_secs(1)).await;
    for path in [
        "/v1/vram",
        "//v1/vram",
        "/v1//vram",
        "/v1/./vram",
        "/v1/x/../vram",
        "/v1/%2e/vram",
        "/v1/x/%2E%2e/vram",
        "/v1/%76ram",
        "/v1%2Fvram",
        "/v1%2f%2fvram",
        "/v1/%2576ram",
        "/v1%5Cvram",
        "/v1;a/vram",
        "/V1/VRAM",
        "http://localhost/v1/vram",
        "http://localhost//v1/vram",
    ] {
        let answer = read_all(send(&addr, path).await).await;
        let refused = answer.starts_with("HTTP/1.1 403") || answer.starts_with("HTTP/1.1 400");
        assert!(refused, "{path}: {answer}");
    }
    for path in [
        "/",
        "/v1/chat/completions",
        "/v1/models/",
        "/v1/models/org%2Fmodel-1.5%3Alatest",
        "/v1/files?path=//a/../b%25",
    ] {
        let answer = read_all(send(&addr, path).await).await;
        assert!(answer.starts_with("HTTP/1.1 200"), "{path}: {answer}");
    }
}

#[tokio::test]
async fn without_keys_other_sites_are_refused() {
    let (backend, _finish) = backend().await;
    let (addr, _h) = gate(backend, State::Running, Duration::from_secs(1)).await;
    for headers in [
        "origin: https://evil.example\r\n",
        "origin: null\r\n",
        "origin: http://localhost.evil.example:80\r\n",
        "sec-fetch-site: cross-site\r\n",
    ] {
        let answer = read_all(send_with(&addr, "/v1/chat", headers).await).await;
        assert!(answer.starts_with("HTTP/1.1 403"), "{headers}: {answer}");
    }
    for headers in [
        "",
        "origin: http://localhost:3000\r\nsec-fetch-site: same-site\r\n",
        "origin: http://127.0.0.1:3000\r\nsec-fetch-site: cross-site\r\n",
        "sec-fetch-site: none\r\n",
    ] {
        let answer = read_all(send_with(&addr, "/v1/chat", headers).await).await;
        assert!(answer.starts_with("HTTP/1.1 200"), "{headers}: {answer}");
    }
}
