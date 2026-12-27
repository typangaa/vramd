//! The command line's side of the control socket.

use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::header::{HeaderValue, AUTHORIZATION};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::signal::unix::{signal, SignalKind};

use crate::proto::{Ask, Event, Grant, Kind};
use crate::runner::{self, Runner};
use crate::status::Ended;

/// How long a queued client waits for a restarting daemon.
const RECONNECT: Duration = Duration::from_secs(60);
/// How often `wait` asks.
const POLL: Duration = Duration::from_secs(2);

/// One HTTP/1 request on a connection of its own. `key` is an `Authorization` header.
pub async fn send(
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    (method, host, path): (&str, &str, &str),
    key: Option<&HeaderValue>,
    body: Vec<u8>,
) -> Result<hyper::Response<Incoming>> {
    let (mut send, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(conn);
    let mut req = hyper::Request::builder()
        .method(method)
        .uri(path)
        .header("host", host)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body)))?;
    if let Some(key) = key {
        req.headers_mut().insert(AUTHORIZATION, key.clone());
    }
    Ok(send.send_request(req).await?)
}

pub async fn call(
    socket: &Path,
    method: &str,
    path: &str,
    body: Vec<u8>,
) -> Result<hyper::Response<Incoming>> {
    let stream = UnixStream::connect(socket).await.with_context(|| {
        format!(
            "cannot reach the daemon at {} (is `vramd daemon` running?)",
            socket.display()
        )
    })?;
    let res = send(stream, (method, "vramd", path), None, body).await?;
    if res.status().is_success() {
        return Ok(res);
    }
    let status = res.status();
    let text = res.into_body().collect().await?.to_bytes();
    let message = serde_json::from_slice::<serde_json::Value>(&text)
        .ok()
        .and_then(|v| v["error"].as_str().map(str::to_string))
        .unwrap_or_else(|| String::from_utf8_lossy(&text).into_owned());
    bail!("{status}: {message}")
}

pub async fn json<T: serde::de::DeserializeOwned>(
    socket: &Path,
    method: &str,
    path: &str,
    body: Vec<u8>,
) -> Result<T> {
    let res = call(socket, method, path, body).await?;
    Ok(serde_json::from_slice(
        &res.into_body().collect().await?.to_bytes(),
    )?)
}

/// Splits the lease stream into events.
struct Events {
    body: Incoming,
    buffer: Vec<u8>,
}

impl Events {
    fn new(res: hyper::Response<Incoming>) -> Self {
        Events {
            body: res.into_body(),
            buffer: Vec::new(),
        }
    }

    /// `None` when the daemon has gone. Cancel safe.
    async fn next(&mut self) -> Option<Event> {
        loop {
            if let Some(end) = self.buffer.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.buffer.drain(..=end).collect();
                match serde_json::from_slice(&line) {
                    Ok(e) => return Some(e),
                    Err(_) => continue,
                }
            }
            let frame = self.body.frame().await?.ok()?;
            if let Ok(data) = frame.into_data() {
                self.buffer.extend_from_slice(&data);
            }
        }
    }
}

/// Print a submitted job's output, with `follow` until it ends.
pub async fn logs(socket: &Path, id: u64, follow: bool) -> Result<()> {
    use std::io::Write;
    let path = format!("/v1/jobs/{id}/log?follow={follow}");
    let mut body = call(socket, "GET", &path, Vec::new()).await?.into_body();
    while let Some(frame) = body.frame().await {
        if let Ok(data) = frame.context("the log was cut off")?.into_data() {
            std::io::stdout().write_all(&data)?;
            std::io::stdout().flush()?;
        }
    }
    Ok(())
}

/// Block until job `id`, or its array, has ended, and say how. Returns the
/// exit code. Rides out a restart of the daemon.
pub async fn wait(socket: &Path, id: u64, array: bool, timeout: Option<u64>) -> Result<i32> {
    let path = format!("/v1/jobs/{id}/wait?array={array}");
    let ask = || json::<Option<Ended>>(socket, "GET", &path, Vec::new());
    let ended = async {
        let mut answered: Option<Instant> = None;
        loop {
            match ask().await {
                Ok(Some(end)) => return Ok(end),
                Ok(None) => answered = Some(Instant::now()),
                // An HTTP status, or a daemon that was never there or is gone.
                Err(e)
                    if e.to_string().starts_with('4')
                        || answered.is_none_or(|t| t.elapsed() > RECONNECT) =>
                {
                    return Err(e)
                }
                Err(_) => {}
            }
            tokio::time::sleep(POLL).await;
        }
    };
    let limit = timeout.map_or(Duration::MAX, Duration::from_secs);
    let ended = match tokio::time::timeout(limit, ended).await {
        Ok(ended) => ended?,
        // It may have ended since it was last asked about.
        Err(_) => match tokio::time::timeout(POLL, ask()).await {
            Ok(Ok(Some(end))) => end,
            _ => bail!("job {id} has not ended yet (--timeout)"),
        },
    };
    eprintln!("{}", ended.line);
    Ok(ended.code)
}

/// Take the lease up again, waiting for the daemon to come back. Fails when it
/// says no.
async fn reattach(socket: &Path, id: u64, waiting: bool) -> Result<Events> {
    loop {
        let body = serde_json::to_vec(&serde_json::json!({ "waiting": waiting }))?;
        match call(socket, "POST", &format!("/v1/lease/{id}"), body).await {
            Ok(res) => return Ok(Events::new(res)),
            // An HTTP status, not a failure to connect.
            Err(e) if e.to_string().starts_with('4') => return Err(e),
            Err(_) => tokio::time::sleep(Duration::from_secs(1)).await,
        }
    }
}

/// The job's id and grant, riding out a restart of the daemon.
async fn granted(socket: &Path, events: &mut Events) -> Result<(u64, Grant)> {
    let mut job = 0;
    loop {
        while let Some(event) = events.next().await {
            match event {
                Event::Queued { id } => {
                    job = id;
                    eprintln!("vramd: job {id} queued");
                }
                Event::Waiting { reason } => eprintln!("vramd: {reason}"),
                Event::Granted(grant) => return Ok((job, grant)),
                Event::Revoke { .. } => bail!("cancelled"),
                Event::Ping => {}
            }
        }
        if job == 0 {
            bail!("lost the daemon while waiting");
        }
        eprintln!("vramd: lost the daemon; waiting for it to come back");
        *events = tokio::time::timeout(RECONNECT, reattach(socket, job, true))
            .await
            .context("lost the daemon while waiting")??;
    }
}

/// Hold a lease while running `ask.cmd` here (or until Ctrl-C without one).
/// Returns the exit code.
pub async fn lease(socket: &Path, ask: Ask) -> Result<i32> {
    let body = serde_json::to_vec(&ask)?;
    let res = call(socket, "POST", "/v1/lease", body).await?;
    let mut events = Events::new(res);
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let (id, grant) = tokio::select! {
        g = granted(socket, &mut events) => g?,
        _ = interrupt.recv() => return Ok(130),
        _ = terminate.recv() => return Ok(143),
    };
    eprintln!("vramd: granted cards {:?}", grant.gpus);

    if ask.cmd.is_empty() {
        let mut connected = true;
        loop {
            tokio::select! {
                e = events.next(), if connected => match e {
                    Some(Event::Revoke { .. }) => return Ok(1),
                    Some(_) => {}
                    None => {
                        connected = false;
                        eprintln!("vramd: lost the daemon; still holding");
                    }
                },
                again = reattach(socket, id, false), if !connected => {
                    events = again?;
                    connected = true;
                }
                _ = interrupt.recv() => return Ok(0),
                _ = terminate.recv() => return Ok(0),
            }
        }
    }

    // An adopted client is limited already, and so is what it starts.
    let systemd = !grant.adopted && std::env::var_os("VRAMD_NO_SYSTEMD").is_none();
    let argv = runner::pinned(&grant.limits, &ask.cmd);
    let mut command = if systemd {
        let mut c = Command::new("systemd-run");
        c.args(["--user", "--scope", "--quiet", "--collect"])
            .arg(format!("--unit={}", grant.unit));
        if ask.kind != Kind::Hold {
            c.args(runner::properties(&grant.limits, ask.class));
        }
        c.arg("--").args(&argv);
        c
    } else {
        let mut c = Command::new(&argv[0]);
        c.args(&argv[1..]);
        c
    };
    command
        .envs(grant.env.iter().cloned())
        .stdin(Stdio::inherit());
    let score = runner::oom_score(ask.class).to_string();
    // SAFETY: only a file write between fork and exec.
    unsafe {
        command.pre_exec(move || {
            let _ = std::fs::write("/proc/self/oom_score_adj", &score);
            Ok(())
        });
    }
    let mut child = command.spawn().context("start command")?;
    let pid = child.id().map_or(0, |p| p as i32);

    let mut kill_at: Option<tokio::time::Instant> = None;
    let mut connected = true;
    // The daemon no longer knows the lease.
    let mut refused = false;
    let status = loop {
        tokio::select! {
            status = child.wait() => break status?,
            // Ctrl-C reaches the child from the terminal by itself; `kill` does not.
            _ = interrupt.recv() => if !in_foreground() {
                send_signal(systemd, &grant, pid, libc::SIGTERM).await;
            },
            _ = terminate.recv() => send_signal(systemd, &grant, pid, libc::SIGTERM).await,
            e = events.next(), if connected => match e {
                Some(Event::Revoke { grace_s }) => {
                    eprintln!("vramd: told to make room; stopping in {grace_s}s");
                    send_signal(systemd, &grant, pid, libc::SIGTERM).await;
                    kill_at = Some(tokio::time::Instant::now() + Duration::from_secs(grace_s));
                }
                Some(_) => {}
                None => {
                    connected = false;
                    eprintln!("vramd: lost the daemon; the command keeps running");
                }
            },
            again = reattach(socket, id, false), if !connected && !refused => match again {
                Ok(stream) => {
                    events = stream;
                    connected = true;
                }
                Err(e) => {
                    refused = true;
                    eprintln!("vramd: {e:#}");
                }
            },
            () = tokio::time::sleep_until(kill_at.unwrap_or_else(tokio::time::Instant::now)),
                if kill_at.is_some() =>
            {
                send_signal(systemd, &grant, pid, libc::SIGKILL).await;
                kill_at = None;
            }
        }
    };
    use std::os::unix::process::ExitStatusExt;
    let code = status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
    // Tell the daemon while we still hold the lease: without this the job
    // counts as failed. It may be restarting, so try for a while.
    let report = async {
        let path = format!("/v1/jobs/{id}/exit");
        let body = serde_json::to_vec(&serde_json::json!({ "code": code }))?;
        while let Err(e) = call(socket, "POST", &path, body.clone()).await {
            if e.to_string().starts_with('4') {
                return Err(e);
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        anyhow::Ok(())
    };
    let _ = tokio::time::timeout(Duration::from_secs(10), report).await;
    Ok(code)
}

/// Signal the command: its whole unit or scope where there is one.
/// Whether a terminal sends its Ctrl-C to us, and so to our child.
fn in_foreground() -> bool {
    use std::os::fd::AsRawFd;
    std::fs::File::open("/dev/tty").is_ok_and(|tty| {
        // SAFETY: both only take and return integers.
        unsafe { libc::tcgetpgrp(tty.as_raw_fd()) == libc::getpgrp() }
    })
}

async fn send_signal(systemd: bool, grant: &Grant, pid: i32, sig: i32) {
    if systemd {
        let force = sig == libc::SIGKILL;
        let _ = Runner::Systemd.stop(&grant.unit, force).await;
        return;
    }
    let peers = grant.adopted.then(|| scope_peers(&grant.unit)).flatten();
    for pid in peers.unwrap_or_else(|| vec![pid]) {
        if pid > 1 {
            // SAFETY: kill() has no memory effects.
            unsafe { libc::kill(pid, sig) };
        }
    }
}

/// The other processes in our scope, if we are in `unit`.
fn scope_peers(unit: &str) -> Option<Vec<i32>> {
    let group = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let group = group.trim_end().strip_prefix("0::")?;
    if !group.ends_with(&format!("/{unit}")) {
        return None;
    }
    let procs = std::fs::read_to_string(format!("/sys/fs/cgroup{group}/cgroup.procs")).ok()?;
    let me = std::process::id() as i32;
    let others = procs.lines().filter_map(|l| l.parse().ok());
    Some(others.filter(|&p| p != me).collect())
}
