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
            if buf[..n].starts_with(b"GET /echo") {
                // Say which Authorization header arrived.
                let text = String::from_utf8_lossy(&buf[..n]).to_lowercase();
                let auth = text.lines().find(|l| l.starts_with("authorization:"));
                let body = format!("auth=[{}]", auth.unwrap_or("none"));
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                s.write_all(reply.as_bytes()).await.unwrap();
            } else if buf[..n].starts_with(b"GET /stream") {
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
    Access {
        keys: None,
        backend_key: None,
        max_in_flight: 8,
        max_held: 32,
    }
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
    let handle = Handle::new(state);
    let h = handle.clone();
    tokio::spawn(vramd::gate::serve(
        listener,
        backend,
        h,
        "/health".into(),
        vec!["/v1/vram".into()],
        max_hold,
        Duration::from_secs(1),
        access,
    ));
    (addr, handle)
}

async fn send(addr: &str, path: &str) -> TcpStream {
    send_with(addr, path, "").await
}

async fn send_with(addr: &str, path: &str, extra: &str) -> TcpStream {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n{extra}\r\n");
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
    let request = send(&addr, "/v1/chat").await;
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

fn keyed(keys: &Keys, backend_key: Option<&str>, max: usize) -> Access {
    Access {
        keys: Some(keys.clone()),
        backend_key: backend_key.map(Into::into),
        max_in_flight: max,
        max_held: max,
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
    let access = keyed(&keys, Some("secret"), 8);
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
    let access = keyed(&keys, None, 8);
    let (addr, _h) = gate_with(backend, State::Running, Duration::from_secs(1), access).await;
    let ok = read_all(send_with(&addr, "/echo", &bearer("k1")).await).await;
    assert!(ok.ends_with("auth=[none]"), "{ok}");
}

#[tokio::test]
async fn one_users_cap_leaves_the_others_alone() {
    let (backend, finish) = backend().await;
    let keys = Keys::default();
    keys.write().unwrap().insert(hash_key("a"), 1000);
    keys.write().unwrap().insert(hash_key("b"), 1001);
    let access = keyed(&keys, None, 1);
    let (addr, handle) = gate_with(backend, State::Running, Duration::from_secs(1), access).await;
    // A's stream takes A's only slot.
    let mut s = send_with(&addr, "/stream", &bearer("a")).await;
    let mut seen = Vec::new();
    while !String::from_utf8_lossy(&seen).contains("first") {
        let mut buf = [0; 256];
        let n = s.read(&mut buf).await.unwrap();
        seen.extend_from_slice(&buf[..n]);
    }
    let again = read_all(send_with(&addr, "/v1/chat", &bearer("a")).await).await;
    assert!(again.starts_with("HTTP/1.1 429"), "{again}");
    let other = read_all(send_with(&addr, "/v1/chat", &bearer("b")).await).await;
    assert!(other.starts_with("HTTP/1.1 200"), "{other}");
    finish.send(()).unwrap();
    read_all(s).await;
    for _ in 0..100 {
        if handle.in_flight() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let after = read_all(send_with(&addr, "/v1/chat", &bearer("a")).await).await;
    assert!(after.starts_with("HTTP/1.1 200"), "{after}");
}

#[tokio::test]
async fn held_requests_are_capped_too() {
    let (backend, _finish) = backend().await;
    let keys = Keys::default();
    keys.write().unwrap().insert(hash_key("a"), 1000);
    let access = keyed(&keys, None, 1);
    let (addr, handle) = gate_with(backend, State::Stopped, Duration::from_secs(10), access).await;
    let held = send_with(&addr, "/v1/chat", &bearer("a")).await;
    while handle.waiting() == 0 {
        tokio::task::yield_now().await;
    }
    let more = read_all(send_with(&addr, "/v1/chat", &bearer("a")).await).await;
    assert!(more.starts_with("HTTP/1.1 429"), "{more}");
    drop(held);
}
