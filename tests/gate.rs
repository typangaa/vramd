use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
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
            if buf[..n].starts_with(b"GET /stream") {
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

async fn gate(backend: String, state: State, max_hold: Duration) -> (String, Arc<Handle>) {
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
    ));
    (addr, handle)
}

async fn send(addr: &str, path: &str) -> TcpStream {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n");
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
